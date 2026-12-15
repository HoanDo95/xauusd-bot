use axum::{extract::Query, response::IntoResponse, Json};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
pub(super) struct WorkflowEventsQuery {
    pub signal_id: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// GET /api/workflow-events?signal_id=...&limit=...
///
/// Read-only exact workflow timestamps for one signal. Signals without events
/// (legacy) simply return an empty list; the dashboard falls back to inferred
/// timestamps.
pub(super) async fn get_workflow_events(
    Query(query): Query<WorkflowEventsQuery>,
) -> impl IntoResponse {
    let signal_id = query.signal_id.trim().to_string();
    if signal_id.is_empty() {
        return Json(json!({
            "status": "error",
            "message": "signal_id is required",
            "events": [],
        }));
    }
    let limit = query.limit.unwrap_or(50);
    let lookup_id = signal_id.clone();
    let events = tokio::task::spawn_blocking(move || {
        crate::workflow_events::load_for_signal(&lookup_id, limit)
    })
    .await
    .unwrap_or_default();
    Json(json!({
        "status": "ok",
        "signal_id": signal_id,
        "events": events,
    }))
}
