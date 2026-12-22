//! On-demand AI entry check.
//!
//! This is a manual, read-only "what would the AI do right now?" view. It builds
//! the same brief as Scanner Start, asks the AI for a BUY/SELL/STANDBY decision,
//! and derives a reference entry plan from the deterministic candidate or a
//! scenario. It never inserts/persists a signal, never sends Telegram, never
//! consumes the Sniper quota and never places a trade. The AI never invents or
//! changes live SL/TP: plan levels always come from the candidate/scenario.

use super::{current_live_view, current_scenarios, AppState};
use crate::ai_decision::{
    ai_decision_enabled, relaxed_candidate_config, review_market_decision, AiDecision,
};
use crate::analyzer::GoldMarketAnalyzer;
use crate::macro_flow::align_signal_with_macro_flow;
use crate::market_panorama::{build_market_panorama, MarketPanorama};
use crate::market_strategist::StrategistView;
use crate::models::{BotConfig, Signal, SignalType};
use crate::rsi::rsi_snapshot;
use crate::scenario_signal::{best_early_entry_scenario, signal_from_scenario};
use crate::scenarios::{
    is_reference_only_scenario, scenario_triggered, Scenario, ScenarioResponse,
};
use crate::storage::PersistentStore;
use crate::volume_delta::compute_delta;
use crate::zone_plan;
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::warn;

pub(crate) const AI_DECISION_DISABLED_MESSAGE: &str = "AI Decision Mode đang tắt.";
pub(crate) const AI_DECISION_UNAVAILABLE_MESSAGE: &str =
    "AI tạm thời không phản hồi (có thể bị giới hạn tần suất). Thử lại sau 1–2 phút.";
pub(crate) const STANDBY_PLAN_NOTE: &str = "AI STANDBY — kế hoạch tham khảo, chưa phải entry";
pub(crate) const MARKET_CLOSED_MESSAGE: &str =
    "Thị trường vàng đóng cửa cuối tuần — không có entry check. Weekend brief 08:00.";

/// Zone-advisory reference plan derived from a deterministic candidate or
/// scenario. Levels use the fixed zone profile (SL 20, TP1 20, TP2 40–50), not
/// the structural stop. It is display-only; it is never inserted as a trade
/// signal and carries no lot, account % or risk budget.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryPlan {
    /// BUY | SELL
    pub side: String,
    /// CANDIDATE | PRIMARY | ALTERNATE | WATCHLIST
    pub source: String,
    pub entry: f64,
    pub stop_loss: f64,
    pub take_profit_1: f64,
    pub take_profit_2: f64,
    /// TP2 reward / 20-point SL (2.0–2.5), not the structural R:R.
    pub risk_reward: f64,
    /// True when the source levels are ordered. Never an account-risk verdict.
    pub valid: bool,
    /// Scenario confidence / candidate confluence (0..=100), when known.
    pub readiness: Option<u8>,
    /// True when the plan comes from a scenario that cleared the early-entry
    /// threshold before its M15 trigger confirmed. Entry remains the trigger.
    pub early_entry: bool,
    /// False for a deterministic reference plan; true for the fallback advisory
    /// plan shown when the PRIMARY is invalid. Never a trade signal.
    #[serde(default)]
    pub advisory: bool,
    pub note: String,
}

/// Full on-demand AI entry check result. Read-only and never a trade signal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryCheckResult {
    pub decision: AiDecision,
    pub live_view: Value,
    pub scenarios: ScenarioResponse,
    pub entry_plan: Option<EntryPlan>,
    pub generated_at: String,
    /// Cached H1 AI Market Strategist view (advisory; never an entry/signal).
    #[serde(default)]
    pub market_strategist: Option<StrategistView>,
    /// Deterministic market panorama: volatility, structure, zones, scenarios,
    /// news. Present even when AI is disabled/unavailable.
    #[serde(default)]
    pub panorama: Option<MarketPanorama>,
    /// Read-only conflict/advisory lines for this manual view. They never
    /// change levels, scoring, signals or Telegram trade alerts.
    #[serde(default)]
    pub conflicts: Vec<String>,
}

fn action_signal_type(action: &str) -> Option<SignalType> {
    match action.trim().to_uppercase().as_str() {
        "BUY" => Some(SignalType::Buy),
        "SELL" => Some(SignalType::Sell),
        _ => None,
    }
}

fn scenario_signal_type(bias: &str) -> Option<SignalType> {
    match bias.trim().to_uppercase().as_str() {
        "BULLISH" => Some(SignalType::Buy),
        "BEARISH" => Some(SignalType::Sell),
        _ => None,
    }
}

fn bias_matches_action(bias: &str, action: &str) -> bool {
    match action_signal_type(action) {
        Some(side) => scenario_signal_type(bias) == Some(side),
        None => false,
    }
}

fn levels_ordered(
    side: SignalType,
    entry: f64,
    stop_loss: f64,
    take_profit_1: f64,
    take_profit_2: f64,
) -> bool {
    if !entry.is_finite()
        || entry <= 0.0
        || !stop_loss.is_finite()
        || stop_loss <= 0.0
        || !take_profit_1.is_finite()
        || take_profit_1 <= 0.0
        || !take_profit_2.is_finite()
        || take_profit_2 <= 0.0
    {
        return false;
    }

    match side {
        SignalType::Buy => {
            stop_loss < entry && entry < take_profit_1 && take_profit_1 < take_profit_2
        }
        SignalType::Sell => {
            stop_loss > entry && entry > take_profit_1 && take_profit_1 > take_profit_2
        }
    }
}

fn candidate_levels_ordered(candidate: &Signal) -> bool {
    levels_ordered(
        candidate.signal_type,
        candidate.entry_price,
        candidate.stop_loss,
        candidate.take_profit_1,
        candidate.take_profit_2,
    )
}

/// A scenario with no structural SL/TP is still a valid entry zone; only a
/// fully specified but reversed set of levels is flagged as not ordered.
fn scenario_levels_ordered(scenario: &Scenario) -> bool {
    let Some(side) = scenario_signal_type(&scenario.bias) else {
        return true;
    };
    let Some(entry) = scenario
        .entry
        .filter(|value| value.is_finite() && *value > 0.0)
    else {
        return true;
    };
    let Some(stop_loss) = scenario.stop_loss else {
        return true;
    };
    let Some(take_profit_1) = scenario.take_profit_1 else {
        return true;
    };
    let Some(take_profit_2) = scenario.take_profit_2 else {
        return true;
    };

    levels_ordered(side, entry, stop_loss, take_profit_1, take_profit_2)
}

/// Build the zone-advisory reference plan. Levels are the fixed zone profile;
/// the underlying source only contributes the entry and the structural TP2
/// distance. Account risk, lot size and margin are deliberately not evaluated.
fn build_entry_plan(
    side: SignalType,
    source: &str,
    entry: f64,
    scenario_tp2: Option<f64>,
    note: String,
    source_valid: bool,
) -> EntryPlan {
    let (stop_loss, take_profit_1, take_profit_2, tp2_points) =
        zone_plan::levels(entry, side.as_str(), scenario_tp2);
    let risk_reward = tp2_points / zone_plan::SL_POINTS;
    let mut plan = EntryPlan {
        side: side.as_str().to_string(),
        source: source.trim().to_uppercase(),
        entry,
        stop_loss,
        take_profit_1,
        take_profit_2,
        risk_reward,
        valid: source_valid && entry.is_finite() && entry > 0.0,
        readiness: None,
        early_entry: false,
        advisory: false,
        note,
    };
    if !plan.valid {
        let reason = if entry.is_finite() && entry > 0.0 {
            format!(
                "nguồn không hợp lệ: {} levels phải đúng thứ tự; zone plan vẫn là tham khảo",
                side.as_str()
            )
        } else {
            "entry không hợp lệ".to_string()
        };
        plan.note = if plan.note.trim().is_empty() {
            format!("Không hợp lệ: {reason}")
        } else {
            format!("{} — không hợp lệ: {reason}", plan.note)
        };
    }
    plan
}

fn plan_from_candidate(candidate: &Signal) -> EntryPlan {
    let side = candidate.signal_type;
    let mut plan = build_entry_plan(
        side,
        "CANDIDATE",
        candidate.entry_price,
        Some(candidate.take_profit_2),
        if candidate.dedup_key.contains("_SCENARIO_") {
            format!(
                "Kế hoạch tham khảo từ scenario {} — entry tại trigger, chờ xác nhận.",
                side.as_str()
            )
        } else {
            format!(
                "Kế hoạch tham khảo từ candidate {} (relaxed filters).",
                side.as_str()
            )
        },
        candidate_levels_ordered(candidate),
    );
    plan.readiness = Some(candidate.confluence_score);
    plan.early_entry = !candidate.is_entry_filled
        && !matches!(candidate.entry_type, crate::models::EntryType::Market);
    plan
}

fn plan_from_scenario(scenario: &Scenario, config: &BotConfig, note: String) -> Option<EntryPlan> {
    if is_reference_only_scenario(&scenario.id) {
        return None;
    }
    let side = scenario_signal_type(&scenario.bias)?;
    let entry = scenario
        .entry
        .filter(|value| value.is_finite() && *value > 0.0)?;
    let source = if scenario.role.trim().is_empty() {
        "PRIMARY".to_string()
    } else {
        scenario.role.trim().to_uppercase()
    };
    let mut plan = build_entry_plan(
        side,
        &source,
        entry,
        scenario.take_profit_2,
        note,
        scenario_levels_ordered(scenario),
    );
    plan.readiness = Some(scenario.confidence);
    plan.early_entry = scenario.confidence >= config.early_entry_min_confidence;
    Some(plan)
}

fn candidate_is_reference_only(candidate: &Signal) -> bool {
    crate::scenarios::REFERENCE_ONLY_SCENARIO_IDS
        .iter()
        .any(|id| candidate.dedup_key.contains(&format!("SCENARIO_{id}")))
}

/// Pure plan selection shared by `run_entry_check` and the unit tests.
///
/// - AI BUY/SELL + matching candidate side => CANDIDATE plan.
/// - otherwise the AI-selected PRIMARY/ALTERNATE/WATCHLIST scenario, only when
///   its bias matches the AI direction.
/// - AI STANDBY => PRIMARY scenario as a reference plan, never an entry.
pub(crate) fn select_entry_plan(
    decision: &AiDecision,
    candidate: Option<&Signal>,
    scenarios: &ScenarioResponse,
    config: &BotConfig,
) -> Option<EntryPlan> {
    let action = decision.action.trim().to_uppercase();

    match action.as_str() {
        "BUY" | "SELL" => {
            if let Some(candidate) = candidate.filter(|candidate| {
                candidate.signal_type.as_str() == action.as_str()
                    && !candidate_is_reference_only(candidate)
            }) {
                return Some(plan_from_candidate(candidate));
            }

            let role = decision
                .selected_scenario
                .as_deref()
                .map(str::trim)
                .map(str::to_uppercase)?;
            if !matches!(role.as_str(), "PRIMARY" | "ALTERNATE" | "WATCHLIST") {
                return None;
            }

            let scenario = scenarios.scenarios.iter().find(|scenario| {
                scenario.role.eq_ignore_ascii_case(&role)
                    && !is_reference_only_scenario(&scenario.id)
                    && bias_matches_action(&scenario.bias, &action)
                    && scenario
                        .entry
                        .is_some_and(|value| value.is_finite() && value > 0.0)
            })?;
            let note = format!("Kế hoạch tham khảo từ kịch bản {role}.");
            plan_from_scenario(scenario, config, note)
        }
        "STANDBY" => {
            let primary = scenarios
                .scenarios
                .iter()
                .find(|scenario| scenario.role.eq_ignore_ascii_case("PRIMARY"))?;
            if let Some(plan) = plan_from_scenario(primary, config, STANDBY_PLAN_NOTE.to_string()) {
                return Some(plan);
            }

            // A PRIMARY with no numeric entry is still shown as a compact
            // reference. If it has no zone at all, fall back to the first valid
            // scenario with an entry. Levels always come from the scenario; the
            // AI never invents them and the view never sizes a position.
            if let Some(valid) = scenarios.scenarios.iter().find(|scenario| {
                scenario.valid
                    && !is_reference_only_scenario(&scenario.id)
                    && scenario
                        .entry
                        .is_some_and(|value| value.is_finite() && value > 0.0)
            }) {
                if valid.id != primary.id {
                    if let Some(mut advisory) = plan_from_scenario(
                        valid,
                        config,
                        format!(
                            "{STANDBY_PLAN_NOTE} — ADVISORY từ kịch bản {} (không phải signal).",
                            valid.role
                        ),
                    ) {
                        advisory.advisory = true;
                        return Some(advisory);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Read-only conflict lines for `/start-entry` and the dashboard.
///
/// Exposes disagreements between the deterministic macro-first ranking, the
/// advisory AI pick and the HTF structure. It never changes selection, levels,
/// scoring or any trade signal.
pub(crate) fn build_entry_conflicts(
    panorama: Option<&MarketPanorama>,
    scenarios: &ScenarioResponse,
    strategist: Option<&StrategistView>,
    plan: Option<&EntryPlan>,
) -> Vec<String> {
    let mut conflicts = Vec::new();

    let deterministic_primary = scenarios
        .scenarios
        .iter()
        .find(|scenario| scenario.role.eq_ignore_ascii_case("PRIMARY"));
    if let (Some(primary), Some(view)) = (deterministic_primary, strategist) {
        if let Some(ai_primary) = view
            .primary_scenario_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if !primary.id.eq_ignore_ascii_case(ai_primary) {
                conflicts.push(format!(
                    "CONFLICT: PRIMARY deterministic {} vs AI Strategist {} — AI chỉ advisory, không đổi levels.",
                    primary.id, ai_primary
                ));
            }
        }
    }

    let Some(panorama) = panorama else {
        return conflicts;
    };

    let macro_bias = panorama
        .macro_block
        .as_ref()
        .map(|block| block.bias.trim().to_uppercase())
        .unwrap_or_default();
    let d1 = panorama.structure.d1_bias.trim().to_uppercase();
    let h4 = panorama.structure.h4_bias.trim().to_uppercase();
    let macro_opposes_htf = (macro_bias == "BULLISH" && d1 == "BEARISH" && h4 == "BEARISH")
        || (macro_bias == "BEARISH" && d1 == "BULLISH" && h4 == "BULLISH");
    if macro_opposes_htf {
        conflicts.push(format!(
            "MACRO vs HTF: macro {macro_bias} nhưng D1 {d1} / H4 {h4} — ưu tiên cấu trúc HTF, không chase ngược trend."
        ));
        conflicts.push(
            "RANKING: macro-first (ALIGNED +30 · H4 +20 · D1 0) — PRIMARY có thể ngược D1/H4; đổi ranking cần backtest."
                .to_string(),
        );
        let htf_bias = d1.as_str();
        if let Some(htf_scenario) = panorama
            .scenarios
            .iter()
            .filter(|scenario| {
                scenario.enabled && scenario.valid && scenario.bias.eq_ignore_ascii_case(htf_bias)
            })
            .min_by_key(|scenario| {
                if scenario
                    .scenario_id
                    .eq_ignore_ascii_case("bearish_breakdown")
                    || scenario
                        .scenario_id
                        .eq_ignore_ascii_case("bullish_breakout")
                {
                    0
                } else {
                    1
                }
            })
        {
            conflicts.push(format!(
                "HTF REFERENCE: {} ({}) — thuận D1/H4; chỉ để canh, không phải signal.",
                htf_scenario.scenario_id, htf_scenario.role
            ));
        }
    }
    if let Some(block) = panorama.macro_block.as_ref() {
        if block.flow_quality.eq_ignore_ascii_case("DIVERGING") {
            conflicts.push(format!(
                "MACRO FLOW: DIVERGING — confidence {}% chỉ là context, không xác nhận hướng.",
                block.confidence
            ));
        }
    }

    let h4_atr = panorama
        .volatility
        .h4_atr
        .filter(|value| value.is_finite() && *value > 0.0);
    let buffer = h4_atr.map(|atr| (atr * 0.25).max(1.5)).unwrap_or(1.5);

    if let Some(plan) = plan {
        let side = plan.side.trim().to_uppercase();
        let zone = match side.as_str() {
            "BUY" => nearest_zone(&panorama.zones.supports, plan.stop_loss, buffer)
                .map(|price| ("support", price)),
            "SELL" => nearest_zone(&panorama.zones.resistances, plan.stop_loss, buffer)
                .map(|price| ("resistance", price)),
            _ => None,
        };
        if let Some((label, level)) = zone {
            conflicts.push(format!(
                "SL reference {:.2} sát {label} {:.2} ({:.2} USD) — dễ bị sweep; đây là SL20 cố định, không phải structural SL.",
                plan.stop_loss,
                level,
                (plan.stop_loss - level).abs()
            ));
        }
    }

    // Keep the intentionally disabled rejection scenario visible as context,
    // but only when price is actually near its zone — otherwise this is noise.
    if let Some(price) = panorama.price.filter(|value| value.is_finite()) {
        if let Some(scenario) = panorama.scenarios.iter().find(|scenario| {
            scenario
                .scenario_id
                .eq_ignore_ascii_case("bearish_rejection")
                && !scenario.enabled
        }) {
            let low = scenario.zone_low.min(scenario.zone_high);
            let high = scenario.zone_low.max(scenario.zone_high);
            if price >= low - buffer && price <= high + buffer {
                conflicts.push(format!(
                    "REFERENCE: bearish_rejection tại {low:.2}–{high:.2} đang DISABLED (backtest âm) — chỉ tham khảo, không signal."
                ));
            }
        }
    }

    conflicts
}

fn nearest_zone(
    zones: &[crate::market_panorama::ZoneView],
    price: f64,
    buffer: f64,
) -> Option<f64> {
    zones
        .iter()
        .filter(|zone| zone.price.is_finite() && (price - zone.price).abs() <= buffer)
        .min_by(|left, right| {
            (price - left.price)
                .abs()
                .total_cmp(&(price - right.price).abs())
        })
        .map(|zone| zone.price)
}

/// Build the full AI brief, ask for one decision, and derive a reference plan.
///
/// Read-only by design: no signal is inserted or persisted, the scanner's
/// `last_ai_decision` is NOT updated, no Telegram message is sent and the daily
/// quota is untouched. The decision is returned only in the API/Telegram reply.
pub(crate) async fn run_entry_check(state: &AppState) -> Result<EntryCheckResult, String> {
    if PersistentStore::is_market_closed_weekend(Utc::now()) {
        return Err(MARKET_CLOSED_MESSAGE.to_string());
    }
    let config = state.config.read().await.clone();
    let candles = state.candles.read().await.clone();
    let live_price = *state.live_price.read().await;
    let mut context = state.market_context.read().await.clone();
    let macro_flow = state.macro_flow.read().await.clone();
    let events = state.news_filter.read().await.calendar_events.clone();
    let now = Utc::now();
    let now_ms = now.timestamp_millis();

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
    let relaxed = relaxed_candidate_config(&config);
    let live_view = current_live_view(state).await;
    let scenarios = current_scenarios(state).await;
    let candidate =
        GoldMarketAnalyzer::analyze_market_with_live_price(&candles, &relaxed, live_price, now_ms)
            .or_else(|| {
                if !config.early_entry_enabled {
                    return None;
                }
                best_early_entry_scenario(&scenarios, config.early_entry_min_confidence).and_then(
                    |scenario| signal_from_scenario(scenario, &config, &candles, live_price, now),
                )
            });

    // The deterministic panorama is always available, even when AI is off or
    // unavailable. This is the primary product of `/start-entry`.
    let panorama = Some(build_market_panorama(state).await);

    let mut decision = if ai_decision_enabled(&config) {
        review_market_decision(
            candidate.as_ref(),
            context.as_ref(),
            macro_flow.as_ref(),
            Some(&scenarios),
            Some(&rsi),
            Some(&delta),
            &events,
            &config,
        )
        .await
        .unwrap_or_else(|| {
            warn!("⚠️ [AI Entry Check] AI không phản hồi — trả panorama deterministic.");
            AiDecision {
                action: "STANDBY".to_string(),
                confidence_score: 0.0,
                selected_scenario: None,
                reason: AI_DECISION_UNAVAILABLE_MESSAGE.to_string(),
                execution_rule: None,
                macro_flow_alignment: None,
                macro_flow_note: None,
                provider: "unavailable".to_string(),
                model: "unavailable".to_string(),
            }
        })
    } else {
        AiDecision {
            action: "STANDBY".to_string(),
            confidence_score: 0.0,
            selected_scenario: None,
            reason: AI_DECISION_DISABLED_MESSAGE.to_string(),
            execution_rule: None,
            macro_flow_alignment: None,
            macro_flow_note: None,
            provider: "disabled".to_string(),
            model: "disabled".to_string(),
        }
    };

    // Keep one macro snapshot for both the AI decision and the panorama.
    // If the AI omitted the alignment, derive it from the PRIMARY scenario
    // direction and the same macro snapshot used by the panorama.
    let needs_macro_alignment = decision
        .macro_flow_alignment
        .as_deref()
        .map(|value| value.trim().is_empty() || value.eq_ignore_ascii_case("UNKNOWN"))
        .unwrap_or(true);
    if needs_macro_alignment {
        if let Some(macro_flow) = macro_flow.as_ref() {
            let primary_bias = scenarios
                .scenarios
                .iter()
                .find(|scenario| scenario.role.eq_ignore_ascii_case("PRIMARY"))
                .map(|scenario| scenario.bias.trim().to_uppercase());
            if let Some(bias) = primary_bias {
                let side = match bias.as_str() {
                    "BEARISH" => Some("SELL"),
                    "BULLISH" => Some("BUY"),
                    _ => None,
                };
                if let Some(side) = side {
                    let alignment = align_signal_with_macro_flow(side, Some(macro_flow));
                    decision.macro_flow_alignment = Some(alignment.alignment.clone());
                    if decision.macro_flow_note.is_none() {
                        decision.macro_flow_note = Some(alignment.note);
                    }
                }
            }
        }
    }

    // Deliberately do NOT write `state.last_ai_decision`: this is a manual
    // market view, not a scanner signal. Writing it would make Action View
    // display the entry-check verdict as if it were the latest signal decision.
    // A scenario-built candidate should be displayed under its scenario role
    // (PRIMARY/ALTERNATE), not as an opaque CANDIDATE plan.
    let plan_candidate = candidate
        .as_ref()
        .filter(|candidate| !candidate.dedup_key.contains("_SCENARIO_"));
    let mut entry_plan = select_entry_plan(&decision, plan_candidate, &scenarios, &config);
    let mut invalidate_plan = false;
    if let (Some(plan), Some(candle)) = (entry_plan.as_mut(), candles.last()) {
        if let Some(scenario) = scenarios
            .scenarios
            .iter()
            .find(|scenario| scenario.role.eq_ignore_ascii_case(&plan.source))
        {
            let price = live_price
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(candle.close);
            let invalidated = match scenario.bias.trim().to_uppercase().as_str() {
                "BEARISH" => scenario.stop_loss.is_some_and(|stop| price >= stop),
                "BULLISH" => scenario.stop_loss.is_some_and(|stop| price <= stop),
                _ => false,
            };
            if invalidated {
                plan.valid = false;
                plan.early_entry = false;
                invalidate_plan = true;
                plan.note
                    .push_str(" · INVALIDATED — giá đã vượt structural stop; zone chỉ tham khảo.");
            } else if scenario_triggered(scenario, candle) {
                plan.early_entry = false;
                plan.note
                    .push_str(" · Trigger đã chạm — không còn là early entry, chờ vùng mới.");
            } else {
                plan.note.push_str(" · WAITING — chưa trigger.");
            }
        }
    }
    if invalidate_plan {
        // Do not present an invalidated PRIMARY as the active reference plan.
        entry_plan = None;
    }

    // Every manual `/start-entry` view refreshes the AI Strategist when enabled.
    let market_strategist = if config.market_strategist_enabled {
        let outlook = crate::api::compute_market_outlook(state).await;
        crate::api::refresh_market_strategist(state, &outlook, &config).await
    } else {
        None
    };
    let conflicts = build_entry_conflicts(
        panorama.as_ref(),
        &scenarios,
        market_strategist.as_ref(),
        entry_plan.as_ref(),
    );

    Ok(EntryCheckResult {
        decision,
        live_view,
        scenarios,
        entry_plan,
        generated_at: now.to_rfc3339(),
        market_strategist,
        panorama,
        conflicts,
    })
}

/// POST /api/ai/entry-check — manual on-demand AI decision + reference plan.
///
/// 200 `{"status":"ok","result":{...}}` or 503
/// `{"status":"unavailable","message":"..."}`. No Telegram, signal or quota.
pub(super) async fn entry_check(State(state): State<AppState>) -> impl IntoResponse {
    match run_entry_check(&state).await {
        Ok(result) => {
            let text = crate::telegram::TelegramNotifier::format_entry_check(&result);
            state
                .notifications
                .push("primary", Some("entry_check"), &text, None)
                .await;
            (
                StatusCode::OK,
                Json(json!({
                    "status": "ok",
                    "is_signal": false,
                    "source": "MANUAL_ENTRY_CHECK",
                    "result": result
                })),
            )
        }
        Err(message) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "unavailable",
                "message": message
            })),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market_panorama::{
        MacroBlock, PanoramaScenario, StructureBlock, VolatilityBlock, ZoneView, ZonesBlock,
    };
    use crate::models::{EntryType, SignalStatus, Timeframe};
    use crate::scenarios::ScenarioMarket;

    fn config() -> BotConfig {
        BotConfig {
            account_balance: 10_000.0,
            risk_percentage: 1.0,
            account_leverage: 100.0,
            min_risk_reward: 2.0,
            ..BotConfig::default()
        }
    }

    fn candidate(
        side: SignalType,
        entry: f64,
        stop_loss: f64,
        take_profit_1: f64,
        take_profit_2: f64,
        risk_reward: f64,
    ) -> Signal {
        let risk = (entry - stop_loss).abs();
        Signal {
            id: "SIG-ENTRY-CHECK".to_string(),
            symbol: "XAU/USD".to_string(),
            signal_type: side,
            timeframe: Timeframe::M15,
            entry_price: entry,
            stop_loss,
            take_profit_1,
            take_profit_2,
            risk_points: risk,
            reward_points_tp1: (take_profit_1 - entry).abs(),
            reward_points_tp2: (take_profit_2 - entry).abs(),
            risk_reward_ratio: risk_reward,
            volume_surge_ratio: 1.8,
            recommended_lot_size: 0.09,
            risk_amount_usd: 94.5,
            potential_profit_tp1_usd: 189.0,
            potential_profit_tp2_usd: 283.5,
            price_action_notes: "Bullish pinbar".to_string(),
            volume_analysis_notes: "Volume 1.8x MA20".to_string(),
            full_rationale: "R:R 1:2".to_string(),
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
            candle_close_price: entry,
            live_market_price: Some(entry),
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

    fn decision(action: &str, selected_scenario: Option<&str>) -> AiDecision {
        AiDecision {
            action: action.to_string(),
            confidence_score: 0.85,
            selected_scenario: selected_scenario.map(str::to_string),
            reason: "structure agrees".to_string(),
            execution_rule: None,
            macro_flow_alignment: Some("ALIGNED".to_string()),
            macro_flow_note: None,
            provider: "opencode_go".to_string(),
            model: "test-model".to_string(),
        }
    }

    fn scenario(role: &str, bias: &str) -> Scenario {
        let (entry, stop_loss, take_profit_1, take_profit_2) = match bias {
            "BEARISH" => (2701.0, 2711.0, 2681.0, 2671.0),
            _ => (2701.0, 2691.0, 2721.0, 2731.0),
        };
        Scenario {
            id: format!("SCN-{role}"),
            name: format!("{role} setup"),
            bias: bias.to_string(),
            trigger: "M15 close confirmation".to_string(),
            condition: "structure".to_string(),
            entry: Some(entry),
            stop_loss: Some(stop_loss),
            take_profit_1: Some(take_profit_1),
            take_profit_2: Some(take_profit_2),
            risk_reward: Some(2.0),
            trigger_price: Some(entry),
            trigger_direction: "ABOVE".to_string(),
            trigger_timeframe: "M15".to_string(),
            invalidation: "M15 close back through the level".to_string(),
            confidence: 85,
            macro_alignment: "ALIGNED".to_string(),
            valid: true,
            role: role.to_string(),
            priority: 90,
            notes: Vec::new(),
        }
    }

    fn scenario_response(scenarios: Vec<Scenario>) -> ScenarioResponse {
        ScenarioResponse {
            status: "ok".to_string(),
            generated_at: "2026-11-12T00:00:00Z".to_string(),
            price: Some(2700.0),
            source: "BINANCE_PAXG".to_string(),
            volume_source: "BINANCE_PAXG_PROXY".to_string(),
            market: Some(ScenarioMarket {
                h4_bias: "BULLISH".to_string(),
                h1_bias: "BULLISH".to_string(),
                d1_bias: "BULLISH".to_string(),
                h4_atr: 18.0,
                nearest_support: Some(2690.0),
                nearest_resistance: Some(2710.0),
                rsi_m15: Some(55.0),
                rsi_state: "Neutral".to_string(),
                macro_bias: "BULLISH".to_string(),
                macro_confidence: 80,
                daily_change_pct: None,
                rsi_h1: None,
                rsi_h4: None,
                rsi_d1: None,
            }),
            scenarios,
            warnings: Vec::new(),
        }
    }

    fn strategist_view(primary: Option<&str>) -> StrategistView {
        StrategistView {
            generated_at: "2026-12-01T00:00:00Z".to_string(),
            model: "test-model".to_string(),
            prompt_version: "v1".to_string(),
            market_view: "test view".to_string(),
            structure: "TREND_BEAR".to_string(),
            primary_scenario_id: primary.map(str::to_string),
            primary_action: Some("WATCH_SELL".to_string()),
            alternative_scenario_id: None,
            risk_notes: Vec::new(),
        }
    }

    #[test]
    fn conflicts_flag_ai_pick_that_differs_from_deterministic_primary() {
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BULLISH")]);
        let view = strategist_view(Some("bearish_breakdown"));

        let conflicts = build_entry_conflicts(None, &scenarios, Some(&view), None);

        assert_eq!(conflicts.len(), 1);
        assert!(conflicts[0].contains("CONFLICT"));
        assert!(conflicts[0].contains("SCN-PRIMARY"));
        assert!(conflicts[0].contains("bearish_breakdown"));
    }

    #[test]
    fn conflicts_flag_macro_against_both_htf_and_diverging_flow() {
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BULLISH")]);
        let panorama = MarketPanorama {
            macro_block: Some(MacroBlock {
                bias: "BULLISH".to_string(),
                confidence: 95,
                score: 3,
                flow_quality: "DIVERGING".to_string(),
                alignment: "ALIGNED".to_string(),
                note: String::new(),
            }),
            structure: StructureBlock {
                d1_bias: "BEARISH".to_string(),
                h4_bias: "BEARISH".to_string(),
                ..StructureBlock::default()
            },
            scenarios: vec![PanoramaScenario {
                scenario_id: "bearish_breakdown".to_string(),
                bias: "BEARISH".to_string(),
                enabled: true,
                valid: true,
                role: "WATCHLIST".to_string(),
                ..PanoramaScenario::default()
            }],
            ..MarketPanorama::default()
        };

        let conflicts = build_entry_conflicts(Some(&panorama), &scenarios, None, None);

        assert!(conflicts.iter().any(|line| line.contains("MACRO vs HTF")));
        assert!(conflicts.iter().any(|line| line.contains("DIVERGING")));
        assert!(conflicts
            .iter()
            .any(|line| line.contains("HTF REFERENCE") && line.contains("bearish_breakdown")));
    }

    #[test]
    fn conflicts_flag_reference_sl_sitting_on_support() {
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BULLISH")]);
        let panorama = MarketPanorama {
            volatility: VolatilityBlock {
                h4_atr: Some(40.17),
                ..VolatilityBlock::default()
            },
            zones: ZonesBlock {
                supports: vec![ZoneView {
                    price: 3636.43,
                    ..ZoneView::default()
                }],
                ..ZonesBlock::default()
            },
            ..MarketPanorama::default()
        };
        let plan = EntryPlan {
            side: "BUY".to_string(),
            source: "PRIMARY".to_string(),
            entry: 3656.46,
            stop_loss: 3636.46,
            take_profit_1: 3676.46,
            take_profit_2: 3696.46,
            risk_reward: 2.0,
            valid: true,
            readiness: Some(85),
            early_entry: false,
            advisory: false,
            note: String::new(),
        };

        let conflicts = build_entry_conflicts(Some(&panorama), &scenarios, None, Some(&plan));

        assert!(conflicts.iter().any(|line| {
            line.contains("SL reference") && line.contains("support") && line.contains("3636.43")
        }));
    }

    #[test]
    fn conflicts_reference_disabled_rejection_near_price() {
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BULLISH")]);
        let panorama = MarketPanorama {
            price: Some(3647.0),
            volatility: VolatilityBlock {
                h4_atr: Some(40.17),
                ..VolatilityBlock::default()
            },
            scenarios: vec![PanoramaScenario {
                scenario_id: "bearish_rejection".to_string(),
                zone_low: 3646.0,
                zone_high: 3648.0,
                enabled: false,
                ..PanoramaScenario::default()
            }],
            ..MarketPanorama::default()
        };

        let conflicts = build_entry_conflicts(Some(&panorama), &scenarios, None, None);

        assert!(conflicts
            .iter()
            .any(|line| { line.contains("bearish_rejection") && line.contains("DISABLED") }));
    }

    #[test]
    fn no_conflicts_when_primary_macro_and_htf_agree() {
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BULLISH")]);
        let view = strategist_view(Some("SCN-PRIMARY"));
        let panorama = MarketPanorama {
            macro_block: Some(MacroBlock {
                bias: "BULLISH".to_string(),
                confidence: 80,
                score: 3,
                flow_quality: "CONFIRMING".to_string(),
                alignment: "ALIGNED".to_string(),
                note: String::new(),
            }),
            structure: StructureBlock {
                d1_bias: "BULLISH".to_string(),
                h4_bias: "BULLISH".to_string(),
                ..StructureBlock::default()
            },
            ..MarketPanorama::default()
        };

        let conflicts = build_entry_conflicts(Some(&panorama), &scenarios, Some(&view), None);

        assert!(conflicts.is_empty());
    }

    #[test]
    fn ai_buy_with_matching_candidate_builds_candidate_plan() {
        let candidate = candidate(SignalType::Buy, 2684.5, 2674.0, 2705.5, 2716.0, 2.0);
        let decision = decision("BUY", Some("PRIMARY"));
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BULLISH")]);

        let plan = select_entry_plan(&decision, Some(&candidate), &scenarios, &config())
            .expect("candidate plan");

        assert_eq!(plan.side, "BUY");
        assert_eq!(plan.source, "CANDIDATE");
        assert_eq!(plan.entry, 2684.5);
        assert_eq!(plan.stop_loss, 2664.5);
        assert_eq!(plan.take_profit_1, 2704.5);
        assert_eq!(plan.take_profit_2, 2724.5);
        assert_eq!(plan.risk_reward, 2.0);
        assert_eq!(plan.readiness, Some(90));
        assert!(!plan.early_entry);
        assert!(plan.valid, "valid candidate must pass zone-plan checks");
        assert!(plan.note.contains("candidate"));
    }

    #[test]
    fn ai_buy_without_candidate_uses_selected_primary_scenario() {
        let decision = decision("BUY", Some("PRIMARY"));
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BULLISH")]);

        let plan =
            select_entry_plan(&decision, None, &scenarios, &config()).expect("scenario plan");

        assert_eq!(plan.side, "BUY");
        assert_eq!(plan.source, "PRIMARY");
        assert_eq!(plan.entry, 2701.0);
        assert_eq!(plan.stop_loss, 2681.0);
        assert_eq!(plan.take_profit_1, 2721.0);
        assert_eq!(plan.take_profit_2, 2741.0);
        assert_eq!(plan.readiness, Some(85));
        assert!(!plan.early_entry);
        assert!(plan.valid);
        assert!(plan.note.contains("PRIMARY"));
    }

    #[test]
    fn scenario_at_threshold_is_flagged_as_early_entry() {
        let decision = decision("BUY", Some("PRIMARY"));
        let mut primary = scenario("PRIMARY", "BULLISH");
        primary.confidence = 90;
        let scenarios = scenario_response(vec![primary]);

        let plan =
            select_entry_plan(&decision, None, &scenarios, &config()).expect("scenario plan");

        assert_eq!(plan.readiness, Some(90));
        assert!(plan.early_entry);
        assert!(plan.valid);
    }

    #[test]
    fn ai_standby_uses_primary_reference_plan() {
        let decision = decision("STANDBY", None);
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BULLISH")]);

        let plan =
            select_entry_plan(&decision, None, &scenarios, &config()).expect("reference plan");

        assert_eq!(plan.side, "BUY");
        assert_eq!(plan.source, "PRIMARY");
        assert!(plan.valid);
        assert!(plan.note.contains("AI STANDBY"));
        assert!(plan.note.contains("chưa phải entry"));
    }

    #[test]
    fn wide_structural_stop_does_not_block_zone_view() {
        // The real PRIMARY uses a ~61.75-point structural stop. The view must
        // still show the fixed 20-point zone stop instead of rejecting it on the
        // account risk budget or the old 45-point structural cap.
        let decision = decision("STANDBY", None);
        let mut primary = scenario("PRIMARY", "BEARISH");
        primary.entry = Some(3490.31);
        primary.stop_loss = Some(3552.06);
        primary.take_profit_1 = Some(3366.80);
        primary.take_profit_2 = Some(3305.06);
        primary.risk_reward = Some(2.0);
        let scenarios = scenario_response(vec![primary]);
        let mut cfg = config();
        cfg.risk_percentage = 0.5;

        let plan = select_entry_plan(&decision, None, &scenarios, &cfg).expect("zone plan");

        assert!(plan.valid);
        assert_eq!(plan.stop_loss, 3510.31);
        assert_eq!(plan.take_profit_1, 3470.31);
        assert_eq!(plan.take_profit_2, 3440.31);
        assert!((plan.risk_reward - 2.5).abs() < 1e-9);
    }

    #[test]
    fn invalid_candidate_levels_mark_plan_invalid_with_note() {
        // Reversed BUY levels: the plan stays visible but must be flagged unsafe.
        let candidate = candidate(SignalType::Buy, 2400.0, 2410.0, 2380.0, 2370.0, 2.0);
        let decision = decision("BUY", None);
        let scenarios = scenario_response(Vec::new());

        let plan = select_entry_plan(&decision, Some(&candidate), &scenarios, &config())
            .expect("invalid plan is still returned for display");

        assert!(!plan.valid);
        assert!(plan.note.contains("không hợp lệ"));
        assert!(plan.note.contains("BUY levels"));
    }

    #[test]
    fn ai_buy_does_not_use_opposite_bias_scenario() {
        let decision = decision("BUY", Some("PRIMARY"));
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BEARISH")]);

        assert!(select_entry_plan(&decision, None, &scenarios, &config()).is_none());
    }

    #[test]
    fn opposite_candidate_falls_back_to_matching_scenario() {
        let candidate = candidate(SignalType::Sell, 2701.0, 2711.0, 2681.0, 2671.0, 2.0);
        let decision = decision("BUY", Some("PRIMARY"));
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BULLISH")]);

        let plan = select_entry_plan(&decision, Some(&candidate), &scenarios, &config())
            .expect("matching scenario plan");

        assert_eq!(plan.source, "PRIMARY");
        assert_eq!(plan.side, "BUY");
    }

    #[test]
    fn reference_only_bounce_is_not_used_for_entry_plan() {
        let decision = decision("STANDBY", None);
        let mut primary = scenario("PRIMARY", "BEARISH");
        primary.entry = None;
        let mut bounce = scenario("WATCHLIST", "BULLISH");
        bounce.id = "bullish_bounce".to_string();
        let scenarios = scenario_response(vec![primary, bounce]);

        assert!(select_entry_plan(&decision, None, &scenarios, &config()).is_none());
    }

    #[test]
    fn no_plan_when_no_candidate_and_no_matching_scenario() {
        let decision = decision("SELL", Some("WATCHLIST"));
        let scenarios = scenario_response(vec![scenario("PRIMARY", "BULLISH")]);

        assert!(select_entry_plan(&decision, None, &scenarios, &config()).is_none());
    }
}
