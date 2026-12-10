use super::AppState;
use axum::{
    extract::State,
    response::sse::{Event, KeepAlive, Sse},
};
use chrono::Utc;
use futures_util::stream::unfold;
use serde_json::json;
use std::{convert::Infallible, time::Duration};

/// GET /api/stream/signals
///
/// Server-Sent Events stream of the signal snapshot. A full snapshot is sent
/// whenever the persisted signal list changes; the browser workflow panel uses
/// it for near-instant updates without polling. The stream is read-only and
/// does not mutate state.
pub(super) async fn stream_signals(
    State(state): State<AppState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let stream = unfold((state, String::new()), |(state, last)| async move {
        loop {
            let signals = state.signals.read().await.clone();
            let config = state.config.read().await.clone();
            let now = Utc::now();
            let payload = json!({
                "signals": signals,
                "signalsToday": crate::storage::PersistentStore::count_live_signals_today(&signals, now),
                "maxSignalsPerDay": config.max_signals_per_day,
                "dailyQuotaEnabled": config.daily_quota_enabled,
                "dailyQuotaReached": config.daily_quota_enabled
                    && crate::storage::PersistentStore::has_reached_daily_quota(
                        &signals,
                        config.max_signals_per_day,
                        now,
                    ),
            });
            let data = serde_json::to_string(&payload).unwrap_or_default();
            if data != last {
                return Some((
                    Ok(Event::default().event("signals").data(data.clone())),
                    (state, data),
                ));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}
