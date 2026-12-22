use crate::api::AppState;
use axum::extract::{Query, State};
use axum::Json;
use std::collections::HashMap;

/// GET /api/topdown-pa?limit=50 — shadow-only read-only snapshot.
pub async fn get_topdown_pa(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let limit = params
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(50)
        .clamp(1, 200);
    let snapshot = state.topdown_shadow.read().await.with_limit(limit);
    Json(serde_json::json!({
        "mode": snapshot.mode,
        "enabled": snapshot.enabled,
        "updatedAt": snapshot.updated_at,
        "state": snapshot.state,
        "config": snapshot.config,
        "summary": snapshot.summary,
        "totalRecords": snapshot.total_records,
        "records": snapshot.records,
    }))
}
