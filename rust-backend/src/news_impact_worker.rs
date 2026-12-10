//! News impact worker (5-minute cadence).
//!
//! Responsibilities:
//! 1. Refresh `actual` from ForexFactory for High-Impact USD events that just
//!    passed (strict fetch, never the offline mock fallback).
//! 2. Rebuild `data/news_reactions.json` records from closed M15 candles.
//! 3. Run the capped AI News Analyst after `actual` is available.
//!
//! This worker is advisory only. It never touches signals, quota, Telegram,
//! kill switch, score or the Risk Officer prompt.

use crate::api::{persist_state, AppState};
use crate::models::{BotConfig, Candle, Timeframe};
use crate::news_analyst::analyze_news_impact;
use crate::news_filter::{EconomicEvent, ImpactLevel};
use crate::news_impact::{
    build_record, measure_usd_reaction, summarize, upsert_record, GoldRelevance, NewsImpactRecord,
    Reaction, RecordContext, DEFAULT_REACTION_HORIZON_MINUTES, MAX_NEWS_IMPACT_RECORDS,
};
use crate::scheduler::DailyScheduler;
use chrono::{DateTime, Duration, Utc};
use std::collections::HashMap;
use std::time::Instant;
use tokio::time::{interval, Duration as TokioDuration};
use tracing::{info, warn};

const WORKER_INTERVAL_SECS: u64 = 300;
const ACTUAL_REFRESH_WINDOW_MINUTES: i64 = 60;
const ACTUAL_REFRESH_MAX_ATTEMPTS: u8 = 12;
const RECORD_LOOKBACK_HOURS: i64 = 72;
const AI_RETRY_AFTER_MINUTES: i64 = 30;
const AI_MAX_ATTEMPTS_PER_EVENT: u8 = 2;
const NEWS_IMPACT_ALERT_15M_MINUTES: i64 = 20;
const NEWS_IMPACT_ALERT_60M_MINUTES: i64 = 65;
const NEWS_IMPACT_ALERT_MAX_AGE_HOURS: i64 = 6;
const MAX_NEWS_IMPACT_ALERT_KEYS: usize = 500;
const USD_CACHE_SECS: u64 = 600;
const YAHOO_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/122.0 Safari/537.36";

struct UsdSeries {
    symbol: String,
    source: String,
    candles: Vec<Candle>,
    fetched_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewsImpactAlertStage {
    Initial15m,
    Update60m,
}

impl NewsImpactAlertStage {
    fn code(self) -> &'static str {
        match self {
            Self::Initial15m => "15m",
            Self::Update60m => "60m",
        }
    }
}

fn reaction_code(reaction: Reaction) -> &'static str {
    match reaction {
        Reaction::Up => "BULLISH",
        Reaction::Down => "BEARISH",
        Reaction::Flat => "NEUTRAL",
        Reaction::Unknown => "UNKNOWN",
    }
}

fn alert_signature(record: &NewsImpactRecord) -> String {
    let gold = reaction_code(record.reaction);
    let usd = record
        .usd
        .as_ref()
        .map(|usd| reaction_code(usd.reaction))
        .unwrap_or("NA");
    format!("{gold}|{usd}")
}

fn signature_has_measurement(signature: &str) -> bool {
    signature != "UNKNOWN|NA" && signature != "UNKNOWN|UNKNOWN"
}

/// Initial alert after +15m; update at +65m when +60m is available.
/// The event must still be recent so a restart does not replay old red news.
fn news_impact_alert_stage(
    record: &NewsImpactRecord,
    now: DateTime<Utc>,
) -> Option<NewsImpactAlertStage> {
    if record.impact != ImpactLevel::High || !record.currency.eq_ignore_ascii_case("USD") {
        return None;
    }
    let age = now - record.scheduled_time;
    if age < Duration::minutes(NEWS_IMPACT_ALERT_15M_MINUTES)
        || age > Duration::hours(NEWS_IMPACT_ALERT_MAX_AGE_HOURS)
    {
        return None;
    }
    if age >= Duration::minutes(NEWS_IMPACT_ALERT_60M_MINUTES) && record.return_60m.is_some() {
        return Some(NewsImpactAlertStage::Update60m);
    }
    record
        .return_15m
        .is_some()
        .then_some(NewsImpactAlertStage::Initial15m)
}

fn alert_key(event_id: &str, stage: NewsImpactAlertStage, signature: &str) -> String {
    format!("{event_id}:{}:{signature}", stage.code())
}

fn sent_signature(keys: &[String], event_id: &str, stage: NewsImpactAlertStage) -> Option<String> {
    let prefix = format!("{event_id}:{}:", stage.code());
    keys.iter()
        .find_map(|key| key.strip_prefix(&prefix).map(str::to_string))
}

async fn send_due_news_impact_alerts(
    state: &AppState,
    records: &[NewsImpactRecord],
    config: &BotConfig,
    now: DateTime<Utc>,
) {
    if !config.news_impact_alert_enabled || !config.news_reaction_enabled {
        return;
    }
    if config.telegram_bot_token.trim().is_empty() {
        return;
    }
    let extra_chat_ids = crate::telegram::parse_chat_ids(&config.telegram_alert_chat_ids);
    if config.news_impact_alert_to_scalp {
        if extra_chat_ids.is_empty() {
            warn!(
                "⚠️ [News Impact] news_impact_alert_to_scalp=true nhưng telegram_alert_chat_ids rỗng."
            );
            return;
        }
    } else if config.telegram_chat_id.trim().is_empty() {
        return;
    }

    let telegram = state.telegram.read().await.clone();
    let sent_keys = state.news_impact_alerts_sent.read().await.clone();
    let mut new_keys = Vec::new();

    for record in records {
        let Some(stage) = news_impact_alert_stage(record, now) else {
            continue;
        };
        let signature = alert_signature(record);
        if !signature_has_measurement(&signature) {
            continue;
        }
        if let Some(previous) = sent_signature(&sent_keys, &record.event_id, stage) {
            // Initial alerts are sent once. A +60m update only goes out when
            // the measured direction actually changed.
            if stage == NewsImpactAlertStage::Initial15m || previous == signature {
                continue;
            }
        }

        match telegram.send_news_impact_alert(record, stage.code()).await {
            Ok(message_id) => {
                info!(
                    "📰 [News Impact] Telegram {} alert {} → {} (message_id={}).",
                    stage.code(),
                    record.event_id,
                    signature,
                    message_id
                );
                new_keys.push(alert_key(&record.event_id, stage, &signature));
            }
            Err(err) => warn!(
                "⚠️ [News Impact] Không gửi được Telegram {} alert {}: {}",
                stage.code(),
                record.event_id,
                err
            ),
        }
    }

    if new_keys.is_empty() {
        return;
    }

    {
        let mut keys = state.news_impact_alerts_sent.write().await;
        for key in new_keys {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        if keys.len() > MAX_NEWS_IMPACT_ALERT_KEYS {
            let excess = keys.len() - MAX_NEWS_IMPACT_ALERT_KEYS;
            keys.drain(0..excess);
        }
    }
    if let Err(err) = persist_state(state).await {
        warn!("⚠️ [News Impact] Không lưu được dedup alert key: {}", err);
    }
}

/// Fetch DXY M15 closes from Yahoo. This is a context-only series; it never
/// gates a signal. The worker refreshes it at most every 10 minutes.
async fn fetch_usd_series(client: &reqwest::Client) -> Option<UsdSeries> {
    for symbol in ["DX-Y.NYB", "DX=F"] {
        let encoded = symbol.replace('=', "%3D");
        let url = format!(
            "https://query1.finance.yahoo.com/v8/finance/chart/{}?range=5d&interval=15m&includePrePost=false",
            encoded
        );
        let Ok(response) = client
            .get(&url)
            .header(reqwest::header::USER_AGENT, YAHOO_USER_AGENT)
            .header(reqwest::header::ACCEPT, "application/json,text/plain,*/*")
            .send()
            .await
        else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(payload) = response.json::<serde_json::Value>().await else {
            continue;
        };
        let Some((timestamps, closes, _)) = crate::macro_flow::parse_yahoo_chart(&payload) else {
            continue;
        };
        let now_ms = Utc::now().timestamp_millis();
        let step = Timeframe::M15.duration_millis();
        let mut candles: Vec<Candle> = timestamps
            .iter()
            .zip(closes.iter())
            .filter_map(|(timestamp, close)| {
                if !close.is_finite() || *close <= 0.0 {
                    return None;
                }
                let timestamp = timestamp.saturating_mul(1000);
                (timestamp + step <= now_ms).then_some(Candle {
                    timestamp,
                    open: *close,
                    high: *close,
                    low: *close,
                    close: *close,
                    volume: 0.0,
                    taker_buy_volume: 0.0,
                    timeframe: Timeframe::M15,
                })
            })
            .collect();
        if candles.len() < 4 {
            continue;
        }
        candles.sort_by_key(|candle| candle.timestamp);
        candles.dedup_by_key(|candle| candle.timestamp);
        return Some(UsdSeries {
            symbol: symbol.to_string(),
            source: format!("YAHOO:{symbol}"),
            candles,
            fetched_at: Instant::now(),
        });
    }
    None
}

/// A High/Medium-Impact USD event that just passed and still has no `actual`.
pub(crate) fn needs_actual_refresh(event: &EconomicEvent, now: DateTime<Utc>) -> bool {
    event.impact != ImpactLevel::Low
        && event.currency.eq_ignore_ascii_case("USD")
        && event.actual.is_none()
        && event.scheduled_time <= now
        && event.scheduled_time >= now - Duration::minutes(ACTUAL_REFRESH_WINDOW_MINUTES)
}

/// Cost/quality gate for the AI analyst.
pub(crate) fn eligible_for_ai(
    record: &NewsImpactRecord,
    config: &BotConfig,
    now: DateTime<Utc>,
) -> bool {
    config.news_ai_analyst_enabled
        && config.news_ai_daily_cap > 0
        && record.impact == ImpactLevel::High
        && record.currency.eq_ignore_ascii_case("USD")
        && record.gold_relevance == GoldRelevance::High
        && record.actual.is_some()
        && record.ai.is_none()
        && record.ai_attempts < AI_MAX_ATTEMPTS_PER_EVENT
        && now >= record.scheduled_time + Duration::minutes(5)
        && now <= record.scheduled_time + Duration::hours(24)
        && record
            .ai_attempted_at
            .map(|last| now - last >= Duration::minutes(AI_RETRY_AFTER_MINUTES))
            .unwrap_or(true)
}

async fn refresh_actuals(
    state: &AppState,
    scheduler: &DailyScheduler,
    attempts: &mut HashMap<String, u8>,
) {
    let now = Utc::now();
    let pending: Vec<String> = {
        let news = state.news_filter.read().await;
        news.calendar_events
            .iter()
            .filter(|event| needs_actual_refresh(event, now))
            .filter(|event| {
                attempts.get(&event.id).copied().unwrap_or(0) < ACTUAL_REFRESH_MAX_ATTEMPTS
            })
            .map(|event| event.id.clone())
            .collect()
    };
    if pending.is_empty() {
        return;
    }
    let pending_count = pending.len();

    let Some(fresh) = scheduler.fetch_economic_events_strict().await else {
        for id in pending {
            let entry = attempts.entry(id).or_insert(0);
            *entry = entry.saturating_add(1);
        }
        warn!(
            "⚠️ [News Impact] Không refresh được actual cho {} sự kiện (network/HTTP/parse).",
            pending_count
        );
        return;
    };

    let touched = {
        let mut news = state.news_filter.write().await;
        news.merge_event_details(&fresh)
    };
    for id in pending {
        let entry = attempts.entry(id).or_insert(0);
        *entry = entry.saturating_add(1);
    }
    info!(
        "📰 [News Impact] Đã refresh actual: {} sự kiện chờ, {} event được cập nhật/bổ sung.",
        pending_count, touched
    );
}

/// Spawn the 5-minute news-impact worker.
pub fn spawn_news_impact_worker(state: AppState) {
    tokio::spawn(async move {
        info!("📰 [News Impact] Worker khởi động (chu kỳ 5 phút, advisory-only).");
        tokio::time::sleep(TokioDuration::from_secs(30)).await;
        let scheduler = DailyScheduler::from_env();
        let mut ticker = interval(TokioDuration::from_secs(WORKER_INTERVAL_SECS));
        let mut actual_attempts: HashMap<String, u8> = HashMap::new();
        let http = reqwest::Client::new();
        let mut usd_cache: Option<UsdSeries> = None;

        loop {
            ticker.tick().await;
            let config = state.config.read().await.clone();
            if !config.news_reaction_enabled {
                continue;
            }

            refresh_actuals(&state, &scheduler, &mut actual_attempts).await;

            let now = Utc::now();
            let events = state.news_filter.read().await.calendar_events.clone();
            let candles = state.candles.read().await.clone();
            let h4_atr = state
                .market_context
                .read()
                .await
                .as_ref()
                .map(|context| context.h4.atr14);
            let price_source = state.active_data_source.read().await.clone();
            let volume_source = state.active_volume_source.read().await.clone();
            let refresh_usd = usd_cache
                .as_ref()
                .map(|series| series.fetched_at.elapsed().as_secs() >= USD_CACHE_SECS)
                .unwrap_or(true);
            if refresh_usd {
                if let Some(series) = fetch_usd_series(&http).await {
                    usd_cache = Some(series);
                }
            }
            let usd_candles = usd_cache
                .as_ref()
                .map(|series| series.candles.as_slice())
                .unwrap_or(&[]);
            let usd_symbol = usd_cache
                .as_ref()
                .map(|series| series.symbol.as_str())
                .unwrap_or("DX-Y.NYB");
            let usd_source = usd_cache
                .as_ref()
                .map(|series| series.source.as_str())
                .unwrap_or("YAHOO:DX-Y.NYB");
            let horizon = if config.news_reaction_horizon_minutes > 0 {
                config.news_reaction_horizon_minutes
            } else {
                DEFAULT_REACTION_HORIZON_MINUTES
            };

            let mut records = state.news_impact.read().await.clone();
            let mut changed = false;
            let cutoff = now - Duration::hours(RECORD_LOOKBACK_HOURS);

            for event in events
                .iter()
                .filter(|event| event.scheduled_time <= now && event.scheduled_time >= cutoff)
            {
                let existing = records
                    .iter()
                    .find(|record| record.event_id == event.id)
                    .cloned();
                // Freeze completed records: once the 240-minute window is over,
                // a changing H4 ATR must not relabel a historical reaction.
                // AI may still attach later through the separate AI loop below.
                // Exception: backfill DXY once when the record predates the USD
                // reaction field; gold fields stay frozen.
                if existing
                    .as_ref()
                    .map(|record| record.status == "COMPLETE")
                    .unwrap_or(false)
                {
                    if let Some(existing) = existing.as_ref() {
                        if existing.usd.is_none() {
                            if let Some(usd) = measure_usd_reaction(
                                event.scheduled_time,
                                usd_candles,
                                usd_symbol,
                                usd_source,
                            ) {
                                if usd.reaction != Reaction::Unknown {
                                    let mut updated = existing.clone();
                                    updated.usd = Some(usd);
                                    updated.updated_at = now;
                                    upsert_record(&mut records, updated);
                                    changed = true;
                                }
                            }
                        }
                    }
                    continue;
                }
                let mut record = build_record(
                    event,
                    existing.as_ref(),
                    &RecordContext {
                        candles: &candles,
                        h4_atr,
                        usd_candles,
                        usd_symbol,
                        usd_source,
                        price_source: &price_source,
                        volume_source: &volume_source,
                        horizon_minutes: horizon,
                        now,
                    },
                );
                if let Some(existing) = existing.as_ref() {
                    // `updated_at` changes every tick; compare content first so
                    // an unchanged record does not rewrite the JSON file every
                    // five minutes.
                    record.updated_at = existing.updated_at;
                    if &record == existing {
                        continue;
                    }
                    record.updated_at = now;
                }
                upsert_record(&mut records, record);
                changed = true;
            }

            // Backfill DXY for records that predate the USD field (or whose
            // calendar event has already rolled out of the current week).
            if !usd_candles.is_empty() {
                for record in records.iter_mut() {
                    if record.usd.is_some() {
                        continue;
                    }
                    if let Some(usd) = measure_usd_reaction(
                        record.scheduled_time,
                        usd_candles,
                        usd_symbol,
                        usd_source,
                    ) {
                        if usd.reaction != Reaction::Unknown {
                            record.usd = Some(usd);
                            record.updated_at = now;
                            changed = true;
                        }
                    }
                }
            }

            if config.news_ai_analyst_enabled && config.news_ai_daily_cap > 0 {
                let today = now.date_naive();
                let mut calls_today: usize = records
                    .iter()
                    .filter(|record| {
                        record
                            .ai_attempted_at
                            .map(|time| time.date_naive() == today)
                            .unwrap_or(false)
                    })
                    .map(|record| record.ai_attempts as usize)
                    .sum();

                for record in records.iter_mut() {
                    if calls_today >= config.news_ai_daily_cap {
                        break;
                    }
                    if !eligible_for_ai(record, &config, now) {
                        continue;
                    }

                    record.ai_attempted_at = Some(now);
                    record.ai_attempts = record.ai_attempts.saturating_add(1);
                    calls_today += 1;
                    changed = true;

                    match analyze_news_impact(record).await {
                        Some(view) => {
                            info!(
                                "📰 [News Impact] AI {} → {} {}% ({})",
                                record.event_id,
                                view.gold_lean.as_str(),
                                view.confidence,
                                view.model
                            );
                            record.ai = Some(view);
                        }
                        None => {
                            warn!(
                                "⚠️ [News Impact] AI không trả về view hợp lệ cho {} (attempt {}/{}).",
                                record.event_id, record.ai_attempts, AI_MAX_ATTEMPTS_PER_EVENT
                            );
                        }
                    }
                }
            }

            if changed {
                records.sort_by_key(|record| record.scheduled_time);
                if records.len() > MAX_NEWS_IMPACT_RECORDS {
                    let excess = records.len() - MAX_NEWS_IMPACT_RECORDS;
                    records.drain(0..excess);
                }
                *state.news_impact.write().await = records.clone();

                let store = state.news_impact_store.clone();
                let to_save = records.clone();
                match tokio::task::spawn_blocking(move || store.save(&to_save)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => warn!("⚠️ [News Impact] Không lưu được record: {}", err),
                    Err(err) => warn!("⚠️ [News Impact] Join error khi lưu record: {}", err),
                }

                let summary = summarize(&records);
                info!(
                    "📰 [News Impact] records={} measured={} up={} down={} flat={} unknown={} · AI {}/{}",
                    summary.total_events,
                    summary.measured_events,
                    summary.up,
                    summary.down,
                    summary.flat,
                    summary.unknown,
                    summary.ai_correct,
                    summary.ai_total
                );
            }

            // Telegram advisory alert is independent from record changes so a
            // failed send can retry on the next 5-minute tick.
            send_due_news_impact_alerts(&state, &records, &config, now).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::news_impact::{EventClass, Lean, NewsAiView, Reaction, UsdReaction};
    use chrono::TimeZone;

    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 17, hour, minute, 0)
            .single()
            .expect("valid time")
    }

    fn event(scheduled_time: DateTime<Utc>) -> EconomicEvent {
        EconomicEvent {
            id: "FF-1".to_string(),
            title: "Core CPI m/m".to_string(),
            currency: "USD".to_string(),
            impact: ImpactLevel::High,
            scheduled_time,
            forecast: Some("0.3%".to_string()),
            previous: Some("0.2%".to_string()),
            actual: None,
        }
    }

    #[test]
    fn actual_refresh_only_for_recent_high_usd_missing_actual() {
        let now = at(13, 45);
        assert!(needs_actual_refresh(&event(at(13, 30)), now));
        assert!(!needs_actual_refresh(&event(at(12, 0)), now));
        assert!(!needs_actual_refresh(&event(at(14, 0)), now));

        let mut with_actual = event(at(13, 30));
        with_actual.actual = Some("0.4%".to_string());
        assert!(!needs_actual_refresh(&with_actual, now));

        let mut medium = event(at(13, 30));
        medium.impact = ImpactLevel::Medium;
        assert!(needs_actual_refresh(&medium, now));
    }

    #[test]
    fn ai_requires_high_usd_actual_and_relevance() {
        let now = at(14, 0);
        let config = BotConfig::default();
        let mut record = NewsImpactRecord {
            event_id: "FF-1".to_string(),
            impact: ImpactLevel::High,
            currency: "USD".to_string(),
            gold_relevance: GoldRelevance::High,
            actual: Some("0.5%".to_string()),
            scheduled_time: at(13, 30),
            ..NewsImpactRecord::default()
        };
        assert!(eligible_for_ai(&record, &config, now));

        record.actual = None;
        assert!(!eligible_for_ai(&record, &config, now));

        record.actual = Some("0.5%".to_string());
        record.gold_relevance = GoldRelevance::Medium;
        assert!(!eligible_for_ai(&record, &config, now));

        record.gold_relevance = GoldRelevance::High;
        record.ai = Some(NewsAiView {
            gold_lean: Lean::Down,
            ..NewsAiView::default()
        });
        assert!(!eligible_for_ai(&record, &config, now));
    }

    #[test]
    fn ai_respects_retry_window_and_attempt_cap() {
        let now = at(14, 0);
        let config = BotConfig::default();
        let mut record = NewsImpactRecord {
            event_id: "FF-1".to_string(),
            impact: ImpactLevel::High,
            currency: "USD".to_string(),
            gold_relevance: GoldRelevance::High,
            actual: Some("0.5%".to_string()),
            scheduled_time: at(13, 30),
            ai_attempted_at: Some(at(13, 55)),
            ai_attempts: 1,
            ..NewsImpactRecord::default()
        };
        assert!(!eligible_for_ai(&record, &config, now));

        record.ai_attempted_at = Some(at(13, 20));
        assert!(eligible_for_ai(&record, &config, now));

        record.ai_attempts = 2;
        assert!(!eligible_for_ai(&record, &config, now));
    }

    #[test]
    fn ai_never_runs_before_five_minutes_after_event() {
        let now = at(13, 32);
        let config = BotConfig::default();
        let record = NewsImpactRecord {
            event_id: "FF-1".to_string(),
            impact: ImpactLevel::High,
            currency: "USD".to_string(),
            gold_relevance: GoldRelevance::High,
            actual: Some("0.5%".to_string()),
            scheduled_time: at(13, 30),
            ..NewsImpactRecord::default()
        };
        assert!(!eligible_for_ai(&record, &config, now));
    }

    #[test]
    fn reaction_fields_do_not_affect_ai_eligibility() {
        let now = at(14, 0);
        let config = BotConfig::default();
        let record = NewsImpactRecord {
            event_id: "FF-1".to_string(),
            impact: ImpactLevel::High,
            currency: "USD".to_string(),
            gold_relevance: GoldRelevance::High,
            actual: Some("0.5%".to_string()),
            scheduled_time: at(13, 30),
            event_class: EventClass::Inflation,
            reaction: Reaction::Down,
            ..NewsImpactRecord::default()
        };
        assert!(eligible_for_ai(&record, &config, now));
    }

    fn alert_record(scheduled_time: DateTime<Utc>) -> NewsImpactRecord {
        NewsImpactRecord {
            event_id: "FF-ALERT-1".to_string(),
            title: "Core CPI m/m".to_string(),
            impact: ImpactLevel::High,
            currency: "USD".to_string(),
            scheduled_time,
            return_15m: Some(-32.0),
            return_15m_pct: Some(-0.9),
            return_60m: Some(-38.0),
            return_60m_pct: Some(-1.1),
            reaction: Reaction::Down,
            usd: Some(UsdReaction {
                reaction: Reaction::Up,
                return_15m_pct: Some(0.12),
                return_60m_pct: Some(0.31),
                ..UsdReaction::default()
            }),
            ..NewsImpactRecord::default()
        }
    }

    #[test]
    fn alert_stage_starts_at_15m_and_updates_at_60m() {
        let record = alert_record(at(13, 30));
        assert_eq!(news_impact_alert_stage(&record, at(13, 45)), None);
        assert_eq!(
            news_impact_alert_stage(&record, at(13, 55)),
            Some(NewsImpactAlertStage::Initial15m)
        );
        assert_eq!(
            news_impact_alert_stage(&record, at(14, 40)),
            Some(NewsImpactAlertStage::Update60m)
        );
        // A restart hours later must not replay an old red-news alert.
        assert_eq!(news_impact_alert_stage(&record, at(20, 0)), None);
    }

    #[test]
    fn alert_stage_ignores_medium_and_unmeasured_events() {
        let mut record = alert_record(at(13, 30));
        record.return_15m = None;
        record.return_60m = None;
        record.usd = None;
        assert_eq!(news_impact_alert_stage(&record, at(14, 0)), None);

        record.return_15m = Some(-32.0);
        record.impact = ImpactLevel::Medium;
        assert_eq!(news_impact_alert_stage(&record, at(14, 0)), None);
    }

    #[test]
    fn alert_signature_and_dedup_keys_cover_both_assets() {
        let record = alert_record(at(13, 30));
        let signature = alert_signature(&record);
        assert_eq!(signature, "BEARISH|BULLISH");
        assert!(signature_has_measurement(&signature));
        assert!(!signature_has_measurement("UNKNOWN|NA"));
        assert!(!signature_has_measurement("UNKNOWN|UNKNOWN"));

        let key = alert_key("FF-ALERT-1", NewsImpactAlertStage::Initial15m, &signature);
        let keys = vec![key.clone()];
        assert_eq!(
            sent_signature(&keys, "FF-ALERT-1", NewsImpactAlertStage::Initial15m),
            Some(signature.clone())
        );
        assert_eq!(
            sent_signature(&keys, "FF-ALERT-1", NewsImpactAlertStage::Update60m),
            None
        );
        assert_eq!(
            sent_signature(&keys, "FF-OTHER", NewsImpactAlertStage::Initial15m),
            None
        );
    }
}
