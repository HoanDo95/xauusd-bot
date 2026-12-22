use super::{price_source_label, AppState};
use crate::config_guard;
use crate::decision_trace::{config_hash, STRATEGY_VERSION};
use crate::models::Timeframe;
use crate::storage::PersistentStore;
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use chrono::{DateTime, Utc};
use serde_json::json;

/// The scanner must stay alive even when the market stops producing candles.
fn feed_is_ok(
    active_data_source: &str,
    last_scan_at: Option<DateTime<Utc>>,
    candle_age_secs: Option<i64>,
    timeframe: Timeframe,
    now: DateTime<Utc>,
) -> bool {
    if active_data_source.eq_ignore_ascii_case("FALLBACK_SEED")
        || active_data_source.eq_ignore_ascii_case("SPOT_BASIS_UNAVAILABLE")
        || last_scan_at.is_none_or(|at| (now - at).num_seconds() > 180)
    {
        return false;
    }

    let live = !PersistentStore::is_market_closed_weekend(now)
        && PersistentStore::is_within_split_session(now, true);
    !live || candle_age_secs.is_some_and(|age| age <= timeframe.duration_millis() / 1000 + 300)
}

fn health_status(feed_ok: bool) -> (StatusCode, &'static str) {
    if feed_ok {
        (StatusCode::OK, "healthy")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "degraded")
    }
}

pub(super) async fn health_check(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let signals = state.signals.read().await.clone();
    let live_price = *state.live_price.read().await;
    let live_spread = *state.live_spread.read().await;
    let active_data_source = state.active_data_source.read().await.clone();
    let active_volume_source = state.active_volume_source.read().await.clone();
    let spot_price = *state.spot_price.read().await;
    let spot_basis = *state.spot_basis.read().await;
    let last_scan_at = *state.last_scan_at.read().await;
    let spot_basis_at = *state.spot_basis_at.read().await;
    let macro_flow = state.macro_flow.read().await.clone();
    let macro_flow_updated_at = *state.macro_flow_updated_at.read().await;
    let price_source = price_source_label(&active_data_source, spot_basis);
    let now = Utc::now();

    let (candles_count, candle_age_secs, timeframe) = {
        let candles = state.candles.read().await;
        let latest = candles.last();
        let timeframe = latest.map_or(config.timeframe, |candle| candle.timeframe);
        let age = latest.map(|candle| {
            let close_time = candle.timestamp.saturating_add(timeframe.duration_millis());
            (now.timestamp_millis().saturating_sub(close_time) / 1000).max(0)
        });
        (candles.len(), age, timeframe)
    };

    let signals_today = PersistentStore::count_live_signals_today(&signals, now);
    let filled_today = PersistentStore::count_live_fills_today(&signals, now);
    let daily_quota_reached = config.daily_quota_enabled
        && PersistentStore::has_reached_daily_quota(&signals, config.max_signals_per_day, now);
    let config_warnings = config_guard::evaluate(&config);
    let config_guard_ok = !config_guard::has_errors(&config_warnings);
    let is_market_safe = state
        .news_filter
        .read()
        .await
        .check_kill_switch(now, &config);
    let market_open = !PersistentStore::is_market_closed_weekend(now);

    let last_scan_age_secs = last_scan_at.map(|at| (now - at).num_seconds().max(0));
    let spot_basis_age_secs = spot_basis
        .and(spot_basis_at)
        .map(|at| (now - at).num_seconds().max(0));
    let feed_ok = feed_is_ok(
        &active_data_source,
        last_scan_at,
        candle_age_secs,
        timeframe,
        now,
    );
    let macro_flow_ok = macro_flow.is_some()
        && macro_flow_updated_at
            .map(|at| (now - at).num_seconds() <= 30 * 60)
            .unwrap_or(false);
    let macro_flow_bias = macro_flow
        .as_ref()
        .map(|snapshot| snapshot.scorecard.macro_bias.clone());
    let macro_flow_confidence = macro_flow
        .as_ref()
        .map(|snapshot| snapshot.scorecard.confidence);
    let (http_status, status) = health_status(feed_ok);

    let body = Json(json!({
        "status": status,
        "service": "Gold Signal Bot (Rust Backend)",
        "engine": "Tokio 1.40 / Axum 0.7 High Performance",
        "asset": "XAU/USD",
        "version": "1.3.0",
        "strategyVersion": STRATEGY_VERSION,
        "profile": std::env::var("BOT_PROFILE").unwrap_or_else(|_| "swing".to_string()),
        "configHash": config_hash(&config),
        "symbol": config.symbol,
        "timeframe": config.timeframe,
        "isActive": config.is_active,
        "marketOpen": market_open,
        "weekendBriefEnabled": config.weekend_brief_enabled,
        "candlesCount": candles_count,
        "signalsCount": signals.len(),
        "signalsToday": signals_today,
        "filledToday": filled_today,
        "maxSignalsPerDay": config.max_signals_per_day,
        "configGuardOk": config_guard_ok,
        "configWarnings": config_warnings,
        "dailyQuotaEnabled": config.daily_quota_enabled,
        "dailyQuotaReached": daily_quota_reached,
        "riskGuardrailsEnabled": config.risk_guardrails_enabled,
        "maxConcurrentSignals": config.max_concurrent_signals,
        "maxDailyRiskPercent": config.max_daily_risk_percent,
        "maxDailyLossR": config.max_daily_loss_r,
        "sameDirectionCooldownMinutes": config.same_direction_cooldown_minutes,
        "counterMacroFilterEnabled": config.counter_macro_filter_enabled,
        "bearishRejectionEnabled": config.bearish_rejection_enabled,
        "minRsiH1ForBuy": config.min_rsi_h1_for_buy,
        "htfLevelsEnabled": config.htf_levels_enabled,
        "structuralSlAtrCap": config.structural_sl_atr_cap,
        "yahooFuturesVolumeEnabled": config.yahoo_futures_volume_enabled,
        "earlyEntryEnabled": config.early_entry_enabled,
        "earlyEntryMinConfidence": config.early_entry_min_confidence,
        "earlyEntryMaxDistanceR": config.early_entry_max_distance_r,
        "quantumWeightedScoreEnabled": config.quantum_weighted_score_enabled,
        "triggerConfirmationEnabled": config.trigger_confirmation_enabled,
        "quantumVolumeConfirmRatio": config.quantum_volume_confirm_ratio,
        "sessionFilterEnabled": config.session_filter_enabled,
        "h4FilterEnabled": config.htf_h4_filter_enabled,
        "d1FilterEnabled": config.htf_d1_filter_enabled,
        "aiReviewEnabled": config.ai_signal_review_enabled,
        "aiReviewMode": config.ai_review_mode,
        "volumeDeltaFilterEnabled": config.volume_delta_filter_enabled,
        "rsiFilterEnabled": config.rsi_filter_enabled,
        "divergenceAlertEnabled": config.divergence_alert_enabled,
        "actionTriggerAlertEnabled": config.action_trigger_alert_enabled,
        "actionQuietMode": config.action_quiet_mode,
        "actionWatchDistanceAtr": config.action_watch_distance_atr,
        "actionWatchMaxDistancePoints": config.action_watch_max_distance_points,
        "actionWatchMinConfidence": config.action_watch_min_confidence,
        "actionTriggerCooldownMinutes": config.action_trigger_cooldown_minutes,
        "triggerJournalEnabled": config.trigger_journal_enabled,
        "marketViewTelegramEnabled": config.market_view_telegram_enabled,
        "marketStrategistEnabled": config.market_strategist_enabled,
        "marketViewCooldownMinutes": config.market_view_cooldown_minutes,
        "maxSpreadProxyAtr": config.max_spread_proxy_atr,
        "dailyPlanEnabled": config.daily_plan_enabled,
        "dailyPlanSignalEnabled": config.daily_plan_signal_enabled,
        "scenarioAutoSignalEnabled": config.scenario_auto_signal_enabled,
        "scenarioAlertTelegramEnabled": config.scenario_alert_telegram_enabled,
        "legacyScannerSignalEnabled": config.legacy_scanner_signal_enabled,
        "legacySwingShadowEnabled": config.legacy_swing_shadow_enabled,
        "legacySwingShadowDeterministic": config.legacy_swing_shadow_deterministic,
        "legacySwingShadowRsiRegime50": config.legacy_swing_shadow_rsi_regime_50,
        "legacySwingLiveEnabled": config.legacy_swing_live_enabled,
        "rsi50ShadowEnabled": config.rsi50_shadow_enabled,
        "rsi50ShadowH4Only": config.rsi50_shadow_h4_only,
        "rsi50SwingEnabled": config.rsi50_swing_enabled,
        "rsi50SwingTelegramEnabled": config.rsi50_swing_telegram_enabled,
        "rsi50SwingDirectionLock": config.rsi50_swing_direction_lock,
        "ictShadowEnabled": config.ict_shadow_enabled,
        "newsImpactAlertToScalp": config.news_impact_alert_to_scalp,
        "macroFlowEnabled": config.macro_flow_enabled,
        "macroFlowOk": macro_flow_ok,
        "macroFlowUpdatedAt": macro_flow_updated_at.map(|at| at.to_rfc3339()),
        "macroFlowBias": macro_flow_bias,
        "macroFlowConfidence": macro_flow_confidence,
        "dataSource": active_data_source,
        "volumeSource": active_volume_source,
        "priceSource": price_source,
        "spotPrice": spot_price,
        "spotBasis": spot_basis,
        "livePrice": live_price,
        "spreadUsd": live_spread,
        "feedOk": feed_ok,
        "lastScanAt": last_scan_at.map(|at| at.to_rfc3339()),
        "lastScanAgeSecs": last_scan_age_secs,
        "candleAgeSecs": candle_age_secs,
        "spotBasisAgeSecs": spot_basis_age_secs,
        "killSwitchActive": !is_market_safe,
        "telegramConfigured": !config.telegram_bot_token.trim().is_empty(),
        "webhookPassphraseConfigured": !config.webhook_passphrase.trim().is_empty(),
        "cron_schedule": "08:00 AM Daily",
        "tradingview_webhook": "/api/webhook/tradingview"
    }));
    (http_status, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(seconds_ago: i64) -> DateTime<Utc> {
        let now = Utc
            .with_ymd_and_hms(2026, 11, 9, 12, 0, 0)
            .single()
            .expect("valid datetime");
        now - chrono::Duration::seconds(seconds_ago)
    }

    #[test]
    fn feed_is_ok_requires_recent_scan_and_live_source() {
        let now = at(0);
        let ok = |source, scan| feed_is_ok(source, scan, Some(60), Timeframe::M15, now);
        assert!(ok("BINANCE_PAXG", Some(at(60))));
        assert!(ok("TWELVEDATA", Some(at(180))));
        assert!(!ok("BINANCE_PAXG", Some(at(181))));
        assert!(!ok("BINANCE_PAXG", None));
        assert!(!ok("FALLBACK_SEED", Some(at(1))));
        assert!(!ok("SPOT_BASIS_UNAVAILABLE", Some(at(1))));
    }

    #[test]
    fn live_feed_requires_a_recent_closed_candle() {
        let now = at(0);
        let ok = |age, timeframe| feed_is_ok("EXNESS", Some(now), age, timeframe, now);
        assert!(ok(Some(1200), Timeframe::M15));
        assert!(!ok(Some(1201), Timeframe::M15));
        assert!(!ok(None, Timeframe::M15));
        assert!(ok(Some(3900), Timeframe::H1));
        assert!(!ok(Some(3901), Timeframe::H1));
    }

    #[test]
    fn weekends_and_rollover_only_relax_candle_freshness() {
        // Saturday, Sunday, Tuesday 05:00 and 06:59 VN.
        for (day, hour, minute) in [(7, 12, 0), (8, 12, 0), (9, 22, 0), (9, 23, 59)] {
            let now = Utc
                .with_ymd_and_hms(2026, 11, day, hour, minute, 0)
                .unwrap();
            let ok = |source, scan, age| feed_is_ok(source, scan, age, Timeframe::M15, now);
            assert!(ok("EXNESS", Some(now), Some(86400)));
            assert!(ok("EXNESS", Some(now), None));
            assert!(!ok("EXNESS", None, None));
            assert!(!ok("FALLBACK_SEED", Some(now), None));
        }
        // Tuesday 08:00 VN = 01:00 UTC (live session opens at 08:00 VN).
        let reopen = Utc.with_ymd_and_hms(2026, 11, 10, 1, 0, 0).unwrap();
        assert!(!feed_is_ok(
            "EXNESS",
            Some(reopen),
            None,
            Timeframe::M15,
            reopen
        ));
    }

    #[test]
    fn http_status_matches_feed_health() {
        assert_eq!(health_status(true), (StatusCode::OK, "healthy"));
        assert_eq!(
            health_status(false),
            (StatusCode::SERVICE_UNAVAILABLE, "degraded")
        );
    }
}
