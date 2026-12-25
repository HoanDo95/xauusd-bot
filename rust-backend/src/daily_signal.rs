//! Daily View signal engine.
//!
//! The Daily View freezes PRIMARY + ALTERNATE levels per session slot. This
//! worker is the only live signal source during the Daily View experiment:
//!
//! - both roles are armed;
//! - only a closed M15 candle can confirm a trigger;
//! - one direction can be active at a time (opposite triggers are logged as
//!   blocked references, never inserted);
//! - Entry is the M15 close that confirms the trigger (executable price at
//!   the moment the signal is emitted); SL/TP are fixed SL15 / TP1 2R / TP2 3R
//!   anchored to that close; scenario levels remain trigger context only;
//! - an untriggered plan carries into the next slot only when the plan matches;
//! - the Telegram alert goes to the scalp channel only and includes a citation.

use crate::api::{current_scenarios, persist_state, AppState};
use crate::daily_plan::DailyPlan;
use crate::math::round2;
use crate::models::{BotConfig, EntryType, Signal, SignalStatus, SignalType, Timeframe};
use crate::scenarios::{is_reference_only_scenario, Scenario};
use crate::storage::PersistentStore;
use crate::telegram::TelegramNotifier;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

pub const DAILY_SIGNAL_INTERVAL_SECS: u64 = 30;
pub const MAX_BLOCKED_IDS: usize = 20;
const CARRY_TOLERANCE_ATR: f64 = 0.25;
const CARRY_TOLERANCE_POINTS: f64 = 10.0;
/// One M15 bar plus 5 minutes of grace. Longer than this means the scanner
/// missed the latest closed bar, so the signal waits instead of chasing.
const MAX_SIGNAL_CANDLE_AGE_MINUTES: i64 = 20;
/// A late restart may still show the Daily View, but it must not arm a new
/// signal stream on a plan that was built long after its slot.
const MAX_SIGNAL_PLAN_AGE_MINUTES: i64 = 30;

/// Unified Daily View signal geometry: fixed SL 15 points, TP1 2R, TP2 3R.
pub(crate) const DAILY_SIGNAL_SL_POINTS: f64 = 15.0;
pub(crate) const DAILY_SIGNAL_TP1_R: f64 = 2.0;
pub(crate) const DAILY_SIGNAL_TP2_R: f64 = 3.0;
/// A carried plan may keep an untriggered scenario eligible, but only while the
/// original plan is still fresh. Beyond this, the trigger is a late chase.
pub(crate) const MAX_CARRIED_PLAN_AGE_MINUTES: i64 = 180;
/// Must match the Daily View delivery threshold.
const MIN_DAILY_VIEW_CONFIDENCE: u8 = 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DailySignalState {
    #[serde(default)]
    pub slot_key: String,
    #[serde(default)]
    pub session_label: String,
    #[serde(default)]
    pub armed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub carried_from: Option<String>,
    /// Original plan time, preserved across carries. Used to stop late chases.
    #[serde(default)]
    pub origin_generated_at: Option<DateTime<Utc>>,
    /// Side that already hit SL in this plan; opposite side waits for a fresh plan.
    #[serde(default)]
    pub failed_side: Option<String>,
    #[serde(default)]
    pub failed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub scenarios: Vec<Scenario>,
    #[serde(default)]
    pub triggered_ids: Vec<String>,
    #[serde(default)]
    pub blocked_ids: Vec<String>,
    #[serde(default)]
    pub last_eval_candle: Option<i64>,
    #[serde(default)]
    pub active_signal_id: Option<String>,
    #[serde(default)]
    pub active_side: Option<String>,
    #[serde(default)]
    pub h4_atr_at_arm: Option<f64>,
}

fn side_for(scenario: &Scenario) -> Option<SignalType> {
    match scenario.bias.trim().to_uppercase().as_str() {
        "BULLISH" => Some(SignalType::Buy),
        "BEARISH" => Some(SignalType::Sell),
        _ => None,
    }
}

fn has_levels(scenario: &Scenario) -> bool {
    scenario
        .trigger_price
        .filter(|value| value.is_finite() && *value > 0.0)
        .is_some()
        && scenario
            .entry
            .filter(|value| value.is_finite() && *value > 0.0)
            .is_some()
        && scenario
            .stop_loss
            .filter(|value| value.is_finite() && *value > 0.0)
            .is_some()
        && scenario
            .take_profit_1
            .filter(|value| value.is_finite() && *value > 0.0)
            .is_some()
        && scenario
            .take_profit_2
            .filter(|value| value.is_finite() && *value > 0.0)
            .is_some()
}

/// PRIMARY + ALTERNATE only; WATCHLIST/reference-only scenarios never signal.
pub fn actionable_scenarios(scenarios: &[Scenario]) -> Vec<Scenario> {
    scenarios
        .iter()
        .filter(|scenario| {
            matches!(
                scenario.role.trim().to_uppercase().as_str(),
                "PRIMARY" | "ALTERNATE"
            ) && !is_reference_only_scenario(&scenario.id)
                && has_levels(scenario)
                && side_for(scenario).is_some()
        })
        .cloned()
        .collect()
}

/// A Daily View trigger requires a closed M15 close confirmation, not just a
/// wick touch. TOUCH scenarios must close back in the bias direction.
pub fn trigger_confirmed(scenario: &Scenario, candle: &crate::models::Candle) -> bool {
    let Some(trigger) = scenario.trigger_price.filter(|value| value.is_finite()) else {
        return false;
    };
    match scenario.trigger_direction.trim().to_uppercase().as_str() {
        "ABOVE" => candle.close > trigger,
        "BELOW" => candle.close < trigger,
        "TOUCH" => match scenario.bias.trim().to_uppercase().as_str() {
            "BULLISH" => candle.low <= trigger && candle.close > trigger,
            "BEARISH" => candle.high >= trigger && candle.close < trigger,
            _ => false,
        },
        _ => false,
    }
}

/// Fresh trigger only: the previous closed M15 bar must not already satisfy the
/// same trigger. This prevents a plan from firing immediately on a level that
/// was already crossed before the slot armed.
pub fn trigger_crossed(
    scenario: &Scenario,
    previous: Option<&crate::models::Candle>,
    candle: &crate::models::Candle,
) -> bool {
    if !trigger_confirmed(scenario, candle) {
        return false;
    }
    previous
        .map(|previous| !trigger_confirmed(scenario, previous))
        .unwrap_or(true)
}

/// Carry an untriggered plan into the next slot only when both roles still
/// describe the same direction and nearly the same trigger.
pub fn plans_match(old: &[Scenario], new: &[Scenario], h4_atr: Option<f64>) -> bool {
    let old = actionable_scenarios(old);
    let new = actionable_scenarios(new);
    if old.is_empty() || new.is_empty() {
        return false;
    }
    let tolerance = (h4_atr.unwrap_or(0.0).abs() * CARRY_TOLERANCE_ATR).max(CARRY_TOLERANCE_POINTS);
    for role in ["PRIMARY", "ALTERNATE"] {
        let old_scenario = old
            .iter()
            .find(|scenario| scenario.role.eq_ignore_ascii_case(role));
        let new_scenario = new
            .iter()
            .find(|scenario| scenario.role.eq_ignore_ascii_case(role));
        match (old_scenario, new_scenario) {
            (None, None) => continue,
            (Some(_), None) | (None, Some(_)) => return false,
            (Some(old_scenario), Some(new_scenario)) => {
                if !old_scenario.id.eq_ignore_ascii_case(&new_scenario.id)
                    || !old_scenario.bias.eq_ignore_ascii_case(&new_scenario.bias)
                    || side_for(old_scenario) != side_for(new_scenario)
                {
                    return false;
                }
                let (Some(old_trigger), Some(new_trigger)) =
                    (old_scenario.trigger_price, new_scenario.trigger_price)
                else {
                    return false;
                };
                if (old_trigger - new_trigger).abs() > tolerance {
                    return false;
                }
            }
        }
    }
    true
}

/// Parse a Vietnam-time slot key (`YYYY-MM-DD:HHMM`) into UTC.
pub fn slot_key_utc(key: &str) -> Option<DateTime<Utc>> {
    let (date, time) = key.split_once(':')?;
    if time.len() != 4 {
        return None;
    }
    let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let hour: u32 = time[..2].parse().ok()?;
    let minute: u32 = time[2..].parse().ok()?;
    let naive = date.and_hms_opt(hour, minute, 0)?;
    let local = DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc);
    Some(local - Duration::hours(7))
}

/// A carried plan keeps an untriggered scenario eligible only while the
/// original plan is still fresh.
pub fn carried_plan_expired(
    carried_from: Option<&str>,
    origin: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    carried_from.is_some()
        && origin.is_some_and(|origin| (now - origin).num_minutes() > MAX_CARRIED_PLAN_AGE_MINUTES)
}

/// A carried plan is re-confirmed by the slot that rebuilt the same levels, so
/// its age counts from that slot. Never moves the origin backwards and leaves
/// non-carried plans untouched.
pub fn refreshed_carry_origin(
    carried_from: Option<&str>,
    origin: Option<DateTime<Utc>>,
    confirmed_at: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match (carried_from, origin) {
        (Some(_), Some(origin)) if origin < confirmed_at => Some(confirmed_at),
        (Some(_), None) => Some(confirmed_at),
        _ => origin,
    }
}

/// After one side hits SL in a plan, the opposite side waits for a fresh plan.
pub fn failed_side_blocks(failed_side: Option<&str>, side: SignalType) -> bool {
    failed_side.is_some_and(|failed| !failed.eq_ignore_ascii_case(side.as_str()))
}

pub fn citation_for(
    plan: &DailyPlan,
    scenario: &Scenario,
    candle: &crate::models::Candle,
) -> String {
    let start = plan.generated_at + Duration::hours(7);
    let end = plan.valid_until + Duration::hours(7);
    let trigger_close =
        DateTime::<Utc>::from_timestamp_millis(candle.timestamp + Timeframe::M15.duration_millis())
            .unwrap_or_else(Utc::now)
            + Duration::hours(7);
    let session = if plan.session_label.trim().is_empty() {
        "Daily"
    } else {
        plan.session_label.trim()
    };
    format!(
        "Nguồn: Daily View {} {} ({}) · {} · {}\nSlot: {}–{} VN · Trigger: M15 close {} VN",
        start.format("%H:%M"),
        start.format("%d/%m/%Y"),
        session,
        scenario.role.trim().to_uppercase(),
        scenario.id,
        start.format("%H:%M"),
        end.format("%H:%M"),
        trigger_close.format("%H:%M"),
    )
}

fn session_brief_key(plan: &DailyPlan) -> Option<String> {
    let code = match plan.session_label.trim() {
        label if label.eq_ignore_ascii_case("Morning") => "MORNING",
        label if label.eq_ignore_ascii_case("London brief") => "LONDON",
        label if label.eq_ignore_ascii_case("New York brief") => "NEW_YORK",
        _ => return None,
    };
    let date = (plan.generated_at + Duration::hours(7)).format("%Y-%m-%d");
    Some(format!("SESSION_{code}_{date}"))
}

fn daily_dedup_key(config: &BotConfig, slot_key: &str, scenario_id: &str) -> String {
    format!(
        "DAILY_{}_{}_{}_{}",
        config.symbol.replace('/', ""),
        config.timeframe,
        slot_key.replace(':', "_"),
        scenario_id
    )
}

fn build_signal(
    config: &BotConfig,
    plan: &DailyPlan,
    scenario: &Scenario,
    candle: &crate::models::Candle,
    data_source: &str,
    citation: &str,
    now: DateTime<Utc>,
) -> Option<Signal> {
    let side = side_for(scenario)?;
    let entry = round2(candle.close);
    if !entry.is_finite() || entry <= 0.0 {
        return None;
    }
    // Unified Daily Signal levels: fixed SL 15, TP1 2R, TP2 3R, anchored to
    // the M15 close at signal time (never the stale scenario trigger level).
    // Scenario levels remain trigger/invalidation context only; no early
    // invalidation exit.
    let dir = match side {
        SignalType::Buy => 1.0,
        SignalType::Sell => -1.0,
    };
    let stop_loss = round2(entry - dir * DAILY_SIGNAL_SL_POINTS);
    let take_profit_1 = round2(entry + dir * DAILY_SIGNAL_SL_POINTS * DAILY_SIGNAL_TP1_R);
    let take_profit_2 = round2(entry + dir * DAILY_SIGNAL_SL_POINTS * DAILY_SIGNAL_TP2_R);
    let risk_points = DAILY_SIGNAL_SL_POINTS;
    let reward_tp1 = (take_profit_1 - entry).abs();
    let reward_tp2 = (take_profit_2 - entry).abs();
    let risk_reward = if risk_points > 0.0 {
        reward_tp2 / risk_points
    } else {
        0.0
    };
    let entry_type = EntryType::Market;
    Some(Signal {
        id: format!(
            "SIG-DAILY-{}-{}",
            now.timestamp_millis(),
            scenario.id.to_uppercase()
        ),
        symbol: config.symbol.clone(),
        signal_type: side,
        timeframe: Timeframe::M15,
        entry_price: round2(entry),
        stop_loss: round2(stop_loss),
        take_profit_1: round2(take_profit_1),
        take_profit_2: round2(take_profit_2),
        risk_points: round2(risk_points),
        reward_points_tp1: round2(reward_tp1),
        reward_points_tp2: round2(reward_tp2),
        risk_reward_ratio: (risk_reward * 100.0).round() / 100.0,
        volume_surge_ratio: 0.0,
        recommended_lot_size: 0.0,
        risk_amount_usd: 0.0,
        potential_profit_tp1_usd: 0.0,
        potential_profit_tp2_usd: 0.0,
        price_action_notes: citation.to_string(),
        volume_analysis_notes: "Daily View M15 close confirmation; fixed SL 15 / TP1 2R / TP2 3R.".to_string(),
        full_rationale: format!(
            "{} | Trigger: {} | Invalidation: {}",
            citation, scenario.trigger, scenario.invalidation
        ),
        status: SignalStatus::Active,
        created_at: now,
        telegram_message_id: None,
        dedup_key: daily_dedup_key(config, &plan.slot_key, &scenario.id),
        candle_timestamp: candle.timestamp,
        tp1_hit_candle_timestamp: None,
        is_simulated: false,
        ledger_key: String::new(),
        entry_reason: format!(
            "{} {} ({}% confidence): M15 close {:.2} xác nhận trigger {} {:.2} tại {} — entry tại giá đóng nến {:.2}; {}.",
            scenario.role.trim().to_uppercase(),
            scenario.id,
            scenario.confidence,
            candle.close,
            scenario.trigger_direction,
            scenario.trigger_price.unwrap_or(entry),
            plan.session_label,
            entry,
            scenario.name
        ),
        sl_reason: format!(
            "SL 15 cố định tại {:.2} = entry {:.2} (M15 close) {} 15 giá; TP1 2R / TP2 3R (không dùng invalidation scenario).",
            stop_loss,
            entry,
            if side == SignalType::Buy { "-" } else { "+" }
        ),
        confluence_score: scenario.confidence,
        outcome_at: None,
        invalidation_price: None,
        exit_price: None,
        entry_type,
        candle_close_price: candle.close,
        live_market_price: Some(candle.close),
        retest_limit_price: None,
        data_source: data_source.to_string(),
        is_entry_filled: true,
        ai_verdict: Some("ADVISORY".to_string()),
        ai_confidence: Some(scenario.confidence as f64 / 100.0),
        ai_reason: Some(
            "Daily View trigger; AI is advisory only and never a gate for this signal.".to_string(),
        ),
        delta_ratio: None,
        cvd: None,
        delta: None,
        rsi_value: None,
        rsi_state: None,
        rsi_divergence: None,
        macro_flow_alignment: Some(scenario.macro_alignment.clone()),
        macro_flow_note: Some(format!(
            "Daily View {} · {}",
            plan.slot_key, plan.session_label
        )),
        cancel_reason: None,
        management_note: Some(
            "Daily View signal - fixed SL 15 / TP1 2R / TP2 3R from M15 close; view-only, no lot/risk/account %, no auto-trade."
                .to_string(),
        ),
    })
}

/// Convert an existing active Daily View signal to fixed SL 15 / TP 2R-3R.
fn normalize_active_daily_signal(signal: &mut Signal) -> bool {
    if !signal.dedup_key.starts_with("DAILY_")
        || signal.status != SignalStatus::Active
        || !signal.entry_price.is_finite()
        || signal.entry_price <= 0.0
    {
        return false;
    }
    let dir = match signal.signal_type {
        SignalType::Buy => 1.0,
        SignalType::Sell => -1.0,
    };
    let stop_loss = round2(signal.entry_price - dir * DAILY_SIGNAL_SL_POINTS);
    let take_profit_1 =
        round2(signal.entry_price + dir * DAILY_SIGNAL_SL_POINTS * DAILY_SIGNAL_TP1_R);
    let take_profit_2 =
        round2(signal.entry_price + dir * DAILY_SIGNAL_SL_POINTS * DAILY_SIGNAL_TP2_R);
    let reward_tp1 = DAILY_SIGNAL_SL_POINTS * DAILY_SIGNAL_TP1_R;
    let reward_tp2 = DAILY_SIGNAL_SL_POINTS * DAILY_SIGNAL_TP2_R;
    if (signal.stop_loss - stop_loss).abs() < 1e-9
        && (signal.take_profit_1 - take_profit_1).abs() < 1e-9
        && (signal.take_profit_2 - take_profit_2).abs() < 1e-9
        && (signal.risk_points - DAILY_SIGNAL_SL_POINTS).abs() < 1e-9
        && signal.invalidation_price.is_none()
    {
        return false;
    }
    signal.stop_loss = stop_loss;
    signal.take_profit_1 = take_profit_1;
    signal.take_profit_2 = take_profit_2;
    signal.risk_points = DAILY_SIGNAL_SL_POINTS;
    signal.reward_points_tp1 = reward_tp1;
    signal.reward_points_tp2 = reward_tp2;
    signal.risk_reward_ratio = (reward_tp2 / DAILY_SIGNAL_SL_POINTS * 100.0).round() / 100.0;
    signal.invalidation_price = None;
    signal.management_note = Some(
        "Daily View signal - fixed SL 15 / TP1 2R / TP2 3R; no lot/risk/account %, no auto-trade."
            .to_string(),
    );
    true
}

fn active_sides(signals: &[Signal], include_legacy: bool) -> Vec<SignalType> {
    signals
        .iter()
        .filter(|signal| {
            !signal.is_simulated
                && signal.ledger() == crate::models::LEDGER_LEGACY
                && matches!(
                    signal.status,
                    SignalStatus::Active | SignalStatus::Target1Hit
                )
                && (include_legacy
                    || signal.dedup_key.starts_with("DAILY_")
                    || signal.dedup_key.starts_with("RSI50SWING_"))
        })
        .map(|signal| signal.signal_type)
        .collect()
}

fn push_blocked(state: &mut DailySignalState, scenario_id: &str) {
    if !state.blocked_ids.iter().any(|id| id == scenario_id) {
        state.blocked_ids.push(scenario_id.to_string());
        if state.blocked_ids.len() > MAX_BLOCKED_IDS {
            let excess = state.blocked_ids.len() - MAX_BLOCKED_IDS;
            state.blocked_ids.drain(0..excess);
        }
    }
}

async fn send_daily_signal(
    state: &AppState,
    signal: &Signal,
    citation: &str,
    config: &BotConfig,
) -> Result<Option<i64>, String> {
    let extra_chat_ids = crate::telegram::parse_chat_ids(&config.telegram_alert_chat_ids);
    let telegram = state.telegram.read().await.clone();
    if !crate::telegram::should_attempt_delivery(
        telegram.has_dashboard(),
        true,
        extra_chat_ids.len(),
    ) {
        warn!(
            "⚠️ [Daily Signal] Không có telegram_alert_chat_ids — signal {} chỉ lên dashboard.",
            signal.id
        );
        return Ok(None);
    }
    let sent = telegram
        .send_daily_signal_alert(signal, citation, &extra_chat_ids)
        .await?;
    Ok(crate::telegram::first_positive_message_id(&sent))
}

fn daily_session_open(now: DateTime<Utc>, config: &BotConfig) -> bool {
    !PersistentStore::is_market_closed_weekend(now)
        && PersistentStore::is_within_split_session(now, config.session_filter_enabled)
}

/// Evaluate one worker tick. Kept separate so the pure trigger/carry helpers are
/// easy to test and the async lock usage stays explicit.
async fn evaluate_daily_signals(state: &AppState) {
    let config = state.config.read().await.clone();
    if !config.is_active || !config.daily_plan_signal_enabled {
        return;
    }
    let now = Utc::now();
    if !daily_session_open(now, &config) {
        return;
    }
    if !state
        .news_filter
        .read()
        .await
        .check_kill_switch(now, &config)
    {
        return;
    }

    // One-time correction for Daily View signals created before the zone-level
    // alignment fix.
    let normalized = {
        let mut signals = state.signals.write().await;
        let mut changed = false;
        for signal in signals.iter_mut() {
            changed |= normalize_active_daily_signal(signal);
        }
        changed
    };
    if normalized {
        info!("🛠️ [Daily Signal] Đã chuyển active Daily signal sang fixed SL15/TP 2R-3R.");
        if let Err(err) = persist_state(state).await {
            warn!("⚠️ [Daily Signal] Không lưu được level migration: {}", err);
        }
    }

    // Ensures the frozen plan for the current session slot exists.
    let _ = current_scenarios(state).await;
    let Some(plan) = state.daily_plan.read().await.clone() else {
        return;
    };
    let current_slot =
        crate::daily_plan::current_slot_with_lead(now, config.session_alert_lead_minutes);
    if plan.slot_key != current_slot.key {
        // The feed/plan build failed for the new slot; never trade an expired plan.
        return;
    }
    // Daily View Telegram must precede any Daily View signal for the slot.
    if config.market_view_telegram_enabled {
        let daily_sent = state.daily_view_sent.read().await;
        if !daily_sent.contains_key(&plan.slot_key) {
            return;
        }
    }
    // Keep the Telegram order Daily View → session brief → Daily signal.
    if config.session_alerts_enabled {
        if let Some(brief_key) = session_brief_key(&plan) {
            let brief_sent = state.sent_session_alerts.read().await;
            if !brief_sent.iter().any(|key| key == &brief_key) {
                return;
            }
        }
    }
    let candles = state.candles.read().await.clone();
    if !crate::daily_plan::candles_include_last_closed_m15(&candles, now) {
        return;
    }
    let h4_atr = plan
        .scenarios
        .market
        .as_ref()
        .map(|market| market.h4_atr)
        .filter(|value| value.is_finite() && *value > 0.0);
    let primary_confidence = plan
        .scenarios
        .scenarios
        .iter()
        .find(|scenario| scenario.role.eq_ignore_ascii_case("PRIMARY"))
        .map(|scenario| scenario.confidence)
        .unwrap_or(0);
    if primary_confidence < MIN_DAILY_VIEW_CONFIDENCE {
        return;
    }
    let plan_scenarios = actionable_scenarios(&plan.scenarios.scenarios);
    // While the legacy flows are off, old active signals are historical residue;
    // they must not block the new Daily View stream. If a legacy flow is turned
    // back on, include all active signals in the one-direction lock.
    let include_legacy_active = config.legacy_scanner_signal_enabled
        || config.scenario_auto_signal_enabled
        || config.legacy_swing_live_enabled;

    let mut daily = state.daily_signal_state.read().await.clone();
    let mut changed = false;

    if daily.slot_key != plan.slot_key {
        if (now - plan.generated_at).num_minutes() > MAX_SIGNAL_PLAN_AGE_MINUTES {
            warn!(
                "⏳ [Daily Signal] Bỏ qua plan {} VN vì đã quá {} phút — không arm muộn.",
                plan.session_label, MAX_SIGNAL_PLAN_AGE_MINUTES
            );
            return;
        }
        let previous_slot = daily.slot_key.clone();
        let carry =
            !daily.scenarios.is_empty() && plans_match(&daily.scenarios, &plan_scenarios, h4_atr);
        daily.scenarios = plan_scenarios.clone();
        if carry {
            daily.carried_from = Some(previous_slot.clone());
            if daily.origin_generated_at.is_none() {
                daily.origin_generated_at = slot_key_utc(&previous_slot);
            }
            info!(
                "🔁 [Daily Signal] Carry plan {} → {} ({}).",
                previous_slot, plan.slot_key, plan.session_label
            );
        } else {
            daily.triggered_ids.clear();
            daily.blocked_ids.clear();
            daily.carried_from = None;
            daily.last_eval_candle = None;
            daily.origin_generated_at = Some(plan.generated_at);
            daily.failed_side = None;
            daily.failed_at = None;
        }
        daily.slot_key = plan.slot_key.clone();
        daily.session_label = plan.session_label.clone();
        // Arm at the real evaluation time, not the slot label. A late restart
        // must not immediately fire on a bar that closed before the plan was
        // actually built.
        daily.armed_at = Some(now);
        daily.expires_at = Some(plan.valid_until);
        daily.h4_atr_at_arm = h4_atr;
        changed = true;
    }

    // Migrate old persisted state and preserve the original plan time across
    // carries. A state written before this field existed still has
    // `carried_from`, so infer the origin from that slot key.
    if daily.origin_generated_at.is_none() {
        daily.origin_generated_at = daily
            .carried_from
            .as_deref()
            .and_then(slot_key_utc)
            .or(Some(plan.generated_at));
        changed = true;
    }
    // A carry happens only when the current slot rebuilt the same levels from
    // fresh data, so the carried plan is re-confirmed: its age restarts at the
    // current slot. Keeping the 07:00 origin blocked every carried trigger for
    // the rest of the day. Also repairs state persisted with an older origin.
    let refreshed_origin = refreshed_carry_origin(
        daily.carried_from.as_deref(),
        daily.origin_generated_at,
        plan.generated_at,
    );
    if refreshed_origin != daily.origin_generated_at {
        info!(
            "🔁 [Daily Signal] Plan carry được slot {} xác nhận lại — tính tuổi plan từ slot mới.",
            plan.slot_key
        );
        daily.origin_generated_at = refreshed_origin;
        changed = true;
    }
    let carried_plan_too_old = carried_plan_expired(
        daily.carried_from.as_deref(),
        daily.origin_generated_at,
        now,
    );

    // Clear a closed daily signal so the opposite scenario may trigger later in
    // the same slot.
    let closed_signal = {
        let signals = state.signals.read().await;
        daily.active_signal_id.as_ref().and_then(|id| {
            signals
                .iter()
                .find(|signal| signal.id == *id)
                .map(|signal| {
                    (
                        signal.id.clone(),
                        signal.status,
                        signal.signal_type.as_str().to_string(),
                        signal.outcome_at,
                    )
                })
        })
    };
    let active_signal = closed_signal
        .as_ref()
        .filter(|(_, status, _, _)| {
            matches!(status, &SignalStatus::Active | &SignalStatus::Target1Hit)
        })
        .map(|(id, _, _, _)| id.clone());
    if daily.active_signal_id.is_some() && active_signal.is_none() {
        if let Some((_, status, side, outcome_at)) = closed_signal.as_ref() {
            if matches!(status, &SignalStatus::StopLossHit) {
                daily.failed_side = Some(side.clone());
                daily.failed_at = *outcome_at;
                info!(
                    "🧱 [Daily Signal] {} SL — khóa chiều ngược lại trong cùng plan.",
                    side
                );
            }
        }
        daily.active_signal_id = None;
        daily.active_side = None;
        changed = true;
    }

    let mut m15_candles: Vec<_> = candles
        .iter()
        .filter(|candle| candle.timeframe == Timeframe::M15)
        .cloned()
        .collect();
    m15_candles.sort_by_key(|candle| candle.timestamp);
    m15_candles.dedup_by_key(|candle| candle.timestamp);
    let latest_candle = m15_candles.last().cloned();
    let previous_candle = if m15_candles.len() >= 2 {
        Some(&m15_candles[m15_candles.len() - 2])
    } else {
        None
    };

    let mut send_failed = false;
    if let Some(candle) = latest_candle {
        let already_evaluated = daily.last_eval_candle == Some(candle.timestamp);
        let candle_closes_after_arm = daily
            .armed_at
            .map(|armed| {
                candle.timestamp + Timeframe::M15.duration_millis() > armed.timestamp_millis()
            })
            .unwrap_or(true);
        let candle_close_at = DateTime::<Utc>::from_timestamp_millis(
            candle.timestamp + Timeframe::M15.duration_millis(),
        );
        let fresh_candle = candle_close_at
            .map(|close_at| {
                close_at <= now && (now - close_at).num_minutes() <= MAX_SIGNAL_CANDLE_AGE_MINUTES
            })
            .unwrap_or(false);
        if !already_evaluated && candle_closes_after_arm && fresh_candle {
            let sides = {
                let signals = state.signals.read().await;
                active_sides(&signals, include_legacy_active)
            };
            let mut attempted = false;
            for scenario in daily.scenarios.clone() {
                if daily.triggered_ids.iter().any(|id| id == &scenario.id) {
                    continue;
                }
                if !trigger_crossed(&scenario, previous_candle, &candle) {
                    continue;
                }
                let Some(side) = side_for(&scenario) else {
                    continue;
                };
                if carried_plan_too_old {
                    warn!(
                        "⏳ [Daily Signal] Bỏ qua {} {} vì plan carry từ {} đã quá {} phút — chống chase muộn.",
                        scenario.role,
                        scenario.id,
                        daily.carried_from.as_deref().unwrap_or("?"),
                        MAX_CARRIED_PLAN_AGE_MINUTES
                    );
                    continue;
                }
                if failed_side_blocks(daily.failed_side.as_deref(), side) {
                    push_blocked(&mut daily, &scenario.id);
                    changed = true;
                    info!(
                        "⛔ [Daily Signal] {} {} bị block vì {} đã SL trong cùng plan — chờ plan mới.",
                        scenario.role,
                        scenario.id,
                        daily.failed_side.as_deref().unwrap_or("?")
                    );
                    continue;
                }
                attempted = true;
                let opposite_active = sides.iter().any(|active| *active != side);
                if opposite_active {
                    push_blocked(&mut daily, &scenario.id);
                    changed = true;
                    info!(
                        "⛔ [Daily Signal] {} {} bị block vì đang có lệnh ngược chiều active.",
                        scenario.role, scenario.id
                    );
                    continue;
                }
                if sides.contains(&side) {
                    info!(
                        "ℹ️ [Daily Signal] {} {} cùng hướng đang active — bỏ qua duplicate.",
                        scenario.role, scenario.id
                    );
                    continue;
                }

                let citation = citation_for(&plan, &scenario, &candle);
                let Some(mut signal) = build_signal(
                    &config,
                    &plan,
                    &scenario,
                    &candle,
                    &state.active_data_source.read().await.clone(),
                    &citation,
                    Utc::now(),
                ) else {
                    warn!(
                        "⚠️ [Daily Signal] Không build được signal cho {} (levels).",
                        scenario.id
                    );
                    continue;
                };

                let _gate = state.signal_gate.lock().await;
                {
                    let signals = state.signals.read().await;
                    if signals
                        .iter()
                        .any(|existing| existing.dedup_key == signal.dedup_key)
                    {
                        daily.triggered_ids.push(scenario.id.clone());
                        changed = true;
                        continue;
                    }
                    let current_sides = active_sides(&signals, include_legacy_active);
                    if current_sides.iter().any(|active| *active != side) {
                        push_blocked(&mut daily, &scenario.id);
                        changed = true;
                        continue;
                    }
                    if current_sides.contains(&side) {
                        continue;
                    }
                }

                if let Some(reason) =
                    crate::api::live_signal_block_reason(state, &config, &signal, true).await
                {
                    push_blocked(&mut daily, &scenario.id);
                    changed = true;
                    warn!(
                        "⛔ [Daily Signal] {} {} bị block bởi guardrail: {}",
                        scenario.role, scenario.id, reason
                    );
                    crate::workflow_events::record(&signal.id, "GATES", "blocked", reason);
                    continue;
                }

                match send_daily_signal(state, &signal, &citation, &config).await {
                    Ok(message_id) => {
                        signal.telegram_message_id = message_id;
                        state.signals.write().await.insert(0, signal.clone());
                        daily.triggered_ids.push(scenario.id.clone());
                        daily.active_signal_id = Some(signal.id.clone());
                        daily.active_side = Some(side.as_str().to_string());
                        changed = true;
                        info!(
                            "🎯 [Daily Signal] {} {} {} @ {:.2} · scalp msg={:?}",
                            plan.slot_key,
                            scenario.role,
                            scenario.id,
                            signal.entry_price,
                            message_id
                        );
                        if let Err(err) = persist_state(state).await {
                            warn!("⚠️ [Daily Signal] Không lưu signal: {}", err);
                        }
                        let trigger_at = candle_close_at.unwrap_or(now);
                        crate::workflow_events::record_at(
                            &signal.id,
                            "PLAN",
                            plan.generated_at,
                            "done",
                            format!("Daily View {} · {}", plan.slot_key, plan.session_label),
                        );
                        crate::workflow_events::record_at(
                            &signal.id,
                            "TRIGGER",
                            trigger_at,
                            "done",
                            format!(
                                "M15 close {} · {} {}",
                                trigger_at.format("%H:%M UTC"),
                                scenario.role,
                                scenario.id
                            ),
                        );
                        crate::workflow_events::record(
                            &signal.id,
                            "GATES",
                            "done",
                            "one active direction · stale 45m · news/session · Daily lock",
                        );
                        crate::workflow_events::record(
                            &signal.id,
                            "SIGNAL",
                            "done",
                            format!(
                                "Entry {:.2} · SL {:.2} · TP1 {:.2} · TP2 {:.2}",
                                signal.entry_price,
                                signal.stop_loss,
                                signal.take_profit_1,
                                signal.take_profit_2
                            ),
                        );
                        let (telegram_status, telegram_detail) =
                            crate::telegram::telegram_workflow_event(message_id);
                        crate::workflow_events::record(
                            &signal.id,
                            "TELEGRAM",
                            telegram_status,
                            telegram_detail,
                        );
                    }
                    Err(err) => {
                        send_failed = true;
                        warn!(
                            "⚠️ [Daily Signal] Không gửi được scalp alert {}: {}",
                            scenario.id, err
                        );
                    }
                }
            }
            if !send_failed {
                daily.last_eval_candle = Some(candle.timestamp);
                changed = true;
            } else if attempted {
                // Leave last_eval_candle untouched so the next tick retries.
                changed = true;
            }
        }
    }

    if changed {
        *state.daily_signal_state.write().await = daily;
        if let Err(err) = persist_state(state).await {
            warn!("⚠️ [Daily Signal] Không lưu state: {}", err);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DailySignalPreviewScenario {
    pub role: String,
    pub scenario_id: String,
    pub bias: String,
    pub trigger_price: Option<f64>,
    pub trigger_direction: String,
    pub entry: Option<f64>,
    pub stop_loss: Option<f64>,
    pub take_profit_1: Option<f64>,
    pub take_profit_2: Option<f64>,
    pub valid: bool,
    pub confidence: u8,
    pub status: String,
    pub would_trigger: bool,
    pub blocked_reason: Option<String>,
    pub citation: String,
    pub message_preview: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewCandle {
    pub timestamp: i64,
    pub close: f64,
    pub high: f64,
    pub low: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DailySignalPreview {
    pub enabled: bool,
    pub slot_key: String,
    pub session_label: String,
    pub generated_at: DateTime<Utc>,
    pub valid_until: DateTime<Utc>,
    pub primary_confidence: u8,
    pub latest_candle: Option<PreviewCandle>,
    pub previous_candle: Option<PreviewCandle>,
    pub active_sides: Vec<String>,
    pub scenarios: Vec<DailySignalPreviewScenario>,
    pub note: String,
}

/// Read-only preview of what the Daily View signal engine would do with the
/// current plan and latest candles. Never inserts a signal or sends Telegram.
pub fn preview_daily_signal(
    plan: &DailyPlan,
    candles: &[crate::models::Candle],
    signals: &[Signal],
    daily: &DailySignalState,
    config: &BotConfig,
    data_source: &str,
    now: DateTime<Utc>,
) -> DailySignalPreview {
    let mut m15: Vec<_> = candles
        .iter()
        .filter(|candle| candle.timeframe == Timeframe::M15)
        .cloned()
        .collect();
    m15.sort_by_key(|candle| candle.timestamp);
    m15.dedup_by_key(|candle| candle.timestamp);
    let latest = m15.last().cloned();
    let previous = if m15.len() >= 2 {
        Some(m15[m15.len() - 2].clone())
    } else {
        None
    };
    let primary_confidence = plan
        .scenarios
        .scenarios
        .iter()
        .find(|scenario| scenario.role.eq_ignore_ascii_case("PRIMARY"))
        .map(|scenario| scenario.confidence)
        .unwrap_or(0);
    let include_legacy =
        config.legacy_scanner_signal_enabled || config.scenario_auto_signal_enabled;
    let active = active_sides(signals, include_legacy);
    let session_open = daily_session_open(now, config);
    let active_names: Vec<String> = active
        .iter()
        .map(|side| side.as_str().to_string())
        .collect();

    let mut scenarios = Vec::new();
    for scenario in actionable_scenarios(&plan.scenarios.scenarios) {
        let side = side_for(&scenario);
        let citation = latest
            .as_ref()
            .map(|candle| citation_for(plan, &scenario, candle))
            .unwrap_or_else(|| "Chưa có nến M15 để tạo citation.".to_string());
        let message_preview = latest.as_ref().and_then(|candle| {
            build_signal(config, plan, &scenario, candle, data_source, &citation, now)
                .map(|signal| TelegramNotifier::format_daily_signal_message(&signal, &citation))
        });

        let age_ok = latest
            .as_ref()
            .and_then(|candle| {
                DateTime::<Utc>::from_timestamp_millis(
                    candle.timestamp + Timeframe::M15.duration_millis(),
                )
            })
            .map(|close_at| (now - close_at).num_minutes() <= MAX_SIGNAL_CANDLE_AGE_MINUTES)
            .unwrap_or(false);
        let after_arm = latest
            .as_ref()
            .map(|candle| {
                candle.timestamp + Timeframe::M15.duration_millis()
                    > plan.generated_at.timestamp_millis()
            })
            .unwrap_or(false);
        let crossed = latest
            .as_ref()
            .map(|candle| trigger_crossed(&scenario, previous.as_ref(), candle))
            .unwrap_or(false);
        let already = daily.triggered_ids.iter().any(|id| id == &scenario.id);
        let mut blocked_reason = None;
        if crossed && age_ok && after_arm {
            if !session_open {
                blocked_reason = Some("OFF_SESSION".to_string());
            } else if let Some(side) = side {
                if active.iter().any(|active_side| *active_side != side) {
                    blocked_reason = Some("OPPOSITE_ACTIVE".to_string());
                } else if active.contains(&side) {
                    blocked_reason = Some("SAME_DIRECTION_ACTIVE".to_string());
                }
            }
        }
        let would_trigger = crossed && age_ok && after_arm && blocked_reason.is_none() && !already;
        let status = if already {
            "ALREADY_TRIGGERED"
        } else if !age_ok {
            "STALE_CANDLE"
        } else if !after_arm {
            "WAITING_FOR_NEXT_CANDLE"
        } else if blocked_reason.is_some() {
            "BLOCKED"
        } else if would_trigger {
            "TRIGGERED_NOW"
        } else {
            "WAITING"
        }
        .to_string();

        let preview_entry = latest
            .as_ref()
            .map(|candle| round2(candle.close))
            .or_else(|| scenario.entry.or(scenario.trigger_price))
            .filter(|entry| entry.is_finite() && *entry > 0.0);
        let (preview_entry, preview_stop_loss, preview_take_profit_1, preview_take_profit_2) =
            match (side_for(&scenario), preview_entry) {
                (Some(side), Some(entry)) => {
                    let dir = if side == SignalType::Buy { 1.0 } else { -1.0 };
                    (
                        Some(entry),
                        Some(round2(entry - dir * DAILY_SIGNAL_SL_POINTS)),
                        Some(round2(
                            entry + dir * DAILY_SIGNAL_SL_POINTS * DAILY_SIGNAL_TP1_R,
                        )),
                        Some(round2(
                            entry + dir * DAILY_SIGNAL_SL_POINTS * DAILY_SIGNAL_TP2_R,
                        )),
                    )
                }
                _ => (
                    scenario.entry.or(scenario.trigger_price),
                    scenario.stop_loss,
                    scenario.take_profit_1,
                    scenario.take_profit_2,
                ),
            };
        scenarios.push(DailySignalPreviewScenario {
            role: scenario.role.clone(),
            scenario_id: scenario.id.clone(),
            bias: scenario.bias.clone(),
            trigger_price: scenario.trigger_price,
            trigger_direction: scenario.trigger_direction.clone(),
            entry: preview_entry,
            stop_loss: preview_stop_loss,
            take_profit_1: preview_take_profit_1,
            take_profit_2: preview_take_profit_2,
            valid: scenario.valid,
            confidence: scenario.confidence,
            status,
            would_trigger,
            blocked_reason,
            citation,
            message_preview,
        });
    }

    DailySignalPreview {
        enabled: config.daily_plan_signal_enabled,
        slot_key: plan.slot_key.clone(),
        session_label: plan.session_label.clone(),
        generated_at: plan.generated_at,
        valid_until: plan.valid_until,
        primary_confidence,
        latest_candle: latest.map(|candle| PreviewCandle {
            timestamp: candle.timestamp,
            close: candle.close,
            high: candle.high,
            low: candle.low,
        }),
        previous_candle: previous.map(|candle| PreviewCandle {
            timestamp: candle.timestamp,
            close: candle.close,
            high: candle.high,
            low: candle.low,
        }),
        active_sides: active_names,
        scenarios,
        note: "Preview only: không chèn signal, không gửi Telegram. message_preview là hypothetical format.".to_string(),
    }
}

/// Spawn the Daily View signal worker.
pub fn spawn_daily_signal_worker(state: AppState) {
    tokio::spawn(async move {
        info!(
            "🎯 [Daily Signal] Worker khởi động (30s; Daily View PRIMARY+ALTERNATE, scalp-only)."
        );
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(DAILY_SIGNAL_INTERVAL_SECS));
        loop {
            interval.tick().await;
            evaluate_daily_signals(&state).await;
        }
    });
}

/// Format the scalp alert. Public for tests and reuse.
pub fn format_daily_signal_message(signal: &Signal, citation: &str) -> String {
    TelegramNotifier::format_daily_signal_message(signal, citation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Candle;
    use chrono::TimeZone;

    fn scenario(role: &str, id: &str, bias: &str, trigger: f64) -> Scenario {
        Scenario {
            id: id.to_string(),
            name: id.to_string(),
            bias: bias.to_string(),
            trigger: "test".to_string(),
            condition: "test".to_string(),
            entry: Some(trigger),
            stop_loss: Some(if bias == "BULLISH" {
                trigger - 20.0
            } else {
                trigger + 20.0
            }),
            take_profit_1: Some(if bias == "BULLISH" {
                trigger + 20.0
            } else {
                trigger - 20.0
            }),
            take_profit_2: Some(if bias == "BULLISH" {
                trigger + 40.0
            } else {
                trigger - 40.0
            }),
            risk_reward: Some(2.0),
            trigger_price: Some(trigger),
            trigger_direction: "TOUCH".to_string(),
            trigger_timeframe: "M15".to_string(),
            invalidation: "test".to_string(),
            confidence: 80,
            macro_alignment: "ALIGNED".to_string(),
            valid: true,
            role: role.to_string(),
            priority: 100,
            notes: vec![],
        }
    }

    fn candle(close: f64, high: f64, low: f64) -> Candle {
        Candle {
            timestamp: 1_800_000_000_000,
            open: close,
            high,
            low,
            close,
            volume: 1.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }
    }

    #[test]
    fn actionable_scenarios_keep_primary_and_alternate_only() {
        let mut watchlist = scenario("WATCHLIST", "bullish_bounce", "BULLISH", 100.0);
        watchlist.role = "WATCHLIST".to_string();
        let scenarios = vec![
            scenario("PRIMARY", "bearish_breakdown", "BEARISH", 100.0),
            scenario("ALTERNATE", "bullish_breakout", "BULLISH", 110.0),
            watchlist,
        ];
        let actionable = actionable_scenarios(&scenarios);
        assert_eq!(actionable.len(), 2);
        assert_eq!(actionable[0].role, "PRIMARY");
        assert_eq!(actionable[1].role, "ALTERNATE");
    }

    #[test]
    fn touch_requires_close_confirmation() {
        let bullish = scenario("PRIMARY", "bullish_bounce", "BULLISH", 100.0);
        assert!(trigger_confirmed(&bullish, &candle(101.0, 102.0, 99.0)));
        assert!(!trigger_confirmed(&bullish, &candle(99.0, 102.0, 99.0)));

        let bearish = scenario("PRIMARY", "bearish_rejection", "BEARISH", 100.0);
        assert!(trigger_confirmed(&bearish, &candle(99.0, 101.0, 98.0)));
        assert!(!trigger_confirmed(&bearish, &candle(101.0, 101.0, 98.0)));
    }

    fn plan() -> DailyPlan {
        DailyPlan {
            slot_key: "2026-11-26:1400".to_string(),
            generated_at: chrono::Utc
                .with_ymd_and_hms(2026, 11, 26, 7, 0, 0)
                .single()
                .expect("time"),
            valid_until: chrono::Utc
                .with_ymd_and_hms(2026, 11, 26, 13, 30, 0)
                .single()
                .expect("time"),
            session_label: "London brief".to_string(),
            scenarios: crate::scenarios::ScenarioResponse {
                status: "ok".to_string(),
                generated_at: "2026-11-26T07:00:00Z".to_string(),
                price: None,
                source: "EXNESS".to_string(),
                volume_source: "EXNESS_TICK".to_string(),
                market: None,
                scenarios: vec![],
                warnings: vec![],
            },
        }
    }

    #[test]
    fn session_brief_key_matches_plan_label() {
        let mut p = plan();
        assert_eq!(
            session_brief_key(&p),
            Some("SESSION_LONDON_2026-11-26".to_string())
        );
        p.session_label = "New York brief".to_string();
        assert_eq!(
            session_brief_key(&p),
            Some("SESSION_NEW_YORK_2026-11-26".to_string())
        );
        p.session_label = "Morning".to_string();
        assert_eq!(
            session_brief_key(&p),
            Some("SESSION_MORNING_2026-11-26".to_string())
        );
    }

    #[test]
    fn build_signal_uses_fixed_sl15_tp_2r3r_and_citation() {
        let scenario = scenario("PRIMARY", "bearish_breakdown", "BEARISH", 100.0);
        let signal = build_signal(
            &BotConfig::default(),
            &plan(),
            &scenario,
            &candle(99.0, 101.0, 98.0),
            "EXNESS",
            "Nguồn: Daily View 14:00 26/11/2026 (London brief) · PRIMARY · bearish_breakdown",
            Utc::now(),
        )
        .expect("signal");
        assert_eq!(signal.signal_type, SignalType::Sell);
        assert_eq!(signal.entry_price, 99.0);
        assert_eq!(signal.stop_loss, 114.0);
        assert_eq!(signal.take_profit_1, 69.0);
        assert_eq!(signal.take_profit_2, 54.0);
        assert_eq!(signal.risk_points, 15.0);
        assert_eq!(signal.reward_points_tp1, 30.0);
        assert_eq!(signal.reward_points_tp2, 45.0);
        assert_eq!(signal.risk_reward_ratio, 3.0);
        assert_eq!(signal.invalidation_price, None);
        assert!(signal.dedup_key.starts_with("DAILY_"));
        assert!(signal.price_action_notes.contains("Daily View 14:00"));
        assert_eq!(signal.recommended_lot_size, 0.0);
        assert_eq!(signal.risk_amount_usd, 0.0);
        assert_eq!(signal.ledger(), crate::models::LEDGER_LEGACY);
        assert!(signal.entry_reason.contains("PRIMARY bearish_breakdown"));
        assert!(signal.entry_reason.contains("M15 close"));
        assert!(signal.sl_reason.contains("SL 15"));
        assert!(signal.sl_reason.contains("114.00"));
    }

    #[test]
    fn build_signal_ignores_scenario_invalidation_price() {
        let mut scenario = scenario("PRIMARY", "bearish_breakdown", "BEARISH", 100.0);
        scenario.invalidation = "Đóng M15 trở lại trên 105.25".to_string();
        let signal = build_signal(
            &BotConfig::default(),
            &plan(),
            &scenario,
            &candle(99.0, 101.0, 98.0),
            "EXNESS",
            "test",
            Utc::now(),
        )
        .expect("signal");
        assert_eq!(signal.invalidation_price, None);
    }

    #[test]
    fn build_signal_ignores_invalidation_on_profit_side() {
        let mut scenario = scenario("PRIMARY", "bullish_breakout", "BULLISH", 100.0);
        scenario.invalidation = "Đóng M15 trở lại dưới 105.00".to_string();
        let signal = build_signal(
            &BotConfig::default(),
            &plan(),
            &scenario,
            &candle(99.0, 101.0, 98.0),
            "EXNESS",
            "test",
            Utc::now(),
        )
        .expect("signal");
        assert_eq!(signal.invalidation_price, None);
    }

    #[test]
    fn build_signal_uses_fixed_15_levels_regardless_of_scenario_tp2() {
        let mut scenario = scenario("PRIMARY", "bearish_breakdown", "BEARISH", 100.0);
        scenario.take_profit_2 = Some(10.0); // 90 structural points -> zone clamp 50
        let signal = build_signal(
            &BotConfig::default(),
            &plan(),
            &scenario,
            &candle(99.0, 101.0, 98.0),
            "EXNESS",
            "Nguồn: Daily View 14:00 26/11/2026 (London brief) · PRIMARY · bearish_breakdown",
            Utc::now(),
        )
        .expect("signal");
        assert_eq!(signal.entry_price, 99.0);
        assert_eq!(signal.stop_loss, 114.0);
        assert_eq!(signal.take_profit_1, 69.0);
        assert_eq!(signal.take_profit_2, 54.0);
        assert_eq!(signal.risk_points, 15.0);
        assert_eq!(signal.risk_reward_ratio, 3.0);
    }

    #[test]
    fn citation_names_the_daily_slot_and_trigger_close() {
        let scenario = scenario("PRIMARY", "bearish_breakdown", "BEARISH", 100.0);
        let citation = citation_for(&plan(), &scenario, &candle(99.0, 101.0, 98.0));
        assert!(citation.contains("Daily View 14:00 26/11/2026"));
        assert!(citation.contains("London brief"));
        assert!(citation.contains("PRIMARY · bearish_breakdown"));
        assert!(citation.contains("14:00–20:30 VN"));
        assert!(citation.contains("M15 close"));
    }

    #[test]
    fn active_daily_signal_is_normalized_to_fixed_15_levels() {
        let mut signal = sample_signal_for_lock();
        signal.dedup_key = "DAILY_XAUUSD_M15_2026-11-27_0700_bullish_breakout".to_string();
        signal.status = SignalStatus::Active;
        signal.signal_type = SignalType::Buy;
        signal.entry_price = 100.0;
        signal.stop_loss = 50.0;
        signal.take_profit_1 = 200.0;
        signal.take_profit_2 = 300.0;
        signal.risk_points = 50.0;
        signal.invalidation_price = Some(95.0);
        assert!(normalize_active_daily_signal(&mut signal));
        assert_eq!(signal.stop_loss, 85.0);
        assert_eq!(signal.take_profit_1, 130.0);
        assert_eq!(signal.take_profit_2, 145.0);
        assert_eq!(signal.risk_points, 15.0);
        assert_eq!(signal.reward_points_tp1, 30.0);
        assert_eq!(signal.reward_points_tp2, 45.0);
        assert_eq!(signal.risk_reward_ratio, 3.0);
        assert_eq!(signal.invalidation_price, None);
    }

    #[test]
    fn daily_direction_lock_ignores_legacy_active_until_legacy_enabled() {
        let daily = Signal {
            dedup_key: "DAILY_XAUUSD_M15_2026-11-26_1400_bearish_breakdown".to_string(),
            signal_type: SignalType::Sell,
            status: SignalStatus::Active,
            ..sample_signal_for_lock()
        };
        let legacy = Signal {
            dedup_key: "XAU/USD_M15_1".to_string(),
            signal_type: SignalType::Buy,
            status: SignalStatus::Active,
            ..sample_signal_for_lock()
        };
        let signals = vec![daily, legacy];
        assert_eq!(active_sides(&signals, false), vec![SignalType::Sell]);
        assert_eq!(
            active_sides(&signals, true),
            vec![SignalType::Sell, SignalType::Buy]
        );
    }

    #[test]
    fn active_sides_includes_rsi50_for_cross_stream_lock() {
        let daily = Signal {
            dedup_key: "DAILY_XAUUSD_M15_2026-11-26_1400_bearish_breakdown".to_string(),
            signal_type: SignalType::Sell,
            status: SignalStatus::Active,
            ..sample_signal_for_lock()
        };
        let rsi50 = Signal {
            dedup_key: "RSI50SWING_1790000000_SELL".to_string(),
            signal_type: SignalType::Sell,
            status: SignalStatus::Active,
            ..sample_signal_for_lock()
        };
        let simulated = Signal {
            dedup_key: "RSI50SWING_1790000001_SELL".to_string(),
            signal_type: SignalType::Sell,
            status: SignalStatus::Active,
            is_simulated: true,
            ledger_key: String::new(),
            entry_reason: String::new(),
            sl_reason: String::new(),
            ..sample_signal_for_lock()
        };
        let signals = vec![daily, rsi50, simulated];
        assert_eq!(
            active_sides(&signals, false),
            vec![SignalType::Sell, SignalType::Sell]
        );
    }

    fn sample_signal_for_lock() -> Signal {
        Signal {
            id: "SIG-LOCK".to_string(),
            symbol: "XAU/USD".to_string(),
            signal_type: SignalType::Buy,
            timeframe: Timeframe::M15,
            entry_price: 100.0,
            stop_loss: 90.0,
            take_profit_1: 110.0,
            take_profit_2: 120.0,
            risk_points: 10.0,
            reward_points_tp1: 10.0,
            reward_points_tp2: 20.0,
            risk_reward_ratio: 2.0,
            volume_surge_ratio: 0.0,
            recommended_lot_size: 0.0,
            risk_amount_usd: 0.0,
            potential_profit_tp1_usd: 0.0,
            potential_profit_tp2_usd: 0.0,
            price_action_notes: String::new(),
            volume_analysis_notes: String::new(),
            full_rationale: String::new(),
            status: SignalStatus::Active,
            created_at: Utc::now(),
            telegram_message_id: None,
            dedup_key: "SIG-LOCK".to_string(),
            candle_timestamp: 0,
            tp1_hit_candle_timestamp: None,
            is_simulated: false,
            ledger_key: String::new(),
            entry_reason: String::new(),
            sl_reason: String::new(),
            confluence_score: 0,
            outcome_at: None,
            invalidation_price: None,
            exit_price: None,
            entry_type: EntryType::Market,
            candle_close_price: 100.0,
            live_market_price: Some(100.0),
            retest_limit_price: None,
            data_source: "TEST".to_string(),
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

    #[test]
    fn daily_session_gate_and_preview_agree_at_vietnam_session_boundaries() {
        let mut plan = plan();
        plan.scenarios.scenarios = vec![scenario("PRIMARY", "bullish_breakout", "BULLISH", 100.0)];
        for (day, hour, minute, enabled, expected) in [
            (26, 21, 59, true, true),  // 04:59 VN
            (26, 22, 0, true, false),  // 05:00 VN
            (26, 22, 30, true, false), // 05:30 VN
            (26, 23, 59, true, false), // 06:59 VN
            (27, 0, 30, true, false),  // 07:30 VN
            (27, 1, 0, true, true),    // 08:00 VN
            (26, 22, 30, false, true),
            (28, 0, 0, false, false), // Saturday even with filtering off
        ] {
            let now = Utc
                .with_ymd_and_hms(2026, 11, day, hour, minute, 0)
                .unwrap();
            let config = BotConfig {
                session_filter_enabled: enabled,
                ..BotConfig::default()
            };
            assert_eq!(
                daily_session_open(now, &config),
                expected,
                "{now} filter={enabled}"
            );
            plan.generated_at = now - chrono::Duration::hours(1);
            plan.valid_until = now + chrono::Duration::hours(1);
            let mut bar = candle(101.0, 102.0, 99.0);
            bar.timestamp = now.timestamp_millis() - Timeframe::M15.duration_millis();
            let preview = preview_daily_signal(
                &plan,
                &[bar],
                &[],
                &DailySignalState::default(),
                &config,
                "TEST",
                now,
            );
            let item = &preview.scenarios[0];
            assert_eq!(item.would_trigger, expected);
            assert_eq!(
                item.blocked_reason.as_deref(),
                (!expected).then_some("OFF_SESSION")
            );
        }
    }

    #[test]
    fn build_signal_anchors_levels_to_signal_candle_close() {
        let scenario = scenario("PRIMARY", "bearish_breakdown", "BEARISH", 100.0);
        let signal = build_signal(
            &BotConfig::default(),
            &plan(),
            &scenario,
            &candle(99.0, 101.0, 98.0),
            "EXNESS",
            "test citation",
            Utc::now(),
        )
        .expect("signal");
        assert_eq!(signal.entry_price, 99.0);
        assert_eq!(signal.stop_loss, 114.0);
        assert_eq!(signal.take_profit_1, 69.0);
        assert_eq!(signal.take_profit_2, 54.0);
        assert_eq!(signal.entry_type, EntryType::Market);
        assert!(signal.sl_reason.contains("entry 99.00"));
        assert!(!signal
            .management_note
            .as_deref()
            .unwrap_or("")
            .contains("SL20"));
    }

    #[test]
    fn preview_reports_waiting_trigger_and_hypothetical_message() {
        let mut plan = plan();
        plan.scenarios.scenarios = vec![scenario("PRIMARY", "bullish_breakout", "BULLISH", 100.0)];
        let candle = candle(99.0, 101.0, 98.0);
        let daily = DailySignalState {
            slot_key: plan.slot_key.clone(),
            ..DailySignalState::default()
        };
        let preview = preview_daily_signal(
            &plan,
            &[candle],
            &[],
            &daily,
            &BotConfig::default(),
            "EXNESS",
            Utc::now(),
        );
        assert_eq!(preview.scenarios.len(), 1);
        assert!(!preview.scenarios[0].would_trigger);
        assert_eq!(preview.scenarios[0].entry, Some(99.0));
        assert_eq!(preview.scenarios[0].stop_loss, Some(84.0));
        assert_eq!(preview.scenarios[0].take_profit_1, Some(129.0));
        assert_eq!(preview.scenarios[0].take_profit_2, Some(144.0));
        assert!(preview.scenarios[0]
            .message_preview
            .as_deref()
            .unwrap_or("")
            .contains("Daily View 14:00"));
    }

    #[test]
    fn trigger_crossed_requires_a_fresh_cross() {
        let bearish = scenario("PRIMARY", "bearish_breakdown", "BEARISH", 100.0);
        let already_below = candle(99.0, 100.0, 98.0);
        let fresh_break = candle(99.0, 101.0, 98.0);
        assert!(!trigger_crossed(
            &bearish,
            Some(&already_below),
            &fresh_break
        ));
        assert!(trigger_crossed(
            &bearish,
            Some(&candle(101.0, 102.0, 100.0)),
            &fresh_break
        ));
    }

    #[test]
    fn plans_match_when_both_roles_keep_the_same_trigger() {
        let old = vec![
            scenario("PRIMARY", "bearish_breakdown", "BEARISH", 100.0),
            scenario("ALTERNATE", "bullish_breakout", "BULLISH", 110.0),
        ];
        let near = vec![
            scenario("PRIMARY", "bearish_breakdown", "BEARISH", 104.0),
            scenario("ALTERNATE", "bullish_breakout", "BULLISH", 108.0),
        ];
        let far = vec![
            scenario("PRIMARY", "bearish_breakdown", "BEARISH", 120.0),
            scenario("ALTERNATE", "bullish_breakout", "BULLISH", 110.0),
        ];
        assert!(plans_match(&old, &near, Some(30.0)));
        assert!(!plans_match(&old, &far, Some(30.0)));
    }

    #[test]
    fn slot_key_parses_vietnam_time_to_utc() {
        let expected = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        assert_eq!(slot_key_utc("2026-12-01:0700"), Some(expected));
        assert_eq!(slot_key_utc("bad-key"), None);
    }

    #[test]
    fn carried_plan_expires_after_three_hours() {
        let origin = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let before = origin + Duration::minutes(179);
        let after = origin + Duration::minutes(181);

        assert!(!carried_plan_expired(
            Some("2026-12-01:0700"),
            Some(origin),
            before
        ));
        assert!(carried_plan_expired(
            Some("2026-12-01:0700"),
            Some(origin),
            after
        ));
        assert!(!carried_plan_expired(None, Some(origin), after));
    }

    #[test]
    fn carried_plan_age_restarts_at_the_confirming_slot() {
        // 07:00 VN plan carried into the 14:30 VN London slot.
        let morning = Utc.with_ymd_and_hms(2026, 12, 16, 0, 0, 0).unwrap();
        let london = Utc.with_ymd_and_hms(2026, 12, 16, 7, 30, 0).unwrap();
        let origin = refreshed_carry_origin(Some("2026-12-16:0700"), Some(morning), london);
        assert_eq!(origin, Some(london));
        // 15:20 VN: the re-confirmed London plan is still eligible.
        let now = london + Duration::minutes(50);
        assert!(!carried_plan_expired(Some("2026-12-16:0700"), origin, now));
        // Never moves backwards; a non-carried plan is untouched.
        assert_eq!(
            refreshed_carry_origin(Some("x"), Some(london), morning),
            Some(london)
        );
        assert_eq!(
            refreshed_carry_origin(None, Some(morning), london),
            Some(morning)
        );
    }

    #[test]
    fn failed_side_blocks_opposite_only() {
        assert!(failed_side_blocks(Some("SELL"), SignalType::Buy));
        assert!(!failed_side_blocks(Some("SELL"), SignalType::Sell));
        assert!(failed_side_blocks(Some("BUY"), SignalType::Sell));
        assert!(!failed_side_blocks(None, SignalType::Buy));
    }
}
