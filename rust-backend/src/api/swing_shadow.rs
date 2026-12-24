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

/// GET /api/swing-shadow
///
/// Structural/swing view of the legacy strict scanner, recorded as simulated
/// signals only. No Telegram, no live signal, no quota, no Daily View effect.
pub(super) async fn get_swing_shadow(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let signals = state.signals.read().await.clone();
    let current_price = *state.live_price.read().await;
    let mode = if config.legacy_swing_shadow_deterministic && !config.legacy_scanner_signal_enabled
    {
        if config.legacy_swing_shadow_rsi_regime_50 {
            "HTF_H4_D1_RSI50"
        } else {
            "HTF_H4_D1"
        }
    } else {
        "AI_DECISION"
    };
    let mut records: Vec<_> = signals
        .into_iter()
        .filter(|signal| signal.is_simulated && signal.dedup_key.starts_with("SWING_"))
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
    let avg_r = (!closed.is_empty()).then(|| total_r / closed.len() as f64);
    let win_rate = (!closed.is_empty()).then(|| wins as f64 / closed.len() as f64);
    let profit_factor = (gross_loss > 0.0).then(|| gross_win / gross_loss);

    let recent: Vec<_> = records
        .iter()
        .take(20)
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
                "cancel_reason": signal.cancel_reason,
            })
        })
        .collect();

    Json(json!({
        "status": "ok",
        "shadowOnly": true,
        "enabled": config.legacy_swing_shadow_enabled,
        "liveEnabled": config.legacy_swing_live_enabled,
        "mode": mode,
        "summary": {
            "records": records.len(),
            "closed": closed.len(),
            "wins": wins,
            "losses": losses,
            "winRate": win_rate,
            "avgR": avg_r,
            "totalR": total_r,
            "profitFactor": profit_factor,
        },
        "active": records.iter().find(|signal| {
            matches!(signal.status, crate::models::SignalStatus::Active | crate::models::SignalStatus::Target1Hit)
        }).map(|signal| json!({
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
            "current_price": current_price.or(Some(signal.candle_close_price)),
            "tp2_distance": current_price.or(Some(signal.candle_close_price)).map(|price| {
                if signal.signal_type == crate::models::SignalType::Sell {
                    (price - signal.take_profit_2).abs()
                } else {
                    (signal.take_profit_2 - price).abs()
                }
            }),
        })),
        "recent": recent,
        "note": "Swing shadow only: structural SL/TP, simulated, no Telegram/lot/risk.",
    }))
}
