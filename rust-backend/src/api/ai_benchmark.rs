//! `POST /api/ai/benchmark` — run one simulated setup through every provider of
//! `AI_PROVIDERS` separately and compare their AI Decision and latency.
//!
//! The simulated signal is marked `is_simulated`, is never inserted into the
//! signal list, never consumes quota and never places a trade. With
//! `send_telegram` (default true) the simulated signal alert and a comparison
//! of the providers' decisions are sent to the Telegram chat.

use super::simulation::build_simulated_signal;
use super::{current_scenarios, AppState};
use crate::ai_decision::{decide_with_chain, decision_blocks_or_approves};
use crate::ai_providers::resolve_ai_chain;
use crate::models::Signal;
use crate::rsi::rsi_snapshot;
use crate::volume_delta::compute_delta;
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const DEFAULT_TIMEOUT_SECS: u64 = 180;

#[derive(Debug, Default, Deserialize)]
pub(super) struct BenchmarkRequest {
    /// BUY_PINBAR | SELL_PINBAR | RANDOM_CANDLE. Default: BUY_PINBAR, then SELL_PINBAR.
    #[serde(default)]
    setup: Option<String>,
    #[serde(default = "default_true")]
    send_telegram: bool,
    /// Per-provider timeout (default 180 s).
    #[serde(default)]
    timeout_secs: Option<u64>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize)]
struct ProviderResult {
    provider: String,
    ok: bool,
    latency_ms: u128,
    action: Option<String>,
    confidence: Option<f64>,
    selected_scenario: Option<String>,
    blocked: Option<bool>,
    verdict: String,
    reason: Option<String>,
    execution_rule: Option<String>,
}

fn escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn truncate(input: &str, max: usize) -> String {
    if input.chars().count() <= max {
        input.to_string()
    } else {
        let mut out: String = input.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn telegram_summary(signal: Option<&Signal>, results: &[ProviderResult]) -> String {
    let mut text = String::from(
        "🧪 <b>AI BENCHMARK — SIMULATION</b>\n<i>Không phải lệnh thật, không tính quota.</i>\n\n",
    );
    match signal {
        Some(signal) => text.push_str(&format!(
            "Setup: <b>{} {:?}</b> @ {:.2} | SL {:.2} | TP1 {:.2} | R:R 1:{:.1}\n\n",
            signal.signal_type.as_str(),
            signal.timeframe,
            signal.entry_price,
            signal.stop_loss,
            signal.take_profit_1,
            signal.risk_reward_ratio
        )),
        None => text.push_str("Setup: không có candidate (AI chỉ xem scenario)\n\n"),
    }
    for (index, result) in results.iter().enumerate() {
        let secs = result.latency_ms as f64 / 1000.0;
        text.push_str(&format!(
            "<b>{}. {}</b> — ⏱️ {:.1}s\n",
            index + 1,
            escape(&result.provider),
            secs
        ));
        if result.ok {
            text.push_str(&format!(
                "→ {} | confidence {:.0}% | scenario {} | {}\n",
                result.action.as_deref().unwrap_or("?"),
                result.confidence.unwrap_or(0.0) * 100.0,
                escape(result.selected_scenario.as_deref().unwrap_or("NONE")),
                if result.blocked == Some(false) {
                    "✅ cho qua"
                } else {
                    "⛔ chặn"
                }
            ));
            if let Some(reason) = result.reason.as_deref() {
                text.push_str(&format!("💬 {}\n", escape(&truncate(reason, 380))));
            }
        } else {
            text.push_str("→ ❌ không phản hồi / lỗi\n");
        }
        text.push('\n');
    }
    text
}

pub(super) async fn ai_benchmark(
    State(state): State<AppState>,
    payload: Option<Json<BenchmarkRequest>>,
) -> impl IntoResponse {
    let request = payload.map(|Json(r)| r).unwrap_or(BenchmarkRequest {
        send_telegram: true,
        ..Default::default()
    });
    let Some(chain) = resolve_ai_chain() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                json!({ "status": "unavailable", "message": "AI_PROVIDERS không có provider nào dùng được." }),
            ),
        );
    };
    let timeout = Duration::from_secs(
        request
            .timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(10, 600),
    );

    // 1. Simulated candidate (never stored).
    let setups: Vec<String> = match request.setup.as_deref() {
        Some(setup) if !setup.trim().is_empty() => vec![setup.trim().to_uppercase()],
        _ => vec!["BUY_PINBAR".into(), "SELL_PINBAR".into()],
    };
    let mut candidate = None;
    let mut candle = None;
    for setup in &setups {
        let (fake_candle, signal) = build_simulated_signal(&state, setup).await;
        candle = Some(fake_candle);
        if signal.is_some() {
            candidate = signal;
            break;
        }
    }

    // 2. Same brief as the scanner / entry check.
    let config = state.config.read().await.clone();
    let candles = state.candles.read().await.clone();
    let mut context = state.market_context.read().await.clone();
    let macro_flow = state.macro_flow.read().await.clone();
    let events = state.news_filter.read().await.calendar_events.clone();
    let rsi = rsi_snapshot(
        &candles,
        config.rsi_period,
        config.rsi_overbought,
        config.rsi_oversold,
        config.rsi_divergence_lookback,
        config.rsi_pivot_k,
    );
    if let Some(context) = context.as_mut() {
        context.rsi_m15 = Some(rsi.clone());
    }
    let delta = compute_delta(&candles, config.volume_delta_lookback);
    let scenarios = current_scenarios(&state).await;

    // 3. Each provider alone, sequentially, so latencies do not interfere.
    let labels = chain.labels();
    let mut results = Vec::new();
    for (index, label) in labels.iter().enumerate() {
        let Some(single) = chain.single(index, timeout) else {
            continue;
        };
        info!("🧪 [AI Benchmark] {label} đang quyết định...");
        let started = Instant::now();
        let decision = decide_with_chain(
            &single,
            candidate.as_ref(),
            context.as_ref(),
            macro_flow.as_ref(),
            Some(&scenarios),
            Some(&rsi),
            Some(&delta),
            &events,
            &config,
        )
        .await;
        let latency_ms = started.elapsed().as_millis();
        let result = match decision {
            Some(decision) => {
                let (blocked, verdict) = match candidate.as_ref() {
                    Some(signal) => decision_blocks_or_approves(
                        signal,
                        &decision,
                        config.ai_signal_review_min_confidence,
                    ),
                    None => (true, "Không có candidate — chỉ tham khảo.".to_string()),
                };
                ProviderResult {
                    provider: label.clone(),
                    ok: true,
                    latency_ms,
                    action: Some(decision.action.clone()),
                    confidence: Some(decision.confidence_score),
                    selected_scenario: decision.selected_scenario.clone(),
                    blocked: Some(blocked),
                    verdict,
                    reason: Some(decision.reason.clone()),
                    execution_rule: decision.execution_rule.clone(),
                }
            }
            None => ProviderResult {
                provider: label.clone(),
                ok: false,
                latency_ms,
                action: None,
                confidence: None,
                selected_scenario: None,
                blocked: None,
                verdict: "Không phản hồi / lỗi / quá thời gian".to_string(),
                reason: None,
                execution_rule: None,
            },
        };
        info!(
            "🧪 [AI Benchmark] {label}: {} trong {:.1}s",
            result.action.as_deref().unwrap_or("FAILED"),
            latency_ms as f64 / 1000.0
        );
        results.push(result);
    }

    // 4. Telegram: simulated signal + comparison.
    let mut telegram_ids = Vec::new();
    if request.send_telegram {
        let telegram = state.telegram.read().await.clone();
        if let Some(signal) = candidate.as_ref() {
            match telegram.send_signal_alert(signal).await {
                Ok(id) => telegram_ids.push(id),
                Err(err) => warn!("⚠️ [AI Benchmark] Gửi signal giả lập lỗi: {err}"),
            }
        }
        match telegram
            .send_html_message(&telegram_summary(candidate.as_ref(), &results))
            .await
        {
            Ok(id) => telegram_ids.push(id),
            Err(err) => warn!("⚠️ [AI Benchmark] Gửi bảng so sánh lỗi: {err}"),
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "is_simulated": true,
            "candle": candle,
            "candidate": candidate,
            "results": results,
            "telegram_message_ids": telegram_ids,
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_escapes_and_marks_failures() {
        let results = vec![
            ProviderResult {
                provider: "codex_cli:gpt-6.3-astra".into(),
                ok: true,
                latency_ms: 7_400,
                action: Some("BUY".into()),
                confidence: Some(0.82),
                selected_scenario: Some("PRIMARY".into()),
                blocked: Some(false),
                verdict: "ok".into(),
                reason: Some("RSI < 30 & support <hold>".into()),
                execution_rule: None,
            },
            ProviderResult {
                provider: "antigravity_cli".into(),
                ok: false,
                latency_ms: 180_000,
                action: None,
                confidence: None,
                selected_scenario: None,
                blocked: None,
                verdict: "fail".into(),
                reason: None,
                execution_rule: None,
            },
        ];
        let text = telegram_summary(None, &results);
        assert!(text.contains("1. codex_cli:gpt-6.3-astra</b> — ⏱️ 7.4s"));
        assert!(text.contains("BUY | confidence 82% | scenario PRIMARY | ✅ cho qua"));
        assert!(text.contains("RSI &lt; 30 &amp; support &lt;hold&gt;"));
        assert!(text.contains("2. antigravity_cli</b> — ⏱️ 180.0s\n→ ❌"));
    }
}
