use super::AppState;
use axum::{extract::State, response::IntoResponse, Json};
use serde_json::json;

/// GET /api/ict-shadow
///
/// V2-S forward shadow: SELL-only strict D1/H4, journal-only. Read-only.
pub(super) async fn get_ict_shadow(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let store = crate::ict_shadow::IctShadowStore::from_env();
    let shadow = store.load_state();
    let events = store.load_events();
    let outcomes: Vec<(f64, f64)> = events
        .iter()
        .filter(|event| event.event == "ict_outcome")
        .filter_map(|event| event.r_multiple.map(|r| (r, event.risk.unwrap_or(0.0))))
        .collect();
    // Forward gate uses the same 1.0 USD/oz cost as the executable backtest.
    let net_outcomes: Vec<f64> = outcomes
        .iter()
        .map(|(r, risk)| r - if *risk > 0.0 { 1.0 / risk } else { 0.0 })
        .collect();
    let wins = net_outcomes.iter().filter(|value| **value > 0.0).count();
    let losses = net_outcomes.iter().filter(|value| **value < 0.0).count();
    let total: f64 = net_outcomes.iter().sum();
    let gross_win: f64 = net_outcomes.iter().filter(|value| **value > 0.0).sum();
    let gross_loss: f64 = net_outcomes
        .iter()
        .filter(|value| **value < 0.0)
        .map(|value| value.abs())
        .sum();

    let recent: Vec<_> = events
        .iter()
        .rev()
        .take(20)
        .map(|event| {
            json!({
                "event": event.event,
                "setupId": event.setup_id,
                "side": event.side,
                "createdAt": event.created_at,
                "detectedCandle": event.detected_candle,
                "entry": event.entry,
                "stopLoss": event.stop_loss,
                "takeProfit1": event.take_profit_1,
                "takeProfit2": event.take_profit_2,
                "risk": event.risk,
                "outcome": event.outcome,
                "rMultiple": event.r_multiple,
                "reason": event.reason,
            })
        })
        .collect();

    Json(json!({
        "status": "ok",
        "enabled": config.ict_shadow_enabled,
        "shadowOnly": true,
        "variant": "V2-S · SELL-only · strict D1/H4 BEARISH · London/NY killzone",
        "active": shadow.active.as_ref().map(|setup| json!({
            "id": setup.id,
            "side": setup.direction,
            "status": setup.status,
            "detectedAt": setup.detected_at,
            "detectedCandle": setup.detected_candle,
            "expiresCandle": setup.expires_candle,
            "sweepLevel": setup.sweep_level,
            "sweepExtreme": setup.sweep_extreme,
            "entryZoneLow": setup.entry_zone_low,
            "entryZoneHigh": setup.entry_zone_high,
            "entry": setup.entry,
            "stopLoss": setup.stop_loss,
            "takeProfit1": setup.take_profit_1,
            "takeProfit2": setup.take_profit_2,
            "risk": setup.risk,
            "tp1Hit": setup.tp1_hit,
            "notes": setup.notes,
        })),
        "recent": recent,
        "summary": {
            "closed": outcomes.len(),
            "wins": wins,
            "losses": losses,
            "winRate": (!outcomes.is_empty()).then(|| wins as f64 / outcomes.len() as f64),
            "avgR": (!outcomes.is_empty()).then(|| total / outcomes.len() as f64),
            "totalR": total,
            "profitFactor": (gross_loss > 0.0).then(|| gross_win / gross_loss),
            "costUsd": 1.0,
            "costNote": "avgR/totalR/PF are net of 1.0 USD/oz using the recorded risk",
        },
        "lastSkipReason": shadow.last_skip_reason,
        "lastSkipAt": shadow.last_skip_at,
        "lastEvalCandle": shadow.last_eval_candle,
        "note": "ICT V2-S forward shadow: journal-only; no Telegram, no Signal, no quota, no AI, no lot/risk.",
    }))
}
