//! DAILY MARKET VIEW Telegram worker.
//!
//! Sends exactly three discretionary plans per weekday, DST-aware:
//! 08:00 VN plus 30 minutes before London and NYSE open (NYSE brief at
//! 21:00 VN / 20:00 VN in US DST). Every daily send goes through
//! the AI Market Strategist; if AI is unavailable the deterministic plan is
//! still sent with an explicit warning. The worker never inserts a signal,
//! consumes quota or places an order.

use crate::api::market_view::{compute_market_outlook_inner, review_brief, BriefSource};
use crate::api::{persist_state, AppState};
use crate::daily_plan::PlanSlot;
use crate::market_view::MarketOutlook;
use crate::models::Timeframe;
use crate::models::{BotConfig, Candle};
use chrono::{DateTime, Datelike, Duration, Utc};
use std::collections::HashMap;
use std::time::Duration as StdDuration;
use tracing::{info, warn};

const MARKET_VIEW_INTERVAL_SECS: u64 = 15;
pub(crate) const MIN_DAILY_CONFIDENCE: u8 = 60;
const DAILY_VIEW_RETENTION_DAYS: i64 = 7;
/// A slot may still be sent after a short late restart, but not after the
/// signal/brief window has effectively passed. Keep this aligned with the
/// Daily Signal plan-age cap.
const MAX_SLOT_AGE_MINUTES: i64 = 30;

/// Return the current session-relative slot if it is due, not sent yet and
/// young enough to be useful. A late restart does not replay an old slot.
fn daily_plan_slot(
    now: DateTime<Utc>,
    sent: &HashMap<String, DateTime<Utc>>,
    lead_minutes: i64,
) -> Option<crate::daily_plan::PlanSlot> {
    if matches!(
        (now + Duration::hours(7)).weekday(),
        chrono::Weekday::Sat | chrono::Weekday::Sun
    ) {
        return None;
    }
    let slot = crate::daily_plan::current_slot_with_lead(now, lead_minutes);
    let data_ready_at =
        slot.generated_at + Duration::minutes(crate::daily_plan::SLOT_DATA_DELAY_MINUTES);
    if now < data_ready_at {
        return None;
    }
    let age_minutes = (now - slot.generated_at).num_minutes();
    if !(0..=MAX_SLOT_AGE_MINUTES).contains(&age_minutes) {
        return None;
    }
    (!sent.contains_key(&slot.key)).then_some(slot)
}

pub(crate) fn prune_daily_view_sent(sent: &mut HashMap<String, DateTime<Utc>>, now: DateTime<Utc>) {
    let cutoff = now - Duration::days(DAILY_VIEW_RETENTION_DAYS);
    sent.retain(|_, at| *at >= cutoff);
}

pub(crate) fn no_plan_reason(outlook: &MarketOutlook) -> String {
    let mut reason = match outlook.primary.as_ref() {
        None => "Chưa có PRIMARY.".to_string(),
        Some(primary) if primary.confidence < MIN_DAILY_CONFIDENCE => format!(
            "PRIMARY confidence {}% < {}%.",
            primary.confidence, MIN_DAILY_CONFIDENCE
        ),
        Some(_) => "Không đạt điều kiện gửi.".to_string(),
    };
    if let Some(note) = outlook
        .no_trade_reason
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        reason.push(' ');
        reason.push_str(note);
    }
    reason
}

#[derive(Debug, PartialEq)]
pub(crate) enum BriefError {
    Conflict(&'static str),
    Telegram,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BriefReceipt {
    status: &'static str,
    message_id: i64,
    slot: String,
    confidence: u8,
    ai: bool,
}

fn brief_labels(slot: &PlanSlot, now: DateTime<Utc>, manual: bool) -> (String, String) {
    if manual {
        let time = (now + Duration::hours(7)).format("%H:%M").to_string();
        (
            format!("MANUAL / LATE - {} - {}", slot.session_label, time),
            format!("{time} VN"),
        )
    } else {
        (slot.data_label.clone(), format!("{} VN", slot.data_label))
    }
}

pub(crate) async fn send_daily_brief(
    state: &AppState,
    config: &BotConfig,
    slot: &PlanSlot,
    now: DateTime<Utc>,
    manual_candles: Option<Vec<Candle>>,
) -> Result<BriefReceipt, BriefError> {
    // Serialize the check through delivery without holding a state RwLock over network I/O.
    static SEND_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = SEND_LOCK
        .try_lock()
        .map_err(|_| BriefError::Conflict("Daily View send in progress"))?;
    if state.daily_view_sent.read().await.contains_key(&slot.key) {
        return Err(BriefError::Conflict(
            "Daily View already sent for this slot",
        ));
    }
    let manual = manual_candles.is_some();
    let source = manual_candles.map_or(BriefSource::Scheduled, BriefSource::Manual);
    let snapshot = compute_market_outlook_inner(state, config, now, source).await;
    if !manual && snapshot.outlook.plan_stale {
        return Err(BriefError::Conflict("Waiting for the slot M15 close"));
    }
    let outlook = review_brief(state, config, snapshot).await;
    let confidence = outlook.primary.as_ref().map_or(0, |p| p.confidence);
    let ai = outlook.strategist.is_some();
    let (label, data_as_of) = brief_labels(slot, now, manual);
    let telegram = state.telegram.read().await.clone();
    let message_id = if confidence >= MIN_DAILY_CONFIDENCE {
        telegram
            .send_daily_view(&outlook, &label, &data_as_of, None)
            .await
    } else {
        telegram
            .send_daily_view_no_plan(&label, &no_plan_reason(&outlook), &data_as_of, None)
            .await
    }
    .map_err(|_| BriefError::Telegram)?;

    {
        let sent_at = Utc::now();
        let mut sent = state.daily_view_sent.write().await;
        sent.insert(slot.key.clone(), sent_at);
        prune_daily_view_sent(&mut sent, sent_at);
    }
    if let Err(err) = persist_state(state).await {
        warn!(
            "[Market View] Could not persist sent slot {}: {}",
            slot.key, err
        );
    }
    info!(
        "[Market View] DAILY {} VN (slot {} - {}) state {} confidence {}% ai={} msg_id={}",
        label,
        slot.label,
        slot.session_label,
        outlook.bot_state.as_str(),
        confidence,
        ai,
        message_id
    );
    Ok(BriefReceipt {
        status: "sent",
        message_id,
        slot: slot.key.clone(),
        confidence,
        ai,
    })
}

pub fn spawn_market_view_worker(state: AppState) {
    tokio::spawn(async move {
        let lead_minutes = state.config.read().await.session_alert_lead_minutes;
        info!(
            "🧭 [Market View] Worker đã khởi chạy (08:00 + London/NY lead -{}m; gửi sau nến M15 đóng đầu tiên; min confidence {}%, AI mỗi lần gửi).",
            lead_minutes, MIN_DAILY_CONFIDENCE
        );
        let mut interval = tokio::time::interval(StdDuration::from_secs(MARKET_VIEW_INTERVAL_SECS));
        let mut warned_slot = None;

        loop {
            interval.tick().await;
            let config = state.config.read().await.clone();
            if !config.is_active || !config.market_view_telegram_enabled {
                continue;
            }

            let now = Utc::now();
            let sent = state.daily_view_sent.read().await.clone();
            let Some(slot) = daily_plan_slot(now, &sent, config.session_alert_lead_minutes) else {
                continue;
            };
            let latest = state.candles.read().await.last().map(|c| c.timeframe);
            if config.timeframe != Timeframe::M15 || latest.is_some_and(|tf| tf != Timeframe::M15) {
                if warned_slot.as_ref() != Some(&slot.key) {
                    warn!(
                        "[Market View] Daily View slot {} VN requires M15, config.timeframe={}, latest candle={}. Check the feed timeframe.",
                        slot.label, config.timeframe, latest.map(|tf| tf.to_string()).unwrap_or_else(|| "none".into())
                    );
                    warned_slot = Some(slot.key.clone());
                }
                continue;
            }
            if let Err(err) = send_daily_brief(&state, &config, &slot, now, None).await {
                warn!(
                    "[Market View] Daily View {} VN skipped: {:?}",
                    slot.label, err
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn vn_at(y: i32, m: u32, d: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, hour, minute, 0)
            .single()
            .expect("valid Vietnam local time")
            - Duration::hours(7)
    }

    #[test]
    fn late_manual_brief_keeps_session_and_uses_current_vn_time() {
        let now = vn_at(2026, 12, 17, 22, 37);
        let slot = crate::daily_plan::current_slot_with_lead(now, 30);
        assert_eq!(slot.key, "2026-12-17:2100");
        assert_eq!(
            brief_labels(&slot, now, true),
            (
                "MANUAL / LATE - New York brief - 22:37".into(),
                "22:37 VN".into()
            )
        );
        assert_eq!(
            brief_labels(&slot, now, false),
            ("21:15".into(), "21:15 VN".into())
        );
    }

    #[test]
    fn daily_slot_waits_for_the_first_m15_close() {
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 16, 7, 59), &HashMap::new(), 30),
            None
        );
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 16, 8, 0), &HashMap::new(), 30),
            None
        );
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 16, 8, 15), &HashMap::new(), 30).map(|slot| slot.label),
            Some("08:00".to_string())
        );
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 16, 14, 30), &HashMap::new(), 30),
            None
        );
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 16, 14, 45), &HashMap::new(), 30)
                .map(|slot| slot.label),
            Some("14:30".to_string())
        );
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 16, 21, 0), &HashMap::new(), 30),
            None
        );
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 16, 21, 15), &HashMap::new(), 30)
                .map(|slot| slot.label),
            Some("21:00".to_string())
        );
        // Still within the 30-minute send window.
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 16, 21, 16), &HashMap::new(), 30)
                .map(|slot| slot.label),
            Some("21:00".to_string())
        );
        // Too old to replay after a late restart.
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 16, 21, 31), &HashMap::new(), 30),
            None
        );
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 16, 23, 0), &HashMap::new(), 30),
            None
        );
    }

    #[test]
    fn sent_slot_is_not_sent_again() {
        let now = vn_at(2026, 11, 16, 21, 20);
        let mut sent = HashMap::new();
        sent.insert("2026-11-16:2100".to_string(), now);
        assert_eq!(daily_plan_slot(now, &sent, 30), None);
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 17, 8, 15), &sent, 30).map(|slot| slot.label),
            Some("08:00".to_string())
        );
    }

    #[test]
    fn weekends_have_no_daily_slot() {
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 14, 14, 45), &HashMap::new(), 30),
            None
        );
        assert_eq!(
            daily_plan_slot(vn_at(2026, 11, 15, 21, 15), &HashMap::new(), 30),
            None
        );
    }

    #[test]
    fn prune_removes_old_slots() {
        let now = vn_at(2026, 11, 16, 13, 0);
        let mut sent = HashMap::new();
        sent.insert("2026-11-01:0800".to_string(), now - Duration::days(15));
        sent.insert("2026-11-16:0800".to_string(), now - Duration::hours(6));
        prune_daily_view_sent(&mut sent, now);
        assert!(!sent.contains_key("2026-11-01:0800"));
        assert!(sent.contains_key("2026-11-16:0800"));
    }
}
