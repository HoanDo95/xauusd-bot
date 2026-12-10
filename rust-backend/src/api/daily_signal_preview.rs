use super::AppState;
use axum::{extract::State, response::IntoResponse, Json};
use chrono::Utc;
use serde_json::json;

/// GET /api/daily-signal/preview
///
/// Read-only preview of the current frozen Daily View and what the signal
/// engine would do with the latest closed M15 candle. It never inserts a signal
/// or sends Telegram; `message_preview` is the hypothetical scalp format.
pub(super) async fn get_daily_signal_preview(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let Some(plan) = state.daily_plan.read().await.clone() else {
        return Json(json!({
            "status": "unavailable",
            "message": "Daily plan chưa sẵn sàng.",
            "enabled": config.daily_plan_signal_enabled,
        }));
    };
    let candles = state.candles.read().await.clone();
    let signals = state.signals.read().await.clone();
    let daily = state.daily_signal_state.read().await.clone();
    let data_source = state.active_data_source.read().await.clone();
    let now = Utc::now();
    let preview = crate::daily_signal::preview_daily_signal(
        &plan,
        &candles,
        &signals,
        &daily,
        &config,
        &data_source,
        now,
    );
    Json(json!({
        "status": "ok",
        "preview": preview,
        "now": now.to_rfc3339(),
        "dailySignalState": {
            "slotKey": daily.slot_key,
            "triggeredIds": daily.triggered_ids,
            "blockedIds": daily.blocked_ids,
            "activeSignalId": daily.active_signal_id,
            "lastEvalCandle": daily.last_eval_candle,
        },
    }))
}
