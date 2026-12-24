//! RSI50 divergence-pullback shadow research.
//!
//! Thesis:
//! 1. H4 RSI divergence marks weakening momentum. The forward variant is
//!    H4-only (`rsi50_shadow_h4_only=true`); H1 fallback was removed after the
//!    2022–2026 backtest showed H1 negative.
//! 2. Wait for M15 RSI to pull back into 45..55.
//! 3. Require price reaction at EMA50 or a dynamic S/R level.
//! 4. Trigger only on a closed M15 rejection candle, with HTF/macro context.
//!
//! This module is **journal-only**: it never inserts a Signal, never sends
//! Telegram, never touches the kill switch or the Daily View signal engine.
//! Results live in `data/rsi50_shadow.jsonl` and are exposed read-only.

use crate::analyzer::GoldMarketAnalyzer;
use crate::api::AppState;
use crate::macro_flow::{align_signal_with_macro_flow, MacroFlowSnapshot};
use crate::market_context::MarketContext;
use crate::models::{BotConfig, Candle, SignalType, SupportResistanceZone, Timeframe};
use crate::rsi::{divergence_label, rsi_snapshot, RsiDivergence};
use crate::signal_validation::allowed_risk_bounds;
use crate::storage::PersistentStore;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration as StdDuration;
use tracing::{info, warn};

pub const SHADOW_INTERVAL_SECS: u64 = 30;
const STALE_MINUTES: i64 = 20;
pub const MAX_ARM_BARS: i64 = 24; // 6 hours of M15
pub const MAX_TRADE_BARS: i64 = 48; // 12 hours of M15
pub const RSI_PULLBACK_MIN: f64 = 45.0;
pub const RSI_PULLBACK_MAX: f64 = 55.0;
pub const ZONE_TOLERANCE_ATR: f64 = 0.35;
pub const ZONE_TOLERANCE_MAX_POINTS: f64 = 12.0;
pub const MIN_RR: f64 = 2.0;
pub const MIN_RISK_POINTS: f64 = 3.0;
pub const MAX_RISK_POINTS: f64 = 35.0;
pub const DIVERGENCE_COOLDOWN_MINUTES: i64 = 12 * 60;

const STATUS_ARMED: &str = "ARMED";
const STATUS_TRIGGERED: &str = "TRIGGERED";
const OUTCOME_TP1: &str = "TP1";
const OUTCOME_SL: &str = "SL";
const OUTCOME_TIMEOUT: &str = "TIMEOUT";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelsMode {
    Rsi50,
    SwingSr,
    Swing20,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rsi50Setup {
    pub id: String,
    pub direction: String, // BUY | SELL
    pub divergence_tf: String,
    pub divergence_direction: String,
    pub detected_at: DateTime<Utc>,
    pub detected_candle: i64,
    pub expires_candle: i64,
    pub rsi_at_detect: f64,
    pub rsi_pullback_seen: bool,
    pub pullback_at: Option<DateTime<Utc>>,
    pub zone_kind: Option<String>,
    pub zone_price: Option<f64>,
    pub entry: Option<f64>,
    pub stop_loss: Option<f64>,
    pub take_profit_1: Option<f64>,
    pub take_profit_2: Option<f64>,
    pub risk_reward: Option<f64>,
    pub trigger_candle: Option<i64>,
    pub trigger_at: Option<DateTime<Utc>>,
    pub status: String,
    pub outcome: Option<String>,
    pub outcome_at: Option<DateTime<Utc>>,
    pub r_multiple: Option<f64>,
    pub notes: Vec<String>,
}

impl Rsi50Setup {
    pub(crate) fn side(&self) -> Option<SignalType> {
        match self.direction.as_str() {
            "BUY" => Some(SignalType::Buy),
            "SELL" => Some(SignalType::Sell),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Rsi50ShadowState {
    #[serde(default)]
    pub active: Option<Rsi50Setup>,
    #[serde(default)]
    pub last_eval_candle: Option<i64>,
    #[serde(default)]
    pub last_divergence_key: Option<String>,
    #[serde(default)]
    pub last_divergence_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub live_signal_id: Option<String>,
    #[serde(default)]
    pub live_tp1_hit: bool,
    #[serde(default)]
    pub live_last_candle: Option<i64>,
    #[serde(default)]
    pub last_skip_reason: Option<String>,
    #[serde(default)]
    pub last_skip_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rsi50ShadowEvent {
    pub at: DateTime<Utc>,
    pub event: String,
    pub setup_id: String,
    pub direction: String,
    pub divergence_tf: String,
    pub price: Option<f64>,
    pub rsi: Option<f64>,
    pub zone_kind: Option<String>,
    pub zone_price: Option<f64>,
    pub entry: Option<f64>,
    pub stop_loss: Option<f64>,
    pub take_profit_1: Option<f64>,
    pub take_profit_2: Option<f64>,
    pub outcome: Option<String>,
    pub r_multiple: Option<f64>,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct Rsi50ShadowStore {
    state_path: PathBuf,
    journal_path: PathBuf,
}

impl Rsi50ShadowStore {
    pub fn from_env() -> Self {
        Self::from_paths(
            std::env::var("RSI50_SHADOW_STATE_PATH")
                .unwrap_or_else(|_| "data/rsi50_shadow_state.json".to_string()),
            std::env::var("RSI50_SHADOW_JOURNAL_PATH")
                .unwrap_or_else(|_| "data/rsi50_shadow.jsonl".to_string()),
        )
    }

    pub fn from_paths(state_path: impl Into<PathBuf>, journal_path: impl Into<PathBuf>) -> Self {
        Self {
            state_path: state_path.into(),
            journal_path: journal_path.into(),
        }
    }

    pub fn load_state(&self) -> Rsi50ShadowState {
        fs::read_to_string(&self.state_path)
            .ok()
            .and_then(|content| serde_json::from_str(&content).ok())
            .unwrap_or_default()
    }

    pub fn save_state(&self, state: &Rsi50ShadowState) -> Result<(), String> {
        static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
        if let Some(parent) = self.state_path.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp =
            self.state_path
                .with_extension(format!("json.tmp.{}.{}", std::process::id(), counter));
        let payload = serde_json::to_string_pretty(state).map_err(|err| err.to_string())?;
        fs::write(&temp, payload).map_err(|err| err.to_string())?;
        fs::rename(&temp, &self.state_path).map_err(|err| err.to_string())
    }

    pub fn append(&self, event: &Rsi50ShadowEvent) -> Result<(), String> {
        if let Some(parent) = self.journal_path.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        let line = serde_json::to_string(event).map_err(|err| err.to_string())?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.journal_path)
            .map_err(|err| err.to_string())?;
        writeln!(file, "{line}").map_err(|err| err.to_string())
    }

    pub fn load_events(&self) -> Vec<Rsi50ShadowEvent> {
        fs::read_to_string(&self.journal_path)
            .ok()
            .map(|content| {
                content
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Rsi50ShadowEvent>(line).ok())
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Round TP1 to cents on the profit side so cent rounding can never push the
/// reward/risk below `min_rr` (e.g. 1.9999R being rejected by strict validation).
pub(crate) fn round_tp1_outward(entry: f64, stop_loss: f64, side: SignalType, min_rr: f64) -> f64 {
    let entry = round2(entry);
    let stop_loss = round2(stop_loss);
    let risk = (entry - stop_loss).abs();
    match side {
        SignalType::Buy => {
            let raw = entry + risk * min_rr;
            ((raw * 100.0) - 1e-9).ceil() / 100.0
        }
        SignalType::Sell => {
            let raw = entry - risk * min_rr;
            ((raw * 100.0) + 1e-9).floor() / 100.0
        }
    }
}

fn divergence_key(tf: &str, direction: RsiDivergence) -> String {
    format!("{}:{}", tf, divergence_label(direction))
}

/// Pick H4 divergence context. In the default forward variant H1 is only used
/// as a conflict veto; H1 fallback is disabled.
pub fn select_divergence(
    context: &MarketContext,
    h4_only: bool,
) -> Option<(String, RsiDivergence)> {
    let h4 = context
        .rsi_h4
        .as_ref()
        .map(|snapshot| snapshot.divergence)
        .unwrap_or(RsiDivergence::None);
    let h1 = context
        .rsi_h1
        .as_ref()
        .map(|snapshot| snapshot.divergence)
        .unwrap_or(RsiDivergence::None);
    match (h4, h1) {
        (RsiDivergence::Bullish, RsiDivergence::Bearish)
        | (RsiDivergence::Bearish, RsiDivergence::Bullish) => None,
        (RsiDivergence::Bullish, _) => Some(("H4".to_string(), RsiDivergence::Bullish)),
        (RsiDivergence::Bearish, _) => Some(("H4".to_string(), RsiDivergence::Bearish)),
        (RsiDivergence::None, RsiDivergence::Bullish) if !h4_only => {
            Some(("H1".to_string(), RsiDivergence::Bullish))
        }
        (RsiDivergence::None, RsiDivergence::Bearish) if !h4_only => {
            Some(("H1".to_string(), RsiDivergence::Bearish))
        }
        _ => None,
    }
}

pub fn direction_for(divergence: RsiDivergence) -> Option<SignalType> {
    match divergence {
        RsiDivergence::Bullish => Some(SignalType::Buy),
        RsiDivergence::Bearish => Some(SignalType::Sell),
        RsiDivergence::None | RsiDivergence::HiddenBullish | RsiDivergence::HiddenBearish => None,
    }
}

pub fn htf_allows(context: &MarketContext, side: SignalType) -> bool {
    match side {
        SignalType::Buy => {
            !(context.d1.bias.eq_ignore_ascii_case("BEARISH")
                && context.h4.bias.eq_ignore_ascii_case("BEARISH"))
        }
        SignalType::Sell => {
            !(context.d1.bias.eq_ignore_ascii_case("BULLISH")
                && context.h4.bias.eq_ignore_ascii_case("BULLISH"))
        }
    }
}

pub fn macro_allows(macro_flow: Option<&MacroFlowSnapshot>, side: SignalType) -> bool {
    let alignment = align_signal_with_macro_flow(side.as_str(), macro_flow).alignment;
    !alignment.eq_ignore_ascii_case("COUNTER")
}

#[derive(Debug, Clone)]
pub struct ZoneCandidate {
    pub kind: String,
    pub price: f64,
}

pub fn select_zone(
    context: &MarketContext,
    side: SignalType,
    price: f64,
    h4_atr: f64,
) -> Option<ZoneCandidate> {
    if !price.is_finite() || price <= 0.0 || !h4_atr.is_finite() || h4_atr <= 0.0 {
        return None;
    }
    let tolerance = (h4_atr * ZONE_TOLERANCE_ATR).clamp(3.0, ZONE_TOLERANCE_MAX_POINTS);
    let mut candidates = Vec::new();
    let mut push = |kind: &str, value: f64| {
        if value.is_finite() && value > 0.0 {
            candidates.push(ZoneCandidate {
                kind: kind.to_string(),
                price: value,
            });
        }
    };
    match side {
        SignalType::Buy => {
            push("EMA50_H1", context.h1.ema50);
            push("EMA50_H4", context.h4.ema50);
            push("SUPPORT_H1", context.h1.nearest_support.unwrap_or(f64::NAN));
            push("SUPPORT_H4", context.h4.nearest_support.unwrap_or(f64::NAN));
        }
        SignalType::Sell => {
            push("EMA50_H1", context.h1.ema50);
            push("EMA50_H4", context.h4.ema50);
            push(
                "RESISTANCE_H1",
                context.h1.nearest_resistance.unwrap_or(f64::NAN),
            );
            push(
                "RESISTANCE_H4",
                context.h4.nearest_resistance.unwrap_or(f64::NAN),
            );
        }
    }
    candidates
        .into_iter()
        .filter(|zone| (price - zone.price).abs() <= tolerance)
        .min_by(|left, right| {
            (price - left.price)
                .abs()
                .total_cmp(&(price - right.price).abs())
        })
}

pub fn rejection_at_zone(
    candle: &Candle,
    previous: Option<&Candle>,
    zone: &ZoneCandidate,
    side: SignalType,
    tolerance: f64,
) -> bool {
    let body = candle.body_size();
    if body <= 0.0 {
        return false;
    }
    match side {
        SignalType::Buy => {
            let touched = candle.low <= zone.price + tolerance;
            let closed_back = candle.close > zone.price;
            let bullish = candle.close > candle.open;
            let lower_rejection = candle.lower_wick() >= body * 0.5;
            let engulfing = previous.is_some_and(|previous| {
                previous.close < previous.open
                    && candle.close > previous.open
                    && candle.open < previous.close
            });
            touched && closed_back && bullish && (lower_rejection || engulfing)
        }
        SignalType::Sell => {
            let touched = candle.high >= zone.price - tolerance;
            let closed_back = candle.close < zone.price;
            let bearish = candle.close < candle.open;
            let upper_rejection = candle.upper_wick() >= body * 0.5;
            let engulfing = previous.is_some_and(|previous| {
                previous.close > previous.open
                    && candle.close < previous.open
                    && candle.open > previous.close
            });
            touched && closed_back && bearish && (upper_rejection || engulfing)
        }
    }
}

fn swing_low(candles: &[Candle], lookback: usize) -> f64 {
    candles
        .iter()
        .rev()
        .take(lookback)
        .map(|candle| candle.low)
        .fold(f64::INFINITY, f64::min)
}

fn swing_high(candles: &[Candle], lookback: usize) -> f64 {
    candles
        .iter()
        .rev()
        .take(lookback)
        .map(|candle| candle.high)
        .fold(f64::NEG_INFINITY, f64::max)
}

/// Build the shadow trade levels. Returns `(entry, sl, tp1, tp2, risk, rr)`.
pub fn build_levels(
    candles: &[Candle],
    side: SignalType,
    entry: f64,
    zone_price: f64,
    h4_atr: f64,
) -> Option<(f64, f64, f64, f64, f64, f64)> {
    if !entry.is_finite() || entry <= 0.0 || !h4_atr.is_finite() || h4_atr <= 0.0 {
        return None;
    }
    let entry = round2(entry);
    let buffer = (h4_atr * 0.08).clamp(2.0, 6.0);
    let stop_loss = match side {
        SignalType::Buy => {
            let swing = swing_low(candles, 8);
            round2(zone_price.min(swing).min(entry) - buffer)
        }
        SignalType::Sell => {
            let swing = swing_high(candles, 8);
            round2(zone_price.max(swing).max(entry) + buffer)
        }
    };
    let risk = (entry - stop_loss).abs();
    if !(MIN_RISK_POINTS..=MAX_RISK_POINTS).contains(&risk) {
        return None;
    }
    let tp1 = round_tp1_outward(entry, stop_loss, side, MIN_RR);
    let tp2 = match side {
        SignalType::Buy => round2(entry + risk * 3.0),
        SignalType::Sell => round2(entry - risk * 3.0),
    };
    if match side {
        SignalType::Buy => tp2 <= tp1 + 0.01,
        SignalType::Sell => tp2 >= tp1 - 0.01,
    } {
        return None;
    }
    let rr = (tp2 - entry).abs() / risk;
    if rr + 1e-9 < MIN_RR {
        return None;
    }
    Some((
        entry,
        round2(stop_loss),
        tp1,
        tp2,
        round2(risk),
        (rr * 100.0).round() / 100.0,
    ))
}

fn select_structural_tp2(
    is_buy: bool,
    entry: f64,
    take_profit_1: f64,
    risk: f64,
    zones: &[SupportResistanceZone],
) -> f64 {
    if is_buy {
        let candidate = zones
            .iter()
            .map(|zone| round2(zone.price - 1.0))
            .filter(|price| *price > take_profit_1 + 0.01)
            .min_by(f64::total_cmp);
        if let Some(price) = candidate {
            return price;
        }
        round2(entry + (3.0 * risk).max((take_profit_1 - entry).abs() + 0.5))
    } else {
        let candidate = zones
            .iter()
            .map(|zone| round2(zone.price + 1.0))
            .filter(|price| *price < take_profit_1 - 0.01)
            .max_by(f64::total_cmp);
        if let Some(price) = candidate {
            return price;
        }
        round2(entry - (3.0 * risk).max((entry - take_profit_1).abs() + 0.5))
    }
}

/// Legacy swing structural levels for a live RSI50 entry.
/// Returns `(entry, stop_loss, tp1, tp2, risk)`.
pub fn build_swing_levels(
    candles: &[Candle],
    side: SignalType,
    entry: f64,
    mode: LevelsMode,
) -> Option<(f64, f64, f64, f64, f64)> {
    if candles.len() < 35 || !entry.is_finite() || entry <= 0.0 {
        return None;
    }
    let entry = round2(entry);
    let current = candles.last()?;
    let previous = &candles[..candles.len() - 1];
    let is_buy = matches!(side, SignalType::Buy);
    let (min_risk, max_risk) = allowed_risk_bounds(entry);
    let (supports, resistances) = GoldMarketAnalyzer::detect_dynamic_sr_zones(previous, 30, 2.5);

    let (stop_loss, tp1, tp2) = if is_buy {
        let base_sl = match mode {
            LevelsMode::SwingSr => {
                let support = supports
                    .iter()
                    .filter(|zone| zone.price <= entry)
                    .max_by(|a, b| a.price.total_cmp(&b.price));
                current
                    .low
                    .min(support.map(|zone| zone.min_price).unwrap_or(current.low))
                    - 10.0
            }
            LevelsMode::Swing20 => {
                let window = &candles[candles.len().saturating_sub(20)..];
                window
                    .iter()
                    .map(|candle| candle.low)
                    .fold(f64::INFINITY, f64::min)
                    - 2.5
            }
            LevelsMode::Rsi50 => return None,
        };
        let stop_loss = round2(base_sl);
        let risk = (entry - stop_loss).abs();
        if !(min_risk..=max_risk).contains(&risk) {
            return None;
        }
        let tp1 = round_tp1_outward(entry, stop_loss, side, MIN_RR);
        let tp2 = select_structural_tp2(true, entry, tp1, risk, &resistances);
        (stop_loss, tp1, tp2)
    } else {
        let base_sl = match mode {
            LevelsMode::SwingSr => {
                let resistance = resistances
                    .iter()
                    .filter(|zone| zone.price >= entry)
                    .min_by(|a, b| a.price.total_cmp(&b.price));
                current.high.max(
                    resistance
                        .map(|zone| zone.max_price)
                        .unwrap_or(current.high),
                ) + 10.0
            }
            LevelsMode::Swing20 => {
                let window = &candles[candles.len().saturating_sub(20)..];
                window
                    .iter()
                    .map(|candle| candle.high)
                    .fold(f64::NEG_INFINITY, f64::max)
                    + 2.5
            }
            LevelsMode::Rsi50 => return None,
        };
        let stop_loss = round2(base_sl);
        let risk = (stop_loss - entry).abs();
        if !(min_risk..=max_risk).contains(&risk) {
            return None;
        }
        let tp1 = round_tp1_outward(entry, stop_loss, side, MIN_RR);
        let tp2 = select_structural_tp2(false, entry, tp1, risk, &supports);
        (stop_loss, tp1, tp2)
    };

    let ordered = if is_buy {
        stop_loss < entry && tp1 > entry && tp2 > tp1 + 0.01
    } else {
        stop_loss > entry && tp1 < entry && tp2 < tp1 - 0.01
    };
    if !ordered {
        return None;
    }
    let risk = (entry - stop_loss).abs();
    Some((entry, stop_loss, tp1, tp2, round2(risk)))
}

fn event(
    setup: &Rsi50Setup,
    event: &str,
    price: Option<f64>,
    rsi: Option<f64>,
    outcome: Option<&str>,
    r_multiple: Option<f64>,
    note: &str,
) -> Rsi50ShadowEvent {
    Rsi50ShadowEvent {
        at: Utc::now(),
        event: event.to_string(),
        setup_id: setup.id.clone(),
        direction: setup.direction.clone(),
        divergence_tf: setup.divergence_tf.clone(),
        price,
        rsi,
        zone_kind: setup.zone_kind.clone(),
        zone_price: setup.zone_price,
        entry: setup.entry,
        stop_loss: setup.stop_loss,
        take_profit_1: setup.take_profit_1,
        take_profit_2: setup.take_profit_2,
        outcome: outcome.map(str::to_string),
        r_multiple,
        note: note.to_string(),
    }
}

fn append_event(store: &Rsi50ShadowStore, event: &Rsi50ShadowEvent) {
    if let Err(err) = store.append(event) {
        warn!("⚠️ [RSI50 Shadow] Không ghi được journal: {}", err);
    }
}

fn save_state(store: &Rsi50ShadowStore, state: &Rsi50ShadowState) {
    if let Err(err) = store.save_state(state) {
        warn!("⚠️ [RSI50 Shadow] Không lưu được state: {}", err);
    }
}

pub(crate) fn m15_candles(candles: &[Candle]) -> Vec<Candle> {
    let mut bars: Vec<Candle> = candles
        .iter()
        .filter(|candle| candle.timeframe == Timeframe::M15)
        .cloned()
        .collect();
    bars.sort_by_key(|candle| candle.timestamp);
    bars.dedup_by_key(|candle| candle.timestamp);
    bars
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn arm_setup(
    store: &Rsi50ShadowStore,
    state: &mut Rsi50ShadowState,
    context: &MarketContext,
    bars: &[Candle],
    config: &BotConfig,
    macro_flow: Option<&MacroFlowSnapshot>,
    now: DateTime<Utc>,
    stream_label: &str,
) {
    let Some((tf, divergence)) = select_divergence(context, config.rsi50_shadow_h4_only) else {
        state.last_skip_reason = Some("NO_H1_H4_DIVERGENCE".to_string());
        state.last_skip_at = Some(now);
        return;
    };
    let Some(side) = direction_for(divergence) else {
        return;
    };
    if !htf_allows(context, side) {
        state.last_skip_reason = Some("HTF_OPPOSITE".to_string());
        state.last_skip_at = Some(now);
        return;
    }
    if !macro_allows(macro_flow, side) {
        state.last_skip_reason = Some("MACRO_COUNTER".to_string());
        state.last_skip_at = Some(now);
        return;
    }
    let Some(last) = bars.last() else {
        return;
    };
    let rsi = rsi_snapshot(
        bars,
        config.rsi_period,
        config.rsi_overbought,
        config.rsi_oversold,
        config.rsi_divergence_lookback,
        config.rsi_pivot_k,
    );
    let Some(rsi_value) = rsi.value else {
        return;
    };
    let key = divergence_key(&tf, divergence);
    if state.last_divergence_key.as_deref() == Some(&key)
        && state
            .last_divergence_at
            .map(|at| (now - at).num_minutes() < DIVERGENCE_COOLDOWN_MINUTES)
            .unwrap_or(false)
    {
        state.last_skip_reason = Some("DIVERGENCE_COOLDOWN".to_string());
        state.last_skip_at = Some(now);
        return;
    }
    let setup = Rsi50Setup {
        id: format!(
            "RSI50-{}-{}",
            now.timestamp_millis(),
            match side {
                SignalType::Buy => "BUY",
                SignalType::Sell => "SELL",
            }
        ),
        direction: side.as_str().to_string(),
        divergence_tf: tf.clone(),
        divergence_direction: divergence_label(divergence),
        detected_at: now,
        detected_candle: last.timestamp,
        expires_candle: last.timestamp + MAX_ARM_BARS * Timeframe::M15.duration_millis(),
        rsi_at_detect: round2(rsi_value),
        rsi_pullback_seen: (RSI_PULLBACK_MIN..=RSI_PULLBACK_MAX).contains(&rsi_value),
        pullback_at: (RSI_PULLBACK_MIN..=RSI_PULLBACK_MAX)
            .contains(&rsi_value)
            .then_some(now),
        zone_kind: None,
        zone_price: None,
        entry: None,
        stop_loss: None,
        take_profit_1: None,
        take_profit_2: None,
        risk_reward: None,
        trigger_candle: None,
        trigger_at: None,
        status: STATUS_ARMED.to_string(),
        outcome: None,
        outcome_at: None,
        r_multiple: None,
        notes: vec![
            format!("H1 bias {} · H4 bias {}", context.h1.bias, context.h4.bias),
            format!(
                "Macro {}",
                align_signal_with_macro_flow(side.as_str(), macro_flow).alignment
            ),
        ],
    };
    let armed_event = event(
        &setup,
        "ARMED",
        Some(last.close),
        Some(rsi_value),
        None,
        None,
        "H1/H4 divergence + HTF/macro context; waiting for RSI 45-55 pullback.",
    );
    append_event(store, &armed_event);
    state.last_divergence_key = Some(key);
    state.last_divergence_at = Some(now);
    state.last_skip_reason = None;
    state.last_skip_at = None;
    state.active = Some(setup);
    info!(
        "🧪 [{}] ARMED {} {} {} (RSI {:.1})",
        stream_label,
        state.active.as_ref().map(|s| s.id.as_str()).unwrap_or("-"),
        tf,
        side.as_str(),
        rsi_value
    );
    save_state(store, state);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_armed(
    store: &Rsi50ShadowStore,
    state: &mut Rsi50ShadowState,
    context: &MarketContext,
    bars: &[Candle],
    config: &BotConfig,
    now: DateTime<Utc>,
    in_session: bool,
    levels_mode: LevelsMode,
    stream_label: &str,
) {
    let Some(setup) = state.active.clone() else {
        return;
    };
    let Some(last) = bars.last() else {
        return;
    };
    if last.timestamp > setup.expires_candle {
        let expired = event(
            &setup,
            "EXPIRED",
            Some(last.close),
            None,
            Some("EXPIRED"),
            None,
            "Quá 24 nến M15 chưa có rejection trigger.",
        );
        append_event(store, &expired);
        state.active = None;
        save_state(store, state);
        return;
    }
    let rsi = rsi_snapshot(
        bars,
        config.rsi_period,
        config.rsi_overbought,
        config.rsi_oversold,
        config.rsi_divergence_lookback,
        config.rsi_pivot_k,
    );
    let Some(rsi_value) = rsi.value else {
        return;
    };
    let mut updated = setup.clone();
    if !updated.rsi_pullback_seen && (RSI_PULLBACK_MIN..=RSI_PULLBACK_MAX).contains(&rsi_value) {
        updated.rsi_pullback_seen = true;
        updated.pullback_at = Some(now);
        let pullback_event = event(
            &updated,
            "PULLBACK",
            Some(last.close),
            Some(rsi_value),
            None,
            None,
            "RSI M15 vào vùng 45-55; chờ rejection tại EMA/S/R.",
        );
        append_event(store, &pullback_event);
    }
    if updated.rsi_pullback_seen && in_session {
        let Some(side) = updated.side() else {
            state.active = None;
            save_state(store, state);
            return;
        };
        if let Some(zone) = select_zone(context, side, last.close, context.h4.atr14) {
            let tolerance =
                (context.h4.atr14 * ZONE_TOLERANCE_ATR).clamp(3.0, ZONE_TOLERANCE_MAX_POINTS);
            let previous = if bars.len() >= 2 {
                bars.get(bars.len() - 2)
            } else {
                None
            };
            if rejection_at_zone(last, previous, &zone, side, tolerance) {
                let entry = last.close;
                let levels = match levels_mode {
                    LevelsMode::Rsi50 => {
                        build_levels(bars, side, entry, zone.price, context.h4.atr14)
                            .map(|(entry, sl, tp1, tp2, _risk, rr)| (entry, sl, tp1, tp2, rr))
                    }
                    LevelsMode::SwingSr | LevelsMode::Swing20 => {
                        build_swing_levels(bars, side, entry, levels_mode).map(
                            |(entry, sl, tp1, tp2, risk)| {
                                let rr = (tp2 - entry).abs() / risk.max(1e-9);
                                (entry, sl, tp1, tp2, rr)
                            },
                        )
                    }
                };
                if let Some((entry, stop_loss, tp1, tp2, rr)) = levels {
                    updated.status = STATUS_TRIGGERED.to_string();
                    updated.trigger_candle = Some(last.timestamp);
                    updated.trigger_at = Some(now);
                    updated.zone_kind = Some(zone.kind.clone());
                    updated.zone_price = Some(round2(zone.price));
                    updated.entry = Some(entry);
                    updated.stop_loss = Some(stop_loss);
                    updated.take_profit_1 = Some(tp1);
                    updated.take_profit_2 = Some(tp2);
                    updated.risk_reward = Some(rr);
                    updated.notes.push(format!(
                        "Zone {} {:.2} · tolerance {:.2} · RSI {:.1}",
                        zone.kind, zone.price, tolerance, rsi_value
                    ));
                    let trigger_event = event(
                        &updated,
                        "TRIGGER",
                        Some(last.close),
                        Some(rsi_value),
                        None,
                        None,
                        &format!(
                            "Rejection at {} {:.2}; entry {:.2}, SL {:.2}, TP1 {:.2}, TP2 {:.2}, R:R {:.2}.",
                            zone.kind, zone.price, entry, stop_loss, tp1, tp2, rr
                        ),
                    );
                    append_event(store, &trigger_event);
                    info!(
                        "🧪 [{}] TRIGGER {} {} @ {:.2} zone {}",
                        stream_label, updated.id, updated.direction, entry, zone.kind
                    );
                }
            }
        }
    }
    state.active = Some(updated);
    save_state(store, state);
}

fn evaluate_triggered(
    store: &Rsi50ShadowStore,
    state: &mut Rsi50ShadowState,
    bars: &[Candle],
    now: DateTime<Utc>,
) {
    let Some(setup) = state.active.clone() else {
        return;
    };
    let (Some(side), Some(entry), Some(sl), Some(tp1)) = (
        setup.side(),
        setup.entry,
        setup.stop_loss,
        setup.take_profit_1,
    ) else {
        state.active = None;
        save_state(store, state);
        return;
    };
    let Some(trigger_candle) = setup.trigger_candle else {
        state.active = None;
        save_state(store, state);
        return;
    };
    let Some(last) = bars.last() else {
        return;
    };
    if last.timestamp <= trigger_candle {
        return;
    }
    let outcome = match side {
        SignalType::Buy => {
            if last.low <= sl {
                Some((OUTCOME_SL, -1.0, last.close))
            } else if last.high >= tp1 {
                Some((OUTCOME_TP1, 2.0, tp1))
            } else {
                None
            }
        }
        SignalType::Sell => {
            if last.high >= sl {
                Some((OUTCOME_SL, -1.0, last.close))
            } else if last.low <= tp1 {
                Some((OUTCOME_TP1, 2.0, tp1))
            } else {
                None
            }
        }
    };
    if let Some((outcome, r_multiple, price)) = outcome {
        let mut updated = setup.clone();
        updated.status = "CLOSED".to_string();
        updated.outcome = Some(outcome.to_string());
        updated.outcome_at = Some(now);
        updated.r_multiple = Some(r_multiple);
        let outcome_event = event(
            &updated,
            "OUTCOME",
            Some(price),
            None,
            Some(outcome),
            Some(r_multiple),
            &format!("Shadow outcome {outcome}; R {r_multiple:+.2}."),
        );
        append_event(store, &outcome_event);
        info!(
            "🧪 [RSI50 Shadow] OUTCOME {} {} {outcome} R{:+.2}",
            updated.id, updated.direction, r_multiple
        );
        state.active = None;
        save_state(store, state);
        return;
    }
    if last.timestamp > trigger_candle + MAX_TRADE_BARS * Timeframe::M15.duration_millis() {
        let close = last.close;
        let r_multiple = match side {
            SignalType::Buy => (close - entry) / (entry - sl).abs().max(1e-9),
            SignalType::Sell => (entry - close) / (sl - entry).abs().max(1e-9),
        };
        let mut updated = setup.clone();
        updated.status = "CLOSED".to_string();
        updated.outcome = Some(OUTCOME_TIMEOUT.to_string());
        updated.outcome_at = Some(now);
        updated.r_multiple = Some((r_multiple * 100.0).round() / 100.0);
        let timeout_event = event(
            &updated,
            "OUTCOME",
            Some(close),
            None,
            Some(OUTCOME_TIMEOUT),
            updated.r_multiple,
            "Shadow timeout after 48 M15 bars; marked at close.",
        );
        append_event(store, &timeout_event);
        state.active = None;
        save_state(store, state);
    }
}

async fn evaluate(state: &AppState, store: &Rsi50ShadowStore) {
    let config = state.config.read().await.clone();
    if !config.rsi50_shadow_enabled {
        return;
    }
    let now = Utc::now();
    if PersistentStore::is_market_closed_weekend(now) {
        return;
    }
    let candles = state.candles.read().await.clone();
    if !crate::daily_plan::candles_include_last_closed_m15(&candles, now) {
        return;
    }
    let bars = m15_candles(&candles);
    let Some(last) = bars.last() else {
        return;
    };
    let close_at = last.timestamp + Timeframe::M15.duration_millis();
    if (now.timestamp_millis() - close_at).max(0) > STALE_MINUTES * 60 * 1000 {
        return;
    }
    let mut shadow_state = store.load_state();
    if shadow_state.last_eval_candle == Some(last.timestamp) {
        return;
    }
    let context = state.market_context.read().await.clone();
    let Some(context) = context else {
        return;
    };
    let macro_flow = state.macro_flow.read().await.clone();
    let news_safe = state
        .news_filter
        .read()
        .await
        .check_kill_switch(now, &config);
    let in_session =
        PersistentStore::is_within_split_session(now, config.session_filter_enabled) && news_safe;

    match shadow_state.active.clone() {
        None => arm_setup(
            store,
            &mut shadow_state,
            &context,
            &bars,
            &config,
            macro_flow.as_ref(),
            now,
            "RSI50 Shadow",
        ),
        Some(setup) if setup.status == STATUS_ARMED => evaluate_armed(
            store,
            &mut shadow_state,
            &context,
            &bars,
            &config,
            now,
            in_session,
            LevelsMode::Rsi50,
            "RSI50 Shadow",
        ),
        Some(setup) if setup.status == STATUS_TRIGGERED => {
            evaluate_triggered(store, &mut shadow_state, &bars, now)
        }
        Some(_) => {
            shadow_state.active = None;
        }
    }
    shadow_state.last_eval_candle = Some(last.timestamp);
    shadow_state.updated_at = Some(now);
    save_state(store, &shadow_state);
}

pub fn spawn_rsi50_shadow_worker(state: AppState) {
    tokio::spawn(async move {
        let store = Rsi50ShadowStore::from_env();
        info!(
            "🧪 [RSI50 Shadow] Worker khởi động (30s; H4-only variant: divergence + RSI 45-55 + EMA/S/R rejection; journal-only)."
        );
        let mut interval = tokio::time::interval(StdDuration::from_secs(SHADOW_INTERVAL_SECS));
        loop {
            interval.tick().await;
            evaluate(&state, &store).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market_context::build_market_context;
    use crate::models::SignalType;

    fn candle(ts: i64, open: f64, high: f64, low: f64, close: f64) -> Candle {
        Candle {
            timestamp: ts,
            open,
            high,
            low,
            close,
            volume: 1.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }
    }

    fn context(divergence: RsiDivergence) -> MarketContext {
        let mut context = build_market_context(&[], &[], &[], "TEST", None);
        context.rsi_h4 = Some(crate::rsi::RsiSnapshot {
            value: Some(50.0),
            state: "Neutral".to_string(),
            divergence,
            divergence_detail: None,
        });
        context.d1.bias = "BEARISH".to_string();
        context.h4.bias = "BEARISH".to_string();
        context.h4.ema50 = 3600.0;
        context.h4.atr14 = 20.0;
        context
    }

    #[test]
    fn divergence_selection_prefers_h4_and_rejects_conflict() {
        let mut context = context(RsiDivergence::Bearish);
        context.rsi_h1 = Some(crate::rsi::RsiSnapshot {
            value: Some(50.0),
            state: "Neutral".to_string(),
            divergence: RsiDivergence::Bullish,
            divergence_detail: None,
        });
        assert_eq!(select_divergence(&context, true), None);

        context.rsi_h1.as_mut().unwrap().divergence = RsiDivergence::Bearish;
        assert_eq!(
            select_divergence(&context, true),
            Some(("H4".to_string(), RsiDivergence::Bearish))
        );
    }

    #[test]
    fn zone_selection_uses_nearest_ema_or_support() {
        let context = context(RsiDivergence::Bearish);
        let zone = select_zone(&context, SignalType::Sell, 3598.0, 20.0).expect("zone");
        assert!(zone.price > 0.0);
    }

    #[test]
    fn rejection_requires_close_back_below_zone_for_sell() {
        let zone = ZoneCandidate {
            kind: "RESISTANCE_H1".to_string(),
            price: 3600.0,
        };
        let bearish = candle(1, 3602.0, 3605.0, 3597.0, 3598.0);
        assert!(rejection_at_zone(
            &bearish,
            None,
            &zone,
            SignalType::Sell,
            4.0
        ));
        let bullish = candle(2, 3598.0, 3605.0, 3597.0, 3602.0);
        assert!(!rejection_at_zone(
            &bullish,
            None,
            &zone,
            SignalType::Sell,
            4.0
        ));
    }

    #[test]
    fn swing_risk_ceiling_scales_for_both_sides_and_structural_modes() {
        for (mode, buffer) in [(LevelsMode::SwingSr, 10.0), (LevelsMode::Swing20, 2.5)] {
            for risk in [50.0, 60.0, 65.0] {
                let mut bars: Vec<_> = (0..34)
                    .map(|i| candle(i, 4000.0, 4001.0, 3999.0, 4000.0))
                    .collect();
                let distance = risk - buffer;
                bars.push(candle(
                    34,
                    4000.0,
                    4000.0 + distance,
                    4000.0 - distance,
                    4000.0,
                ));
                for side in [SignalType::Buy, SignalType::Sell] {
                    let levels = build_swing_levels(&bars, side, 4000.0, mode);
                    assert_eq!(
                        levels.map(|levels| levels.4),
                        (risk <= 60.0).then_some(risk),
                        "{mode:?} {side:?} risk {risk}"
                    );
                }
            }
        }
    }

    #[test]
    fn swing_structural_levels_are_ordered() {
        let mut bars = Vec::new();
        for i in 0..40 {
            let base = 100.0 + i as f64 * 0.1;
            bars.push(candle(i, base, base + 1.0, base, base + 0.8));
        }
        if let Some(last) = bars.last_mut() {
            last.open = 104.0;
            last.high = 105.0;
            last.low = 100.0;
            last.close = 105.0;
        }
        let (entry, sl, tp1, tp2, risk) =
            build_swing_levels(&bars, SignalType::Buy, 105.0, LevelsMode::SwingSr)
                .expect("swing levels");
        assert_eq!(entry, 105.0);
        assert!(sl < entry);
        assert!(tp1 > entry);
        assert!(tp2 > tp1);
        assert!((3.0..=45.0).contains(&risk));
        assert!(build_swing_levels(&bars, SignalType::Buy, 105.0, LevelsMode::Rsi50).is_none());
    }

    #[test]
    fn levels_have_minimum_three_to_one_and_respect_risk_bounds() {
        let bars = vec![
            candle(1, 100.0, 101.0, 99.0, 100.0),
            candle(2, 100.0, 101.0, 99.0, 100.0),
        ];
        let levels = build_levels(&bars, SignalType::Buy, 100.0, 99.0, 20.0).expect("levels");
        assert!(levels.5 >= 2.0);
        assert!(levels.4 >= MIN_RISK_POINTS);
    }

    #[test]
    fn build_levels_rounds_tp1_outward_to_keep_minimum_2r() {
        let bars = vec![
            candle(1, 100.0, 101.0, 99.0, 100.0),
            candle(2, 100.0, 101.0, 99.0, 100.0),
        ];
        let (entry, sl, tp1, tp2, risk, _rr) =
            build_levels(&bars, SignalType::Buy, 100.006, 99.0, 25.0).expect("levels");
        assert_eq!(entry, 100.01);
        assert_eq!(sl, 97.0);
        assert_eq!(risk, 3.01);
        assert!(
            tp1 >= 106.03,
            "tp1={tp1} must round outward so reward/risk stays >= 2R"
        );
        assert!(tp2 > tp1);
        let actual_risk = (entry - sl).abs();
        assert!((tp1 - entry).abs() / actual_risk >= 2.0 - 1e-9);
    }
}
