use super::AppState;
use axum::{extract::State, response::IntoResponse, Json};
use serde_json::json;

fn r_multiple(signal: &crate::models::Signal) -> Option<f64> {
    let risk = (signal.entry_price - signal.stop_loss).abs();
    if risk <= 0.0 {
        return None;
    }
    match signal.status {
        crate::models::SignalStatus::Target1Hit => None,
        crate::models::SignalStatus::Target1Closed => {
            Some((signal.take_profit_1 - signal.entry_price).abs() / risk)
        }
        crate::models::SignalStatus::Target2Hit => {
            Some((signal.take_profit_2 - signal.entry_price).abs() / risk)
        }
        crate::models::SignalStatus::StopLossHit => Some(-1.0),
        crate::models::SignalStatus::Cancelled => {
            signal.exit_price.map(|exit| match signal.signal_type {
                crate::models::SignalType::Buy => (exit - signal.entry_price) / risk,
                crate::models::SignalType::Sell => (signal.entry_price - exit) / risk,
            })
        }
        crate::models::SignalStatus::Active => None,
    }
}

/// GET /api/rsi50-swing
///
/// Live view-only RSI50 Swing stream status/journal. Read-only.
pub(super) async fn get_rsi50_swing(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let signals = state.signals.read().await.clone();
    let store = crate::rsi50_shadow::Rsi50ShadowStore::from_paths(
        std::env::var("RSI50_SWING_STATE_PATH")
            .unwrap_or_else(|_| "data/rsi50_swing_state.json".to_string()),
        std::env::var("RSI50_SWING_JOURNAL_PATH")
            .unwrap_or_else(|_| "data/rsi50_swing.jsonl".to_string()),
    );
    let swing_state = store.load_state();

    let mut records: Vec<_> = signals
        .into_iter()
        .filter(|signal| signal.dedup_key.starts_with("RSI50SWING_"))
        .collect();
    records.sort_by_key(|signal| std::cmp::Reverse(signal.created_at));

    let closed: Vec<_> = records
        .iter()
        .filter_map(|signal| r_multiple(signal).map(|r| (signal, r)))
        .collect();
    let wins = closed.iter().filter(|(_, r)| *r > 0.0).count();
    let losses = closed.iter().filter(|(_, r)| *r < 0.0).count();
    let total_r: f64 = closed.iter().map(|(_, r)| *r).sum();
    let gross_win: f64 = closed
        .iter()
        .filter(|(_, r)| *r > 0.0)
        .map(|(_, r)| *r)
        .sum();
    let gross_loss: f64 = closed
        .iter()
        .filter(|(_, r)| *r < 0.0)
        .map(|(_, r)| r.abs())
        .sum();
    let active = swing_state
        .live_signal_id
        .as_deref()
        .and_then(|id| records.iter().find(|signal| signal.id == id));

    let recent: Vec<_> = records
        .iter()
        .take(12)
        .map(|signal| {
            json!({
                "id": signal.id,
                "side": signal.signal_type.as_str(),
                "status": format!("{:?}", signal.status),
                "entry": signal.entry_price,
                "stop_loss": signal.stop_loss,
                "take_profit_1": signal.take_profit_1,
                "take_profit_2": signal.take_profit_2,
                "risk_points": signal.risk_points,
                "risk_reward_ratio": signal.risk_reward_ratio,
                "created_at": signal.created_at,
                "outcome_at": signal.outcome_at,
                "r_multiple": r_multiple(signal),
                "notes": signal.price_action_notes,
            })
        })
        .collect();

    Json(json!({
        "status": "ok",
        "enabled": config.rsi50_swing_enabled,
        "telegramEnabled": config.rsi50_swing_telegram_enabled,
        "directionLock": config.rsi50_swing_direction_lock,
        "shadowOnly": false,
        "active": active.map(|signal| json!({
            "id": signal.id,
            "side": signal.signal_type.as_str(),
            "status": format!("{:?}", signal.status),
            "entry": signal.entry_price,
            "stop_loss": signal.stop_loss,
            "take_profit_1": signal.take_profit_1,
            "take_profit_2": signal.take_profit_2,
            "risk_points": signal.risk_points,
            "risk_reward_ratio": signal.risk_reward_ratio,
            "created_at": signal.created_at,
            "outcome_at": signal.outcome_at,
            "r_multiple": r_multiple(signal),
            "notes": signal.price_action_notes,
        })),
        "recent": recent,
        "summary": {
            "records": records.len(),
            "closed": closed.len(),
            "wins": wins,
            "losses": losses,
            "winRate": (!closed.is_empty()).then(|| wins as f64 / closed.len() as f64),
            "avgR": (!closed.is_empty()).then(|| total_r / closed.len() as f64),
            "totalR": total_r,
            "profitFactor": (gross_loss > 0.0).then(|| gross_win / gross_loss),
        },
        "lastSkipReason": swing_state.last_skip_reason,
        "lastSkipAt": swing_state.last_skip_at,
        "lastEvalCandle": swing_state.last_eval_candle,
        "note": "RSI50 Swing live view-only: H4 divergence + M15 RSI 45-55 + EMA/S-R rejection; structural SL/TP, no time cap; no lot/risk/auto-trade.",
    }))
}
