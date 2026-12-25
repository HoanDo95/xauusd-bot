use super::AppState;
use crate::scenarios::{build_scenarios, ScenarioResponse};
use axum::{extract::State, response::IntoResponse, Json};
use chrono::Utc;
use tracing::warn;

/// GET /api/scenarios — four read-only reference scenarios for the current market.
///
/// This handler never sends Telegram, inserts/persists a signal or consumes the
/// daily Sniper quota. It may freeze the daily plan for the current slot. It also
/// never runs the strict signal engine, so the scenarios remain available while
/// `/api/live-view` reports `no_setup`.
pub(super) async fn get_scenarios(State(state): State<AppState>) -> impl IntoResponse {
    Json(current_scenarios(&state).await)
}

/// Shared scenario builder used by `/api/scenarios`, the scanner and the manual
/// scenario-Telegram handler. The first call of a daily slot freezes the plan
/// (persisted to `data/daily_plan.json`); later calls return the same levels.
/// No Telegram/signal/quota side effects.
pub(crate) async fn current_scenarios(state: &AppState) -> ScenarioResponse {
    // Only one caller may freeze a slot. Concurrent first calls otherwise build
    // two slightly different plans and race the atomic file write.
    let _plan_guard = state.daily_plan_lock.lock().await;
    let config = state.config.read().await.clone();
    let now = Utc::now();
    let slot = crate::daily_plan::current_slot_with_lead(now, config.session_alert_lead_minutes);
    let live_price = *state.live_price.read().await;
    let market_context = state.market_context.read().await.clone();

    // Return the frozen plan for the current slot. A dashboard refresh must not
    // re-anchor the levels to the latest price; only a new slot rebuilds.
    // Market stats (daily change/RSI/ATR/bias) are refreshed from the live
    // context so a frozen plan does not display stale D1/H1 numbers.
    {
        let plan = state.daily_plan.read().await;
        if let Some(plan) = plan.as_ref() {
            if plan.slot_key == slot.key {
                let mut response = plan.scenarios.clone();
                if let Some(price) = live_price.filter(|value| value.is_finite() && *value > 0.0) {
                    response.price = Some(price);
                }
                if let Some(context) = market_context.as_ref() {
                    if let Some(market) = response.market.as_mut() {
                        market.d1_bias = context.d1.bias.clone();
                        market.h4_bias = context.h4.bias.clone();
                        market.h1_bias = context.h1.bias.clone();
                        market.h4_atr = round2(context.h4.atr14);
                        market.rsi_m15 = context.rsi_m15.as_ref().and_then(|rsi| rsi.value);
                        if let Some(rsi) = context.rsi_m15.as_ref() {
                            market.rsi_state = rsi.state.clone();
                        }
                        market.rsi_h1 = context.rsi_h1.as_ref().and_then(|rsi| rsi.value);
                        market.rsi_h4 = context.rsi_h4.as_ref().and_then(|rsi| rsi.value);
                        market.rsi_d1 = context.rsi_d1.as_ref().and_then(|rsi| rsi.value);
                        let price = response.price.or(live_price).unwrap_or(context.d1.close);
                        let prev = context.d1.prev_close;
                        if prev.is_finite() && prev > 0.0 && price.is_finite() && price > 0.0 {
                            market.daily_change_pct = Some(round2((price - prev) / prev * 100.0));
                        }
                    }
                }
                return response;
            }
        }
    }

    let latest_candles = state.candles.read().await.clone();
    let macro_flow = state.macro_flow.read().await.clone();
    let active_data_source = state.active_data_source.read().await.clone();
    let active_volume_source = state.active_volume_source.read().await.clone();

    // Freeze the slot with the candles that were already closed at the slot
    // time. This removes the scanner race at :00/:15/:30/:45 and keeps a late
    // restart from anchoring a 14:00 plan to 14:30 prices.
    let Some(candles) =
        crate::daily_plan::candles_closed_by_slot(&latest_candles, slot.generated_at)
    else {
        let mut response = build_scenarios(
            &[],
            &config,
            None,
            market_context.as_ref(),
            macro_flow.as_ref(),
            &active_data_source,
            &active_volume_source,
            slot.generated_at.timestamp_millis(),
        );
        response
            .warnings
            .push(format!("Chờ nến M15 đóng tại slot {} VN.", slot.label));
        return response;
    };
    let slot_price = candles.last().map(|candle| candle.close);

    let mut scenarios = build_scenarios(
        &candles,
        &config,
        slot_price,
        market_context.as_ref(),
        macro_flow.as_ref(),
        &active_data_source,
        &active_volume_source,
        slot.generated_at.timestamp_millis(),
    );

    if scenarios.status == "ok" {
        scenarios.generated_at = slot.generated_at.to_rfc3339();
        let plan = crate::daily_plan::DailyPlan {
            slot_key: slot.key.clone(),
            generated_at: slot.generated_at,
            valid_until: slot.valid_until,
            session_label: slot.session_label.clone(),
            scenarios: scenarios.clone(),
        };
        if let Err(err) = state.daily_plan_store.save(&plan) {
            warn!("⚠️ [DailyPlan] Không lưu được plan: {}", err);
        }
        *state.daily_plan.write().await = Some(plan);
    }

    scenarios
}

/// Read-only latest-data scenario preview for stale carried plans. It never
/// freezes/saves a plan, sends Telegram, inserts a signal or consumes quota.
pub(crate) async fn preview_scenarios_from_latest(state: &AppState) -> ScenarioResponse {
    let config = state.config.read().await.clone();
    let candles = state.candles.read().await.clone();
    let mut response = latest_scenarios(state, &config, &candles, Utc::now()).await;
    response
        .warnings
        .push("PREVIEW_LATEST_DATA — không phải Daily View đã gửi.".to_string());
    response
}

/// Build from a caller's candle snapshot without reading or replacing the frozen slot.
pub(super) async fn latest_scenarios(
    state: &AppState,
    config: &crate::models::BotConfig,
    candles: &[crate::models::Candle],
    now: chrono::DateTime<Utc>,
) -> ScenarioResponse {
    let context = state.market_context.read().await.clone();
    let macro_flow = state.macro_flow.read().await.clone();
    let data_source = state.active_data_source.read().await.clone();
    let volume_source = state.active_volume_source.read().await.clone();
    let start = candles.len().saturating_sub(300);
    let window = &candles[start..];
    let mut response = build_scenarios(
        window,
        config,
        window.last().map(|candle| candle.close),
        context.as_ref(),
        macro_flow.as_ref(),
        &data_source,
        &volume_source,
        now.timestamp_millis(),
    );
    response.generated_at = now.to_rfc3339();
    response
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}
