use super::AppState;
use crate::rsi50_shadow::Rsi50ShadowStore;
use axum::{extract::State, response::IntoResponse, Json};
use serde_json::json;

/// GET /api/rsi50-shadow
///
/// Read-only shadow research feed. It never creates a Signal, sends Telegram,
/// consumes quota or changes the Daily View signal engine.
pub(super) async fn get_rsi50_shadow(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let store = Rsi50ShadowStore::from_env();
    let shadow_state = store.load_state();
    let mut events = store.load_events();
    let outcomes: Vec<_> = events
        .iter()
        .filter(|event| event.event == "OUTCOME")
        .filter_map(|event| event.r_multiple)
        .collect();
    let wins = outcomes.iter().filter(|value| **value > 0.0).count();
    let losses = outcomes.iter().filter(|value| **value < 0.0).count();
    let total_r: f64 = if outcomes.is_empty() {
        0.0
    } else {
        outcomes.iter().sum()
    };
    let gross_win: f64 = if outcomes.is_empty() {
        0.0
    } else {
        outcomes.iter().filter(|value| **value > 0.0).sum()
    };
    let gross_loss: f64 = if outcomes.is_empty() {
        0.0
    } else {
        outcomes
            .iter()
            .filter(|value| **value < 0.0)
            .map(|value| value.abs())
            .sum()
    };
    let avg_r = (!outcomes.is_empty()).then(|| total_r / outcomes.len() as f64);
    let profit_factor = (gross_loss > 0.0).then(|| gross_win / gross_loss);
    let win_rate = (!outcomes.is_empty()).then(|| wins as f64 / outcomes.len() as f64);

    events.sort_by_key(|event| std::cmp::Reverse(event.at));
    events.truncate(60);

    Json(json!({
        "status": "ok",
        "shadowOnly": true,
        "enabled": config.rsi50_shadow_enabled,
        "h4Only": config.rsi50_shadow_h4_only,
        "active": shadow_state.active,
        "lastEvalCandle": shadow_state.last_eval_candle,
        "lastDivergenceKey": shadow_state.last_divergence_key,
        "lastSkipReason": shadow_state.last_skip_reason,
        "lastSkipAt": shadow_state.last_skip_at,
        "summary": {
            "outcomes": outcomes.len(),
            "wins": wins,
            "losses": losses,
            "winRate": win_rate,
            "avgR": avg_r,
            "totalR": total_r,
            "profitFactor": profit_factor,
            "grossWinR": gross_win,
            "grossLossR": gross_loss,
        },
        "recent": events,
        "note": "Journal-only shadow research. No signal, no Telegram, no quota.",
    }))
}
