//! Dashboard notification center API: list/history, mark read, realtime SSE.

use super::AppState;
use crate::notifications::NotificationList;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
    Json,
};
use futures_util::stream::unfold;
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::broadcast;

#[derive(Debug, Deserialize)]
pub(super) struct ListQuery {
    channel: Option<String>,
    category: Option<String>,
    unread_only: Option<bool>,
    q: Option<String>,
    limit: Option<usize>,
}

pub(super) async fn get_notifications(
    State(state): State<AppState>,
    Query(params): Query<ListQuery>,
) -> Json<NotificationList> {
    let list = state
        .notifications
        .list(
            params.channel.as_deref(),
            params.category.as_deref(),
            params.unread_only.unwrap_or(false),
            params.q.as_deref(),
            params.limit.unwrap_or(200),
        )
        .await;
    Json(list)
}

#[derive(Debug, Deserialize)]
pub(super) struct MarkReadRequest {
    #[serde(default)]
    ids: Vec<String>,
    channel: Option<String>,
    #[serde(default)]
    all: bool,
}

pub(super) async fn mark_notifications_read(
    State(state): State<AppState>,
    Json(request): Json<MarkReadRequest>,
) -> impl IntoResponse {
    let ids = if request.ids.is_empty() {
        None
    } else {
        Some(request.ids.as_slice())
    };
    let all = request.all || ids.is_none();
    let updated = match state
        .notifications
        .mark_read(ids, request.channel.as_deref(), all)
        .await
    {
        Ok(updated) => updated,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "status": "error",
                    "message": err
                })),
            );
        }
    };
    let list = state.notifications.list(None, None, false, None, 1).await;
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "updated": updated,
            "unread": list.unread,
        })),
    )
}

#[derive(Debug, Deserialize)]
pub(super) struct StreamQuery {
    channel: Option<String>,
}

pub(super) async fn stream_notifications(
    State(state): State<AppState>,
    Query(params): Query<StreamQuery>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let filter = params
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("all"))
        .map(crate::notifications::normalize_channel);
    let rx = state.notifications.subscribe();
    let stream = unfold(rx, move |mut rx| {
        let filter = filter.clone();
        async move {
            loop {
                match rx.recv().await {
                    Ok(record) => {
                        if let Some(expected) = &filter {
                            if &record.channel != expected {
                                continue;
                            }
                        }
                        let data = serde_json::to_string(&record).unwrap_or_default();
                        return Some((
                            Ok::<Event, Infallible>(
                                Event::default().event("notification").data(data),
                            ),
                            rx,
                        ));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        }
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}
