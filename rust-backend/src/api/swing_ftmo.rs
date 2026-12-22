use crate::api::AppState;
use axum::extract::{Query, State};
use axum::Json;
use std::collections::HashMap;

/// GET /api/swing-ftmo-shadow?limit=50 — read-only shadow snapshot for the two
/// passing FTMO 0.05-lot variants (`filter_struct_15_20`, `fixed_sl_15`).
pub async fn get_swing_ftmo_shadow(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Json<crate::swing_ftmo_shadow::SwingFtmoApiSnapshot> {
    let limit = params
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(50)
        .clamp(1, 200);
    let snapshot = state.swing_ftmo_shadow.read().await.with_limit(limit);
    Json(snapshot)
}
