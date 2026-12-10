use super::AppState;
use crate::news_filter::ImpactLevel;
use crate::news_impact::summarize;
use crate::telegram::TelegramNotifier;
use axum::{
    extract::{Query, State},
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Default, Deserialize)]
pub(super) struct NewsImpactQuery {
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct NewsPreviewQuery {
    #[serde(default)]
    limit: Option<usize>,
}

/// GET /api/news-impact?limit=50
/// Read-only news impact/reaction records. Never affects signals.
pub(super) async fn get_news_impact(
    State(state): State<AppState>,
    Query(query): Query<NewsImpactQuery>,
) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let mut records = state.news_impact.read().await.clone();
    records.sort_by_key(|record| std::cmp::Reverse(record.scheduled_time));
    let updated_at = records
        .iter()
        .map(|record| record.updated_at)
        .max()
        .map(|time| time.to_rfc3339());
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let summary = summarize(&records);
    records.truncate(limit);

    Json(json!({
        "records": records,
        "summary": summary,
        "updatedAt": updated_at,
        "enabled": config.news_reaction_enabled,
        "aiEnabled": config.news_ai_analyst_enabled,
        "aiDailyCap": config.news_ai_daily_cap,
        "horizonMinutes": config.news_reaction_horizon_minutes,
        "advisoryOnly": true,
    }))
}

/// GET /api/news-impact/summary
pub(super) async fn get_news_impact_summary(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let records = state.news_impact.read().await.clone();
    let summary = summarize(&records);
    Json(json!({
        "summary": summary,
        "enabled": config.news_reaction_enabled,
        "aiEnabled": config.news_ai_analyst_enabled,
        "aiDailyCap": config.news_ai_daily_cap,
        "horizonMinutes": config.news_reaction_horizon_minutes,
        "advisoryOnly": true,
    }))
}

/// GET /api/news-impact/preview?limit=5
///
/// Read-only preview of the Telegram News Impact messages for the latest
/// High-Impact USD events. Never sends Telegram or changes dedup state.
pub(super) async fn get_news_impact_preview(
    State(state): State<AppState>,
    Query(query): Query<NewsPreviewQuery>,
) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let mut records = state.news_impact.read().await.clone();
    records.retain(|record| {
        record.impact == ImpactLevel::High && record.currency.eq_ignore_ascii_case("USD")
    });
    records.sort_by_key(|record| std::cmp::Reverse(record.scheduled_time));
    let limit = query.limit.unwrap_or(5).clamp(1, 20);
    records.truncate(limit);

    let previews: Vec<serde_json::Value> = records
        .iter()
        .map(|record| {
            json!({
                "event_id": record.event_id,
                "title": record.title,
                "scheduled_time": record.scheduled_time,
                "actual": record.actual,
                "forecast": record.forecast,
                "gold_reaction": record.reaction.as_str(),
                "usd_reaction": record.usd.as_ref().map(|usd| usd.reaction.as_str()),
                "message_15m": TelegramNotifier::format_news_impact_message(record, "15m"),
                "message_60m": TelegramNotifier::format_news_impact_message(record, "60m"),
            })
        })
        .collect();

    Json(json!({
        "status": "ok",
        "previewOnly": true,
        "enabled": config.news_reaction_enabled && config.news_impact_alert_enabled,
        "toScalp": config.news_impact_alert_to_scalp,
        "scalpConfigured": !config
            .telegram_alert_chat_ids
            .trim()
            .is_empty(),
        "records": previews,
    }))
}
