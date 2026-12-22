use crate::macro_flow::{align_signal_with_macro_flow, MacroFlowSnapshot};
use crate::market_context::{MarketContext, TimeframeContext};
use crate::models::{BotConfig, EconomicEvent, ImpactLevel, Signal};
use crate::rsi::{divergence_label, RsiSnapshot};
use chrono::{DateTime, Duration, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration as StdDuration;
use tracing::{info, warn};

/// OpenCode Go là provider duy nhất cho AI Risk Officer (opt-in).
const OPENCODE_GO_API_BASE: &str = "https://opencode.ai/inference/go/openai/v1";
const DEFAULT_REVIEW_MODEL: &str = "gemini-4-argon";
const OPENCODE_GO_USER_AGENT: &str = "xauusd-bot/1.0";
const REVIEW_TIMEOUT_SECS: u64 = 20;
/// Fallback when the primary model's upstream quota is exhausted (429).
/// DeepSeek V4.1 Flash is cheap, supports JSON mode and is a different upstream
/// from Gemini, so it keeps AI Decision / Entry Check usable during Gemini
/// TPM/resource exhaustion.
const DEFAULT_FALLBACK_MODEL: &str = "deepseek-v4.1-flash";
/// Extra attempts when OpenCode Go returns HTTP 429 (rate limit).
const AI_MAX_RATE_LIMIT_RETRIES: usize = 2;
/// Fallback backoff per retry when the provider does not send Retry-After.
const AI_RETRY_BACKOFF_SECS: [u64; 2] = [1, 3];

/// Kết quả review của AI Chief Risk Officer.
///
/// Đây là dữ liệu **advisory**: `dynamic_sl` / `tp` chỉ để tham khảo, KHÔNG bao giờ
/// được ghi đè Stop Loss / Take Profit của tín hiệu thật.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiSignalReview {
    /// "BUY" | "SELL" | "STANDBY"
    pub action: String,
    /// 0.0..=1.0
    pub confidence_score: f64,
    pub entry_zone: Option<String>,
    pub dynamic_sl: Option<f64>,
    pub tp: Option<f64>,
    pub macro_trend_h1_h4: Option<String>,
    /// RSI M15 đọc từ AI (nested hoặc flat); fallback candidate signal.
    #[serde(default)]
    pub rsi_value: Option<f64>,
    #[serde(default)]
    pub rsi_state: Option<String>,
    #[serde(default)]
    pub rsi_divergence: Option<String>,
    /// Quy tắc thực thi ngắn gọn do AI đề xuất (advisory).
    #[serde(default)]
    pub execution_rule: Option<String>,
    /// AI nhận định mức độ thuận/ngược với macro/flow (advisory).
    #[serde(default)]
    pub macro_flow_alignment: Option<String>,
    /// Ghi chú macro/flow ngắn gọn do AI trả về (advisory).
    #[serde(default)]
    pub macro_flow_note: Option<String>,
    pub reason: String,
    pub provider: String,
    pub model: String,
}

pub(crate) struct ReviewSettings {
    pub(crate) api_key: String,
    pub(crate) api_base: String,
    pub(crate) model: String,
}

/// Resolve cấu hình review từ env. Trả None khi thiếu API key.
/// Tuyệt đối không log key.
pub(crate) fn resolve_review_settings(
    key: &str,
    base: &str,
    model: &str,
) -> Option<ReviewSettings> {
    let api_key = key.trim();
    if api_key.is_empty() {
        return None;
    }

    let api_base = {
        let trimmed = base.trim();
        if trimmed.is_empty() {
            OPENCODE_GO_API_BASE.to_string()
        } else {
            trimmed.to_string()
        }
    };
    let model = {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            DEFAULT_REVIEW_MODEL.to_string()
        } else {
            trimmed.to_string()
        }
    };

    Some(ReviewSettings {
        api_key: api_key.to_string(),
        api_base,
        model,
    })
}

/// Session id gửi kèm OpenCode Go request (một phiên review/ngày UTC).
pub(crate) fn review_session_id(now: DateTime<Utc>) -> String {
    now.format("xauusd-review-%Y-%m-%d").to_string()
}

pub(crate) fn review_min_confidence(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.5, 1.0)
    } else {
        0.75
    }
}

pub(crate) fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", truncated)
    } else {
        truncated
    }
}

/// Character cap that prefers a sentence boundary, so AI prose never ends in
/// the middle of a clause. Falls back to the last whitespace, then a hard cap.
pub(crate) fn truncate_sentences(value: &str, max_chars: usize) -> String {
    let trimmed = value.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }

    let prefix: String = trimmed.chars().take(max_chars).collect();
    let mut cut = prefix.len();
    for delimiter in ['.', '!', '?', '\n'] {
        if let Some(position) = prefix.rfind(delimiter) {
            cut = cut.min(position + delimiter.len_utf8());
        }
    }
    if cut == prefix.len() {
        if let Some(position) = prefix.rfind(char::is_whitespace) {
            cut = position;
        }
    }

    let body = trimmed[..cut].trim_end();
    if body.is_empty() {
        format!("{}…", prefix.trim_end())
    } else {
        format!("{body}…")
    }
}

pub(crate) fn format_timeframe_context(label: &str, context: &TimeframeContext) -> String {
    let support = context
        .nearest_support
        .map(|price| format!("{:.2}", price))
        .unwrap_or_else(|| "n/a".to_string());
    let resistance = context
        .nearest_resistance
        .map(|price| format!("{:.2}", price))
        .unwrap_or_else(|| "n/a".to_string());

    format!(
        "{}: bias={} close={:.2} EMA50={:.2} EMA200={:.2} EMA50_slope3={:.2} structure={} channel_pos={:.2} ATR14={:.2} support={} resistance={} candles={}",
        label,
        context.bias,
        context.close,
        context.ema50,
        context.ema200,
        context.ema50_slope_3,
        context.structure,
        context.channel_position,
        context.atr14,
        support,
        resistance,
        context.candles
    )
}

pub(crate) fn format_rsi_value(snapshot: &RsiSnapshot) -> String {
    let value = snapshot
        .value
        .map(|value| format!("{:.1}", value))
        .unwrap_or_else(|| "n/a".to_string());
    format!(
        "value={} state={} divergence={}",
        value,
        snapshot.state,
        divergence_label(snapshot.divergence)
    )
}

/// Khối RSI gọn cho prompt. M15 ưu tiên context, fallback candidate signal;
/// H1/H4 lấy từ context và in "n/a" khi chưa có.
fn format_rsi_block(candidate: &Signal, context: Option<&MarketContext>) -> String {
    let m15 = context
        .and_then(|context| context.rsi_m15.as_ref())
        .map(format_rsi_value)
        .or_else(|| {
            candidate.rsi_value.map(|value| {
                format!(
                    "value={:.1} state={} divergence={}",
                    value,
                    candidate.rsi_state.as_deref().unwrap_or("n/a"),
                    candidate.rsi_divergence.as_deref().unwrap_or("n/a")
                )
            })
        })
        .unwrap_or_else(|| "n/a".to_string());
    let h1 = context
        .and_then(|context| context.rsi_h1.as_ref())
        .map(format_rsi_value)
        .unwrap_or_else(|| "n/a".to_string());
    let h4 = context
        .and_then(|context| context.rsi_h4.as_ref())
        .map(format_rsi_value)
        .unwrap_or_else(|| "n/a".to_string());
    let d1 = context
        .and_then(|context| context.rsi_d1.as_ref())
        .map(format_rsi_value)
        .unwrap_or_else(|| "n/a".to_string());

    format!(
        "rsi_m15: {}\nrsi_h1: {}\nrsi_h4: {}\nrsi_d1: {}",
        m15, h1, h4, d1
    )
}

pub(crate) fn format_metric_value(value: Option<f64>, decimals: usize) -> String {
    value
        .map(|value| format!("{:.*}", decimals, value))
        .unwrap_or_else(|| "n/a".to_string())
}

pub(crate) fn format_metric_change(value: Option<f64>, decimals: usize) -> String {
    value
        .map(|value| format!("{:+.decimals$}", value, decimals = decimals))
        .unwrap_or_else(|| "n/a".to_string())
}

/// Khối Macro & Flow gọn cho prompt. Read-only; không bao giờ là hard rule.
fn format_macro_flow_block(candidate: &Signal, macro_flow: Option<&MacroFlowSnapshot>) -> String {
    let Some(snapshot) = macro_flow else {
        return "Macro & Flow (read-only):\nmacro_flow: unavailable".to_string();
    };

    let scorecard = &snapshot.scorecard;
    let alignment = align_signal_with_macro_flow(candidate.signal_type.as_str(), Some(snapshot));
    let metric = |key: &str| snapshot.metrics.iter().find(|metric| metric.key == key);
    let real_yield = metric("real_yield_10y");
    let dxy = metric("dxy");
    let gold = metric("gold");

    let real_yield_value = format_metric_value(real_yield.and_then(|metric| metric.value), 2);
    let real_yield_change = format_metric_change(real_yield.and_then(|metric| metric.change_5d), 2);
    let dxy_value = format_metric_value(dxy.and_then(|metric| metric.value), 1);
    let dxy_change = format_metric_change(dxy.and_then(|metric| metric.change_5d_pct), 2);
    let gold_value = format_metric_value(gold.and_then(|metric| metric.value), 0);
    let gold_change = format_metric_change(gold.and_then(|metric| metric.change_5d_pct), 2);

    let cot_line = snapshot
        .cot
        .as_ref()
        .map(|cot| {
            format!(
                "COT net={:.0} (weekly change {:+.0}, {:.2}% OI)",
                cot.noncommercial_net, cot.noncommercial_net_change, cot.net_pct_oi
            )
        })
        .unwrap_or_else(|| "COT: n/a".to_string());

    format!(
        "Macro & Flow (read-only):\n\
        bias={} score={} confidence={} flow={}\n\
        real_yield_10y={} (5d {}) DXY={} (5d {}%) gold={} (5d {}%)\n\
        {}\n\
        risk_regime={} rate_regime={} usd_regime={} vol_regime={}\n\
        alignment_with_candidate={}",
        scorecard.macro_bias,
        scorecard.score,
        scorecard.confidence,
        scorecard.flow_quality,
        real_yield_value,
        real_yield_change,
        dxy_value,
        dxy_change,
        gold_value,
        gold_change,
        cot_line,
        scorecard.risk_regime,
        scorecard.rate_regime,
        scorecard.usd_regime,
        scorecard.vol_regime,
        alignment.alignment
    )
}

/// Prompt gọn: chỉ dữ liệu cần cho quyết định veto/standby.
fn build_review_prompt(
    candidate: &Signal,
    context: Option<&MarketContext>,
    macro_flow: Option<&MacroFlowSnapshot>,
    events: &[EconomicEvent],
    now: DateTime<Utc>,
    config: &BotConfig,
) -> String {
    let vn_now = now + Duration::hours(7);
    let session_label = if crate::storage::PersistentStore::is_within_split_session(
        now,
        config.session_filter_enabled,
    ) {
        "IN live session 08:00-05:00 VN"
    } else {
        "OUTSIDE live session 08:00-05:00 VN"
    };

    let context_lines = match context {
        Some(context) => format!(
            "{}\n{}\n{}\nprice_source={} spot_basis={}",
            format_timeframe_context("D1", &context.d1),
            format_timeframe_context("H4", &context.h4),
            format_timeframe_context("H1", &context.h1),
            context.price_source,
            context
                .spot_basis
                .map(|basis| format!("{:+.2}", basis))
                .unwrap_or_else(|| "n/a".to_string())
        ),
        None => "Market context unavailable (HTF feed not ready).".to_string(),
    };

    let upcoming_events: Vec<String> = events
        .iter()
        .filter(|event| {
            event.impact == ImpactLevel::High
                && event.currency.eq_ignore_ascii_case("USD")
                && event.scheduled_time >= now
        })
        .take(5)
        .map(|event| {
            format!(
                "{} @ {} UTC (forecast={})",
                event.title,
                event.scheduled_time.format("%d/%m %H:%M"),
                event.forecast.as_deref().unwrap_or("n/a")
            )
        })
        .collect();
    let events_text = if upcoming_events.is_empty() {
        "none".to_string()
    } else {
        upcoming_events.join("; ")
    };

    let current_price = candidate.live_market_price.unwrap_or(candidate.entry_price);
    let rsi_lines = format_rsi_block(candidate, context);
    let macro_flow_lines = format_macro_flow_block(candidate, macro_flow);

    format!(
        "You are the independent Chief Risk Officer (AI) for a XAU/USD signal bot.\n\
        Your role is VETO-ONLY. You may approve the candidate direction, recommend STANDBY, \
        or contradict it. You must NEVER invent or change live SL/TP; dynamic_sl and tp are \
        advisory observations only.\n\n\
        Market context (read-only):\n{}\n\n\
        RSI context (Wilder, closed candles):\n{}\n\n\
        {}\n\n\
        Candidate signal:\n\
        side={} entry={:.2} SL={:.2} TP1={:.2} TP2={:.2} RR=1:{:.2} view_only=no_lot\n\
        volume_surge={:.2}x entry_type={} candle_close={:.2} current_price={:.2}\n\
        price_action={}\n\n\
        Timing: {} UTC | {} (VN) | {}\n\
        Upcoming High-Impact USD events: {}\n\n\
        User's 3-layer confluence rules:\n\
        1) SELL setup requires H4/H1 supply confluence AND (RSI M15 Overbought OR Bearish Divergence). \
        BUY is the mirror: H4/H1 demand confluence AND (RSI M15 Oversold OR Bullish Divergence).\n\
        2) Volume confirmation: absorption (volume surge) or exhaustion. If volume does not confirm, \
        lower confidence or choose STANDBY.\n\
        3) If one of the three layers is missing or contradictory, prefer STANDBY.\n\n\
        Risk rules of thumb: reject counter-D1/H4 trades, stretched channel entries, \
        thin R:R, and signals immediately before red news. Be conservative but concise.\n\n\
        Macro & Flow rules (context only, never a hard rule):\n\
        - Macro/flow is context, not a hard rule; never invent data.\n\
        - If alignment_with_candidate=COUNTER, lower confidence or choose STANDBY unless technical \
        confluence is exceptional.\n\
        - If ALIGNED, you may approve but still require R:R/structure.\n\n\
        Return ONLY one valid JSON object with exactly these keys:\n\
        {{\"action\":\"BUY\"|\"SELL\"|\"STANDBY\",\"confidence_score\":0.0,\
        \"entry_zone\":\"short text or null\",\"dynamic_sl\":null,\"tp\":null,\
        \"macro_trend_h1_h4\":\"short text or null\",\
        \"rsi_indicator_m15\":{{\"value\":76.4,\"status\":\"Overbought\",\"divergence\":\"Bearish\"}},\
        \"execution_rule\":\"short text or null\",\
        \"macro_flow_alignment\":\"ALIGNED\"|\"COUNTER\"|\"MIXED\"|\"UNKNOWN\",\
        \"macro_flow_note\":\"short text or null\",\"reason\":\"non-empty, <=240 chars\"}}\n\
        action must be uppercase BUY, SELL or STANDBY. confidence_score must be 0.0-1.0. \
        rsi_indicator_m15 must mirror the supplied RSI context (use null value when unavailable).",
        context_lines,
        rsi_lines,
        macro_flow_lines,
        candidate.signal_type.as_str(),
        candidate.entry_price,
        candidate.stop_loss,
        candidate.take_profit_1,
        candidate.take_profit_2,
        candidate.risk_reward_ratio,
        candidate.volume_surge_ratio,
        candidate.entry_type.as_str(),
        candidate.candle_close_price,
        current_price,
        truncate_chars(&candidate.price_action_notes, 200),
        now.format("%Y-%m-%d %H:%M"),
        vn_now.format("%Y-%m-%d %H:%M"),
        session_label,
        events_text
    )
}

pub(crate) fn normalize_json_content(content: &str) -> &str {
    let trimmed = content.trim();
    let without_open = if let Some(rest) = trimmed.strip_prefix("```json") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("```JSON") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("```") {
        rest
    } else {
        trimmed
    };
    let without_close = without_open
        .trim()
        .strip_suffix("```")
        .unwrap_or(without_open.trim());
    without_close.trim()
}

pub(crate) fn optional_string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToString::to_string)
}

pub(crate) fn optional_f64(value: &Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
}

fn normalize_rsi_state(value: &str) -> String {
    match value.trim().to_uppercase().as_str() {
        "OVERBOUGHT" => "Overbought",
        "OVERSOLD" => "Oversold",
        "NEUTRAL" => "Neutral",
        _ => value.trim(),
    }
    .to_string()
}

fn normalize_rsi_divergence(value: &str) -> String {
    match value.trim().to_uppercase().as_str() {
        "NONE" => "None",
        "BULLISH" => "Bullish",
        "BEARISH" => "Bearish",
        _ => value.trim(),
    }
    .to_string()
}

pub(crate) fn normalize_macro_flow_alignment(value: &str) -> Option<String> {
    let normalized = value.trim().to_uppercase();
    matches!(
        normalized.as_str(),
        "ALIGNED" | "COUNTER" | "MIXED" | "UNKNOWN"
    )
    .then_some(normalized)
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToString::to_string)
}

/// Đọc RSI từ object lồng `rsi_indicator_m15` hoặc các key phẳng.
/// Object sai kiểu/thiếu field không làm crash; field nào có thì dùng field đó.
fn parse_rsi_fields(value: &Value) -> (Option<f64>, Option<String>, Option<String>) {
    let mut rsi_value = optional_f64(value, "rsi_value");
    let mut rsi_state =
        optional_string(value, "rsi_state").map(|state| normalize_rsi_state(&state));
    let mut rsi_divergence = optional_string(value, "rsi_divergence")
        .map(|divergence| normalize_rsi_divergence(&divergence));

    if let Some(nested) = value.get("rsi_indicator_m15").and_then(Value::as_object) {
        let nested_value = nested.get("value").and_then(Value::as_f64);
        if rsi_value.is_none() {
            rsi_value = nested_value.filter(|number| number.is_finite());
        }
        if rsi_state.is_none() {
            rsi_state =
                non_empty_string(nested.get("status")).map(|state| normalize_rsi_state(&state));
        }
        if rsi_divergence.is_none() {
            rsi_divergence = non_empty_string(nested.get("divergence"))
                .map(|divergence| normalize_rsi_divergence(&divergence));
        }
    }

    (rsi_value, rsi_state, rsi_divergence)
}

/// Parse + validate JSON do AI trả về. Malformed => None.
fn parse_review_content(content: &str, provider: &str, model: &str) -> Option<AiSignalReview> {
    let value: Value = serde_json::from_str(normalize_json_content(content)).ok()?;

    let action = value.get("action")?.as_str()?.trim().to_uppercase();
    if !matches!(action.as_str(), "BUY" | "SELL" | "STANDBY") {
        return None;
    }

    let confidence = value.get("confidence_score")?.as_f64()?;
    if !confidence.is_finite() {
        return None;
    }

    let reason = value.get("reason")?.as_str()?.trim();
    if reason.is_empty() {
        return None;
    }

    let (rsi_value, rsi_state, rsi_divergence) = parse_rsi_fields(&value);
    let macro_flow_alignment = optional_string(&value, "macro_flow_alignment")
        .and_then(|alignment| normalize_macro_flow_alignment(&alignment));
    let macro_flow_note = optional_string(&value, "macro_flow_note");

    Some(AiSignalReview {
        action,
        confidence_score: confidence.clamp(0.0, 1.0),
        entry_zone: optional_string(&value, "entry_zone"),
        dynamic_sl: optional_f64(&value, "dynamic_sl"),
        tp: optional_f64(&value, "tp"),
        macro_trend_h1_h4: optional_string(&value, "macro_trend_h1_h4"),
        rsi_value,
        rsi_state,
        rsi_divergence,
        execution_rule: optional_string(&value, "execution_rule"),
        macro_flow_alignment,
        macro_flow_note,
        reason: reason.to_string(),
        provider: provider.to_string(),
        model: model.to_string(),
    })
}

/// Nếu AI bỏ trống RSI, dùng RSI của candidate signal để response luôn có context.
fn apply_candidate_rsi_fallback(review: &mut AiSignalReview, candidate: &Signal) {
    if review.rsi_value.is_none() {
        review.rsi_value = candidate.rsi_value;
    }
    if review.rsi_state.is_none() {
        review.rsi_state = candidate.rsi_state.clone();
    }
    if review.rsi_divergence.is_none() {
        review.rsi_divergence = candidate.rsi_divergence.clone();
    }
}

/// Nếu AI bỏ trống alignment, fallback về đối chiếu deterministic từ snapshot.
/// Advisory only: không ảnh hưởng review_blocks_signal.
fn apply_macro_flow_fallback(
    review: &mut AiSignalReview,
    candidate: &Signal,
    macro_flow: Option<&MacroFlowSnapshot>,
) {
    if review.macro_flow_alignment.is_none() {
        let alignment = align_signal_with_macro_flow(candidate.signal_type.as_str(), macro_flow);
        review.macro_flow_alignment = Some(alignment.alignment);
        if review.macro_flow_note.is_none() {
            review.macro_flow_note = Some(alignment.note);
        }
    }
}

/// Quyết định AI review có chặn tín hiệu hay không (pure, không network).
pub fn review_blocks_signal(
    candidate: &Signal,
    review: &AiSignalReview,
    min_confidence: f64,
) -> (bool, String) {
    let action = review.action.trim().to_uppercase();
    let threshold = review_min_confidence(min_confidence);

    if action == "STANDBY" {
        return (
            true,
            format!(
                "AI Risk Officer chọn STANDBY (confidence {:.0}%): {}",
                review.confidence_score * 100.0,
                review.reason
            ),
        );
    }

    if action != candidate.signal_type.as_str() {
        return (
            true,
            format!(
                "AI Risk Officer phản đối {} (verdict {}, confidence {:.0}%): {}",
                candidate.signal_type.as_str(),
                action,
                review.confidence_score * 100.0,
                review.reason
            ),
        );
    }

    if !review.confidence_score.is_finite() {
        return (
            true,
            "AI confidence không hợp lệ (non-finite) — chặn để an toàn.".to_string(),
        );
    }

    if review.confidence_score < threshold {
        return (
            true,
            format!(
                "AI confidence {:.0}% thấp hơn ngưỡng {:.0}%: {}",
                review.confidence_score * 100.0,
                threshold * 100.0,
                review.reason
            ),
        );
    }

    (
        false,
        format!(
            "AI Risk Officer đồng ý {} (confidence {:.0}%): {}",
            action,
            review.confidence_score * 100.0,
            review.reason
        ),
    )
}

/// Delay before retrying a 429. Uses Retry-After when it is a plain number of
/// seconds, otherwise a short exponential fallback. Clamped to 1..=60s so a bad
/// header cannot stall the scanner for minutes.
fn retry_after_delay(retry_after: Option<&str>, attempt: usize) -> StdDuration {
    let fallback = AI_RETRY_BACKOFF_SECS.get(attempt).copied().unwrap_or(3);
    let secs = retry_after
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(fallback)
        .clamp(1, 60);
    StdDuration::from_secs(secs)
}

/// Resolve the fallback model. `None` when disabled or identical to primary.
fn fallback_model(primary: &str, configured: Option<&str>) -> Option<String> {
    let fallback = configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_FALLBACK_MODEL);
    if matches!(
        fallback.to_ascii_lowercase().as_str(),
        "none" | "off" | "disabled"
    ) || fallback == primary
    {
        None
    } else {
        Some(fallback.to_string())
    }
}

/// Shared OpenCode Go chat-completion call used by both the veto-only review and
/// the AI decision engine. Returns `(assistant_content, model_used)`; never the
/// key. On HTTP 429 the primary model is retried with a short backoff, then the
/// fallback model is tried so an exhausted primary quota does not take AI
/// Decision / Entry Check down.
pub(crate) async fn post_ai_chat_completion(
    settings: &ReviewSettings,
    system_prompt: &str,
    prompt: &str,
    session_id: &str,
    temperature: f64,
    log_label: &str,
) -> Option<(String, String)> {
    let url = format!(
        "{}/chat/completions",
        settings.api_base.trim_end_matches('/')
    );

    let client = Client::builder()
        .timeout(StdDuration::from_secs(REVIEW_TIMEOUT_SECS))
        .build()
        .unwrap_or_else(|_| Client::new());

    let mut models = vec![settings.model.clone()];
    if let Some(fallback) = fallback_model(
        &settings.model,
        std::env::var("AI_SIGNAL_REVIEW_FALLBACK_MODEL")
            .ok()
            .as_deref(),
    ) {
        models.push(fallback);
    }

    for (model_index, model) in models.iter().enumerate() {
        let payload = json!({
            "model": model,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": prompt }
            ],
            "response_format": { "type": "json_object" },
            "temperature": temperature,
            "max_tokens": 800
        });

        for attempt in 0..=AI_MAX_RATE_LIMIT_RETRIES {
            let request = client
                .post(&url)
                .header("Authorization", format!("Bearer {}", settings.api_key))
                .header("Content-Type", "application/json")
                .header("User-Agent", OPENCODE_GO_USER_AGENT)
                .header("x-opencode-session", session_id);

            let response = match request.json(&payload).send().await {
                Ok(response) => response,
                Err(err) => {
                    warn!(
                        "⚠️ [{}] Không kết nối được OpenCode Go ({}).",
                        log_label,
                        err.without_url()
                    );
                    if attempt < AI_MAX_RATE_LIMIT_RETRIES {
                        let delay = retry_after_delay(None, attempt);
                        warn!(
                            "⏳ [{}] Lỗi mạng AI — thử lại sau {}s.",
                            log_label,
                            delay.as_secs()
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    break;
                }
            };

            let status = response.status();
            if status.is_success() {
                let body = match response.json::<Value>().await {
                    Ok(body) => body,
                    Err(err) => {
                        warn!("⚠️ [{}] Response JSON lỗi: {}", log_label, err);
                        return None;
                    }
                };

                let Some(content) = body["choices"][0]["message"]["content"].as_str() else {
                    warn!(
                        "⚠️ [{}] Response thiếu choices[0].message.content.",
                        log_label
                    );
                    return None;
                };

                return Some((content.to_string(), model.clone()));
            }

            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let body = response.text().await.unwrap_or_default();
            let body_snippet: String = body.chars().take(300).collect();
            warn!(
                "⚠️ [{}] OpenCode Go trả HTTP {} (model {}, attempt {}/{}): {}",
                log_label,
                status,
                model,
                attempt + 1,
                AI_MAX_RATE_LIMIT_RETRIES + 1,
                body_snippet
            );

            // 429 and 5xx are retryable provider failures. Other 4xx responses
            // (bad key, unknown model, bad request) are configuration errors:
            // retrying or switching model will not help.
            let retryable = status.as_u16() == 429 || status.is_server_error();
            if retryable && attempt < AI_MAX_RATE_LIMIT_RETRIES {
                let delay = retry_after_delay(retry_after.as_deref(), attempt);
                warn!(
                    "⏳ [{}] AI provider tạm thời không khả dụng — thử lại sau {}s.",
                    log_label,
                    delay.as_secs()
                );
                tokio::time::sleep(delay).await;
                continue;
            }

            if retryable {
                break;
            }

            return None;
        }

        if model_index + 1 < models.len() {
            warn!(
                "🔁 [{}] {} không khả dụng — chuyển sang model dự phòng {}.",
                log_label,
                model,
                models[model_index + 1]
            );
        }
    }

    None
}

/// Gọi OpenCode Go để review một tín hiệu thật.
///
/// Trả None khi AI review tắt, thiếu `OPENCODE_GO_API_KEY`, lỗi mạng/timeout,
/// HTTP lỗi hoặc JSON không hợp lệ. Caller quyết định fail-open/fail-closed.
pub async fn review_signal(
    candidate: &Signal,
    context: Option<&MarketContext>,
    macro_flow: Option<&MacroFlowSnapshot>,
    config: &BotConfig,
    events: &[EconomicEvent],
) -> Option<AiSignalReview> {
    if !config.ai_signal_review_enabled {
        return None;
    }

    let settings = resolve_review_settings(
        &std::env::var("OPENCODE_GO_API_KEY").unwrap_or_default(),
        &std::env::var("OPENCODE_GO_BASE_URL").unwrap_or_default(),
        &std::env::var("AI_SIGNAL_REVIEW_MODEL").unwrap_or_default(),
    )?;

    let now = Utc::now();
    let prompt = build_review_prompt(candidate, context, macro_flow, events, now, config);
    let (content, model_used) = post_ai_chat_completion(
        &settings,
        "You are the independent Chief Risk Officer for an XAU/USD signal bot. You can only approve, veto (STANDBY) or contradict a candidate. Return pure valid JSON only, with no markdown wrapping.",
        &prompt,
        &review_session_id(now),
        0.2,
        "AI Risk Officer",
    )
    .await?;

    let mut review = parse_review_content(&content, "opencode_go", &model_used);
    if let Some(review) = review.as_mut() {
        apply_candidate_rsi_fallback(review, candidate);
        apply_macro_flow_fallback(review, candidate, macro_flow);
    }
    match review.as_ref() {
        Some(review) => info!(
            "🤖 [AI Risk Officer] verdict={} confidence={:.2} model={} macro_alignment={}",
            review.action,
            review.confidence_score,
            review.model,
            review.macro_flow_alignment.as_deref().unwrap_or("n/a")
        ),
        None => warn!("⚠️ [AI Risk Officer] Phản hồi AI không hợp lệ — bỏ qua review."),
    }
    review
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macro_flow::{CotSnapshot, MacroFlowScorecard, MacroMetric};
    use crate::models::{EntryType, SignalStatus, SignalType, Timeframe};
    use chrono::TimeZone;

    #[test]
    fn truncate_sentences_stops_at_a_sentence_boundary() {
        let text = "Câu một ngắn. Câu hai dài hơn nhiều và sẽ bị cắt.";
        let out = truncate_sentences(text, 20);
        assert!(out.starts_with("Câu một ngắn."));
        assert!(out.ends_with('…'));
        assert!(!out.contains("Câu hai"));
    }

    #[test]
    fn retry_after_delay_uses_header_and_falls_back() {
        assert_eq!(retry_after_delay(Some("7"), 0), StdDuration::from_secs(7));
        assert_eq!(retry_after_delay(None, 0), StdDuration::from_secs(1));
        assert_eq!(retry_after_delay(None, 1), StdDuration::from_secs(3));
        assert_eq!(retry_after_delay(Some("0"), 0), StdDuration::from_secs(1));
        assert_eq!(
            retry_after_delay(Some("999"), 0),
            StdDuration::from_secs(60)
        );
    }

    #[test]
    fn fallback_model_skips_same_and_disabled() {
        assert_eq!(
            fallback_model("gemini-4-argon", None).as_deref(),
            Some(DEFAULT_FALLBACK_MODEL)
        );
        assert_eq!(
            fallback_model("gemini-4-argon", Some(" deepseek-v4.1-flash ")).as_deref(),
            Some("deepseek-v4.1-flash")
        );
        assert!(fallback_model("deepseek-v4.1-flash", Some("deepseek-v4.1-flash")).is_none());
        assert!(fallback_model("gemini-4-argon", Some("off")).is_none());
        assert!(fallback_model("gemini-4-argon", Some("disabled")).is_none());
        assert_eq!(
            fallback_model("gemini-4-argon", Some("")).as_deref(),
            Some(DEFAULT_FALLBACK_MODEL)
        );
    }

    fn sample_signal() -> Signal {
        Signal {
            id: "SIG-AI-REVIEW".to_string(),
            symbol: "XAU/USD".to_string(),
            signal_type: SignalType::Buy,
            timeframe: Timeframe::M15,
            entry_price: 2684.50,
            stop_loss: 2674.00,
            take_profit_1: 2705.50,
            take_profit_2: 2716.00,
            risk_points: 10.50,
            reward_points_tp1: 21.00,
            reward_points_tp2: 31.50,
            risk_reward_ratio: 2.0,
            volume_surge_ratio: 1.85,
            recommended_lot_size: 0.09,
            risk_amount_usd: 94.50,
            potential_profit_tp1_usd: 189.00,
            potential_profit_tp2_usd: 283.50,
            price_action_notes: "Bullish Pinbar tại hỗ trợ".to_string(),
            volume_analysis_notes: "Volume 1.85x MA20".to_string(),
            full_rationale: "R:R 1:2.0".to_string(),
            status: SignalStatus::Active,
            created_at: Utc::now(),
            telegram_message_id: None,
            dedup_key: "XAU/USD_M15_1".to_string(),
            candle_timestamp: 1,
            tp1_hit_candle_timestamp: None,
            is_simulated: false,
            ledger_key: String::new(),
            entry_reason: String::new(),
            sl_reason: String::new(),
            confluence_score: 90,
            outcome_at: None,
            invalidation_price: None,
            exit_price: None,
            entry_type: EntryType::Market,
            candle_close_price: 2684.50,
            live_market_price: Some(2684.80),
            retest_limit_price: None,
            data_source: "BINANCE_PAXG".to_string(),
            is_entry_filled: true,
            ai_verdict: None,
            ai_confidence: None,
            ai_reason: None,
            delta_ratio: None,
            cvd: None,
            delta: None,
            rsi_value: None,
            rsi_state: None,
            rsi_divergence: None,
            macro_flow_alignment: None,
            macro_flow_note: None,
            cancel_reason: None,
            management_note: None,
        }
    }

    fn review(action: &str, confidence: f64) -> AiSignalReview {
        AiSignalReview {
            action: action.to_string(),
            confidence_score: confidence,
            entry_zone: None,
            dynamic_sl: None,
            tp: None,
            macro_trend_h1_h4: None,
            rsi_value: None,
            rsi_state: None,
            rsi_divergence: None,
            execution_rule: None,
            macro_flow_alignment: None,
            macro_flow_note: None,
            reason: "structure agrees".to_string(),
            provider: "opencode_go".to_string(),
            model: DEFAULT_REVIEW_MODEL.to_string(),
        }
    }

    fn macro_metric(key: &str, value: f64, change_5d: f64, change_5d_pct: f64) -> MacroMetric {
        MacroMetric {
            key: key.to_string(),
            label: key.to_string(),
            value: Some(value),
            unit: "%".to_string(),
            change_1d: None,
            change_5d: Some(change_5d),
            change_5d_pct: Some(change_5d_pct),
            volume_ratio_20d: None,
            date: Some("2026-11-11".to_string()),
            source: "TEST".to_string(),
            note: String::new(),
        }
    }

    fn macro_snapshot() -> MacroFlowSnapshot {
        MacroFlowSnapshot {
            updated_at: "2026-11-12T00:00:00Z".to_string(),
            fred_ok: true,
            yahoo_ok: true,
            cot_ok: true,
            metrics: vec![
                macro_metric("real_yield_10y", 2.66, 0.04, 1.53),
                macro_metric("dxy", 103.0, 1.45, 1.43),
                macro_metric("gold", 3980.0, -133.8, -3.25),
            ],
            cot: Some(CotSnapshot {
                report_date: "2026-11-03".to_string(),
                open_interest: 399_169.0,
                noncommercial_long: 220_530.0,
                noncommercial_short: 40_982.0,
                noncommercial_net: 179_548.0,
                noncommercial_net_change: -6_903.0,
                net_pct_oi: 44.9806,
                open_interest_change: 2_359.0,
            }),
            scorecard: MacroFlowScorecard {
                macro_bias: "BEARISH".to_string(),
                confidence: 95,
                score: -4,
                direction: "DOWN".to_string(),
                driver: "real yield ↑, DXY ↑".to_string(),
                flow_quality: "CONFIRMING".to_string(),
                risk_regime: "NEUTRAL".to_string(),
                rate_regime: "TIGHTENING".to_string(),
                usd_regime: "STRONG".to_string(),
                vol_regime: "NORMAL".to_string(),
                notes: Vec::new(),
            },
            warnings: Vec::new(),
            sources: Vec::new(),
        }
    }

    #[test]
    fn parses_valid_json_and_clamps_confidence() {
        let content = r#"{
            "action": "buy",
            "confidence_score": 1.4,
            "entry_zone": " 2680-2685 ",
            "dynamic_sl": 2672.5,
            "tp": null,
            "macro_trend_h1_h4": "H4 bullish",
            "reason": "  D1/H4 cùng hướng tăng.  "
        }"#;

        let parsed = parse_review_content(content, "opencode_go", DEFAULT_REVIEW_MODEL)
            .expect("valid review JSON");

        assert_eq!(parsed.action, "BUY");
        assert_eq!(parsed.confidence_score, 1.0);
        assert_eq!(parsed.entry_zone.as_deref(), Some("2680-2685"));
        assert_eq!(parsed.dynamic_sl, Some(2672.5));
        assert_eq!(parsed.tp, None);
        assert_eq!(parsed.macro_trend_h1_h4.as_deref(), Some("H4 bullish"));
        assert_eq!(parsed.rsi_value, None);
        assert_eq!(parsed.rsi_state, None);
        assert_eq!(parsed.rsi_divergence, None);
        assert_eq!(parsed.reason, "D1/H4 cùng hướng tăng.");
        assert_eq!(parsed.provider, "opencode_go");
        assert_eq!(parsed.model, DEFAULT_REVIEW_MODEL);
    }

    #[test]
    fn parses_nested_and_flat_rsi_fields() {
        let nested = r#"{
            "action": "SELL",
            "confidence_score": 0.82,
            "rsi_indicator_m15": {"value": 76.4, "status": "overbought", "divergence": "bearish"},
            "execution_rule": "Wait for M15 close below 2650",
            "reason": "Supply confluence + RSI overbought"
        }"#;
        let parsed =
            parse_review_content(nested, "opencode_go", "test-model").expect("nested RSI JSON");
        assert_eq!(parsed.rsi_value, Some(76.4));
        assert_eq!(parsed.rsi_state.as_deref(), Some("Overbought"));
        assert_eq!(parsed.rsi_divergence.as_deref(), Some("Bearish"));
        assert_eq!(
            parsed.execution_rule.as_deref(),
            Some("Wait for M15 close below 2650")
        );

        let flat = r#"{
            "action": "BUY",
            "confidence_score": 0.9,
            "rsi_value": 28.2,
            "rsi_state": "oversold",
            "rsi_divergence": "bullish",
            "reason": "Demand + RSI oversold"
        }"#;
        let parsed =
            parse_review_content(flat, "opencode_go", "test-model").expect("flat RSI JSON");
        assert_eq!(parsed.rsi_value, Some(28.2));
        assert_eq!(parsed.rsi_state.as_deref(), Some("Oversold"));
        assert_eq!(parsed.rsi_divergence.as_deref(), Some("Bullish"));
    }

    #[test]
    fn malformed_rsi_object_does_not_crash_or_block_parsing() {
        for content in [
            r#"{"action":"BUY","confidence_score":0.8,"rsi_indicator_m15":"not-an-object","reason":"ok"}"#,
            r#"{"action":"BUY","confidence_score":0.8,"rsi_indicator_m15":{"value":"high","status":42},"reason":"ok"}"#,
            r#"{"action":"BUY","confidence_score":0.8,"rsi_indicator_m15":null,"reason":"ok"}"#,
        ] {
            let parsed = parse_review_content(content, "opencode_go", "test-model")
                .expect("valid review despite malformed RSI");
            assert_eq!(parsed.rsi_value, None);
            assert_eq!(parsed.rsi_state, None);
            assert_eq!(parsed.rsi_divergence, None);
        }
    }

    #[test]
    fn rsi_falls_back_to_candidate_fields_when_ai_omits_them() {
        let mut candidate = sample_signal();
        candidate.rsi_value = Some(64.2);
        candidate.rsi_state = Some("Neutral".to_string());
        candidate.rsi_divergence = Some("Bullish".to_string());

        let content = r#"{"action":"BUY","confidence_score":0.8,"reason":"structure agrees"}"#;
        let mut parsed =
            parse_review_content(content, "opencode_go", "test-model").expect("review without RSI");
        apply_candidate_rsi_fallback(&mut parsed, &candidate);

        assert_eq!(parsed.rsi_value, Some(64.2));
        assert_eq!(parsed.rsi_state.as_deref(), Some("Neutral"));
        assert_eq!(parsed.rsi_divergence.as_deref(), Some("Bullish"));

        // AI-provided RSI wins over the candidate fallback.
        let mut provided = parse_review_content(
            r#"{"action":"BUY","confidence_score":0.8,"rsi_value":71.5,"reason":"ok"}"#,
            "opencode_go",
            "test-model",
        )
        .expect("review with RSI");
        apply_candidate_rsi_fallback(&mut provided, &candidate);
        assert_eq!(provided.rsi_value, Some(71.5));
        assert_eq!(provided.rsi_state.as_deref(), Some("Neutral"));
    }

    #[test]
    fn parses_markdown_fenced_json_and_standby() {
        let content = "```json\n{\"action\":\"standby\",\"confidence_score\":0.6,\"reason\":\"red news\"}\n```";
        let parsed =
            parse_review_content(content, "opencode_go", "test-model").expect("fenced review JSON");
        assert_eq!(parsed.action, "STANDBY");
        assert_eq!(parsed.confidence_score, 0.6);
    }

    #[test]
    fn rejects_malformed_or_incomplete_reviews() {
        for content in [
            "not json",
            "{\"action\":\"HOLD\",\"confidence_score\":0.9,\"reason\":\"x\"}",
            "{\"action\":\"BUY\",\"confidence_score\":0.9,\"reason\":\"  \"}",
            "{\"action\":\"BUY\",\"reason\":\"missing confidence\"}",
            "{\"confidence_score\":0.9,\"reason\":\"missing action\"}",
            "{\"action\":\"BUY\",\"confidence_score\":\"high\",\"reason\":\"bad type\"}",
        ] {
            assert!(
                parse_review_content(content, "opencode_go", "test-model").is_none(),
                "expected None for {content}"
            );
        }
    }

    #[test]
    fn blocking_rules_cover_standby_opposite_and_low_confidence() {
        let candidate = sample_signal();

        let (blocked, reason) = review_blocks_signal(&candidate, &review("STANDBY", 0.99), 0.75);
        assert!(blocked);
        assert!(reason.contains("STANDBY"));

        let (blocked, reason) = review_blocks_signal(&candidate, &review("SELL", 0.95), 0.75);
        assert!(blocked);
        assert!(reason.contains("phản đối"));

        let (blocked, reason) = review_blocks_signal(&candidate, &review("BUY", 0.60), 0.75);
        assert!(blocked);
        assert!(reason.contains("thấp hơn ngưỡng"));

        let (blocked, reason) = review_blocks_signal(&candidate, &review("BUY", 0.80), 0.75);
        assert!(!blocked);
        assert!(reason.contains("đồng ý"));
    }

    #[test]
    fn blocking_matches_case_insensitively_and_clamps_threshold() {
        let candidate = sample_signal();
        let (blocked, _) = review_blocks_signal(&candidate, &review("buy", 0.90), 0.75);
        assert!(!blocked);

        let (blocked, _) = review_blocks_signal(&candidate, &review("BUY", 0.55), 0.1);
        assert!(!blocked, "threshold must clamp to 0.5, allowing 0.55");
    }

    #[test]
    fn blocking_rejects_non_finite_confidence() {
        let candidate = sample_signal();
        let (blocked, reason) = review_blocks_signal(&candidate, &review("BUY", f64::NAN), 0.75);
        assert!(blocked);
        assert!(reason.contains("không hợp lệ"));
    }

    #[test]
    fn prompt_contains_market_context_candidate_and_events() {
        let now = Utc
            .with_ymd_and_hms(2026, 11, 10, 14, 30, 0)
            .single()
            .expect("valid timestamp");
        let events = vec![EconomicEvent {
            id: "EVT-CPI".to_string(),
            title: "US Core CPI m/m".to_string(),
            currency: "USD".to_string(),
            impact: ImpactLevel::High,
            scheduled_time: now + Duration::hours(3),
            forecast: Some("0.3%".to_string()),
            previous: Some("0.2%".to_string()),
            actual: None,
        }];

        let prompt = build_review_prompt(
            &sample_signal(),
            None,
            None,
            &events,
            now,
            &BotConfig::default(),
        );

        assert!(prompt.contains("side=BUY"));
        assert!(prompt.contains("Upcoming High-Impact USD events: US Core CPI m/m"));
        assert!(prompt.contains("IN live session 08:00-05:00 VN"));
        assert!(prompt.contains("\"action\":\"BUY\"|"));
        assert!(prompt.contains("VETO-ONLY"));
    }

    #[test]
    fn prompt_contains_rsi_context_and_three_layer_rules() {
        let now = Utc
            .with_ymd_and_hms(2026, 11, 10, 14, 30, 0)
            .single()
            .expect("valid timestamp");
        let mut candidate = sample_signal();
        candidate.rsi_value = Some(76.4);
        candidate.rsi_state = Some("Overbought".to_string());
        candidate.rsi_divergence = Some("Bearish".to_string());

        let prompt = build_review_prompt(&candidate, None, None, &[], now, &BotConfig::default());

        assert!(prompt.contains("RSI context (Wilder, closed candles):"));
        assert!(prompt.contains("rsi_m15: value=76.4 state=Overbought divergence=Bearish"));
        assert!(prompt.contains("rsi_h1: n/a"));
        assert!(prompt.contains("rsi_h4: n/a"));
        assert!(prompt.contains("rsi_d1: n/a"));
        assert!(prompt.contains("SELL setup requires H4/H1 supply confluence"));
        assert!(prompt.contains("BUY is the mirror"));
        assert!(prompt.contains("Volume confirmation: absorption"));
        assert!(prompt.contains("prefer STANDBY"));
        assert!(prompt.contains("\"rsi_indicator_m15\""));
        assert!(prompt.contains("\"execution_rule\""));
    }

    #[test]
    fn prompt_prefers_context_rsi_over_candidate_fields() {
        use crate::rsi::RsiDivergence;

        let now = Utc
            .with_ymd_and_hms(2026, 11, 10, 14, 30, 0)
            .single()
            .expect("valid timestamp");
        let mut candidate = sample_signal();
        candidate.rsi_value = Some(40.0);
        candidate.rsi_state = Some("Neutral".to_string());
        candidate.rsi_divergence = Some("None".to_string());

        let mut context = crate::market_context::build_market_context(&[], &[], &[], "TEST", None);
        context.rsi_m15 = Some(RsiSnapshot {
            value: Some(81.2),
            state: "Overbought".to_string(),
            divergence: RsiDivergence::Bearish,
            divergence_detail: None,
        });

        let prompt = build_review_prompt(
            &candidate,
            Some(&context),
            None,
            &[],
            now,
            &BotConfig::default(),
        );
        assert!(prompt.contains("rsi_m15: value=81.2 state=Overbought divergence=Bearish"));
        assert!(!prompt.contains("rsi_m15: value=40.0"));
    }

    #[test]
    fn prompt_contains_macro_flow_block_and_alignment() {
        let now = Utc
            .with_ymd_and_hms(2026, 11, 10, 14, 30, 0)
            .single()
            .expect("valid timestamp");
        let snapshot = macro_snapshot();

        let prompt = build_review_prompt(
            &sample_signal(),
            None,
            Some(&snapshot),
            &[],
            now,
            &BotConfig::default(),
        );

        assert!(prompt.contains("Macro & Flow (read-only):"));
        assert!(prompt.contains("bias=BEARISH score=-4 confidence=95 flow=CONFIRMING"));
        assert!(prompt.contains(
            "real_yield_10y=2.66 (5d +0.04) DXY=103.0 (5d +1.43%) gold=3980 (5d -3.25%)"
        ));
        assert!(prompt.contains("COT net=179548 (weekly change -6903, 44.98% OI)"));
        assert!(prompt.contains(
            "risk_regime=NEUTRAL rate_regime=TIGHTENING usd_regime=STRONG vol_regime=NORMAL"
        ));
        assert!(prompt.contains("alignment_with_candidate=COUNTER"));
        assert!(prompt.contains("Macro & Flow rules (context only, never a hard rule):"));
        assert!(prompt.contains("\"macro_flow_alignment\""));
        assert!(prompt.contains("\"macro_flow_note\""));
    }

    #[test]
    fn prompt_marks_macro_flow_unavailable_without_snapshot() {
        let now = Utc
            .with_ymd_and_hms(2026, 11, 10, 14, 30, 0)
            .single()
            .expect("valid timestamp");

        let prompt = build_review_prompt(
            &sample_signal(),
            None,
            None,
            &[],
            now,
            &BotConfig::default(),
        );
        assert!(prompt.contains("Macro & Flow (read-only):"));
        assert!(prompt.contains("macro_flow: unavailable"));
        assert!(!prompt.contains("bias=BEARISH"));
    }

    #[test]
    fn parses_and_normalizes_macro_flow_fields() {
        let content = r#"{
            "action": "BUY",
            "confidence_score": 0.8,
            "macro_flow_alignment": " counter ",
            "macro_flow_note": "  Macro ngược hướng, chỉ tham khảo.  ",
            "reason": "structure agrees"
        }"#;
        let parsed =
            parse_review_content(content, "opencode_go", "test-model").expect("macro review JSON");
        assert_eq!(parsed.macro_flow_alignment.as_deref(), Some("COUNTER"));
        assert_eq!(
            parsed.macro_flow_note.as_deref(),
            Some("Macro ngược hướng, chỉ tham khảo.")
        );

        let invalid = r#"{
            "action": "BUY",
            "confidence_score": 0.8,
            "macro_flow_alignment": "sideways",
            "reason": "structure agrees"
        }"#;
        let parsed =
            parse_review_content(invalid, "opencode_go", "test-model").expect("valid review");
        assert_eq!(parsed.macro_flow_alignment, None);
    }

    #[test]
    fn macro_flow_falls_back_to_snapshot_when_ai_omits_it() {
        let candidate = sample_signal();
        let snapshot = macro_snapshot();
        let content = r#"{"action":"BUY","confidence_score":0.8,"reason":"structure agrees"}"#;
        let mut parsed = parse_review_content(content, "opencode_go", "test-model")
            .expect("review without macro");
        apply_macro_flow_fallback(&mut parsed, &candidate, Some(&snapshot));

        assert_eq!(parsed.macro_flow_alignment.as_deref(), Some("COUNTER"));
        assert!(parsed
            .macro_flow_note
            .as_deref()
            .unwrap_or_default()
            .contains("BUY ngược bối cảnh vĩ mô"));

        // AI-provided alignment wins over the deterministic fallback.
        let mut provided = parse_review_content(
            r#"{"action":"BUY","confidence_score":0.8,"macro_flow_alignment":"MIXED","macro_flow_note":"AI note","reason":"ok"}"#,
            "opencode_go",
            "test-model",
        )
        .expect("review with macro");
        apply_macro_flow_fallback(&mut provided, &candidate, Some(&snapshot));
        assert_eq!(provided.macro_flow_alignment.as_deref(), Some("MIXED"));
        assert_eq!(provided.macro_flow_note.as_deref(), Some("AI note"));

        // Without a snapshot the fallback is UNKNOWN, not a block.
        let mut no_snapshot = parse_review_content(
            r#"{"action":"BUY","confidence_score":0.8,"reason":"ok"}"#,
            "opencode_go",
            "test-model",
        )
        .expect("review without macro");
        apply_macro_flow_fallback(&mut no_snapshot, &candidate, None);
        assert_eq!(no_snapshot.macro_flow_alignment.as_deref(), Some("UNKNOWN"));
    }

    #[test]
    fn session_id_uses_utc_date() {
        let now = Utc
            .with_ymd_and_hms(2026, 11, 10, 23, 30, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(review_session_id(now), "xauusd-review-2026-11-10");
    }

    #[test]
    fn review_settings_use_defaults_and_require_key() {
        assert!(resolve_review_settings("", "", "").is_none());
        assert!(resolve_review_settings("   ", "x", "y").is_none());

        let settings = resolve_review_settings(" key ", "", "").expect("settings");
        assert_eq!(settings.api_key, "key");
        assert_eq!(settings.api_base, OPENCODE_GO_API_BASE);
        assert_eq!(settings.model, DEFAULT_REVIEW_MODEL);

        let custom = resolve_review_settings("key", " https://example.test/v1 ", " glm-5.3-flash ")
            .expect("custom settings");
        assert_eq!(custom.api_base, "https://example.test/v1");
        assert_eq!(custom.model, "glm-5.3-flash");
    }

    #[tokio::test]
    async fn review_signal_returns_none_when_disabled_without_network() {
        let candidate = sample_signal();
        let config = BotConfig {
            ai_signal_review_enabled: false,
            ..BotConfig::default()
        };

        let result = review_signal(&candidate, None, None, &config, &[]).await;
        assert!(result.is_none());
    }
}
