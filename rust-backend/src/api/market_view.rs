//! Market View API and shared outlook computation.
//!
//! The view is deterministic and always available (including outside the
//! 08:00-05:00 live session). Hard gates produce NO_TRADE. Only explicit
//! POST requests can send a brief. Reading the view never consumes quota.

use super::{current_scenarios, persist_state, preview_scenarios_from_latest, AppState};
use crate::market_strategist::{review_market_strategist, volume_surge_ratio, StrategistView};
use crate::market_view::{build_outlook, score_market, MarketOutlook, OutlookInput};
use crate::market_view_worker::{send_daily_brief, BriefError};
use crate::models::{BotConfig, Candle, SignalStatus, Timeframe};
use crate::news_filter::ImpactLevel;
use crate::rsi::rsi_snapshot;
use crate::scenarios::scenario_triggered;
use crate::scenarios::ScenarioResponse;
use crate::storage::PersistentStore;
use crate::trigger_journal::{record, TriggerEvent};
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use tracing::{info, warn};

pub(super) async fn send_market_view_telegram(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let now = Utc::now();
    let slot = crate::daily_plan::current_slot_with_lead(now, config.session_alert_lead_minutes);
    let candles = {
        let candles = state.candles.read().await;
        match manual_snapshot(&config, &candles, now) {
            Ok(snapshot) => snapshot,
            Err(response) => return response,
        }
    };
    match send_daily_brief(&state, &config, &slot, now, Some(candles)).await {
        Ok(receipt) => (StatusCode::OK, Json(json!(receipt))),
        Err(err) => brief_error_response(err),
    }
}

fn brief_error_response(err: BriefError) -> (StatusCode, Json<serde_json::Value>) {
    let (status, message) = match err {
        BriefError::Conflict(message) => (StatusCode::CONFLICT, message),
        BriefError::Telegram => (StatusCode::BAD_GATEWAY, "Telegram send failed"),
    };
    (status, Json(json!({"status":"error", "message": message})))
}

fn manual_snapshot(
    config: &BotConfig,
    candles: &[Candle],
    now: DateTime<Utc>,
) -> Result<Vec<Candle>, (StatusCode, Json<serde_json::Value>)> {
    let conflict = |message| brief_error_response(BriefError::Conflict(message));
    if config.timeframe != Timeframe::M15 {
        return Err(conflict("config.timeframe must be M15"));
    }
    let candle = candles
        .last()
        .ok_or_else(|| conflict("No M15 candles available"))?;
    if candle.timeframe != Timeframe::M15 {
        return Err(conflict("Latest candle must be M15"));
    }
    // A closed candle remains current while the next bar forms, plus feed grace.
    let bar_ms = Timeframe::M15.duration_millis();
    let age = now
        .timestamp_millis()
        .saturating_sub(candle.timestamp.saturating_add(bar_ms));
    if age < 0 || age > bar_ms.saturating_add(config.max_candle_age_secs.saturating_mul(1000)) {
        return Err(conflict("Latest M15 candle is stale or still forming"));
    }
    Ok(candles
        .iter()
        .filter(|c| c.timeframe == Timeframe::M15)
        .cloned()
        .collect())
}

pub(crate) enum BriefSource {
    Scheduled,
    Manual(Vec<Candle>),
    Dashboard,
}

/// Keep the strategist on the exact scenarios and bars used for the outlook.
pub(crate) struct OutlookSnapshot {
    pub outlook: MarketOutlook,
    scenarios: ScenarioResponse,
    candles: Vec<Candle>,
}

pub async fn compute_market_outlook(state: &AppState) -> MarketOutlook {
    let config = state.config.read().await.clone();
    compute_market_outlook_inner(state, &config, Utc::now(), BriefSource::Scheduled)
        .await
        .outlook
}

pub async fn compute_market_outlook_for_view(state: &AppState) -> MarketOutlook {
    let config = state.config.read().await.clone();
    compute_market_outlook_inner(state, &config, Utc::now(), BriefSource::Dashboard)
        .await
        .outlook
}

pub(crate) async fn compute_market_outlook_inner(
    state: &AppState,
    config: &BotConfig,
    now: DateTime<Utc>,
    source: BriefSource,
) -> OutlookSnapshot {
    let slot = crate::daily_plan::current_slot_with_lead(now, config.session_alert_lead_minutes);
    // Legacy plans have no trustworthy timeframe provenance. Manual sends
    // always bypass them, even when their key matches the current slot.
    let manual = matches!(source, BriefSource::Manual(_));
    let dashboard = matches!(source, BriefSource::Dashboard);
    let (scenarios, candles, plan_snapshot) = if let BriefSource::Manual(candles) = source {
        let scenarios = super::scenarios::latest_scenarios(state, config, &candles, now).await;
        (scenarios, candles, None)
    } else {
        let scenarios = current_scenarios(state).await;
        let plan = state.daily_plan.read().await.clone();
        (scenarios, state.candles.read().await.clone(), plan)
    };
    let plan_current = manual
        || plan_snapshot.as_ref().is_some_and(|plan| {
            plan.slot_key == slot.key && plan.generated_at == slot.generated_at
        });
    let (
        plan_stale,
        plan_carried_from,
        plan_origin_generated_at,
        signal_stale,
        signal_carried_from,
        signal_origin_generated_at,
    ) = {
        let daily = state.daily_signal_state.read().await;
        (
            !plan_current,
            if plan_current {
                None
            } else {
                daily.carried_from.clone()
            },
            if plan_current {
                None
            } else {
                daily.origin_generated_at.map(|origin| origin.to_rfc3339())
            },
            crate::daily_signal::carried_plan_expired(
                daily.carried_from.as_deref(),
                daily.origin_generated_at,
                now,
            ),
            daily.carried_from.clone(),
            daily.origin_generated_at.map(|origin| origin.to_rfc3339()),
        )
    };
    let scenarios = if dashboard && plan_stale {
        preview_scenarios_from_latest(state).await
    } else {
        scenarios
    };
    let last_candle = candles.last().cloned();
    let mut context = state.market_context.read().await.clone();
    if let Some(context) = context.as_mut() {
        if context.rsi_m15.is_none() {
            context.rsi_m15 = Some(rsi_snapshot(
                &candles,
                config.rsi_period,
                config.rsi_overbought,
                config.rsi_oversold,
                config.rsi_divergence_lookback,
                config.rsi_pivot_k,
            ));
        }
    }
    let session_in = PersistentStore::is_within_split_session(now, config.session_filter_enabled);
    let volume_ratio = volume_surge_ratio(&candles, 20);
    let score = score_market(&scenarios, context.as_ref(), volume_ratio);
    let spread = match last_candle.as_ref() {
        Some(candle) => spread_proxy_atr(state, candle).await,
        None => None,
    };
    let no_trade_reason = no_trade_reason(state, config, now, last_candle.as_ref(), spread).await;
    let news_notes = upcoming_news_notes(state, now).await;
    let active_sniper = active_sniper(state).await;
    let strategist = if config.market_strategist_enabled {
        state.market_strategist_view.read().await.clone()
    } else {
        None
    };
    let primary_scenario = scenarios
        .scenarios
        .iter()
        .find(|scenario| scenario.role.eq_ignore_ascii_case("PRIMARY"));
    let retest_active = state.retest_watch.read().await.is_some();
    let plan_status = if no_trade_reason.is_some() {
        "NO_TRADE"
    } else if primary_scenario.is_none_or(|scenario| !scenario.valid) {
        "INVALIDATED"
    } else if retest_active {
        "RETEST_WINDOW"
    } else if last_candle.as_ref().is_some_and(|candle| {
        primary_scenario.is_some_and(|scenario| scenario_triggered(scenario, candle))
    }) {
        "TRIGGERED"
    } else {
        "ACTIVE"
    }
    .to_string();

    let mut outlook = build_outlook(OutlookInput {
        scenarios: &scenarios,
        context: context.as_ref(),
        now,
        session_in,
        no_trade_reason,
        news_notes,
        spread_proxy_atr: spread,
        active_sniper,
        strategist,
        score,
        plan_status,
    });

    outlook.plan_stale = plan_stale;
    outlook.plan_carried_from = plan_carried_from;
    outlook.plan_origin_generated_at = plan_origin_generated_at;
    outlook.signal_stale = signal_stale;
    outlook.signal_carried_from = signal_carried_from;
    outlook.signal_origin_generated_at = signal_origin_generated_at;
    let use_preview = dashboard && plan_stale;

    // Show the slot times of the frozen daily plan, not the request time. The
    // levels are already anchored by current_scenarios; this keeps the UI honest.
    let mut plan_generated_at = slot.generated_at;
    if manual {
        outlook.generated_at = now.to_rfc3339();
        outlook.valid_until = slot.valid_until.to_rfc3339();
    } else if use_preview {
        outlook.plan_preview = true;
        outlook.plan_status = "STALE_PREVIEW".to_string();
        outlook.generated_at = now.to_rfc3339();
        outlook.valid_until = slot.valid_until.to_rfc3339();
    } else if let Some(plan) = plan_snapshot.as_ref() {
        if plan.slot_key == slot.key {
            outlook.generated_at = plan.generated_at.to_rfc3339();
            outlook.valid_until = plan.valid_until.to_rfc3339();
            plan_generated_at = plan.generated_at;
        }
    }
    outlook.data_as_of = if manual {
        Some(now.to_rfc3339())
    } else if use_preview {
        // Preview uses the latest closed OHLCV candle, not the API build time.
        let preview_as_of = last_candle
            .as_ref()
            .and_then(|candle| {
                DateTime::<Utc>::from_timestamp_millis(candle.timestamp + 15 * 60 * 1000)
            })
            .unwrap_or(now);
        Some(preview_as_of.to_rfc3339())
    } else {
        Some(
            (plan_generated_at + Duration::minutes(crate::daily_plan::SLOT_DATA_DELAY_MINUTES))
                .to_rfc3339(),
        )
    };
    outlook.daily_view_sent_at = state
        .daily_view_sent
        .read()
        .await
        .get(&slot.key)
        .map(|at| at.to_rfc3339());
    OutlookSnapshot {
        outlook,
        scenarios,
        candles,
    }
}

pub async fn get_market_view(State(state): State<AppState>) -> impl IntoResponse {
    Json(compute_market_outlook_for_view(&state).await)
}

/// Manual, read-only AI strategist refresh for testing/A-B. No Telegram, no
/// signal, no quota. The H1 worker calls the same function automatically.
pub async fn refresh_market_strategist_view(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let outlook = compute_market_outlook(&state).await;
    Json(refresh_market_strategist(&state, &outlook, &config).await)
}

/// Manual Daily View send/refresh for the current slot (dashboard notification
/// only, never inserts a signal or consumes quota). Used when the automatic
/// 30-minute slot window was missed (e.g. after a reset/restart) and the
/// operator wants the current Daily View in the Notification Center.
pub async fn send_daily_view_now(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    if !config.is_active || !config.market_view_telegram_enabled {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "status": "error",
                "message": "Daily View đang tắt (market_view_telegram_enabled=false hoặc bot inactive)."
            })),
        )
            .into_response();
    }

    let now = Utc::now();
    let slot = crate::daily_plan::current_slot_with_lead(now, config.session_alert_lead_minutes);
    let mut outlook = compute_market_outlook(&state).await;
    let plan_ready = state
        .daily_plan
        .read()
        .await
        .as_ref()
        .is_some_and(|plan| plan.slot_key == slot.key);
    if !plan_ready {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "status": "error",
                "message": "Chưa có Daily Plan cho slot hiện tại.",
                "slot_key": slot.key
            })),
        )
            .into_response();
    }

    let strategist = refresh_market_strategist(&state, &outlook, &config).await;
    outlook.strategist = strategist;
    let data_as_of = format!("{} VN", slot.data_label);
    let telegram = state.telegram.read().await.clone();
    let result = match outlook.primary.as_ref() {
        Some(primary) if primary.confidence >= crate::market_view_worker::MIN_DAILY_CONFIDENCE => {
            telegram
                .send_daily_view(&outlook, &slot.data_label, &data_as_of, None)
                .await
        }
        _ => {
            let reason = crate::market_view_worker::no_plan_reason(&outlook);
            telegram
                .send_daily_view_no_plan(&slot.data_label, &reason, &data_as_of, None)
                .await
        }
    };

    match result {
        Ok(msg_id) => {
            let sent_at = Utc::now();
            {
                let mut sent = state.daily_view_sent.write().await;
                sent.insert(slot.key.clone(), sent_at);
                crate::market_view_worker::prune_daily_view_sent(&mut sent, sent_at);
            }
            if let Err(err) = persist_state(&state).await {
                warn!(
                    "⚠️ [Market View] Không lưu được slot Daily View thủ công: {}",
                    err
                );
            }
            info!(
                "🧭 [Market View] MANUAL DAILY {} VN (slot {} · {}) · state {} · confidence {}% · ai={} · msg_id={}",
                slot.data_label,
                slot.label,
                slot.session_label,
                outlook.bot_state.as_str(),
                outlook
                    .primary
                    .as_ref()
                    .map(|primary| primary.confidence)
                    .unwrap_or(0),
                outlook.strategist.is_some(),
                msg_id
            );
            (
                StatusCode::OK,
                Json(json!({
                    "status": "ok",
                    "slot_key": slot.key,
                    "label": slot.label,
                    "data_label": slot.data_label,
                    "data_as_of": data_as_of,
                    "session_label": slot.session_label,
                    "sent_at": sent_at.to_rfc3339(),
                    "ai": outlook.strategist.is_some(),
                    "bot_state": outlook.bot_state.as_str(),
                    "primary_confidence": outlook.primary.as_ref().map(|p| p.confidence),
                    "msg_id": msg_id
                })),
            )
                .into_response()
        }
        Err(err) => {
            warn!(
                "⚠️ [Market View] Không gửi được Daily View thủ công: {}",
                err
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"status": "error", "message": err})),
            )
                .into_response()
        }
    }
}

/// Call the strategist, cache the view and journal it. Shared by the H1 worker
/// and the manual refresh endpoint.
pub(crate) async fn refresh_market_strategist(
    state: &AppState,
    outlook: &MarketOutlook,
    config: &BotConfig,
) -> Option<StrategistView> {
    let scenarios = current_scenarios(state).await;
    let candles = state.candles.read().await.clone();
    refresh_market_strategist_from_snapshot(state, outlook, config, &scenarios, &candles).await
}

pub(crate) async fn review_brief(
    state: &AppState,
    config: &BotConfig,
    snapshot: OutlookSnapshot,
) -> MarketOutlook {
    let OutlookSnapshot {
        mut outlook,
        scenarios,
        candles,
    } = snapshot;
    outlook.strategist =
        refresh_market_strategist_from_snapshot(state, &outlook, config, &scenarios, &candles)
            .await;
    outlook
}

async fn refresh_market_strategist_from_snapshot(
    state: &AppState,
    outlook: &MarketOutlook,
    config: &BotConfig,
    scenarios: &ScenarioResponse,
    candles: &[Candle],
) -> Option<StrategistView> {
    let volume_source = state.active_volume_source.read().await.clone();
    let volume_ratio = volume_surge_ratio(candles, 20);
    let mut context = state.market_context.read().await.clone();
    if let Some(context) = context.as_mut() {
        if context.rsi_m15.is_none() {
            context.rsi_m15 = Some(rsi_snapshot(
                candles,
                config.rsi_period,
                config.rsi_overbought,
                config.rsi_oversold,
                config.rsi_divergence_lookback,
                config.rsi_pivot_k,
            ));
        }
    }
    let news_notes: Vec<String> = outlook
        .risk_notes
        .iter()
        .filter(|note| note.starts_with("Tin đỏ"))
        .cloned()
        .collect();
    let view = review_market_strategist(
        scenarios,
        context.as_ref(),
        &news_notes,
        outlook.no_trade_reason.as_deref(),
        outlook.session == "IN",
        &volume_source,
        volume_ratio,
        outlook.score.as_ref(),
    )
    .await;
    *state.market_strategist_view.write().await = view.clone();
    record_strategist_event(state, config, outlook, view.as_ref());
    view
}

fn record_strategist_event(
    state: &AppState,
    config: &BotConfig,
    outlook: &MarketOutlook,
    view: Option<&StrategistView>,
) {
    let mut event = TriggerEvent::new("strategist_view");
    event.created_at = Some(Utc::now());
    event.source = Some("market_strategist".to_string());
    event.regime = Some(outlook.structure.clone());
    event.session = Some(outlook.session.clone());
    event.ai_model = Some(
        view.map(|view| view.model.clone())
            .unwrap_or_else(|| "unavailable".to_string()),
    );
    event.prompt_version = Some(
        view.map(|view| view.prompt_version.clone())
            .unwrap_or_else(|| "strategist_v1".to_string()),
    );
    event.market_view = view.map(|view| view.market_view.clone());
    event.scenario_id = view.and_then(|view| view.primary_scenario_id.clone());
    event.ai_action = view.and_then(|view| view.primary_action.clone());
    event.reason = if view.is_none() {
        Some("strategist_unavailable".to_string())
    } else {
        None
    };
    record(
        &state.trigger_journal,
        config.trigger_journal_enabled,
        &event,
    );
}

/// Hard gates only. RSI/EMA/macro are scoring inputs, never NO_TRADE reasons.
async fn no_trade_reason(
    state: &AppState,
    config: &BotConfig,
    now: DateTime<Utc>,
    last_candle: Option<&Candle>,
    spread_proxy_atr: Option<f64>,
) -> Option<String> {
    if PersistentStore::is_market_closed_weekend(now) {
        return Some("Cuối tuần — thị trường vàng đóng cửa.".to_string());
    }

    let news_block = {
        let news = state.news_filter.read().await;
        news.get_current_blocking_event(now, config).map(|event| {
            format!(
                "Tin đỏ High Impact USD: {} — NO_TRADE trong ±{} phút.",
                event.title, config.pre_news_buffer_minutes
            )
        })
    };
    if let Some(reason) = news_block {
        return Some(reason);
    }

    let source = state.active_data_source.read().await.clone();
    if source.eq_ignore_ascii_case("FALLBACK_SEED")
        || source.eq_ignore_ascii_case("SPOT_BASIS_UNAVAILABLE")
    {
        return Some("Nguồn dữ liệu fallback/stale — NO_TRADE.".to_string());
    }

    let Some(last_candle) = last_candle else {
        return Some(format!("Chưa có nến {} — NO_TRADE.", config.timeframe));
    };
    let close_ms = last_candle
        .timestamp
        .saturating_add(last_candle.timeframe.duration_millis());
    let age_ms = now.timestamp_millis().saturating_sub(close_ms);
    if age_ms > 30 * 60 * 1000 {
        return Some(format!(
            "Dữ liệu {} cũ hơn 30 phút — NO_TRADE.",
            last_candle.timeframe
        ));
    }

    if let Some(spread) = spread_proxy_atr {
        if spread > config.max_spread_proxy_atr {
            return Some(format!(
                "Spread proxy {:.2}×H4 ATR vượt ngưỡng {:.2} — NO_TRADE.",
                spread, config.max_spread_proxy_atr
            ));
        }
    }

    None
}

/// Pure spread proxy formula: |live − close| / H4 ATR.
pub(crate) fn spread_proxy(live: f64, close: f64, h4_atr: f64) -> Option<f64> {
    if !live.is_finite() || !close.is_finite() || !h4_atr.is_finite() || h4_atr <= 0.0 {
        return None;
    }
    Some(((live - close).abs() / h4_atr).max(0.0))
}

/// Proxy for abnormal spread without a broker bid/ask feed:
/// |live − last M15 close| / H4 ATR. Documented as a proxy, not real spread.
pub(crate) async fn spread_proxy_atr(state: &AppState, last_candle: &Candle) -> Option<f64> {
    let live = (*state.live_price.read().await)?;
    let context = state.market_context.read().await;
    let h4_atr = context.as_ref().map(|context| context.h4.atr14)?;
    spread_proxy(live, last_candle.close, h4_atr)
}

async fn upcoming_news_notes(state: &AppState, now: DateTime<Utc>) -> Vec<String> {
    let events = state.news_filter.read().await.calendar_events.clone();
    events
        .iter()
        .filter(|event| {
            event.currency.eq_ignore_ascii_case("USD") && event.impact == ImpactLevel::High
        })
        .filter_map(|event| {
            let minutes = (event.scheduled_time - now).num_minutes();
            if !(-30..=180).contains(&minutes) {
                return None;
            }
            let timing = if minutes >= 0 {
                format!("sau {minutes} phút")
            } else {
                format!("vừa xong {} phút", -minutes)
            };
            Some(format!(
                "Tin đỏ sắp tới: {} lúc {} UTC ({}).",
                event.title,
                event.scheduled_time.format("%H:%M"),
                timing
            ))
        })
        .take(3)
        .collect()
}

async fn active_sniper(state: &AppState) -> bool {
    let signals = state.signals.read().await;
    signals
        .iter()
        .any(|signal| !signal.is_simulated && matches!(signal.status, SignalStatus::Active))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candle(now: DateTime<Utc>, age_ms: i64) -> Candle {
        Candle {
            timestamp: now.timestamp_millis() - Timeframe::M15.duration_millis() - age_ms,
            open: 2600.0,
            high: 2602.0,
            low: 2599.0,
            close: 2601.0,
            volume: 10.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }
    }

    #[test]
    fn manual_post_conflicts_on_wrong_timeframe_or_missing_data() {
        let now = Utc::now();
        let mut config = BotConfig {
            timeframe: Timeframe::H1,
            ..Default::default()
        };
        let mut bar = candle(now, 0);
        let (status, body) = manual_snapshot(&config, &[bar.clone()], now).unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body.0["status"], "error");
        config.timeframe = Timeframe::M15;
        bar.timeframe = Timeframe::H1;
        for bars in [vec![], vec![candle(now, 0), bar]] {
            assert_eq!(
                manual_snapshot(&config, &bars, now).unwrap_err().0,
                StatusCode::CONFLICT
            );
        }
    }

    #[test]
    fn manual_post_rejects_stale_or_forming_bars_and_filters_hourly_history() {
        let now = Utc::now();
        let config = BotConfig {
            timeframe: Timeframe::M15,
            max_candle_age_secs: 180,
            ..Default::default()
        };
        let limit = (15 * 60 + 180) * 1000;
        for age in [-1, limit + 1] {
            let (status, body) = manual_snapshot(&config, &[candle(now, age)], now).unwrap_err();
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body.0["status"], "error");
        }
        let mut hourly = candle(now, limit);
        hourly.timeframe = Timeframe::H1;
        let bars = manual_snapshot(&config, &[hourly, candle(now, limit)], now).unwrap();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].timeframe, Timeframe::M15);
    }

    #[test]
    fn spread_proxy_is_relative_to_h4_atr() {
        assert_eq!(spread_proxy(2700.0, 2695.0, 10.0), Some(0.5));
        assert_eq!(spread_proxy(2695.0, 2700.0, 10.0), Some(0.5));
        assert_eq!(spread_proxy(2700.0, 2700.0, 10.0), Some(0.0));
        assert_eq!(spread_proxy(2700.0, 2695.0, 0.0), None);
        assert_eq!(spread_proxy(f64::NAN, 2695.0, 10.0), None);
    }
}
