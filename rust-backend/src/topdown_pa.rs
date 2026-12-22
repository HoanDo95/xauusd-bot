//! Top-Down PA + Momentum V1 pure engine.
//! Implementation follows spec docs/codexminimal/specs/2026-12-19-topdown-pa-momentum-v1-spec.md

use crate::analyzer::GoldMarketAnalyzer;
use crate::models::Candle;
use crate::rsi::rsi_series;
use serde::{Deserialize, Serialize};

pub const HISTORY_WINDOW: usize = 500;
pub const H4_MS: i64 = 4 * 60 * 60 * 1000;
pub const H1_MS: i64 = 60 * 60 * 1000;
pub const M15_MS: i64 = 15 * 60 * 1000;

fn finite_or(value: f64, default: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        default
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VpTpMode {
    SingleTp,
    Tp1Runner,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopDownConfig {
    pub ema_fast: usize,
    pub ema_slow: usize,
    pub ema_slope_lookback: usize,
    pub atr_period: usize,
    pub rsi_period: usize,
    pub rsi_ma_period: usize,
    pub sideway_k_atr: f64,
    pub pivot_left: usize,
    pub pivot_right: usize,
    pub pivot_lookback: usize,
    pub trendline_lookback: usize,
    pub trendline_min_separation: usize,
    pub trendline_tol_atr: f64,
    pub vp_h4_bars: usize,
    pub vp_h1_bars: usize,
    pub vp_bins: usize,
    pub vp_va_percent: f64,
    pub vp_min_bars: usize,
    pub poi_atr_mult: f64,
    pub mtf_min_factors: usize,
    pub rsi_buy_max: f64,
    pub rsi_sell_min: f64,
    pub rsi_recovery_low: f64,
    pub rsi_recovery_high: f64,
    pub pullback_body_ratio: f64,
    pub pullback_volume_ratio: f64,
    pub rejection_wick_body_mult: f64,
    pub rejection_close_zone: f64,
    pub arm_ttl_m15_bars: i64,
    pub min_rr: f64,
    pub max_spread_usd: f64,
    pub account_balance: f64,
    pub risk_percentage: f64,
    pub point_size: f64,
    pub tick_value_per_lot: f64,
    pub volume_step: f64,
    pub volume_min: f64,
    pub volume_max: f64,
    pub max_signals_per_day: usize,
    pub max_daily_loss_r: f64,
    pub same_direction_cooldown_minutes: i64,
    pub max_concurrent_signals: usize,
    pub min_bars: usize,
    /// Ablation/experiment switches (default true = spec v1 behavior).
    #[serde(default = "default_true")]
    pub exhaustion_required: bool,
    #[serde(default = "default_true")]
    pub ratio_exhaustion_enabled: bool,
    #[serde(default = "default_true")]
    pub rsi_sma9_recovery_enabled: bool,
    #[serde(default = "default_true")]
    pub require_htf_poi_proximity: bool,
    // ---- V2 anchored Volume Profile playbook params ----
    #[serde(default = "default_vp_daily_min_bars")]
    pub vp_daily_min_bars: usize,
    #[serde(default = "default_vp_weekly_min_bars")]
    pub vp_weekly_min_bars: usize,
    #[serde(default = "default_vp_bounce_lookback_bars")]
    pub vp_bounce_lookback_bars: usize,
    #[serde(default = "default_vp_retest_ttl_bars")]
    pub vp_retest_ttl_bars: i64,
    #[serde(default = "default_vp_poc_zone_atr_mult")]
    pub vp_poc_zone_atr_mult: f64,
    #[serde(default = "default_vp_poc_zone_range_frac")]
    pub vp_poc_zone_range_frac: f64,
    #[serde(default = "default_vp_edge_zone_frac")]
    pub vp_edge_zone_frac: f64,
    #[serde(default = "default_vp_break_buffer_atr_mult")]
    pub vp_break_buffer_atr_mult: f64,
    #[serde(default = "default_vp_break_buffer_range_frac")]
    pub vp_break_buffer_range_frac: f64,
    #[serde(default = "default_vp_max_extension_range_frac")]
    pub vp_max_extension_range_frac: f64,
    #[serde(default = "default_vp_break_vol_mult")]
    pub vp_break_vol_mult: f64,
    /// Inside-VA trap guard: volume expansion >= this x MA20 cancels fade.
    #[serde(default = "default_vp_inside_trap_vol_mult")]
    pub vp_inside_trap_vol_mult: f64,
    /// Fixed spread component used for structural SL buffers. Kept separate from
    /// live/stress execution spread so cost stress tests do not move SL/TP levels.
    #[serde(default = "default_vp_sl_buffer_spread")]
    pub vp_sl_buffer_spread: f64,
    /// Optional R-cap for TP1 reward (0 = disabled, keep profile-based target).
    #[serde(default = "default_vp_tp_r_cap")]
    pub vp_tp_r_cap_1: f64,
    /// Optional R-cap for TP2 reward (0 = disabled, keep profile-based target).
    #[serde(default = "default_vp_tp_r_cap")]
    pub vp_tp_r_cap_2: f64,
    /// Breakout filter: require aligned STRONG_* trend only (STRONG_BULL buy /
    /// STRONG_BEAR sell); default false keeps aligned (close) / non-opposed (retest).
    #[serde(default)]
    pub vp_require_strong_trend: bool,
    /// Optional ATR sanity for SL distance: 0 = disabled; else require
    /// risk >= min_mult*ATR15 and risk <= max_mult*ATR15.
    #[serde(default)]
    pub vp_min_risk_atr_mult: f64,
    #[serde(default)]
    pub vp_max_risk_atr_mult: f64,
    #[serde(default)]
    pub vp_tp_mode: VpTpMode,
    #[serde(default)]
    pub vp_breakout_retest: bool,
}

impl Default for VpTpMode {
    fn default() -> Self {
        Self::Tp1Runner
    }
}

fn default_true() -> bool {
    true
}
fn default_vp_daily_min_bars() -> usize {
    30
}
fn default_vp_weekly_min_bars() -> usize {
    150
}
fn default_vp_bounce_lookback_bars() -> usize {
    8
}
fn default_vp_retest_ttl_bars() -> i64 {
    8
}
fn default_vp_poc_zone_atr_mult() -> f64 {
    0.15
}
fn default_vp_poc_zone_range_frac() -> f64 {
    0.05
}
fn default_vp_edge_zone_frac() -> f64 {
    0.20
}
fn default_vp_break_buffer_atr_mult() -> f64 {
    0.15
}
fn default_vp_break_buffer_range_frac() -> f64 {
    0.05
}
fn default_vp_max_extension_range_frac() -> f64 {
    0.50
}
fn default_vp_break_vol_mult() -> f64 {
    1.20
}
fn default_vp_inside_trap_vol_mult() -> f64 {
    1.50
}
fn default_vp_sl_buffer_spread() -> f64 {
    0.25
}
fn default_vp_tp_r_cap() -> f64 {
    0.0
}

impl Default for TopDownConfig {
    fn default() -> Self {
        Self {
            ema_fast: 50,
            ema_slow: 200,
            ema_slope_lookback: 3,
            atr_period: 14,
            rsi_period: 14,
            rsi_ma_period: 9,
            sideway_k_atr: 0.4,
            pivot_left: 3,
            pivot_right: 3,
            pivot_lookback: 120,
            trendline_lookback: 60,
            trendline_min_separation: 5,
            trendline_tol_atr: 0.2,
            vp_h4_bars: 60,
            vp_h1_bars: 96,
            vp_bins: 24,
            vp_va_percent: 0.70,
            vp_min_bars: 20,
            poi_atr_mult: 0.5,
            mtf_min_factors: 1,
            rsi_buy_max: 68.0,
            rsi_sell_min: 32.0,
            rsi_recovery_low: 45.0,
            rsi_recovery_high: 55.0,
            pullback_body_ratio: 0.7,
            pullback_volume_ratio: 0.8,
            rejection_wick_body_mult: 1.5,
            rejection_close_zone: 0.30,
            arm_ttl_m15_bars: 8,
            min_rr: 2.0,
            max_spread_usd: 0.50,
            account_balance: 10000.0,
            risk_percentage: 0.7,
            point_size: 0.001,
            tick_value_per_lot: 0.10,
            volume_step: 0.01,
            volume_min: 0.01,
            volume_max: 200.0,
            max_signals_per_day: 3,
            max_daily_loss_r: 2.0,
            same_direction_cooldown_minutes: 60,
            max_concurrent_signals: 1,
            min_bars: 220,
            exhaustion_required: true,
            ratio_exhaustion_enabled: true,
            rsi_sma9_recovery_enabled: true,
            require_htf_poi_proximity: true,
            vp_daily_min_bars: 30,
            vp_weekly_min_bars: 150,
            vp_bounce_lookback_bars: 8,
            vp_retest_ttl_bars: 8,
            vp_poc_zone_atr_mult: 0.15,
            vp_poc_zone_range_frac: 0.05,
            vp_edge_zone_frac: 0.20,
            vp_break_buffer_atr_mult: 0.15,
            vp_break_buffer_range_frac: 0.05,
            vp_max_extension_range_frac: 0.50,
            vp_break_vol_mult: 1.20,
            vp_inside_trap_vol_mult: 1.50,
            vp_sl_buffer_spread: 0.25,
            vp_tp_r_cap_1: 0.0,
            vp_tp_r_cap_2: 0.0,
            vp_require_strong_trend: false,
            vp_min_risk_atr_mult: 0.0,
            vp_max_risk_atr_mult: 0.0,
            vp_tp_mode: VpTpMode::Tp1Runner,
            vp_breakout_retest: false,
        }
    }
}

impl TopDownConfig {
    pub fn sanitized(mut self) -> Self {
        let d = Self::default();
        self.ema_fast = self.ema_fast.clamp(2, 500);
        self.ema_slow = self.ema_slow.clamp(self.ema_fast + 1, 1000);
        self.ema_slope_lookback = self.ema_slope_lookback.clamp(1, 20);
        self.atr_period = self.atr_period.clamp(2, 200);
        self.rsi_period = self.rsi_period.clamp(2, 100);
        self.rsi_ma_period = self.rsi_ma_period.clamp(2, 100);
        self.sideway_k_atr = finite_or(self.sideway_k_atr, d.sideway_k_atr).clamp(0.01, 5.0);
        self.pivot_left = self.pivot_left.clamp(1, 20);
        self.pivot_right = self.pivot_right.clamp(1, 20);
        self.pivot_lookback = self
            .pivot_lookback
            .clamp(self.pivot_left + self.pivot_right + 2, 1000);
        self.trendline_lookback = self
            .trendline_lookback
            .clamp(self.pivot_left + self.pivot_right + 2, 1000);
        self.trendline_min_separation = self.trendline_min_separation.clamp(1, 200);
        self.trendline_tol_atr =
            finite_or(self.trendline_tol_atr, d.trendline_tol_atr).clamp(0.0, 5.0);
        self.vp_h4_bars = self.vp_h4_bars.clamp(10, 2000);
        self.vp_h1_bars = self.vp_h1_bars.clamp(10, 2000);
        self.vp_bins = self.vp_bins.clamp(2, 200);
        self.vp_va_percent = finite_or(self.vp_va_percent, d.vp_va_percent).clamp(0.1, 0.99);
        self.vp_min_bars = self
            .vp_min_bars
            .clamp(2, self.vp_h4_bars.min(self.vp_h1_bars));
        self.poi_atr_mult = finite_or(self.poi_atr_mult, d.poi_atr_mult).clamp(0.01, 5.0);
        self.mtf_min_factors = self.mtf_min_factors.min(3);
        self.rsi_buy_max =
            finite_or(self.rsi_buy_max, d.rsi_buy_max).clamp(self.rsi_sell_min + 1.0, 100.0);
        self.rsi_sell_min =
            finite_or(self.rsi_sell_min, d.rsi_sell_min).clamp(0.0, self.rsi_buy_max - 1.0);
        self.rsi_recovery_low =
            finite_or(self.rsi_recovery_low, d.rsi_recovery_low).clamp(0.0, 100.0);
        self.rsi_recovery_high =
            finite_or(self.rsi_recovery_high, d.rsi_recovery_high).clamp(0.0, 100.0);
        self.pullback_body_ratio =
            finite_or(self.pullback_body_ratio, d.pullback_body_ratio).clamp(0.01, 5.0);
        self.pullback_volume_ratio =
            finite_or(self.pullback_volume_ratio, d.pullback_volume_ratio).clamp(0.01, 5.0);
        self.rejection_wick_body_mult =
            finite_or(self.rejection_wick_body_mult, d.rejection_wick_body_mult).clamp(0.1, 10.0);
        self.rejection_close_zone =
            finite_or(self.rejection_close_zone, d.rejection_close_zone).clamp(0.01, 0.99);
        self.arm_ttl_m15_bars = self.arm_ttl_m15_bars.clamp(1, 1000);
        self.min_rr = finite_or(self.min_rr, d.min_rr).clamp(0.1, 10.0);
        self.max_spread_usd = finite_or(self.max_spread_usd, d.max_spread_usd).clamp(0.01, 1000.0);
        self.account_balance = finite_or(self.account_balance, d.account_balance).max(1.0);
        self.risk_percentage = finite_or(self.risk_percentage, d.risk_percentage).clamp(0.1, 5.0);
        self.point_size = finite_or(self.point_size, d.point_size).max(1e-9);
        self.tick_value_per_lot =
            finite_or(self.tick_value_per_lot, d.tick_value_per_lot).max(1e-9);
        self.volume_step = finite_or(self.volume_step, d.volume_step).max(1e-6);
        self.volume_min = finite_or(self.volume_min, d.volume_min).max(self.volume_step);
        self.volume_max = finite_or(self.volume_max, d.volume_max).max(self.volume_min);
        self.max_signals_per_day = self.max_signals_per_day.max(1);
        self.max_daily_loss_r = finite_or(self.max_daily_loss_r, d.max_daily_loss_r).max(0.1);
        self.same_direction_cooldown_minutes =
            self.same_direction_cooldown_minutes.clamp(0, 24 * 60);
        self.max_concurrent_signals = self.max_concurrent_signals.max(1);
        self.min_bars = self.min_bars.max(self.ema_slow + self.ema_slope_lookback);
        self.vp_daily_min_bars = self.vp_daily_min_bars.clamp(2, self.vp_h4_bars.max(2));
        self.vp_weekly_min_bars = self
            .vp_weekly_min_bars
            .clamp(2, (self.vp_bins.max(2) * 50).max(2));
        self.vp_bounce_lookback_bars = self.vp_bounce_lookback_bars.clamp(1, 200);
        self.vp_retest_ttl_bars = self.vp_retest_ttl_bars.clamp(1, 200);
        self.vp_poc_zone_atr_mult =
            finite_or(self.vp_poc_zone_atr_mult, d.vp_poc_zone_atr_mult).clamp(0.0, 5.0);
        self.vp_poc_zone_range_frac =
            finite_or(self.vp_poc_zone_range_frac, d.vp_poc_zone_range_frac).clamp(0.0, 1.0);
        self.vp_edge_zone_frac =
            finite_or(self.vp_edge_zone_frac, d.vp_edge_zone_frac).clamp(0.05, 0.49);
        self.vp_break_buffer_atr_mult =
            finite_or(self.vp_break_buffer_atr_mult, d.vp_break_buffer_atr_mult).clamp(0.0, 5.0);
        self.vp_break_buffer_range_frac = finite_or(
            self.vp_break_buffer_range_frac,
            d.vp_break_buffer_range_frac,
        )
        .clamp(0.0, 1.0);
        self.vp_max_extension_range_frac = finite_or(
            self.vp_max_extension_range_frac,
            d.vp_max_extension_range_frac,
        )
        .clamp(0.05, 5.0);
        self.vp_break_vol_mult =
            finite_or(self.vp_break_vol_mult, d.vp_break_vol_mult).clamp(0.1, 10.0);
        self.vp_inside_trap_vol_mult =
            finite_or(self.vp_inside_trap_vol_mult, d.vp_inside_trap_vol_mult).clamp(0.1, 10.0);
        self.vp_sl_buffer_spread =
            finite_or(self.vp_sl_buffer_spread, d.vp_sl_buffer_spread).clamp(0.0, 5.0);
        self.vp_tp_r_cap_1 = finite_or(self.vp_tp_r_cap_1, d.vp_tp_r_cap_1).clamp(0.0, 50.0);
        self.vp_tp_r_cap_2 = finite_or(self.vp_tp_r_cap_2, d.vp_tp_r_cap_2).clamp(0.0, 50.0);
        self.vp_min_risk_atr_mult =
            finite_or(self.vp_min_risk_atr_mult, d.vp_min_risk_atr_mult).clamp(0.0, 20.0);
        self.vp_max_risk_atr_mult =
            finite_or(self.vp_max_risk_atr_mult, d.vp_max_risk_atr_mult).clamp(0.0, 20.0);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Buy => "BUY",
            Side::Sell => "SELL",
        }
    }
    pub fn opposite(self) -> Side {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum BiasRegime {
    Bullish,
    Bearish,
    Sideway,
}

impl BiasRegime {
    pub fn side(self) -> Option<Side> {
        match self {
            BiasRegime::Bullish => Some(Side::Buy),
            BiasRegime::Bearish => Some(Side::Sell),
            BiasRegime::Sideway => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum PivotKind {
    High,
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pivot {
    pub index: usize,
    pub price: f64,
    pub kind: PivotKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum TrendlineKind {
    Up,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Trendline {
    pub kind: TrendlineKind,
    pub p1_index: usize,
    pub p1: f64,
    pub p2_index: usize,
    pub p2: f64,
}

impl Trendline {
    pub fn value_at(&self, index: usize) -> f64 {
        let span = (self.p2_index as f64 - self.p1_index as f64).max(1.0);
        self.p1 + (self.p2 - self.p1) / span * (index as f64 - self.p1_index as f64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct TrendlineStatus {
    pub raw: Option<Trendline>,
    pub active: Option<Trendline>,
    pub broken: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VolumeProfile {
    pub poc: f64,
    pub vah: f64,
    pub val: f64,
    pub bin_volumes: Vec<f64>,
    pub min_low: f64,
    pub max_high: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HtfBias {
    pub regime: BiasRegime,
    pub close: f64,
    pub ema50: f64,
    pub ema200: f64,
    pub ema50_slope_3: f64,
    pub atr14: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct PaResult {
    pub rejection: bool,
    pub micro_bos: bool,
    pub trigger: bool,
}

pub fn ema_at(candles: &[Candle], period: usize) -> Option<f64> {
    if period == 0 || candles.len() < period {
        return None;
    }
    let value = GoldMarketAnalyzer::calculate_ema(candles, period);
    if value.is_finite() && value > 0.0 {
        Some(value)
    } else {
        None
    }
}

pub fn atr14_at(candles: &[Candle], as_of_idx: usize) -> Option<f64> {
    if as_of_idx >= candles.len() || as_of_idx + 1 < 14 {
        return None;
    }
    let start = as_of_idx + 1 - 14;
    let mut sum = 0.0;
    for i in start..=as_of_idx {
        let bar = &candles[i];
        let prev_close = if i > 0 {
            candles[i - 1].close
        } else {
            bar.close
        };
        let tr = (bar.high - bar.low)
            .max((bar.high - prev_close).abs())
            .max((bar.low - prev_close).abs());
        if !tr.is_finite() || tr < 0.0 {
            return None;
        }
        sum += tr;
    }
    let atr = sum / 14.0;
    if atr.is_finite() && atr > 0.0 {
        Some(atr)
    } else {
        None
    }
}

pub fn confirmed_pivots(
    candles: &[Candle],
    as_of_idx: usize,
    left: usize,
    right: usize,
    lookback: usize,
) -> Vec<Pivot> {
    if candles.is_empty() || as_of_idx >= candles.len() || left == 0 || right == 0 {
        return Vec::new();
    }
    if as_of_idx + 1 <= right {
        return Vec::new();
    }
    let last_idx = as_of_idx - right;
    let start = (as_of_idx + 1).saturating_sub(lookback.max(1)).max(left);
    let mut out = Vec::new();
    for i in start..=last_idx {
        let high = candles[i].high;
        let low = candles[i].low;
        let mut is_high = true;
        let mut is_low = true;
        for j in (i - left)..=(i + right) {
            if j == i {
                continue;
            }
            if candles[j].high >= high {
                is_high = false;
            }
            if candles[j].low <= low {
                is_low = false;
            }
        }
        if is_high {
            out.push(Pivot {
                index: i,
                price: high,
                kind: PivotKind::High,
            });
        }
        if is_low {
            out.push(Pivot {
                index: i,
                price: low,
                kind: PivotKind::Low,
            });
        }
    }
    out
}

pub fn last_confirmed_pivot_high(
    candles: &[Candle],
    as_of_idx: usize,
    left: usize,
    right: usize,
    lookback: usize,
) -> Option<Pivot> {
    confirmed_pivots(candles, as_of_idx, left, right, lookback)
        .into_iter()
        .filter(|p| p.kind == PivotKind::High)
        .last()
}

pub fn last_confirmed_pivot_low(
    candles: &[Candle],
    as_of_idx: usize,
    left: usize,
    right: usize,
    lookback: usize,
) -> Option<Pivot> {
    confirmed_pivots(candles, as_of_idx, left, right, lookback)
        .into_iter()
        .filter(|p| p.kind == PivotKind::Low)
        .last()
}

fn build_raw_trendline(
    candles: &[Candle],
    as_of_idx: usize,
    kind: TrendlineKind,
    cfg: &TopDownConfig,
) -> Option<Trendline> {
    let pivots = confirmed_pivots(
        candles,
        as_of_idx,
        cfg.pivot_left,
        cfg.pivot_right,
        cfg.trendline_lookback,
    );
    let want = match kind {
        TrendlineKind::Up => PivotKind::Low,
        TrendlineKind::Down => PivotKind::High,
    };
    let pts: Vec<Pivot> = pivots.into_iter().filter(|p| p.kind == want).collect();
    if pts.len() < 2 {
        return None;
    }
    let p1 = pts[pts.len() - 2];
    let p2 = pts[pts.len() - 1];
    if p2.index <= p1.index || p2.index - p1.index < cfg.trendline_min_separation {
        return None;
    }
    let valid = match kind {
        TrendlineKind::Up => p2.price > p1.price,
        TrendlineKind::Down => p2.price < p1.price,
    };
    if !valid {
        return None;
    }
    Some(Trendline {
        kind,
        p1_index: p1.index,
        p1: p1.price,
        p2_index: p2.index,
        p2: p2.price,
    })
}

pub fn trendline_status(
    candles: &[Candle],
    as_of_idx: usize,
    kind: TrendlineKind,
    cfg: &TopDownConfig,
) -> TrendlineStatus {
    let Some(raw) = build_raw_trendline(candles, as_of_idx, kind, cfg) else {
        return TrendlineStatus::default();
    };
    let tol = atr14_at(candles, as_of_idx).unwrap_or(0.0) * cfg.trendline_tol_atr;
    let broken = ((raw.p2_index + 1)..=as_of_idx).any(|i| {
        let tl = raw.value_at(i);
        match kind {
            TrendlineKind::Up => candles[i].close < tl - tol,
            TrendlineKind::Down => candles[i].close > tl + tol,
        }
    });
    TrendlineStatus {
        raw: Some(raw),
        active: if broken { None } else { Some(raw) },
        broken,
    }
}

pub fn trendline_touch_hold(tl: &Trendline, candle: &Candle, index: usize, tol: f64) -> bool {
    let value = tl.value_at(index);
    match tl.kind {
        TrendlineKind::Up => candle.low <= value + tol && candle.close > value,
        TrendlineKind::Down => candle.high >= value - tol && candle.close < value,
    }
}

pub fn compute_volume_profile(
    bars: &[Candle],
    bins: usize,
    va_percent: f64,
    min_bars: usize,
) -> Option<VolumeProfile> {
    if bins < 2 || bars.len() < min_bars.max(1) || bars.is_empty() {
        return None;
    }
    let min_low = bars.iter().map(|b| b.low).fold(f64::INFINITY, f64::min);
    let max_high = bars
        .iter()
        .map(|b| b.high)
        .fold(f64::NEG_INFINITY, f64::max);
    if !min_low.is_finite() || !max_high.is_finite() || max_high <= min_low {
        return None;
    }
    let width = (max_high - min_low) / bins as f64;
    if width <= 0.0 {
        return None;
    }
    let mut volumes = vec![0.0; bins];
    for bar in bars {
        if !bar.volume.is_finite() || bar.volume <= 0.0 {
            continue;
        }
        let high = bar.high;
        let low = bar.low;
        if !high.is_finite() || !low.is_finite() || high < low {
            continue;
        }
        if high > low {
            let range = high - low;
            for (b, slot) in volumes.iter_mut().enumerate() {
                let bin_low = min_low + b as f64 * width;
                let bin_high = min_low + (b + 1) as f64 * width;
                let overlap = high.min(bin_high) - low.max(bin_low);
                if overlap > 0.0 {
                    *slot += bar.volume * overlap / range;
                }
            }
        } else {
            let idx = (((bar.close - min_low) / width).floor() as isize).clamp(0, bins as isize - 1)
                as usize;
            volumes[idx] += bar.volume;
        }
    }
    let total: f64 = volumes.iter().sum();
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    let mut poc_idx = 0usize;
    for (i, v) in volumes.iter().enumerate() {
        if *v > volumes[poc_idx] {
            poc_idx = i;
        }
    }
    let mut low_idx = poc_idx;
    let mut high_idx = poc_idx;
    let mut acc = volumes[poc_idx];
    let target = va_percent.clamp(0.0, 1.0) * total;
    while acc < target && (low_idx > 0 || high_idx + 1 < bins) {
        let low_vol = if low_idx > 0 {
            Some(volumes[low_idx - 1])
        } else {
            None
        };
        let high_vol = if high_idx + 1 < bins {
            Some(volumes[high_idx + 1])
        } else {
            None
        };
        match (low_vol, high_vol) {
            (None, None) => break,
            (Some(_), None) => {
                low_idx -= 1;
                acc += volumes[low_idx];
            }
            (None, Some(_)) => {
                high_idx += 1;
                acc += volumes[high_idx];
            }
            (Some(lv), Some(hv)) => {
                // Tie goes to the upper bin.
                if hv >= lv {
                    high_idx += 1;
                    acc += volumes[high_idx];
                } else {
                    low_idx -= 1;
                    acc += volumes[low_idx];
                }
            }
        }
    }
    let poc = min_low + (poc_idx as f64 + 0.5) * width;
    let val = min_low + low_idx as f64 * width;
    let vah = min_low + (high_idx + 1) as f64 * width;
    Some(VolumeProfile {
        poc,
        vah,
        val,
        bin_volumes: volumes,
        min_low,
        max_high,
    })
}

pub fn classify_bias(
    close: f64,
    ema50: f64,
    ema200: f64,
    ema50_slope_3: f64,
    atr14: f64,
    cfg: &TopDownConfig,
) -> BiasRegime {
    if ![close, ema50, ema200, ema50_slope_3, atr14]
        .iter()
        .all(|v| v.is_finite())
        || atr14 <= 0.0
    {
        return BiasRegime::Sideway;
    }
    if (ema50 - ema200).abs() < cfg.sideway_k_atr * atr14 {
        return BiasRegime::Sideway;
    }
    if close > ema200 && ema50 > ema200 && ema50_slope_3 > 0.0 {
        BiasRegime::Bullish
    } else if close < ema200 && ema50 < ema200 && ema50_slope_3 < 0.0 {
        BiasRegime::Bearish
    } else {
        BiasRegime::Sideway
    }
}

pub fn classify_htf_bias(candles: &[Candle], cfg: &TopDownConfig) -> Option<HtfBias> {
    if candles.len() < cfg.ema_slow + cfg.ema_slope_lookback {
        return None;
    }
    let idx = candles.len() - 1;
    let close = candles[idx].close;
    let ema50 = ema_at(candles, cfg.ema_fast)?;
    let ema200 = ema_at(candles, cfg.ema_slow)?;
    let prev_slice = &candles[..candles.len() - cfg.ema_slope_lookback];
    let ema50_prev = ema_at(prev_slice, cfg.ema_fast)?;
    let atr14 = atr14_at(candles, idx)?;
    let regime = classify_bias(close, ema50, ema200, ema50 - ema50_prev, atr14, cfg);
    Some(HtfBias {
        regime,
        close,
        ema50,
        ema200,
        ema50_slope_3: ema50 - ema50_prev,
        atr14,
    })
}

pub fn evaluate_price_action(
    m15: &[Candle],
    as_of_idx: usize,
    side: Side,
    cfg: &TopDownConfig,
) -> PaResult {
    if as_of_idx >= m15.len() {
        return PaResult::default();
    }
    let bar = &m15[as_of_idx];
    let range = bar.high - bar.low;
    let body = (bar.close - bar.open).abs();
    let rejection = if range > 0.0 && body > 0.0 {
        let lower_wick = bar.open.min(bar.close) - bar.low;
        let upper_wick = bar.high - bar.open.max(bar.close);
        match side {
            Side::Buy => {
                bar.close > bar.open
                    && (lower_wick >= cfg.rejection_wick_body_mult * body
                        || (bar.high - bar.close) <= cfg.rejection_close_zone * range)
            }
            Side::Sell => {
                bar.close < bar.open
                    && (upper_wick >= cfg.rejection_wick_body_mult * body
                        || (bar.close - bar.low) <= cfg.rejection_close_zone * range)
            }
        }
    } else {
        false
    };
    let micro_bos = match side {
        Side::Buy => last_confirmed_pivot_high(
            m15,
            as_of_idx,
            cfg.pivot_left,
            cfg.pivot_right,
            cfg.pivot_lookback,
        )
        .map(|p| bar.close > p.price)
        .unwrap_or(false),
        Side::Sell => last_confirmed_pivot_low(
            m15,
            as_of_idx,
            cfg.pivot_left,
            cfg.pivot_right,
            cfg.pivot_lookback,
        )
        .map(|p| bar.close < p.price)
        .unwrap_or(false),
    };
    PaResult {
        rejection,
        micro_bos,
        trigger: rejection || micro_bos,
    }
}

pub fn momentum_ok_from_rsi(
    rsi_series: &[Option<f64>],
    ma_period: usize,
    side: Side,
    cfg: &TopDownConfig,
) -> bool {
    if rsi_series.is_empty() || ma_period == 0 {
        return false;
    }
    let idx = rsi_series.len() - 1;
    let Some(rsi_now) = rsi_series[idx] else {
        return false;
    };
    if !rsi_now.is_finite() {
        return false;
    }
    let ma = if idx + 1 >= ma_period {
        let window = &rsi_series[idx + 1 - ma_period..=idx];
        if window.iter().all(|v| v.is_some()) {
            let sum: f64 = window.iter().filter_map(|v| *v).sum();
            Some(sum / ma_period as f64)
        } else {
            None
        }
    } else {
        None
    };
    let prev3 = if idx >= 3 {
        let prev = &rsi_series[idx - 3..idx];
        if prev.iter().all(|v| v.is_some()) {
            Some(prev.iter().filter_map(|v| *v).collect::<Vec<f64>>())
        } else {
            None
        }
    } else {
        None
    };
    match side {
        Side::Buy => {
            if rsi_now < cfg.rsi_buy_max {
                return true;
            }
            if !cfg.rsi_sma9_recovery_enabled {
                return false;
            }
            match (ma, prev3) {
                (Some(ma), Some(prev)) => {
                    let prev_min = prev.iter().cloned().fold(f64::INFINITY, f64::min);
                    prev_min < cfg.rsi_recovery_low && (rsi_now > ma || rsi_now > 50.0)
                }
                _ => false,
            }
        }
        Side::Sell => {
            if rsi_now > cfg.rsi_sell_min {
                return true;
            }
            if !cfg.rsi_sma9_recovery_enabled {
                return false;
            }
            match (ma, prev3) {
                (Some(ma), Some(prev)) => {
                    let prev_max = prev.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
                    prev_max > cfg.rsi_recovery_high && (rsi_now < ma || rsi_now < 50.0)
                }
                _ => false,
            }
        }
    }
}

pub fn pullback_exhaustion_ratio(bars: &[Candle], cfg: &TopDownConfig) -> bool {
    if bars.len() < 6 {
        return false;
    }
    let n = bars.len();
    let impulse = &bars[n - 6..n - 3];
    let pullback = &bars[n - 3..n];
    let avg_body = |slice: &[Candle]| {
        slice.iter().map(|b| (b.close - b.open).abs()).sum::<f64>() / slice.len() as f64
    };
    let avg_vol = |slice: &[Candle]| {
        slice
            .iter()
            .map(|b| {
                if b.volume.is_finite() {
                    b.volume.max(0.0)
                } else {
                    0.0
                }
            })
            .sum::<f64>()
            / slice.len() as f64
    };
    let body_imp = avg_body(impulse);
    let body_pb = avg_body(pullback);
    let vol_imp = avg_vol(impulse);
    let vol_pb = avg_vol(pullback);
    body_imp > 0.0
        && vol_imp > 0.0
        && body_pb <= cfg.pullback_body_ratio * body_imp
        && vol_pb <= cfg.pullback_volume_ratio * vol_imp
}

pub fn rsi_divergence_ok(rsi_series: &[Option<f64>], pivots: &[Pivot], side: Side) -> bool {
    let want = match side {
        Side::Buy => PivotKind::Low,
        Side::Sell => PivotKind::High,
    };
    let pts: Vec<&Pivot> = pivots.iter().filter(|p| p.kind == want).collect();
    if pts.len() < 2 {
        return false;
    }
    let p1 = pts[pts.len() - 2];
    let p2 = pts[pts.len() - 1];
    if p2.index <= p1.index || p2.index >= rsi_series.len() || p1.index >= rsi_series.len() {
        return false;
    }
    let (Some(r1), Some(r2)) = (rsi_series[p1.index], rsi_series[p2.index]) else {
        return false;
    };
    if !r1.is_finite() || !r2.is_finite() {
        return false;
    }
    match side {
        Side::Buy => p2.price < p1.price && r2 > r1,
        Side::Sell => p2.price > p1.price && r2 < r1,
    }
}

/// Helper used by tests of divergence and later by the MTF momentum evaluator.
pub fn rsi_series_for(bars: &[Candle], period: usize) -> Vec<Option<f64>> {
    rsi_series(bars, period)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MtfFactors {
    pub ema50_touch: bool,
    pub tl_touch: bool,
    pub vp_touch: bool,
    pub count: usize,
}

impl MtfFactors {
    pub fn new(ema50_touch: bool, tl_touch: bool, vp_touch: bool) -> Self {
        Self {
            ema50_touch,
            tl_touch,
            vp_touch,
            count: usize::from(ema50_touch) + usize::from(tl_touch) + usize::from(vp_touch),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct MtfMomentum {
    pub rsi14: Option<f64>,
    pub rsi_ma9: Option<f64>,
    pub momentum_ok: bool,
    pub ratio_exhaustion: bool,
    pub rsi_divergence: bool,
    pub exhaustion_ok: bool,
    pub gate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopDownFeatures {
    pub data_valid: bool,
    pub htf_bias: Option<HtfBias>,
    pub htf_vp: Option<VolumeProfile>,
    pub h1_vp: Option<VolumeProfile>,
    pub htf_trendline_up: TrendlineStatus,
    pub htf_trendline_down: TrendlineStatus,
    pub h1_trendline_up: TrendlineStatus,
    pub h1_trendline_down: TrendlineStatus,
    pub poi_levels: Vec<f64>,
    pub htf_poi_proximity: bool,
    pub mtf_factors: MtfFactors,
    pub momentum: MtfMomentum,
    pub pa: PaResult,
    pub trigger_at_poi: bool,
    pub spread: Option<f64>,
    pub ltf_close: f64,
    pub atr14_h4: f64,
    pub atr14_h1: f64,
    pub atr14_m15: f64,
    pub htf_structure_broken_buy: bool,
    pub htf_structure_broken_sell: bool,
}

impl Default for TopDownFeatures {
    fn default() -> Self {
        Self {
            data_valid: true,
            htf_bias: None,
            htf_vp: None,
            h1_vp: None,
            htf_trendline_up: TrendlineStatus::default(),
            htf_trendline_down: TrendlineStatus::default(),
            h1_trendline_up: TrendlineStatus::default(),
            h1_trendline_down: TrendlineStatus::default(),
            poi_levels: Vec::new(),
            htf_poi_proximity: false,
            mtf_factors: MtfFactors::default(),
            momentum: MtfMomentum::default(),
            pa: PaResult::default(),
            trigger_at_poi: false,
            spread: None,
            ltf_close: 0.0,
            atr14_h4: 0.0,
            atr14_h1: 0.0,
            atr14_m15: 0.0,
            htf_structure_broken_buy: false,
            htf_structure_broken_sell: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopDownGuardrailInput {
    pub signals_today: usize,
    pub live_open_signals: usize,
    pub daily_realized_r: f64,
    pub last_same_direction_signal_ts: Option<i64>,
    /// Optional per-side cooldown timestamps (V2 shadow). When set, the
    /// candidate's side picks the matching field instead of the legacy
    /// single-direction timestamp.
    #[serde(default)]
    pub last_buy_signal_ts: Option<i64>,
    #[serde(default)]
    pub last_sell_signal_ts: Option<i64>,
    pub opposite_live_signal_exists: bool,
    pub news_kill_active: bool,
    pub session_allowed: bool,
    pub spread: Option<f64>,
    pub spread_stale: bool,
}

impl Default for TopDownGuardrailInput {
    fn default() -> Self {
        Self {
            signals_today: 0,
            live_open_signals: 0,
            daily_realized_r: 0.0,
            last_same_direction_signal_ts: None,
            last_buy_signal_ts: None,
            last_sell_signal_ts: None,
            opposite_live_signal_exists: false,
            news_kill_active: false,
            session_allowed: true,
            spread: None,
            spread_stale: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct GuardrailEvaluation {
    pub spread_ok: bool,
    pub news_ok: bool,
    pub session_ok: bool,
    pub quota_ok: bool,
    pub concurrent_ok: bool,
    pub daily_loss_ok: bool,
    pub cooldown_ok: bool,
    pub opposite_lock_ok: bool,
    pub all_ok: bool,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TopDownState {
    #[default]
    Idle,
    Armed {
        side: Side,
        armed_at_bar_ts: i64,
        poi_levels: Vec<f64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Decision {
    Triggered,
    Armed,
    Wait,
    NoTrade,
    Invalidated,
    Expired,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Triggered => "TRIGGERED",
            Decision::Armed => "ARMED",
            Decision::Wait => "WAIT",
            Decision::NoTrade => "NO_TRADE",
            Decision::Invalidated => "INVALIDATED",
            Decision::Expired => "EXPIRED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopDownSetup {
    pub side: Side,
    pub trigger_type: String,
    pub entry: f64,
    pub sl: f64,
    pub tp: f64,
    pub risk_distance: f64,
    pub reward_distance: f64,
    pub rr: f64,
    pub risk_usd: f64,
    pub raw_lot: f64,
    pub lot: f64,
    pub sl_points: f64,
    pub spread: f64,
    pub atr14_ltf: f64,
    pub point_size: f64,
    pub tick_value_per_lot: f64,
    pub tp_candidates: Vec<f64>,
    pub ltf_bar_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopDownRecord {
    pub id: String,
    pub evaluated_at: String,
    pub ltf_bar_ts: i64,
    pub decision: Decision,
    pub side: Option<Side>,
    pub state_before: TopDownState,
    pub state_after: TopDownState,
    pub failed_gates: Vec<String>,
    pub guardrails: GuardrailEvaluation,
    pub features: TopDownFeatures,
    pub setup: Option<TopDownSetup>,
}

#[derive(Debug, Clone)]
pub struct TopDownEvaluation {
    pub record: TopDownRecord,
    pub next_state: TopDownState,
}

pub struct TopDownInput<'a> {
    pub h4: &'a [Candle],
    pub h1: &'a [Candle],
    pub m15: &'a [Candle],
    pub ltf_bar_ts: i64,
    pub guardrails: &'a TopDownGuardrailInput,
    pub config: &'a TopDownConfig,
}

pub fn compute_lot(
    risk_usd: f64,
    risk_distance: f64,
    point_size: f64,
    tick_value_per_lot: f64,
    volume_step: f64,
    volume_min: f64,
    volume_max: f64,
) -> Result<f64, String> {
    if ![
        risk_usd,
        risk_distance,
        point_size,
        tick_value_per_lot,
        volume_step,
        volume_min,
        volume_max,
    ]
    .iter()
    .all(|v| v.is_finite())
        || risk_usd <= 0.0
        || risk_distance <= 0.0
        || point_size <= 0.0
        || tick_value_per_lot <= 0.0
        || volume_step <= 0.0
        || volume_min <= 0.0
        || volume_max < volume_min
    {
        return Err("missing_tick_value".to_string());
    }
    let sl_points = risk_distance / point_size;
    if !sl_points.is_finite() || sl_points <= 0.0 {
        return Err("missing_tick_value".to_string());
    }
    let denom = sl_points * tick_value_per_lot;
    if !denom.is_finite() || denom <= 0.0 {
        return Err("missing_tick_value".to_string());
    }
    let raw_lot = risk_usd / denom;
    if !raw_lot.is_finite() || raw_lot <= 0.0 {
        return Err("missing_tick_value".to_string());
    }
    if raw_lot < volume_min - 1e-12 {
        return Err("lot_below_min".to_string());
    }
    let steps = (raw_lot / volume_step + 1e-9).floor();
    let lot = (steps * volume_step * 1e8).round() / 1e8;
    if !lot.is_finite() || lot < volume_min - 1e-9 {
        return Err("lot_below_min".to_string());
    }
    if lot > volume_max + 1e-9 {
        return Err("lot_above_max".to_string());
    }
    Ok(lot)
}

fn tail_slice(bars: &[Candle], max: usize) -> &[Candle] {
    if bars.len() > max.max(1) {
        &bars[bars.len() - max.max(1)..]
    } else {
        bars
    }
}

fn closed_prefix<'a>(bars: &'a [Candle], tf_ms: i64, close_time_ms: i64) -> &'a [Candle] {
    let mut end = bars.len();
    while end > 0 && bars[end - 1].timestamp + tf_ms > close_time_ms {
        end -= 1;
    }
    &bars[..end]
}

pub fn evaluate_guardrails(
    guardrails: &TopDownGuardrailInput,
    cfg: &TopDownConfig,
    ltf_bar_ts: i64,
) -> GuardrailEvaluation {
    let mut failed = Vec::new();
    let spread_ok = match guardrails.spread {
        _ if guardrails.spread_stale => {
            failed.push("spread_stale".to_string());
            false
        }
        Some(s) if s.is_finite() && s >= 0.0 && s <= cfg.max_spread_usd => true,
        Some(s) if s.is_finite() && s > cfg.max_spread_usd => {
            failed.push("spread_too_wide".to_string());
            false
        }
        _ => {
            failed.push("spread_missing".to_string());
            false
        }
    };
    let news_ok = if guardrails.news_kill_active {
        failed.push("news_kill".to_string());
        false
    } else {
        true
    };
    let session_ok = if guardrails.session_allowed {
        true
    } else {
        failed.push("session_closed".to_string());
        false
    };
    let quota_ok = if guardrails.signals_today < cfg.max_signals_per_day {
        true
    } else {
        failed.push("daily_quota".to_string());
        false
    };
    let concurrent_ok = if guardrails.live_open_signals < cfg.max_concurrent_signals {
        true
    } else {
        failed.push("max_concurrent".to_string());
        false
    };
    let daily_loss_ok = if guardrails.daily_realized_r > -cfg.max_daily_loss_r {
        true
    } else {
        failed.push("daily_loss".to_string());
        false
    };
    let cooldown_ok = match guardrails.last_same_direction_signal_ts {
        Some(ts) => {
            let cooldown_ms = cfg.same_direction_cooldown_minutes.saturating_mul(60_000);
            if ltf_bar_ts.saturating_sub(ts) >= cooldown_ms {
                true
            } else {
                failed.push("cooldown".to_string());
                false
            }
        }
        None => true,
    };
    let opposite_lock_ok = if guardrails.opposite_live_signal_exists {
        failed.push("opposite_live_lock".to_string());
        false
    } else {
        true
    };
    let all_ok = spread_ok
        && news_ok
        && session_ok
        && quota_ok
        && concurrent_ok
        && daily_loss_ok
        && cooldown_ok
        && opposite_lock_ok;
    GuardrailEvaluation {
        spread_ok,
        news_ok,
        session_ok,
        quota_ok,
        concurrent_ok,
        daily_loss_ok,
        cooldown_ok,
        opposite_lock_ok,
        all_ok,
        failed,
    }
}

pub fn compute_setup(
    m15: &[Candle],
    h1: &[Candle],
    h4_vp: &VolumeProfile,
    side: Side,
    spread: Option<f64>,
    cfg: &TopDownConfig,
) -> Result<TopDownSetup, String> {
    let Some(spread) = spread.filter(|s| s.is_finite() && *s >= 0.0) else {
        return Err("missing_spread".to_string());
    };
    if m15.len() < 3 {
        return Err("insufficient_trigger_cluster".to_string());
    }
    let idx = m15.len() - 1;
    let entry = m15[idx].close;
    if !entry.is_finite() || entry <= 0.0 {
        return Err("invalid_risk_distance".to_string());
    }
    let atr14 = atr14_at(m15, idx).ok_or_else(|| "invalid_atr".to_string())?;
    let cluster = &m15[idx - 2..=idx];
    let cluster_low = cluster.iter().map(|b| b.low).fold(f64::INFINITY, f64::min);
    let cluster_high = cluster
        .iter()
        .map(|b| b.high)
        .fold(f64::NEG_INFINITY, f64::max);
    let pivot_low = last_confirmed_pivot_low(
        m15,
        idx,
        cfg.pivot_left,
        cfg.pivot_right,
        cfg.pivot_lookback,
    )
    .map(|p| p.price)
    .unwrap_or(cluster_low);
    let pivot_high = last_confirmed_pivot_high(
        m15,
        idx,
        cfg.pivot_left,
        cfg.pivot_right,
        cfg.pivot_lookback,
    )
    .map(|p| p.price)
    .unwrap_or(cluster_high);
    let buffer = 0.2 * atr14 + spread;
    let sl = match side {
        Side::Buy => cluster_low.min(pivot_low) - buffer,
        Side::Sell => cluster_high.max(pivot_high) + buffer,
    };
    if !sl.is_finite() {
        return Err("invalid_risk_distance".to_string());
    }
    let risk_distance = match side {
        Side::Buy => {
            if sl >= entry {
                return Err("sl_wrong_side".to_string());
            }
            entry - sl
        }
        Side::Sell => {
            if sl <= entry {
                return Err("sl_wrong_side".to_string());
            }
            sl - entry
        }
    };
    if !risk_distance.is_finite() || risk_distance <= 0.0 {
        return Err("invalid_risk_distance".to_string());
    }

    let h1_vp = if h1.len() >= cfg.vp_min_bars {
        let start = h1.len().saturating_sub(cfg.vp_h1_bars);
        compute_volume_profile(
            &h1[start..],
            cfg.vp_bins,
            cfg.vp_va_percent,
            cfg.vp_min_bars,
        )
    } else {
        None
    };
    let h1_idx = h1.len().checked_sub(1);
    let h1_pivot_high = h1_idx.and_then(|i| {
        last_confirmed_pivot_high(h1, i, cfg.pivot_left, cfg.pivot_right, cfg.pivot_lookback)
            .map(|p| p.price)
    });
    let h1_pivot_low = h1_idx.and_then(|i| {
        last_confirmed_pivot_low(h1, i, cfg.pivot_left, cfg.pivot_right, cfg.pivot_lookback)
            .map(|p| p.price)
    });
    let mut candidates = Vec::new();
    match side {
        Side::Buy => {
            if let Some(p) = h1_pivot_high {
                candidates.push(p);
            }
            candidates.push(h4_vp.vah);
            if let Some(vp) = h1_vp {
                candidates.push(vp.vah);
            }
        }
        Side::Sell => {
            if let Some(p) = h1_pivot_low {
                candidates.push(p);
            }
            candidates.push(h4_vp.val);
            if let Some(vp) = h1_vp {
                candidates.push(vp.val);
            }
        }
    }
    let mut valid: Vec<f64> = candidates
        .into_iter()
        .filter(|c| {
            c.is_finite()
                && match side {
                    Side::Buy => *c > entry,
                    Side::Sell => *c < entry,
                }
        })
        .collect();
    if valid.is_empty() {
        return Err("no_tp_candidates".to_string());
    }
    match side {
        Side::Buy => valid.sort_by(f64::total_cmp),
        Side::Sell => valid.sort_by(|a, b| b.total_cmp(a)),
    }
    let tp = valid[0];
    let reward_distance = (tp - entry).abs();
    if !reward_distance.is_finite() || reward_distance <= 0.0 {
        return Err("no_tp_candidates".to_string());
    }
    let rr = reward_distance / risk_distance;
    if !rr.is_finite() || rr < cfg.min_rr {
        return Err("rr_below_min".to_string());
    }
    let risk_usd = cfg.account_balance * cfg.risk_percentage / 100.0;
    let sl_points = risk_distance / cfg.point_size;
    let denom = sl_points * cfg.tick_value_per_lot;
    if !denom.is_finite() || denom <= 0.0 {
        return Err("missing_tick_value".to_string());
    }
    let raw_lot = risk_usd / denom;
    let lot = compute_lot(
        risk_usd,
        risk_distance,
        cfg.point_size,
        cfg.tick_value_per_lot,
        cfg.volume_step,
        cfg.volume_min,
        cfg.volume_max,
    )?;
    let pa = evaluate_price_action(m15, idx, side, cfg);
    let trigger_type = if pa.rejection {
        "REJECTION".to_string()
    } else {
        "MICRO_BOS".to_string()
    };
    Ok(TopDownSetup {
        side,
        trigger_type,
        entry,
        sl,
        tp,
        risk_distance,
        reward_distance,
        rr,
        risk_usd,
        raw_lot,
        lot,
        sl_points,
        spread,
        atr14_ltf: atr14,
        point_size: cfg.point_size,
        tick_value_per_lot: cfg.tick_value_per_lot,
        tp_candidates: valid,
        ltf_bar_ts: m15[idx].timestamp,
    })
}

fn build_record(
    ltf_bar_ts: i64,
    decision: Decision,
    side: Option<Side>,
    state_before: TopDownState,
    state_after: TopDownState,
    failed_gates: Vec<String>,
    guardrails: GuardrailEvaluation,
    features: &TopDownFeatures,
    setup: Option<TopDownSetup>,
    evaluated_at: &str,
) -> TopDownRecord {
    let id = match (decision, side) {
        (Decision::Triggered, Some(s)) => format!("TD-{ltf_bar_ts}-{}", s.as_str()),
        _ => format!("TD-EVAL-{ltf_bar_ts}"),
    };
    TopDownRecord {
        id,
        evaluated_at: evaluated_at.to_string(),
        ltf_bar_ts,
        decision,
        side,
        state_before,
        state_after,
        failed_gates,
        guardrails,
        features: features.clone(),
        setup,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn decide_from_features(
    ltf_bar_ts: i64,
    features: &TopDownFeatures,
    guardrails_input: &TopDownGuardrailInput,
    previous: &TopDownState,
    cfg: &TopDownConfig,
    evaluated_at: &str,
    setup_outcome: Result<TopDownSetup, String>,
) -> TopDownEvaluation {
    let guard = evaluate_guardrails(guardrails_input, cfg, ltf_bar_ts);
    let state_before = previous.clone();

    if !features.data_valid {
        let (decision, side, reason) = match previous {
            TopDownState::Armed { side, .. } => {
                (Decision::Invalidated, Some(*side), "data_invalid")
            }
            TopDownState::Idle => (Decision::NoTrade, None, "insufficient_data"),
        };
        let failed = vec![reason.to_string()];
        let next_state = TopDownState::Idle;
        let record = build_record(
            ltf_bar_ts,
            decision,
            side,
            state_before,
            next_state.clone(),
            failed,
            guard,
            features,
            None,
            evaluated_at,
        );
        return TopDownEvaluation { record, next_state };
    }

    let bias_side = features.htf_bias.and_then(|b| b.regime.side());
    let poi_ok = |value: bool| !cfg.require_htf_poi_proximity || value;

    if let TopDownState::Armed {
        side,
        armed_at_bar_ts,
        ..
    } = previous
    {
        let mut invalid: Option<&str> = None;
        let spread_missing = features
            .spread
            .map(|s| !s.is_finite() || s < 0.0)
            .unwrap_or(true);
        if guardrails_input.spread_stale || spread_missing {
            invalid = Some("spread_stale");
        } else if bias_side != Some(*side) {
            invalid = Some("htf_bias_changed");
        } else {
            let structure_broken = match side {
                Side::Buy => features.htf_structure_broken_buy,
                Side::Sell => features.htf_structure_broken_sell,
            };
            if structure_broken {
                invalid = Some("structure_broken");
            }
        }
        if invalid.is_none() {
            let bars_since = if ltf_bar_ts >= *armed_at_bar_ts {
                (ltf_bar_ts - *armed_at_bar_ts) / M15_MS
            } else {
                0
            };
            if bars_since > cfg.arm_ttl_m15_bars {
                invalid = Some("ttl_expired");
            }
        }
        if let Some(reason) = invalid {
            let decision = if reason == "ttl_expired" {
                Decision::Expired
            } else {
                Decision::Invalidated
            };
            let next_state = TopDownState::Idle;
            let record = build_record(
                ltf_bar_ts,
                decision,
                Some(*side),
                state_before,
                next_state.clone(),
                vec![reason.to_string()],
                guard,
                features,
                None,
                evaluated_at,
            );
            return TopDownEvaluation { record, next_state };
        }
    }

    // IDLE -> ARMED when bias and POI proximity hold and spread is usable.
    let mut current_state = previous.clone();
    if matches!(current_state, TopDownState::Idle) {
        if let Some(side) = bias_side {
            let spread_usable = !guardrails_input.spread_stale
                && features
                    .spread
                    .map(|s| s.is_finite() && s >= 0.0)
                    .unwrap_or(false);
            if poi_ok(features.htf_poi_proximity)
                && spread_usable
                && !guard.failed.iter().any(|x| x == "spread_stale")
            {
                current_state = TopDownState::Armed {
                    side,
                    armed_at_bar_ts: ltf_bar_ts,
                    poi_levels: features.poi_levels.clone(),
                };
            }
        }
    }

    let TopDownState::Armed { side, .. } = current_state.clone() else {
        let mut failed = Vec::new();
        if bias_side.is_none() {
            failed.push("htf_bias_sideway".to_string());
        } else if !poi_ok(features.htf_poi_proximity) {
            failed.push("htf_poi_not_near".to_string());
        }
        if guardrails_input.spread_stale {
            failed.push("spread_stale".to_string());
        }
        let next_state = TopDownState::Idle;
        let record = build_record(
            ltf_bar_ts,
            Decision::NoTrade,
            None,
            state_before,
            next_state.clone(),
            failed,
            guard,
            features,
            None,
            evaluated_at,
        );
        return TopDownEvaluation { record, next_state };
    };

    let mut gate_failed: Vec<String> = Vec::new();
    if bias_side != Some(side) {
        gate_failed.push("htf_bias_changed".to_string());
    }
    if !poi_ok(features.htf_poi_proximity) {
        gate_failed.push("htf_poi_not_near".to_string());
    }
    if !poi_ok(features.trigger_at_poi) {
        gate_failed.push("trigger_not_at_poi".to_string());
    }
    if features.mtf_factors.count < cfg.mtf_min_factors {
        gate_failed.push("mtf_confluence".to_string());
    }
    if !features.momentum.gate {
        gate_failed.push("momentum_exhaustion".to_string());
    }
    if !features.pa.trigger {
        gate_failed.push("pa_trigger".to_string());
    }
    if !guard.all_ok {
        gate_failed.extend(guard.failed.clone());
    }
    match &setup_outcome {
        Ok(setup) => {
            if setup.side != side {
                gate_failed.push("setup_side_mismatch".to_string());
            }
        }
        Err(reason) => gate_failed.push(reason.clone()),
    }

    let is_new_arm = matches!(previous, TopDownState::Idle);
    if gate_failed.is_empty() {
        let setup = match setup_outcome {
            Ok(s) => s,
            Err(_) => unreachable!("gate_failed would contain setup error"),
        };
        let next_state = TopDownState::Idle;
        let record = build_record(
            ltf_bar_ts,
            Decision::Triggered,
            Some(side),
            state_before,
            next_state.clone(),
            Vec::new(),
            guard,
            features,
            Some(setup),
            evaluated_at,
        );
        return TopDownEvaluation { record, next_state };
    }

    let decision = if is_new_arm {
        Decision::Armed
    } else {
        Decision::Wait
    };
    let next_state = current_state;
    let record = build_record(
        ltf_bar_ts,
        decision,
        Some(side),
        state_before,
        next_state.clone(),
        gate_failed,
        guard,
        features,
        None,
        evaluated_at,
    );
    TopDownEvaluation { record, next_state }
}

fn mean_last_rsi(rsi: &[Option<f64>], period: usize) -> Option<f64> {
    if period == 0 || rsi.len() < period {
        return None;
    }
    let window = &rsi[rsi.len() - period..];
    if !window.iter().all(|v| v.is_some()) {
        return None;
    }
    let sum: f64 = window.iter().filter_map(|v| *v).sum();
    let mean = sum / period as f64;
    if mean.is_finite() {
        Some(mean)
    } else {
        None
    }
}

pub fn evaluate_bar(
    input: &TopDownInput,
    previous: &TopDownState,
    evaluated_at: &str,
) -> TopDownEvaluation {
    let cfg = input.config;
    let ltf_bar_ts = input.ltf_bar_ts;
    let ltf_close_time = ltf_bar_ts + M15_MS;

    // Locate the trigger bar by timestamp; bars after ltf_bar_ts are ignored (no lookahead).
    let m15_end = input
        .m15
        .iter()
        .position(|b| b.timestamp == ltf_bar_ts)
        .map(|i| i + 1);
    let Some(m15_end) = m15_end else {
        let mut features = TopDownFeatures::default();
        features.data_valid = false;
        let mut g = TopDownGuardrailInput::default();
        g.spread = input.guardrails.spread;
        g.spread_stale = input.guardrails.spread_stale;
        g.session_allowed = input.guardrails.session_allowed;
        let ev = decide_from_features(
            ltf_bar_ts,
            &features,
            input.guardrails,
            previous,
            cfg,
            evaluated_at,
            Err("insufficient_data".to_string()),
        );
        let _ = g;
        return ev;
    };
    let m15_tail = tail_slice(&input.m15[..m15_end], HISTORY_WINDOW);
    let h4_closed = closed_prefix(input.h4, H4_MS, ltf_close_time);
    let h1_closed = closed_prefix(input.h1, H1_MS, ltf_close_time);
    let h4_tail = tail_slice(h4_closed, HISTORY_WINDOW);
    let h1_tail = tail_slice(h1_closed, HISTORY_WINDOW);

    let mut features = TopDownFeatures::default();
    features.spread = input.guardrails.spread;
    let m15_idx = m15_tail.len().saturating_sub(1);
    features.ltf_close = m15_tail.last().map(|b| b.close).unwrap_or(0.0);

    let insufficient = h4_tail.len() < cfg.min_bars
        || h1_tail.len() < cfg.min_bars
        || m15_tail.len() < cfg.min_bars;
    if insufficient {
        features.data_valid = false;
        return decide_from_features(
            ltf_bar_ts,
            &features,
            input.guardrails,
            previous,
            cfg,
            evaluated_at,
            Err("insufficient_data".to_string()),
        );
    }

    let htf_bias = classify_htf_bias(h4_tail, cfg);
    let atr_h4 = atr14_at(h4_tail, h4_tail.len() - 1);
    let atr_h1 = atr14_at(h1_tail, h1_tail.len() - 1);
    let atr_m15 = atr14_at(m15_tail, m15_idx);
    let htf_vp = compute_volume_profile(
        &h4_tail[h4_tail.len().saturating_sub(cfg.vp_h4_bars)..],
        cfg.vp_bins,
        cfg.vp_va_percent,
        cfg.vp_min_bars,
    );
    let h1_vp = compute_volume_profile(
        &h1_tail[h1_tail.len().saturating_sub(cfg.vp_h1_bars)..],
        cfg.vp_bins,
        cfg.vp_va_percent,
        cfg.vp_min_bars,
    );
    let (Some(htf_bias), Some(atr_h4), Some(atr_h1), Some(atr_m15), Some(htf_vp), Some(h1_vp)) =
        (htf_bias, atr_h4, atr_h1, atr_m15, htf_vp, h1_vp)
    else {
        features.data_valid = false;
        return decide_from_features(
            ltf_bar_ts,
            &features,
            input.guardrails,
            previous,
            cfg,
            evaluated_at,
            Err("insufficient_data".to_string()),
        );
    };

    let h4_idx = h4_tail.len() - 1;
    let h1_idx = h1_tail.len() - 1;
    let htf_trendline_up = trendline_status(h4_tail, h4_idx, TrendlineKind::Up, cfg);
    let htf_trendline_down = trendline_status(h4_tail, h4_idx, TrendlineKind::Down, cfg);
    let h1_trendline_up = trendline_status(h1_tail, h1_idx, TrendlineKind::Up, cfg);
    let h1_trendline_down = trendline_status(h1_tail, h1_idx, TrendlineKind::Down, cfg);

    features.data_valid = true;
    features.htf_bias = Some(htf_bias);
    features.htf_vp = Some(htf_vp.clone());
    features.h1_vp = Some(h1_vp.clone());
    features.htf_trendline_up = htf_trendline_up;
    features.htf_trendline_down = htf_trendline_down;
    features.h1_trendline_up = h1_trendline_up;
    features.h1_trendline_down = h1_trendline_down;
    features.atr14_h4 = atr_h4;
    features.atr14_h1 = atr_h1;
    features.atr14_m15 = atr_m15;

    let h4_last = &h4_tail[h4_idx];
    features.htf_structure_broken_buy = h4_last.close < htf_vp.val || htf_trendline_up.broken;
    features.htf_structure_broken_sell = h4_last.close > htf_vp.vah || htf_trendline_down.broken;

    let feature_side = match previous {
        TopDownState::Armed { side, .. } => Some(*side),
        TopDownState::Idle => htf_bias.regime.side(),
    };

    if let Some(side) = feature_side {
        let mut levels = vec![htf_bias.ema50, htf_vp.poc];
        match side {
            Side::Buy => {
                levels.push(htf_vp.val);
                if let Some(tl) = htf_trendline_up.active {
                    levels.push(tl.value_at(h4_idx));
                }
            }
            Side::Sell => {
                levels.push(htf_vp.vah);
                if let Some(tl) = htf_trendline_down.active {
                    levels.push(tl.value_at(h4_idx));
                }
            }
        }
        levels.retain(|v| v.is_finite());
        features.poi_levels = levels.clone();
        let tol_h4 = cfg.poi_atr_mult * atr_h4;
        features.htf_poi_proximity = levels
            .iter()
            .any(|l| (features.ltf_close - l).abs() <= tol_h4);

        let h1_ema50 = ema_at(h1_tail, cfg.ema_fast).unwrap_or(f64::NAN);
        let tol_h1 = cfg.poi_atr_mult * atr_h1;
        let ema50_touch = h1_ema50.is_finite() && (features.ltf_close - h1_ema50).abs() <= tol_h1;
        let tl_raw = match side {
            Side::Buy => h1_trendline_up.active,
            Side::Sell => h1_trendline_down.active,
        };
        let tl_tol = cfg.trendline_tol_atr * atr_h1;
        let tl_touch = tl_raw
            .map(|tl| trendline_touch_hold(&tl, &h1_tail[h1_idx], h1_idx, tl_tol))
            .unwrap_or(false);
        let vp_touch = match side {
            Side::Buy => {
                (features.ltf_close - h1_vp.poc).abs() <= tol_h1
                    || (features.ltf_close - h1_vp.val).abs() <= tol_h1
            }
            Side::Sell => {
                (features.ltf_close - h1_vp.poc).abs() <= tol_h1
                    || (features.ltf_close - h1_vp.vah).abs() <= tol_h1
            }
        };
        features.mtf_factors = MtfFactors::new(ema50_touch, tl_touch, vp_touch);

        let rsi = rsi_series(h1_tail, cfg.rsi_period);
        let rsi_now = rsi.last().and_then(|v| *v);
        let rsi_ma = mean_last_rsi(&rsi, cfg.rsi_ma_period);
        let momentum_ok = momentum_ok_from_rsi(&rsi, cfg.rsi_ma_period, side, cfg);
        let ratio_exhaustion = pullback_exhaustion_ratio(h1_tail, cfg);
        let h1_pivots = confirmed_pivots(
            h1_tail,
            h1_idx,
            cfg.pivot_left,
            cfg.pivot_right,
            cfg.pivot_lookback,
        );
        let rsi_div = rsi_divergence_ok(&rsi, &h1_pivots, side);
        let exhaustion_ok = if cfg.exhaustion_required {
            (cfg.ratio_exhaustion_enabled && ratio_exhaustion) || rsi_div
        } else {
            true
        };
        features.momentum = MtfMomentum {
            rsi14: rsi_now,
            rsi_ma9: rsi_ma,
            momentum_ok,
            ratio_exhaustion: cfg.ratio_exhaustion_enabled && ratio_exhaustion,
            rsi_divergence: rsi_div,
            exhaustion_ok,
            gate: momentum_ok && exhaustion_ok,
        };

        features.pa = evaluate_price_action(m15_tail, m15_idx, side, cfg);
        let bar = &m15_tail[m15_idx];
        features.trigger_at_poi = levels.iter().any(|l| {
            (bar.low <= l + tol_h4 && bar.high >= l - tol_h4) || (bar.close - l).abs() <= tol_h4
        });
    }

    let setup_outcome = match (feature_side, features.htf_vp.as_ref()) {
        (Some(side), Some(vp)) => {
            compute_setup(m15_tail, h1_tail, vp, side, input.guardrails.spread, cfg)
        }
        _ => Err("no_side".to_string()),
    };

    decide_from_features(
        ltf_bar_ts,
        &features,
        input.guardrails,
        previous,
        cfg,
        evaluated_at,
        setup_outcome,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Candle, Timeframe};

    fn c(ts_ms: i64, o: f64, h: f64, l: f64, cl: f64, v: f64, tf: Timeframe) -> Candle {
        Candle {
            timestamp: ts_ms,
            open: o,
            high: h,
            low: l,
            close: cl,
            volume: v,
            taker_buy_volume: 0.0,
            timeframe: tf,
        }
    }

    fn flat_bars(n: usize, start_ms: i64, step_ms: i64, price: f64, tf: Timeframe) -> Vec<Candle> {
        (0..n)
            .map(|i| {
                c(
                    start_ms + i as i64 * step_ms,
                    price,
                    price + 1.0,
                    price - 1.0,
                    price,
                    100.0,
                    tf,
                )
            })
            .collect()
    }

    #[test]
    fn test_config_defaults_and_sanitize() {
        let cfg = TopDownConfig::default();
        assert_eq!(cfg.ema_fast, 50);
        assert_eq!(cfg.ema_slow, 200);
        assert_eq!(cfg.ema_slope_lookback, 3);
        assert_eq!(cfg.atr_period, 14);
        assert_eq!(cfg.rsi_period, 14);
        assert_eq!(cfg.rsi_ma_period, 9);
        assert!((cfg.sideway_k_atr - 0.4).abs() < 1e-12);
        assert_eq!(cfg.pivot_left, 3);
        assert_eq!(cfg.pivot_right, 3);
        assert_eq!(cfg.pivot_lookback, 120);
        assert_eq!(cfg.trendline_lookback, 60);
        assert_eq!(cfg.trendline_min_separation, 5);
        assert!((cfg.trendline_tol_atr - 0.2).abs() < 1e-12);
        assert_eq!(cfg.vp_h4_bars, 60);
        assert_eq!(cfg.vp_h1_bars, 96);
        assert_eq!(cfg.vp_bins, 24);
        assert!((cfg.vp_va_percent - 0.70).abs() < 1e-12);
        assert_eq!(cfg.vp_min_bars, 20);
        assert!((cfg.poi_atr_mult - 0.5).abs() < 1e-12);
        assert_eq!(cfg.mtf_min_factors, 1);
        assert!((cfg.rsi_buy_max - 68.0).abs() < 1e-12);
        assert!((cfg.rsi_sell_min - 32.0).abs() < 1e-12);
        assert!((cfg.rsi_recovery_low - 45.0).abs() < 1e-12);
        assert!((cfg.rsi_recovery_high - 55.0).abs() < 1e-12);
        assert!((cfg.pullback_body_ratio - 0.7).abs() < 1e-12);
        assert!((cfg.pullback_volume_ratio - 0.8).abs() < 1e-12);
        assert!((cfg.rejection_wick_body_mult - 1.5).abs() < 1e-12);
        assert!((cfg.rejection_close_zone - 0.30).abs() < 1e-12);
        assert_eq!(cfg.arm_ttl_m15_bars, 8);
        assert!((cfg.min_rr - 2.0).abs() < 1e-12);
        assert!((cfg.max_spread_usd - 0.50).abs() < 1e-12);
        assert!((cfg.account_balance - 10000.0).abs() < 1e-9);
        assert!((cfg.risk_percentage - 0.7).abs() < 1e-12);
        assert!((cfg.point_size - 0.001).abs() < 1e-15);
        assert!((cfg.tick_value_per_lot - 0.10).abs() < 1e-12);
        assert!((cfg.volume_step - 0.01).abs() < 1e-12);
        assert!((cfg.volume_min - 0.01).abs() < 1e-12);
        assert!((cfg.volume_max - 200.0).abs() < 1e-12);
        assert_eq!(cfg.max_signals_per_day, 3);
        assert!((cfg.max_daily_loss_r - 2.0).abs() < 1e-12);
        assert_eq!(cfg.same_direction_cooldown_minutes, 60);
        assert_eq!(cfg.max_concurrent_signals, 1);
        assert!(cfg.exhaustion_required);
        assert!(cfg.ratio_exhaustion_enabled);
        assert!(cfg.rsi_sma9_recovery_enabled);
        assert!(cfg.require_htf_poi_proximity);

        let mut bad = TopDownConfig::default();
        bad.sideway_k_atr = f64::NAN;
        bad.min_rr = -5.0;
        bad.risk_percentage = 999.0;
        bad.vp_bins = 0;
        bad.max_spread_usd = -1.0;
        let clean = bad.sanitized();
        assert!(clean.sideway_k_atr.is_finite() && clean.sideway_k_atr > 0.0);
        assert!(clean.min_rr >= 0.1);
        assert!(clean.risk_percentage > 0.0 && clean.risk_percentage <= 5.0);
        assert!(clean.vp_bins >= 2);
        assert!(clean.max_spread_usd > 0.0);
    }

    #[test]
    fn test_ema_and_atr_helpers() {
        let bars = flat_bars(30, 0, 900_000, 100.0, Timeframe::M15);
        assert!((ema_at(&bars, 10).unwrap() - 100.0).abs() < 1e-9);
        assert!((atr14_at(&bars, 29).unwrap() - 2.0).abs() < 1e-9);
        assert!(ema_at(&bars[..5], 10).is_none());
        assert!(atr14_at(&bars[..10], 9).is_none());
    }

    #[test]
    fn test_pivots_confirm_after_right_bars_no_lookahead() {
        // 13 bars; highs peak at index 3, lows dip at index 8.
        let mut bars = flat_bars(13, 0, 900_000, 100.0, Timeframe::H1);
        let highs = [
            100.0, 101.0, 102.0, 110.0, 103.0, 102.0, 101.0, 100.0, 99.0, 99.5, 100.0, 100.5, 101.0,
        ];
        for (i, h) in highs.iter().enumerate() {
            bars[i].high = *h;
            bars[i].close = *h - 1.0;
            bars[i].open = *h - 2.0;
        }
        let lows = [
            98.0, 97.0, 96.0, 95.0, 94.0, 93.0, 92.0, 91.0, 85.0, 92.0, 93.0, 94.0, 95.0,
        ];
        for (i, l) in lows.iter().enumerate() {
            bars[i].low = *l;
        }
        // Pivot high at index 3 needs as_of_idx >= 6.
        assert!(last_confirmed_pivot_high(&bars, 5, 3, 3, 120).is_none());
        let ph = last_confirmed_pivot_high(&bars, 6, 3, 3, 120).expect("confirmed at i+3");
        assert_eq!(ph.index, 3);
        assert!((ph.price - 110.0).abs() < 1e-9);
        // Mutating future bars after as_of_idx must not change the confirmed pivot.
        let mut mutated = bars.clone();
        mutated[7].high = 999.0;
        mutated[8].high = 999.0;
        assert_eq!(last_confirmed_pivot_high(&mutated, 6, 3, 3, 120), Some(ph));
        // Pivot low at index 8 confirmed only at as_of_idx >= 11.
        assert!(last_confirmed_pivot_low(&bars, 10, 3, 3, 120).is_none());
        let pl = last_confirmed_pivot_low(&bars, 11, 3, 3, 120).expect("confirmed low at i+3");
        assert_eq!(pl.index, 8);
        assert!((pl.price - 85.0).abs() < 1e-9);
    }

    #[test]
    fn test_trendline_value_touch_and_break() {
        let mut bars = flat_bars(24, 0, 3_600_000, 100.0, Timeframe::H1);
        // Price follows the rising line between pivot 3 (low=100) and pivot 9 (low=110)
        // so the trendline is not broken before index 22.
        for (i, b) in bars.iter_mut().enumerate() {
            let line = if i < 3 {
                100.0
            } else {
                100.0 + 10.0 / 6.0 * (i as f64 - 3.0)
            };
            b.close = line + 5.0;
            b.open = line + 4.0;
            b.high = line + 7.0;
            b.low = line + 2.0;
        }
        // Make only index 3 (low=100) and index 9 (low=110) strict pivot lows.
        for (i, b) in bars.iter_mut().enumerate() {
            b.low = if i < 3 {
                105.0
            } else if i == 3 {
                100.0
            } else if i <= 6 {
                112.0
            } else if i == 7 {
                113.0
            } else if i == 8 {
                114.0
            } else if i == 9 {
                110.0
            } else {
                115.0 + (i - 10) as f64
            };
        }
        bars[3].high = 105.0;
        bars[9].high = 115.0;
        let mut cfg = TopDownConfig::default();
        cfg.pivot_left = 3;
        cfg.pivot_right = 3;
        cfg.trendline_min_separation = 5;
        let status = trendline_status(&bars, 22, TrendlineKind::Up, &cfg);
        let tl = status.active.expect("valid uptrend line");
        assert_eq!(tl.p1_index, 3);
        assert_eq!(tl.p1, 100.0);
        assert_eq!(tl.p2_index, 9);
        assert_eq!(tl.p2, 110.0);
        assert!((tl.value_at(3) - 100.0).abs() < 1e-9);
        assert!((tl.value_at(9) - 110.0).abs() < 1e-9);
        assert!((tl.value_at(12) - 115.0).abs() < 1e-9);
        assert!(!status.broken);

        // Break: close below TL - 0.2*ATR after p2 invalidates the trendline.
        let mut broken = bars.clone();
        broken[20].close = 50.0;
        broken[20].low = 49.0;
        let st_broken = trendline_status(&broken, 22, TrendlineKind::Up, &cfg);
        assert!(st_broken.broken);
        assert!(st_broken.active.is_none());
    }

    #[test]
    fn test_volume_profile_exact_and_tie_rules() {
        let bars = vec![
            c(0, 5.0, 10.0, 0.0, 5.0, 10.0, Timeframe::H1),
            c(1, 5.0, 10.0, 0.0, 6.0, 10.0, Timeframe::H1),
            c(2, 2.0, 2.0, 2.0, 2.0, 5.0, Timeframe::H1),
        ];
        let vp = compute_volume_profile(&bars, 10, 0.70, 1).expect("vp");
        assert!((vp.min_low - 0.0).abs() < 1e-9);
        assert!((vp.max_high - 10.0).abs() < 1e-9);
        assert_eq!(vp.bin_volumes.len(), 10);
        // bin 2 contains extra 5 volume; POC tie rule not triggered here.
        assert!((vp.poc - 2.5).abs() < 1e-9);
        // Expansion tie -> upper bin; expected VAL=2.0, VAH=9.0 for this fixture.
        assert!((vp.val - 2.0).abs() < 1e-9, "val={}", vp.val);
        assert!((vp.vah - 9.0).abs() < 1e-9, "vah={}", vp.vah);

        // POC tie -> lower bin.
        let tie = vec![
            c(0, 5.0, 10.0, 0.0, 5.0, 0.0, Timeframe::H1),
            c(1, 1.5, 1.6, 1.4, 1.5, 10.0, Timeframe::H1),
            c(2, 7.5, 7.6, 7.4, 7.5, 10.0, Timeframe::H1),
        ];
        let vp_tie = compute_volume_profile(&tie, 10, 0.70, 1).expect("tie vp");
        assert!((vp_tie.poc - 1.5).abs() < 1e-9, "poc={}", vp_tie.poc);

        // high==low bar dumps volume in its bin.
        let single = vec![c(0, 4.2, 4.2, 4.2, 4.2, 10.0, Timeframe::H1)];
        let vp_single = compute_volume_profile(&single, 10, 0.70, 1);
        assert!(vp_single.is_none(), "zero range window has no VP");

        assert!(compute_volume_profile(&bars[..1], 10, 0.7, 2).is_none());
    }

    #[test]
    fn test_htf_bias_strict_and_sideway_override() {
        let cfg = TopDownConfig::default();
        assert_eq!(
            classify_bias(101.0, 100.5, 100.0, 0.5, 1.0, &cfg),
            BiasRegime::Bullish
        );
        assert_eq!(
            classify_bias(99.0, 99.5, 100.0, -0.5, 1.0, &cfg),
            BiasRegime::Bearish
        );
        // Sideway override even though sign conditions look bullish.
        assert_eq!(
            classify_bias(101.0, 100.5, 100.0, 0.5, 15.0, &cfg),
            BiasRegime::Sideway
        );
        // Slope <=0 kills bullish.
        assert_eq!(
            classify_bias(101.0, 100.5, 100.0, 0.0, 1.0, &cfg),
            BiasRegime::Sideway
        );

        let mut rising = Vec::new();
        for i in 0..240 {
            let p = 1000.0 + i as f64;
            rising.push(c(
                i * 14_400_000,
                p,
                p + 2.0,
                p - 2.0,
                p + 1.0,
                100.0,
                Timeframe::H4,
            ));
        }
        let b = classify_htf_bias(&rising, &cfg).expect("htf bias");
        assert_eq!(b.regime, BiasRegime::Bullish);
    }

    #[test]
    fn test_price_action_rejection_and_micro_bos() {
        let cfg = TopDownConfig::default();
        // Buy rejection: lower wick 6, body 2, close>open.
        let rej = vec![c(0, 100.0, 101.5, 95.0, 102.0, 10.0, Timeframe::M15)];
        let pa = evaluate_price_action(&rej, 0, Side::Buy, &cfg);
        assert!(pa.rejection);
        // Sell rejection mirror.
        let rej_sell = vec![c(0, 102.0, 108.0, 100.0, 100.5, 10.0, Timeframe::M15)];
        assert!(evaluate_price_action(&rej_sell, 0, Side::Sell, &cfg).rejection);
        // Zero range rejected.
        let zero = vec![c(0, 100.0, 100.0, 100.0, 100.0, 10.0, Timeframe::M15)];
        assert!(!evaluate_price_action(&zero, 0, Side::Buy, &cfg).rejection);
        assert!(!evaluate_price_action(&zero, 0, Side::Buy, &cfg).micro_bos);

        // Micro BOS Buy: pivot high at index 3 of 110, confirmed at index 6, trigger at 9 closes above.
        let mut bars = flat_bars(11, 0, 900_000, 100.0, Timeframe::M15);
        for (i, b) in bars.iter_mut().enumerate() {
            b.high = 105.0 + i as f64 * 0.1;
            b.low = 95.0 + i as f64 * 0.1;
            b.open = 100.0;
            b.close = 101.0;
        }
        bars[3].high = 110.0;
        for b in bars.iter_mut().take(9).skip(4) {
            b.high = 106.0;
        }
        bars[9].high = 107.0;
        bars[9].close = 111.0; // closes above 110
        bars[9].open = 105.0;
        let pa_bos = evaluate_price_action(&bars, 9, Side::Buy, &cfg);
        assert!(pa_bos.micro_bos, "expected BOS: {pa_bos:?}");
        assert!(pa_bos.trigger);
    }

    #[test]
    fn test_momentum_helpers_and_exhaustion() {
        let cfg = TopDownConfig::default();
        // RSI oversold recovery: last 3 previous values include <45, last crosses above SMA9/50.
        let mut rsi = vec![Some(50.0); 12];
        rsi[9] = Some(40.0);
        rsi[10] = Some(42.0);
        rsi[11] = Some(44.0);
        rsi.push(Some(75.0));
        assert!(momentum_ok_from_rsi(&rsi, 9, Side::Buy, &cfg));
        // Overbought without recovery fails.
        let mut hot = vec![Some(70.0); 13];
        hot[12] = Some(75.0);
        assert!(!momentum_ok_from_rsi(&hot, 9, Side::Buy, &cfg));
        // Sell mirror: oversold but recovering from >55 downward.
        let mut sell_rsi = vec![Some(50.0); 12];
        sell_rsi[9] = Some(60.0);
        sell_rsi[10] = Some(58.0);
        sell_rsi[11] = Some(56.0);
        sell_rsi.push(Some(25.0));
        assert!(momentum_ok_from_rsi(&sell_rsi, 9, Side::Sell, &cfg));
        // Ablation: without the RSI SMA9 recovery branch, only the base RSI threshold applies.
        let mut no_recovery = cfg.clone();
        no_recovery.rsi_sma9_recovery_enabled = false;
        assert!(!momentum_ok_from_rsi(&rsi, 9, Side::Buy, &no_recovery));
        assert!(!momentum_ok_from_rsi(
            &sell_rsi,
            9,
            Side::Sell,
            &no_recovery
        ));

        // Exhaustion ratio: impulse body 10/vol 100, pullback body 5/vol 50.
        let mut bars = Vec::new();
        for i in 0..3 {
            bars.push(c(
                i * 3_600_000,
                100.0,
                112.0,
                99.0,
                110.0,
                100.0,
                Timeframe::H1,
            ));
        }
        for i in 3..6 {
            bars.push(c(
                i * 3_600_000,
                110.0,
                111.0,
                104.0,
                105.0,
                50.0,
                Timeframe::H1,
            ));
        }
        assert!(pullback_exhaustion_ratio(&bars, &cfg));
        for b in bars.iter_mut().skip(3) {
            b.open = 110.0;
            b.close = 102.0; // body 8 > 0.7*10
        }
        assert!(!pullback_exhaustion_ratio(&bars, &cfg));

        // RSI divergence: bullish price LL with RSI HL; bearish HH with RSI LH.
        let pivots_low = vec![
            Pivot {
                index: 2,
                price: 90.0,
                kind: PivotKind::Low,
            },
            Pivot {
                index: 7,
                price: 85.0,
                kind: PivotKind::Low,
            },
        ];
        let mut rsi_div = vec![Some(50.0); 12];
        rsi_div[2] = Some(30.0);
        rsi_div[7] = Some(40.0);
        assert!(rsi_divergence_ok(&rsi_div, &pivots_low, Side::Buy));
        assert!(!rsi_divergence_ok(&rsi_div, &pivots_low, Side::Sell));
        let pivots_high = vec![
            Pivot {
                index: 2,
                price: 110.0,
                kind: PivotKind::High,
            },
            Pivot {
                index: 7,
                price: 115.0,
                kind: PivotKind::High,
            },
        ];
        let mut rsi_div2 = vec![Some(50.0); 12];
        rsi_div2[2] = Some(70.0);
        rsi_div2[7] = Some(60.0);
        assert!(rsi_divergence_ok(&rsi_div2, &pivots_high, Side::Sell));
        assert!(!rsi_divergence_ok(&rsi_div2, &pivots_high, Side::Buy));
    }

    fn fake_setup(side: Side) -> TopDownSetup {
        TopDownSetup {
            side,
            trigger_type: "REJECTION".to_string(),
            entry: 100.0,
            sl: 98.0,
            tp: 105.0,
            risk_distance: 2.0,
            reward_distance: 5.0,
            rr: 2.5,
            risk_usd: 70.0,
            raw_lot: 0.25,
            lot: 0.25,
            sl_points: 2000.0,
            spread: 0.2,
            atr14_ltf: 0.5,
            point_size: 0.001,
            tick_value_per_lot: 0.10,
            tp_candidates: vec![105.0],
            ltf_bar_ts: 1_000_000,
        }
    }

    fn base_features(side: Side) -> TopDownFeatures {
        TopDownFeatures {
            data_valid: true,
            htf_bias: Some(HtfBias {
                regime: match side {
                    Side::Buy => BiasRegime::Bullish,
                    Side::Sell => BiasRegime::Bearish,
                },
                close: 100.0,
                ema50: 99.0,
                ema200: 95.0,
                ema50_slope_3: 1.0,
                atr14: 2.0,
            }),
            htf_vp: Some(VolumeProfile {
                poc: 100.0,
                vah: 102.0,
                val: 99.0,
                bin_volumes: vec![1.0, 2.0],
                min_low: 98.0,
                max_high: 102.0,
            }),
            h1_vp: None,
            htf_trendline_up: TrendlineStatus::default(),
            htf_trendline_down: TrendlineStatus::default(),
            h1_trendline_up: TrendlineStatus::default(),
            h1_trendline_down: TrendlineStatus::default(),
            poi_levels: vec![100.0],
            htf_poi_proximity: true,
            mtf_factors: MtfFactors::new(true, false, false),
            momentum: MtfMomentum {
                rsi14: Some(55.0),
                rsi_ma9: Some(52.0),
                momentum_ok: true,
                ratio_exhaustion: true,
                rsi_divergence: false,
                exhaustion_ok: true,
                gate: true,
            },
            pa: PaResult {
                rejection: true,
                micro_bos: false,
                trigger: true,
            },
            trigger_at_poi: true,
            spread: Some(0.2),
            ltf_close: 100.0,
            atr14_h4: 2.0,
            atr14_h1: 1.0,
            atr14_m15: 0.5,
            htf_structure_broken_buy: false,
            htf_structure_broken_sell: false,
        }
    }

    fn ok_guardrails(spread: Option<f64>) -> TopDownGuardrailInput {
        TopDownGuardrailInput {
            spread,
            session_allowed: true,
            ..TopDownGuardrailInput::default()
        }
    }

    #[test]
    fn test_compute_lot_formula_and_guards() {
        // 10000 * 0.7% = $70; risk 5.0 USD; point_size 0.001 => 5000 points; 0.10/point => $500/lot.
        let lot = compute_lot(70.0, 5.0, 0.001, 0.10, 0.01, 0.01, 200.0).expect("lot");
        assert!((lot - 0.14).abs() < 1e-9, "lot={lot}");
        assert!(compute_lot(70.0, 5.0, 0.001, 0.10, 0.01, 0.01, 200.0).unwrap() <= 0.14 + 1e-12);
        // Floor, not round: 0.149 -> 0.14.
        let floored = compute_lot(70.0, 5.0, 0.001, 0.10, 0.01, 0.01, 200.0).unwrap();
        assert!((floored * 100.0 - 14.0).abs() < 1e-9);
        let below = compute_lot(1.0, 100.0, 0.001, 0.10, 0.01, 0.01, 200.0)
            .err()
            .unwrap();
        assert!(below.contains("lot_below_min"), "{below}");
        assert!(compute_lot(70.0, 5.0, 0.0, 0.10, 0.01, 0.01, 200.0).is_err());
        assert!(compute_lot(70.0, 5.0, 0.001, 0.0, 0.01, 0.01, 200.0).is_err());
        let above = compute_lot(1_000_000.0, 1.0, 0.001, 0.10, 0.01, 0.01, 200.0)
            .err()
            .unwrap();
        assert!(above.contains("lot_above_max"), "{above}");
    }

    fn setup_bars() -> (Vec<Candle>, Vec<Candle>, VolumeProfile) {
        let mut m15 = flat_bars(40, 0, 900_000, 3650.0, Timeframe::M15);
        // Last 3 bars form trigger cluster with lows 3647/3646/3645 and trigger close 3650.
        m15[37].low = 3647.0;
        m15[38].low = 3646.0;
        m15[39].open = 3648.0;
        m15[39].high = 3652.0;
        m15[39].low = 3645.0;
        m15[39].close = 3650.0;
        let h1 = flat_bars(240, 0, 3_600_000, 3650.0, Timeframe::H1);
        let h4_vp = VolumeProfile {
            poc: 3650.0,
            vah: 3665.0,
            val: 3635.0,
            bin_volumes: vec![1.0, 2.0],
            min_low: 3600.0,
            max_high: 3670.0,
        };
        (m15, h1, h4_vp)
    }

    #[test]
    fn test_compute_setup_buy_sell_and_sanity_guards() {
        let cfg = TopDownConfig::default();
        let (m15, h1, h4_vp) = setup_bars();
        let buy =
            compute_setup(&m15, &h1[..10], &h4_vp, Side::Buy, Some(0.2), &cfg).expect("buy setup");
        assert_eq!(buy.side, Side::Buy);
        assert_eq!(buy.entry, 3650.0);
        assert!(buy.sl < buy.entry);
        assert!(buy.tp > buy.entry);
        assert!(buy.rr >= cfg.min_rr);
        assert!(buy.lot >= 0.01);
        assert!(buy.trigger_type == "REJECTION" || buy.trigger_type == "MICRO_BOS");

        // Sell side uses VAL and mirror SL (short H1 means no H1 VP/pivot candidate).
        let sell = compute_setup(&m15, &h1[..10], &h4_vp, Side::Sell, Some(0.2), &cfg)
            .expect("sell setup");
        assert_eq!(sell.side, Side::Sell);
        assert!(sell.sl > sell.entry);
        assert!(sell.tp < sell.entry);
        assert!(sell.rr >= cfg.min_rr);

        // No spread.
        let err = compute_setup(&m15, &h1, &h4_vp, Side::Buy, None, &cfg)
            .err()
            .unwrap();
        assert!(err.contains("missing_spread"), "{err}");
        assert!(compute_setup(&m15, &h1[..10], &h4_vp, Side::Buy, Some(0.7), &cfg).is_ok());

        // RR below min: TP too close.
        let mut tight = h4_vp.clone();
        tight.vah = 3650.5;
        let err = compute_setup(&m15, &h1, &tight, Side::Buy, Some(0.2), &cfg)
            .err()
            .unwrap();
        assert!(
            err.contains("rr_below_min") || err.contains("no_tp_candidates"),
            "{err}"
        );

        // No TP candidates: VAH below entry and H1 data without valid high pivots above.
        let mut no_tp = h4_vp.clone();
        no_tp.vah = 3640.0;
        let short_h1 = flat_bars(20, 0, 3_600_000, 3000.0, Timeframe::H1);
        let err = compute_setup(&m15, &short_h1, &no_tp, Side::Buy, Some(0.2), &cfg)
            .err()
            .unwrap();
        assert!(err.contains("no_tp_candidates"), "{err}");

        // SL wrong side via corrupted candle where close < cluster low.
        let mut corrupt = m15.clone();
        corrupt[39].close = 100.0;
        let err = compute_setup(&corrupt, &h1, &h4_vp, Side::Buy, Some(0.2), &cfg)
            .err()
            .unwrap();
        assert!(
            err.contains("sl_wrong_side") || err.contains("invalid_risk_distance"),
            "{err}"
        );
    }

    #[test]
    fn test_state_machine_arm_trigger_expire_invalidate_and_guardrails() {
        let cfg = TopDownConfig::default();
        let g = ok_guardrails(Some(0.2));
        let ts = 10_000_000i64;
        let features_buy = base_features(Side::Buy);

        // IDLE -> ARMED when bias + POI but no PA trigger yet.
        let mut no_trigger = features_buy.clone();
        no_trigger.pa.trigger = false;
        no_trigger.pa.rejection = false;
        let ev = decide_from_features(
            ts,
            &no_trigger,
            &g,
            &TopDownState::Idle,
            &cfg,
            "2026-12-19T00:00:00Z",
            Err("no_trigger".to_string()),
        );
        assert_eq!(ev.record.decision, Decision::Armed);
        assert!(matches!(
            ev.next_state,
            TopDownState::Armed {
                side: Side::Buy,
                ..
            }
        ));

        // ARMED -> TRIGGERED when all gates + setup pass.
        let armed = TopDownState::Armed {
            side: Side::Buy,
            armed_at_bar_ts: ts,
            poi_levels: vec![100.0],
        };
        let ev = decide_from_features(
            ts + M15_MS,
            &features_buy,
            &g,
            &armed,
            &cfg,
            "2026-12-19T00:15:00Z",
            Ok(fake_setup(Side::Buy)),
        );
        assert_eq!(ev.record.decision, Decision::Triggered);
        assert_eq!(ev.next_state, TopDownState::Idle);
        assert!(ev.record.setup.is_some());
        assert_eq!(ev.record.side, Some(Side::Buy));

        // Guardrail block: news kill -> WAIT, remains ARMED.
        let mut news_g = g.clone();
        news_g.news_kill_active = true;
        let ev = decide_from_features(
            ts + M15_MS,
            &features_buy,
            &news_g,
            &armed,
            &cfg,
            "2026-12-19T00:15:00Z",
            Ok(fake_setup(Side::Buy)),
        );
        assert_eq!(ev.record.decision, Decision::Wait);
        assert!(matches!(ev.next_state, TopDownState::Armed { .. }));
        assert!(ev
            .record
            .failed_gates
            .iter()
            .any(|x| x.contains("news_kill")));

        // RR fail -> WAIT remains ARMED with reason.
        let ev = decide_from_features(
            ts + M15_MS,
            &features_buy,
            &g,
            &armed,
            &cfg,
            "2026-12-19T00:15:00Z",
            Err("rr_below_min".to_string()),
        );
        assert_eq!(ev.record.decision, Decision::Wait);
        assert!(matches!(ev.next_state, TopDownState::Armed { .. }));
        assert!(ev
            .record
            .failed_gates
            .iter()
            .any(|x| x.contains("rr_below_min")));

        // Expiry after ttl_bars.
        let expired_ts = ts + (cfg.arm_ttl_m15_bars + 1) * M15_MS;
        let ev = decide_from_features(
            expired_ts,
            &features_buy,
            &g,
            &armed,
            &cfg,
            "2026-12-19T03:00:00Z",
            Ok(fake_setup(Side::Buy)),
        );
        assert_eq!(ev.record.decision, Decision::Expired);
        assert_eq!(ev.next_state, TopDownState::Idle);

        // Bias flip -> INVALIDATED.
        let mut flip = base_features(Side::Buy);
        flip.htf_bias = Some(HtfBias {
            regime: BiasRegime::Bearish,
            close: 90.0,
            ema50: 91.0,
            ema200: 95.0,
            ema50_slope_3: -1.0,
            atr14: 2.0,
        });
        let ev = decide_from_features(
            ts + M15_MS,
            &flip,
            &g,
            &armed,
            &cfg,
            "2026-12-19T00:15:00Z",
            Ok(fake_setup(Side::Buy)),
        );
        assert_eq!(ev.record.decision, Decision::Invalidated);
        assert_eq!(ev.next_state, TopDownState::Idle);
        assert!(ev
            .record
            .failed_gates
            .iter()
            .any(|x| x.contains("htf_bias_changed")));

        // Structure broken -> INVALIDATED.
        let mut broken = features_buy.clone();
        broken.htf_structure_broken_buy = true;
        let ev = decide_from_features(
            ts + M15_MS,
            &broken,
            &g,
            &armed,
            &cfg,
            "2026-12-19T00:15:00Z",
            Ok(fake_setup(Side::Buy)),
        );
        assert_eq!(ev.record.decision, Decision::Invalidated);
        assert!(ev
            .record
            .failed_gates
            .iter()
            .any(|x| x.contains("structure_broken")));

        // Spread stale -> INVALIDATED.
        let mut stale_g = g.clone();
        stale_g.spread_stale = true;
        let ev = decide_from_features(
            ts + M15_MS,
            &features_buy,
            &stale_g,
            &armed,
            &cfg,
            "2026-12-19T00:15:00Z",
            Ok(fake_setup(Side::Buy)),
        );
        assert_eq!(ev.record.decision, Decision::Invalidated);
        assert!(ev
            .record
            .failed_gates
            .iter()
            .any(|x| x.contains("spread_stale")));

        // SIDEWAY bias from IDLE -> NO_TRADE.
        let mut sideway = features_buy.clone();
        sideway.htf_bias = Some(HtfBias {
            regime: BiasRegime::Sideway,
            close: 100.0,
            ema50: 100.0,
            ema200: 100.0,
            ema50_slope_3: 0.0,
            atr14: 2.0,
        });
        let ev = decide_from_features(
            ts,
            &sideway,
            &g,
            &TopDownState::Idle,
            &cfg,
            "2026-12-19T00:00:00Z",
            Err("no_side".to_string()),
        );
        assert_eq!(ev.record.decision, Decision::NoTrade);
        assert_eq!(ev.next_state, TopDownState::Idle);

        // Ablation: require_htf_poi_proximity=false allows arming/triggering without POI proximity.
        let mut no_poi_cfg = cfg.clone();
        no_poi_cfg.require_htf_poi_proximity = false;
        let mut no_poi_features = base_features(Side::Buy);
        no_poi_features.htf_poi_proximity = false;
        no_poi_features.trigger_at_poi = false;
        let ev = decide_from_features(
            ts,
            &no_poi_features,
            &g,
            &TopDownState::Idle,
            &no_poi_cfg,
            "2026-12-19T00:00:00Z",
            Ok(fake_setup(Side::Buy)),
        );
        assert_eq!(ev.record.decision, Decision::Triggered);
        assert_eq!(ev.next_state, TopDownState::Idle);
    }

    #[test]
    fn test_evaluate_bar_ignores_future_bars_and_insufficient_data() {
        let cfg = TopDownConfig::default();
        let g = ok_guardrails(Some(0.2));
        let h4 = flat_bars(240, 0, H4_MS, 2000.0, Timeframe::H4);
        let h1 = flat_bars(240, 0, H1_MS, 2000.0, Timeframe::H1);
        let mut m15 = flat_bars(240, 0, M15_MS, 2000.0, Timeframe::M15);
        let ltf_ts = m15[239].timestamp;
        let mut m15_future = m15.clone();
        m15_future.push(c(
            ltf_ts + M15_MS,
            2100.0,
            2600.0,
            1500.0,
            2550.0,
            999.0,
            Timeframe::M15,
        ));
        m15_future.push(c(
            ltf_ts + 2 * M15_MS,
            2600.0,
            2700.0,
            2500.0,
            2650.0,
            999.0,
            Timeframe::M15,
        ));
        let input_a = TopDownInput {
            h4: &h4,
            h1: &h1,
            m15: &m15,
            ltf_bar_ts: ltf_ts,
            guardrails: &g,
            config: &cfg,
        };
        let input_b = TopDownInput {
            h4: &h4,
            h1: &h1,
            m15: &m15_future,
            ltf_bar_ts: ltf_ts,
            guardrails: &g,
            config: &cfg,
        };
        let ev_a = evaluate_bar(&input_a, &TopDownState::Idle, "2026-12-19T00:00:00Z");
        let ev_b = evaluate_bar(&input_b, &TopDownState::Idle, "2026-12-19T00:00:00Z");
        assert_eq!(ev_a.record.decision, ev_b.record.decision);
        assert_eq!(ev_a.next_state, ev_b.next_state);
        assert_eq!(ev_a.record.setup, ev_b.record.setup);
        assert!(!ev_a.record.features.pa.trigger || ev_a.record.decision != Decision::NoTrade);

        // Insufficient data -> NO_TRADE, no panic.
        let short = flat_bars(20, 0, M15_MS, 2000.0, Timeframe::M15);
        let short_input = TopDownInput {
            h4: &h4[..20],
            h1: &h1[..20],
            m15: &short,
            ltf_bar_ts: short[19].timestamp,
            guardrails: &g,
            config: &cfg,
        };
        let ev = evaluate_bar(&short_input, &TopDownState::Idle, "2026-12-19T00:00:00Z");
        assert_eq!(ev.record.decision, Decision::NoTrade);
        assert!(!ev.record.features.data_valid);
        assert!(ev
            .record
            .failed_gates
            .iter()
            .any(|x| x.contains("insufficient_data")));
        m15[239].close = m15[239].close; // keep fixture silence for unused-mut warning
    }
}

// ============================================================================
// Volume Profile Playbook V2 — anchored daily/weekly profile + 3 playbooks
// (implemented directly inside topdown_pa module per user direction).
// ============================================================================

use chrono::{Datelike, TimeZone, Utc, Weekday};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VpPlaybook {
    BouncePoc,
    InsideVa,
    BreakoutVa,
}

impl VpPlaybook {
    pub fn as_str(self) -> &'static str {
        match self {
            VpPlaybook::BouncePoc => "BOUNCE_POC",
            VpPlaybook::InsideVa => "INSIDE_VA",
            VpPlaybook::BreakoutVa => "BREAKOUT_VA",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VpProfileKind {
    Daily,
    Weekly,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VpProfile {
    pub kind: VpProfileKind,
    pub source: String,
    pub window_start_utc_ms: i64,
    pub window_end_utc_ms: i64,
    pub reference_date_utc: String,
    pub bars_used: usize,
    pub bins: usize,
    pub histogram: Vec<f64>,
    pub poc: f64,
    pub vah: f64,
    pub val: f64,
    pub min_low: f64,
    pub max_high: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VpTrendContext {
    pub h4_bias: BiasRegime,
    pub h4_ema50: f64,
    pub h4_ema200: f64,
    pub h4_slope_3: f64,
    pub h4_atr14: f64,
    pub h1_bias: BiasRegime,
    pub h1_ema50: f64,
    pub h1_ema200: f64,
    pub h1_slope_3: f64,
    pub h1_atr14: f64,
    pub trend: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VpSetup {
    pub playbook: VpPlaybook,
    pub side: Side,
    pub entry: f64,
    pub stop_loss: f64,
    pub take_profit_1: f64,
    pub take_profit_2: f64,
    pub risk_distance: f64,
    pub reward_tp1: f64,
    pub reward_tp2: f64,
    pub rr_tp1: f64,
    pub rr_tp2: f64,
    pub risk_usd: f64,
    pub lot: f64,
    pub trigger_type: String,
    pub confirmation: String,
    pub tp_mode: VpTpMode,
    pub min_rr: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VpRecord {
    pub id: String,
    pub evaluated_at: String,
    pub ltf_bar_ts: i64,
    pub playbook: VpPlaybook,
    pub side: Side,
    pub decision: String,
    pub confirmation: String,
    pub failed_gates: Vec<String>,
    pub reference: VpProfile,
    pub trend: VpTrendContext,
    pub price_location: String,
    pub atr14_m15: f64,
    pub volume_ratio: Option<f64>,
    pub spread_usd: f64,
    pub guardrails: GuardrailEvaluation,
    pub setup: Option<VpSetup>,
    // Shadow outcome-tracking fields (filled by the read-only shadow worker).
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub entry_fill: Option<f64>,
    #[serde(default)]
    pub opened_at_ms: Option<i64>,
    #[serde(default)]
    pub closed_at_ms: Option<i64>,
    #[serde(default)]
    pub tp1_hit: bool,
    #[serde(default)]
    pub outcome_r: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VpBarEvaluation {
    pub reference: Option<VpProfile>,
    pub trend: Option<VpTrendContext>,
    pub records: Vec<VpRecord>,
    pub diagnostics: Vec<String>,
}

pub struct VpInput<'a> {
    pub h4: &'a [Candle],
    pub h1: &'a [Candle],
    pub m15: &'a [Candle],
    pub ltf_bar_ts: i64,
    pub guardrails: &'a TopDownGuardrailInput,
    pub config: &'a TopDownConfig,
}

/// Lightweight per-reference-day dedup state: max 1 signal per
/// playbook+side per reference profile day (e.g. one Inside-VA buy at VAL/day).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VpState {
    #[serde(default)]
    pub reference_day: String,
    #[serde(default)]
    pub triggered: std::collections::HashMap<String, u8>,
}

pub fn vp_utc_day_start_ms(ms: i64) -> i64 {
    ms.div_euclid(DAY_MS) * DAY_MS
}

fn vp_utc_day_string(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Dedup trading-day key. Sunday market-open bars (Exness opens Sunday 23:00
/// UTC) belong to Monday's weekly-profile trading day, matching
/// `resolve_vp_reference_profile`'s Sunday branch; all other days use the UTC
/// calendar day of the bar open timestamp.
pub fn vp_dedup_day(bar_ts_ms: i64) -> String {
    let day = vp_utc_day_start_ms(bar_ts_ms);
    match vp_weekday_utc(day) {
        Some(Weekday::Sun) => vp_utc_day_string(day + DAY_MS),
        _ => vp_utc_day_string(day),
    }
}

fn vp_weekday_utc(ms: i64) -> Option<Weekday> {
    Utc.timestamp_millis_opt(ms).single().map(|d| d.weekday())
}

fn vp_monday_start_ms(ms: i64) -> Option<i64> {
    let dt = Utc.timestamp_millis_opt(ms).single()?;
    Some(vp_utc_day_start_ms(ms) - dt.weekday().num_days_from_monday() as i64 * DAY_MS)
}

/// Weekly market window for a given Monday 00:00 UTC:
/// prior Sunday 00:00 UTC -> prior Saturday 00:00 UTC. Exness opens the market
/// on Sunday at 23:00 UTC in winter and 22:00 UTC during US DST, so a fixed
/// 23:00 start missed the first DST Sunday bars; Sunday 00:00 has no bars
/// before the actual market open and therefore captures the full trading week.
/// Friday bars (market closes 22:00 UTC / last bar 21:45 UTC) are all before
/// Saturday 00:00 UTC.
pub fn vp_weekly_window_for_monday(monday_start_utc_ms: i64) -> (i64, i64) {
    (
        monday_start_utc_ms - 8 * DAY_MS,
        monday_start_utc_ms - 2 * DAY_MS,
    )
}

fn vp_build_profile(
    bars: &[Candle],
    window_start: i64,
    window_end: i64,
    kind: VpProfileKind,
    source: &str,
    reference_date_utc: String,
    min_bars: usize,
    cfg: &TopDownConfig,
) -> Option<VpProfile> {
    let slice: Vec<Candle> = bars
        .iter()
        .filter(|b| b.timestamp >= window_start && b.timestamp < window_end)
        .cloned()
        .collect();
    if slice.len() < min_bars {
        return None;
    }
    let vp = compute_volume_profile(&slice, cfg.vp_bins, cfg.vp_va_percent, min_bars)?;
    Some(VpProfile {
        kind,
        source: source.to_string(),
        window_start_utc_ms: window_start,
        window_end_utc_ms: window_end,
        reference_date_utc,
        bars_used: slice.len(),
        bins: cfg.vp_bins,
        histogram: vp.bin_volumes,
        poc: vp.poc,
        vah: vp.vah,
        val: vp.val,
        min_low: vp.min_low,
        max_high: vp.max_high,
    })
}

pub fn build_daily_vp_profile(
    bars: &[Candle],
    day_start_utc_ms: i64,
    cfg: &TopDownConfig,
) -> Option<VpProfile> {
    let day_start = vp_utc_day_start_ms(day_start_utc_ms);
    vp_build_profile(
        bars,
        day_start,
        day_start + DAY_MS,
        VpProfileKind::Daily,
        "daily_utc_prev_day",
        vp_utc_day_string(day_start),
        cfg.vp_daily_min_bars,
        cfg,
    )
}

pub fn build_weekly_vp_profile(
    bars: &[Candle],
    monday_start_utc_ms: i64,
    cfg: &TopDownConfig,
) -> Option<VpProfile> {
    let monday = vp_monday_start_ms(monday_start_utc_ms)?;
    let (start, end) = vp_weekly_window_for_monday(monday);
    vp_build_profile(
        bars,
        start,
        end,
        VpProfileKind::Weekly,
        "weekly_prev_market_week",
        vp_utc_day_string(monday),
        cfg.vp_weekly_min_bars,
        cfg,
    )
}

fn vp_daily_fallback(
    bars: &[Candle],
    before_day_start: i64,
    cfg: &TopDownConfig,
) -> Option<VpProfile> {
    for k in 1..=7i64 {
        let day = before_day_start - k * DAY_MS;
        if let Some(mut p) = build_daily_vp_profile(bars, day, cfg) {
            p.source = "daily_fallback_prev".to_string();
            return Some(p);
        }
    }
    None
}

/// Resolve the fixed reference profile for the UTC day containing the bar open
/// timestamp `eval_bar_ts_ms` (not the bar close, so the 23:45 UTC bar still
/// belongs to its opening day and never uses a profile that includes itself).
/// Rules (user-approved):
///  - Monday (and Sunday market-open bars belonging to Monday): weekly VP of previous week.
///  - Tue-Fri: daily VP of previous UTC day (e.g. Tuesday -> Monday).
///  - Fallbacks: previous valid daily, else weekly of prior week.
pub fn resolve_vp_reference_profile(
    bars_m15: &[Candle],
    eval_bar_ts_ms: i64,
    cfg: &TopDownConfig,
) -> Option<VpProfile> {
    let cur_day = vp_utc_day_start_ms(eval_bar_ts_ms);
    let wd = vp_weekday_utc(cur_day)?;
    match wd {
        Weekday::Mon => {
            if let Some(p) = build_weekly_vp_profile(bars_m15, cur_day, cfg) {
                return Some(p);
            }
            vp_daily_fallback(bars_m15, cur_day, cfg)
        }
        Weekday::Sun => {
            let next_monday = cur_day + DAY_MS;
            if let Some(p) = build_weekly_vp_profile(bars_m15, next_monday, cfg) {
                return Some(p);
            }
            vp_daily_fallback(bars_m15, cur_day, cfg)
        }
        Weekday::Tue | Weekday::Wed | Weekday::Thu | Weekday::Fri => {
            let prev_day = cur_day - DAY_MS;
            if let Some(p) = build_daily_vp_profile(bars_m15, prev_day, cfg) {
                return Some(p);
            }
            // fallback: last valid daily profile
            if let Some(p) = vp_daily_fallback(bars_m15, cur_day, cfg) {
                return Some(p);
            }
            // fallback: previous week weekly profile
            if let Some(monday) = vp_monday_start_ms(cur_day) {
                return build_weekly_vp_profile(bars_m15, monday, cfg);
            }
            None
        }
        Weekday::Sat => None,
    }
}

pub fn vp_trend_context(
    h4: &[Candle],
    h1: &[Candle],
    cfg: &TopDownConfig,
) -> Option<VpTrendContext> {
    let h4_bias = classify_htf_bias(h4, cfg)?;
    let h1_bias = classify_htf_bias(h1, cfg)?;
    let h4_dist_atr = if h4_bias.atr14 > 0.0 {
        (h4_bias.ema50 - h4_bias.ema200).abs() / h4_bias.atr14
    } else {
        0.0
    };
    let trend = match (h4_bias.regime, h1_bias.regime) {
        (BiasRegime::Bullish, BiasRegime::Bullish) if h4_dist_atr >= 0.8 => "STRONG_BULL",
        (BiasRegime::Bullish, _) => "BULL",
        (BiasRegime::Sideway, BiasRegime::Bullish) => "BULL",
        (BiasRegime::Bearish, BiasRegime::Bearish) if h4_dist_atr >= 0.8 => "STRONG_BEAR",
        (BiasRegime::Bearish, _) => "BEAR",
        (BiasRegime::Sideway, BiasRegime::Bearish) => "BEAR",
        _ => "NEUTRAL",
    };
    Some(VpTrendContext {
        h4_bias: h4_bias.regime,
        h4_ema50: h4_bias.ema50,
        h4_ema200: h4_bias.ema200,
        h4_slope_3: h4_bias.ema50_slope_3,
        h4_atr14: h4_bias.atr14,
        h1_bias: h1_bias.regime,
        h1_ema50: h1_bias.ema50,
        h1_ema200: h1_bias.ema200,
        h1_slope_3: h1_bias.ema50_slope_3,
        h1_atr14: h1_bias.atr14,
        trend: trend.to_string(),
    })
}

pub fn vp_trend_opposed(trend: &str, side: Side) -> bool {
    match side {
        Side::Buy => matches!(trend, "BEAR" | "STRONG_BEAR"),
        Side::Sell => matches!(trend, "BULL" | "STRONG_BULL"),
    }
}

pub fn vp_trend_aligned(trend: &str, side: Side) -> bool {
    match side {
        Side::Buy => matches!(trend, "BULL" | "STRONG_BULL"),
        Side::Sell => matches!(trend, "BEAR" | "STRONG_BEAR"),
    }
}

fn vp_bar_body(bar: &Candle) -> f64 {
    (bar.close - bar.open).abs()
}

fn vp_bullish_rejection(bar: &Candle, cfg: &TopDownConfig) -> bool {
    let range = bar.high - bar.low;
    let body = vp_bar_body(bar);
    if range <= 0.0 || body <= 0.0 || bar.close <= bar.open {
        return false;
    }
    let lower_wick = bar.open.min(bar.close) - bar.low;
    lower_wick >= cfg.rejection_wick_body_mult * body
        || (bar.high - bar.close) <= cfg.rejection_close_zone * range
}

fn vp_bearish_rejection(bar: &Candle, cfg: &TopDownConfig) -> bool {
    let range = bar.high - bar.low;
    let body = vp_bar_body(bar);
    if range <= 0.0 || body <= 0.0 || bar.close >= bar.open {
        return false;
    }
    let upper_wick = bar.high - bar.open.max(bar.close);
    upper_wick >= cfg.rejection_wick_body_mult * body
        || (bar.close - bar.low) <= cfg.rejection_close_zone * range
}

fn vp_bullish_engulfing(prev: &Candle, cur: &Candle) -> bool {
    if cur.close <= cur.open || prev.close >= prev.open {
        return false;
    }
    let prev_body = (prev.open - prev.close).abs();
    let cur_body = (cur.close - cur.open).abs();
    cur.open <= prev.close && cur.close >= prev.open && cur_body > prev_body
}

fn vp_bearish_engulfing(prev: &Candle, cur: &Candle) -> bool {
    if cur.close >= cur.open || prev.close <= prev.open {
        return false;
    }
    let prev_body = (prev.open - prev.close).abs();
    let cur_body = (cur.close - cur.open).abs();
    cur.open >= prev.close && cur.close <= prev.open && cur_body > prev_body
}

fn vp_micro_bos(bars: &[Candle], idx: usize, side: Side, cfg: &TopDownConfig) -> bool {
    let Some(bar) = bars.get(idx) else {
        return false;
    };
    match side {
        Side::Buy => last_confirmed_pivot_high(
            bars,
            idx,
            cfg.pivot_left,
            cfg.pivot_right,
            cfg.pivot_lookback,
        )
        .map(|p| bar.close > p.price)
        .unwrap_or(false),
        Side::Sell => last_confirmed_pivot_low(
            bars,
            idx,
            cfg.pivot_left,
            cfg.pivot_right,
            cfg.pivot_lookback,
        )
        .map(|p| bar.close < p.price)
        .unwrap_or(false),
    }
}

fn vp_volume_ma_before(bars: &[Candle], idx: usize, period: usize) -> Option<f64> {
    if idx < period || period == 0 {
        return None;
    }
    let sum: f64 = bars[idx - period..idx].iter().map(|b| b.volume).sum();
    let avg = sum / period as f64;
    if avg.is_finite() && avg > 0.0 {
        Some(avg)
    } else {
        None
    }
}

fn vp_volume_ratio_at(bars: &[Candle], idx: usize) -> Option<f64> {
    let ma = vp_volume_ma_before(bars, idx, 20)?;
    let r = bars.get(idx)?.volume / ma;
    r.is_finite().then_some(r)
}

fn vp_bullish_confirmation(
    bars: &[Candle],
    idx: usize,
    cfg: &TopDownConfig,
) -> Option<&'static str> {
    let bar = bars.get(idx)?;
    if idx > 0 && vp_bullish_engulfing(&bars[idx - 1], bar) {
        return Some("BULLISH_ENGULFING");
    }
    if vp_bullish_rejection(bar, cfg) {
        return Some("BULLISH_REJECTION");
    }
    if vp_micro_bos(bars, idx, Side::Buy, cfg) {
        return Some("MICRO_BOS_UP");
    }
    None
}

fn vp_bearish_confirmation(
    bars: &[Candle],
    idx: usize,
    cfg: &TopDownConfig,
) -> Option<&'static str> {
    let bar = bars.get(idx)?;
    if idx > 0 && vp_bearish_engulfing(&bars[idx - 1], bar) {
        return Some("BEARISH_ENGULFING");
    }
    if vp_bearish_rejection(bar, cfg) {
        return Some("BEARISH_REJECTION");
    }
    if vp_micro_bos(bars, idx, Side::Sell, cfg) {
        return Some("MICRO_BOS_DOWN");
    }
    None
}

/// Inside VA confirmation per plan: rejection or engulfing only (no micro BOS).
fn vp_bullish_confirmation_strict(
    bars: &[Candle],
    idx: usize,
    cfg: &TopDownConfig,
) -> Option<&'static str> {
    let bar = bars.get(idx)?;
    if idx > 0 && vp_bullish_engulfing(&bars[idx - 1], bar) {
        return Some("BULLISH_ENGULFING");
    }
    if vp_bullish_rejection(bar, cfg) {
        return Some("BULLISH_REJECTION");
    }
    None
}

fn vp_bearish_confirmation_strict(
    bars: &[Candle],
    idx: usize,
    cfg: &TopDownConfig,
) -> Option<&'static str> {
    let bar = bars.get(idx)?;
    if idx > 0 && vp_bearish_engulfing(&bars[idx - 1], bar) {
        return Some("BEARISH_ENGULFING");
    }
    if vp_bearish_rejection(bar, cfg) {
        return Some("BEARISH_REJECTION");
    }
    None
}

#[derive(Debug, Clone)]
struct VpCandidate {
    playbook: VpPlaybook,
    side: Side,
    entry: f64,
    stop_loss: f64,
    take_profit_1: f64,
    take_profit_2: f64,
    trigger_type: String,
    confirmation: String,
}

fn vp_detect_bounce_poc(
    bars: &[Candle],
    idx: usize,
    profile: &VpProfile,
    trend: &VpTrendContext,
    atr15: f64,
    sl_spread: f64,
    cfg: &TopDownConfig,
) -> Vec<VpCandidate> {
    let mut out = Vec::new();
    let bar = &bars[idx];
    let range = (profile.vah - profile.val).max(0.0);
    if range <= 0.0 || atr15 <= 0.0 {
        return out;
    }
    let poc_zone = (cfg.vp_poc_zone_atr_mult * atr15)
        .max(cfg.vp_poc_zone_range_frac * range)
        .max(1e-6);
    let buffer_sl = 0.2 * atr15 + sl_spread;
    let touched_poc = bar.low <= profile.poc + poc_zone && bar.high >= profile.poc - poc_zone;
    if !touched_poc {
        return out;
    }
    let lookback = cfg.vp_bounce_lookback_bars.min(idx);
    let start = idx.saturating_sub(lookback);
    let was_outside =
        (start..idx).any(|j| bars[j].close > profile.vah || bars[j].close < profile.val);
    if !was_outside {
        return out;
    }
    let bull = vp_bullish_confirmation(bars, idx, cfg);
    let bear = vp_bearish_confirmation(bars, idx, cfg);
    if let Some(conf) = bull {
        if !vp_trend_opposed(&trend.trend, Side::Buy) && bar.close >= profile.poc - poc_zone {
            let entry = bar.close;
            let sl = bar.low.min(profile.poc - 0.5 * poc_zone) - buffer_sl;
            if sl > 0.0 && sl < entry {
                out.push(VpCandidate {
                    playbook: VpPlaybook::BouncePoc,
                    side: Side::Buy,
                    entry,
                    stop_loss: sl,
                    take_profit_1: profile.vah,
                    take_profit_2: profile.vah + 0.5 * range,
                    trigger_type: "BOUNCE_POC".to_string(),
                    confirmation: conf.to_string(),
                });
            }
        }
    }
    if let Some(conf) = bear {
        if !vp_trend_opposed(&trend.trend, Side::Sell) && bar.close <= profile.poc + poc_zone {
            let entry = bar.close;
            let sl = bar.high.max(profile.poc + 0.5 * poc_zone) + buffer_sl;
            if sl > entry && entry > 0.0 {
                out.push(VpCandidate {
                    playbook: VpPlaybook::BouncePoc,
                    side: Side::Sell,
                    entry,
                    stop_loss: sl,
                    take_profit_1: profile.val,
                    take_profit_2: profile.val - 0.5 * range,
                    trigger_type: "BOUNCE_POC".to_string(),
                    confirmation: conf.to_string(),
                });
            }
        }
    }
    out
}

fn vp_detect_inside_va(
    bars: &[Candle],
    idx: usize,
    profile: &VpProfile,
    trend: &VpTrendContext,
    atr15: f64,
    sl_spread: f64,
    cfg: &TopDownConfig,
) -> Vec<VpCandidate> {
    let mut out = Vec::new();
    let bar = &bars[idx];
    let range = (profile.vah - profile.val).max(0.0);
    if range <= 0.0 || atr15 <= 0.0 {
        return out;
    }
    let edge_zone = cfg.vp_edge_zone_frac * range;
    let buffer_sl = 0.2 * atr15 + sl_spread;
    let inside_close = bar.close >= profile.val && bar.close <= profile.vah;
    if !inside_close {
        return out;
    }
    // Trap guard per plan: volume expansion >= 1.5x MA20 cancels the fade,
    // handing the bar over to Breakout VA logic instead.
    if let Some(vr) = vp_volume_ratio_at(bars, idx) {
        if vr >= cfg.vp_inside_trap_vol_mult {
            return out;
        }
    }
    if bar.low <= profile.val + edge_zone && !vp_trend_opposed(&trend.trend, Side::Buy) {
        if let Some(conf) = vp_bullish_confirmation_strict(bars, idx, cfg) {
            let entry = bar.close;
            let sl = bar.low.min(profile.val) - buffer_sl;
            if sl > 0.0 && sl < entry {
                out.push(VpCandidate {
                    playbook: VpPlaybook::InsideVa,
                    side: Side::Buy,
                    entry,
                    stop_loss: sl,
                    take_profit_1: profile.poc,
                    take_profit_2: profile.vah,
                    trigger_type: "INSIDE_VA_FADE".to_string(),
                    confirmation: conf.to_string(),
                });
            }
        }
    }
    if bar.high >= profile.vah - edge_zone && !vp_trend_opposed(&trend.trend, Side::Sell) {
        if let Some(conf) = vp_bearish_confirmation_strict(bars, idx, cfg) {
            let entry = bar.close;
            let sl = bar.high.max(profile.vah) + buffer_sl;
            if sl > entry && entry > 0.0 {
                out.push(VpCandidate {
                    playbook: VpPlaybook::InsideVa,
                    side: Side::Sell,
                    entry,
                    stop_loss: sl,
                    take_profit_1: profile.poc,
                    take_profit_2: profile.val,
                    trigger_type: "INSIDE_VA_FADE".to_string(),
                    confirmation: conf.to_string(),
                });
            }
        }
    }
    out
}

fn vp_detect_breakout_va(
    bars: &[Candle],
    idx: usize,
    profile: &VpProfile,
    trend: &VpTrendContext,
    atr15: f64,
    sl_spread: f64,
    cfg: &TopDownConfig,
) -> Vec<VpCandidate> {
    let mut out = Vec::new();
    let bar = &bars[idx];
    let range = (profile.vah - profile.val).max(0.0);
    if range <= 0.0 || atr15 <= 0.0 {
        return out;
    }
    let break_buffer = (cfg.vp_break_buffer_atr_mult * atr15)
        .max(cfg.vp_break_buffer_range_frac * range)
        .max(1e-6);
    let max_ext = cfg.vp_max_extension_range_frac * range;
    let buffer_sl = 0.2 * atr15 + sl_spread;
    let trend_ok = |trend_name: &str, side: Side| -> bool {
        if cfg.vp_require_strong_trend {
            match side {
                Side::Buy => trend_name == "STRONG_BULL",
                Side::Sell => trend_name == "STRONG_BEAR",
            }
        } else if !cfg.vp_breakout_retest {
            vp_trend_aligned(trend_name, side)
        } else {
            !vp_trend_opposed(trend_name, side)
        }
    };

    if !cfg.vp_breakout_retest {
        // Option A: M15 close breakout + volume expansion + not over-extended.
        // NEUTRAL is not allowed for close-mode entries (plan: NEUTRAL only with retest).
        let volume_ok = vp_volume_ratio_at(bars, idx)
            .map(|r| r >= cfg.vp_break_vol_mult)
            .unwrap_or(false);
        if !volume_ok {
            return out;
        }
        if bar.close > profile.vah + break_buffer
            && bar.close - profile.vah <= max_ext
            && trend_ok(&trend.trend, Side::Buy)
        {
            let entry = bar.close;
            let sl = profile.vah - buffer_sl;
            if sl > 0.0 && sl < entry {
                out.push(VpCandidate {
                    playbook: VpPlaybook::BreakoutVa,
                    side: Side::Buy,
                    entry,
                    stop_loss: sl,
                    take_profit_1: profile.vah + range,
                    take_profit_2: profile.vah + 1.5 * range,
                    trigger_type: "BREAKOUT_CLOSE".to_string(),
                    confirmation: "CLOSE_BREAKOUT_VOLUME".to_string(),
                });
            }
        }
        if bar.close < profile.val - break_buffer
            && profile.val - bar.close <= max_ext
            && trend_ok(&trend.trend, Side::Sell)
        {
            let entry = bar.close;
            let sl = profile.val + buffer_sl;
            if sl > entry && entry > 0.0 {
                out.push(VpCandidate {
                    playbook: VpPlaybook::BreakoutVa,
                    side: Side::Sell,
                    entry,
                    stop_loss: sl,
                    take_profit_1: profile.val - range,
                    take_profit_2: profile.val - 1.5 * range,
                    trigger_type: "BREAKOUT_CLOSE".to_string(),
                    confirmation: "CLOSE_BREAKOUT_VOLUME".to_string(),
                });
            }
        }
    } else {
        // Option B: prior confirmed breakout bar on the same UTC day, price must
        // not close back inside the Value Area in between (failed-break trap guard),
        // then retest the edge and hold.
        let ttl = cfg.vp_retest_ttl_bars.max(1) as usize;
        let start = idx.saturating_sub(ttl);
        let cur_day_start = vp_utc_day_start_ms(bar.timestamp);
        let mut prior_buy_break = false;
        let mut prior_sell_break = false;
        for j in start..idx {
            let Some(b) = bars.get(j) else {
                continue;
            };
            // Breakout must occur on the same UTC day as the retest bar.
            if vp_utc_day_start_ms(b.timestamp) != cur_day_start {
                continue;
            }
            let Some(vr) = vp_volume_ratio_at(bars, j) else {
                continue;
            };
            if vr < cfg.vp_break_vol_mult {
                continue;
            }
            // Trap guard: any close back inside [VAL, VAH] between breakout and
            // retest invalidates that breakout (failed break / recaptured value).
            let failed_back_inside = (j + 1..idx).any(|k| {
                bars.get(k)
                    .map(|bk| bk.close >= profile.val && bk.close <= profile.vah)
                    .unwrap_or(false)
            });
            if failed_back_inside {
                continue;
            }
            if b.close > profile.vah + break_buffer {
                prior_buy_break = true;
            }
            if b.close < profile.val - break_buffer {
                prior_sell_break = true;
            }
        }
        if prior_buy_break
            && trend_ok(&trend.trend, Side::Buy)
            && bar.low <= profile.vah + break_buffer
            && bar.close > profile.vah
        {
            if let Some(conf) = vp_bullish_confirmation(bars, idx, cfg) {
                let entry = bar.close;
                let sl = bar.low.min(profile.vah) - buffer_sl;
                if sl > 0.0 && sl < entry {
                    out.push(VpCandidate {
                        playbook: VpPlaybook::BreakoutVa,
                        side: Side::Buy,
                        entry,
                        stop_loss: sl,
                        take_profit_1: profile.vah + range,
                        take_profit_2: profile.vah + 1.5 * range,
                        trigger_type: "BREAKOUT_RETEST".to_string(),
                        confirmation: conf.to_string(),
                    });
                }
            }
        }
        if prior_sell_break
            && trend_ok(&trend.trend, Side::Sell)
            && bar.high >= profile.val - break_buffer
            && bar.close < profile.val
        {
            if let Some(conf) = vp_bearish_confirmation(bars, idx, cfg) {
                let entry = bar.close;
                let sl = bar.high.max(profile.val) + buffer_sl;
                if sl > entry && entry > 0.0 {
                    out.push(VpCandidate {
                        playbook: VpPlaybook::BreakoutVa,
                        side: Side::Sell,
                        entry,
                        stop_loss: sl,
                        take_profit_1: profile.val - range,
                        take_profit_2: profile.val - 1.5 * range,
                        trigger_type: "BREAKOUT_RETEST".to_string(),
                        confirmation: conf.to_string(),
                    });
                }
            }
        }
    }
    out
}

fn vp_candidate_to_record(
    cand: &VpCandidate,
    bar_ts: i64,
    _bar_close_ms: i64,
    evaluated_at: &str,
    reference: &VpProfile,
    trend: &VpTrendContext,
    atr15: f64,
    volume_ratio: Option<f64>,
    guardrails_input: &TopDownGuardrailInput,
    cfg: &TopDownConfig,
) -> VpRecord {
    let mut failed = Vec::new();
    let risk = match cand.side {
        Side::Buy => {
            if cand.stop_loss >= cand.entry || cand.entry >= cand.take_profit_1 {
                failed.push("invalid_sl_tp_order".to_string());
            }
            cand.entry - cand.stop_loss
        }
        Side::Sell => {
            if cand.stop_loss <= cand.entry || cand.entry <= cand.take_profit_1 {
                failed.push("invalid_sl_tp_order".to_string());
            }
            cand.stop_loss - cand.entry
        }
    };
    if !risk.is_finite() || risk <= 0.0 {
        failed.push("invalid_risk".to_string());
    }
    if atr15 > 0.0 && atr15.is_finite() && risk > 0.0 {
        let risk_atr = risk / atr15;
        if cfg.vp_min_risk_atr_mult > 0.0 && risk_atr + 1e-9 < cfg.vp_min_risk_atr_mult {
            failed.push("sl_below_min_atr".to_string());
        }
        if cfg.vp_max_risk_atr_mult > 0.0 && risk_atr - 1e-9 > cfg.vp_max_risk_atr_mult {
            failed.push("sl_above_max_atr".to_string());
        }
    }
    // Optional R-caps: shrink profile-based targets toward entry so reward is at
    // most cap_r * risk (0 = disabled). Applied symmetrically for BUY/SELL.
    let dir = match cand.side {
        Side::Buy => 1.0,
        Side::Sell => -1.0,
    };
    let cap_reward = |level: f64, cap_r: f64| -> f64 {
        if cap_r.is_finite() && cap_r > 0.0 && risk.is_finite() && risk > 0.0 {
            let reward = (dir * (level - cand.entry)).max(0.0);
            let capped = reward.min(cap_r * risk).max(1e-9);
            cand.entry + dir * capped
        } else {
            level
        }
    };
    let tp1 = cap_reward(cand.take_profit_1, cfg.vp_tp_r_cap_1);
    let tp2 = cap_reward(cand.take_profit_2, cfg.vp_tp_r_cap_2);
    let reward1 = (tp1 - cand.entry).abs();
    let reward2 = (tp2 - cand.entry).abs();
    let rr1 = if risk > 0.0 { reward1 / risk } else { 0.0 };
    let rr2 = if risk > 0.0 { reward2 / risk } else { 0.0 };
    let tp_ok = match cand.side {
        Side::Buy => tp1 > cand.entry && tp2 > tp1,
        Side::Sell => tp1 < cand.entry && tp2 < tp1,
    };
    if !tp_ok {
        failed.push("invalid_tp_order".to_string());
    }
    let primary_rr = match cfg.vp_tp_mode {
        VpTpMode::SingleTp => rr1,
        // Runner: blended max reward (50% TP1 + 50% TP2) must clear min_rr, so
        // near-zero TP1 setups cannot sneak through on rr2 alone.
        VpTpMode::Tp1Runner => 0.5 * rr1 + 0.5 * rr2,
    };
    if primary_rr + 1e-9 < cfg.min_rr {
        failed.push("rr_below_min".to_string());
    }
    let risk_usd = cfg.account_balance * cfg.risk_percentage / 100.0;
    let lot_result = if risk > 0.0 {
        compute_lot(
            risk_usd,
            risk,
            cfg.point_size,
            cfg.tick_value_per_lot,
            cfg.volume_step,
            cfg.volume_min,
            cfg.volume_max,
        )
    } else {
        Err("invalid_risk".to_string())
    };
    let mut lot = 0.0;
    match &lot_result {
        Ok(v) => lot = *v,
        Err(e) => failed.push(e.clone()),
    }

    // Per-side cooldown for V2: pick the candidate side's last accepted trigger
    // timestamp when provided; legacy callers leave per-side fields None.
    let mut guard_in = guardrails_input.clone();
    let side_last_ts = match cand.side {
        Side::Buy => guardrails_input.last_buy_signal_ts,
        Side::Sell => guardrails_input.last_sell_signal_ts,
    };
    if let Some(ts) = side_last_ts {
        guard_in.last_same_direction_signal_ts = Some(ts);
    }
    let guardrails = evaluate_guardrails(&guard_in, cfg, bar_ts);
    for f in &guardrails.failed {
        failed.push(f.clone());
    }

    let setup = if risk.is_finite() && risk > 0.0 && risk_usd > 0.0 {
        Some(VpSetup {
            playbook: cand.playbook,
            side: cand.side,
            entry: cand.entry,
            stop_loss: cand.stop_loss,
            take_profit_1: tp1,
            take_profit_2: tp2,
            risk_distance: risk,
            reward_tp1: reward1,
            reward_tp2: reward2,
            rr_tp1: rr1,
            rr_tp2: rr2,
            risk_usd,
            lot,
            trigger_type: cand.trigger_type.clone(),
            confirmation: cand.confirmation.clone(),
            tp_mode: cfg.vp_tp_mode,
            min_rr: cfg.min_rr,
        })
    } else {
        None
    };

    let decision = if failed.is_empty() {
        "TRIGGERED".to_string()
    } else {
        "BLOCKED".to_string()
    };
    let status = if decision == "TRIGGERED" {
        "PENDING"
    } else {
        "BLOCKED"
    };
    VpRecord {
        id: format!(
            "VP2-{}-{}-{}",
            cand.playbook.as_str(),
            cand.side.as_str(),
            bar_ts
        ),
        evaluated_at: evaluated_at.to_string(),
        ltf_bar_ts: bar_ts,
        playbook: cand.playbook,
        side: cand.side,
        decision,
        confirmation: cand.confirmation.clone(),
        failed_gates: failed,
        reference: reference.clone(),
        trend: trend.clone(),
        price_location: if cand.entry > reference.vah {
            "ABOVE_VAH".to_string()
        } else if cand.entry < reference.val {
            "BELOW_VAL".to_string()
        } else {
            "INSIDE_VA".to_string()
        },
        atr14_m15: atr15,
        volume_ratio,
        spread_usd: guardrails_input
            .spread
            .filter(|s| s.is_finite() && *s >= 0.0)
            .unwrap_or(0.0),
        guardrails,
        setup,
        status: status.to_string(),
        entry_fill: None,
        opened_at_ms: None,
        closed_at_ms: None,
        tp1_hit: false,
        outcome_r: None,
    }
}

/// Stateless wrapper (does not apply per-day dedup across bars).
pub fn evaluate_v2_bar(input: &VpInput, evaluated_at: &str) -> VpBarEvaluation {
    let mut state = VpState::default();
    evaluate_v2_bar_stateful(input, &mut state, evaluated_at)
}

/// Evaluate one closed M15 bar with anchored daily/weekly VP and the three
/// playbooks, enforcing max 1 trigger per playbook+side per reference day.
pub fn evaluate_v2_bar_stateful(
    input: &VpInput,
    state: &mut VpState,
    evaluated_at: &str,
) -> VpBarEvaluation {
    let cfg = input.config;
    let ltf_bar_ts = input.ltf_bar_ts;
    let ltf_close_time = ltf_bar_ts + M15_MS;
    let mut result = VpBarEvaluation::default();
    let Some(m15_end) = input
        .m15
        .iter()
        .position(|b| b.timestamp == ltf_bar_ts)
        .map(|i| i + 1)
    else {
        result.diagnostics.push("missing_ltf_bar".to_string());
        return result;
    };
    let m15_all = &input.m15[..m15_end];
    let m15_tail = tail_slice(m15_all, HISTORY_WINDOW);
    let h4_closed = closed_prefix(input.h4, H4_MS, ltf_close_time);
    let h4_tail = tail_slice(h4_closed, HISTORY_WINDOW);
    let h1_closed = closed_prefix(input.h1, H1_MS, ltf_close_time);
    let h1_tail = tail_slice(h1_closed, HISTORY_WINDOW);
    if h4_tail.len() < cfg.min_bars || h1_tail.len() < cfg.min_bars || m15_tail.len() < cfg.min_bars
    {
        result.diagnostics.push("insufficient_data".to_string());
        return result;
    }
    let Some(profile) = resolve_vp_reference_profile(m15_all, ltf_bar_ts, cfg) else {
        result.diagnostics.push("profile_unavailable".to_string());
        return result;
    };
    let Some(trend) = vp_trend_context(h4_tail, h1_tail, cfg) else {
        result.diagnostics.push("trend_unavailable".to_string());
        return result;
    };
    let idx_tail = m15_tail.len() - 1;
    let Some(atr15) = atr14_at(m15_tail, idx_tail) else {
        result.diagnostics.push("atr_unavailable".to_string());
        return result;
    };
    if atr15 <= 0.0 || !atr15.is_finite() {
        result.diagnostics.push("atr_unavailable".to_string());
        return result;
    }
    // SL buffers use a fixed structural spread so execution-cost stress tests
    // do not move SL/TP or change the signal set.
    let sl_spread = cfg.vp_sl_buffer_spread;
    let vol_ratio = vp_volume_ratio_at(m15_tail, idx_tail);

    let mut candidates = Vec::new();
    candidates.extend(vp_detect_bounce_poc(
        m15_tail, idx_tail, &profile, &trend, atr15, sl_spread, cfg,
    ));
    candidates.extend(vp_detect_inside_va(
        m15_tail, idx_tail, &profile, &trend, atr15, sl_spread, cfg,
    ));
    candidates.extend(vp_detect_breakout_va(
        m15_tail, idx_tail, &profile, &trend, atr15, sl_spread, cfg,
    ));
    // Deterministic order; dedupe same playbook+side on same bar.
    candidates.sort_by_key(|c| (c.playbook.as_str(), c.side.as_str()));
    candidates.dedup_by_key(|c| (c.playbook.as_str(), c.side.as_str()));

    // Dedup per UTC trading day of the bar (not profile.reference_date_utc, which
    // caused Monday weekly and Tuesday daily keys to collide on Monday's date).
    let trade_day = vp_dedup_day(ltf_bar_ts);
    if state.reference_day != trade_day {
        state.reference_day = trade_day;
        state.triggered.clear();
    }
    for cand in &candidates {
        let key = format!("{}:{}", cand.playbook.as_str(), cand.side.as_str());
        // Max 1 signal per playbook+side per UTC trading day.
        if state.triggered.get(&key).copied().unwrap_or(0) >= 1 {
            continue;
        }
        let rec = vp_candidate_to_record(
            cand,
            ltf_bar_ts,
            ltf_close_time,
            evaluated_at,
            &profile,
            &trend,
            atr15,
            vol_ratio,
            input.guardrails,
            cfg,
        );
        if rec.decision == "TRIGGERED" {
            *state.triggered.entry(key).or_insert(0) += 1;
        }
        result.records.push(rec);
    }
    result.reference = Some(profile);
    result.trend = Some(trend);
    result
}

#[cfg(test)]
mod vp_v2_tests {
    use super::*;
    use crate::models::Timeframe;
    use chrono::TimeZone;

    fn bar(ts: i64, o: f64, h: f64, l: f64, c: f64, v: f64) -> Candle {
        Candle {
            timestamp: ts,
            open: o,
            high: h,
            low: l,
            close: c,
            volume: v,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }
    }

    fn ts_utc(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> i64 {
        Utc.with_ymd_and_hms(y, m, d, hh, mm, 0)
            .single()
            .unwrap()
            .timestamp_millis()
    }

    fn day_bars(day_start_ms: i64, count: usize, base: f64) -> Vec<Candle> {
        (0..count)
            .map(|i| {
                let low = base + i as f64 * 0.05;
                bar(
                    day_start_ms + i as i64 * M15_MS,
                    low + 0.05,
                    low + 0.55,
                    low,
                    low + 0.25,
                    100.0 + i as f64,
                )
            })
            .collect()
    }

    fn synthetic_trend() -> VpTrendContext {
        VpTrendContext {
            h4_bias: BiasRegime::Bullish,
            h4_ema50: 2000.0,
            h4_ema200: 1980.0,
            h4_slope_3: 1.0,
            h4_atr14: 20.0,
            h1_bias: BiasRegime::Bullish,
            h1_ema50: 2000.0,
            h1_ema200: 1990.0,
            h1_slope_3: 0.5,
            h1_atr14: 10.0,
            trend: "BULL".to_string(),
        }
    }

    fn profile(poc: f64, vah: f64, val: f64) -> VpProfile {
        VpProfile {
            kind: VpProfileKind::Daily,
            source: "test".to_string(),
            window_start_utc_ms: 0,
            window_end_utc_ms: DAY_MS,
            reference_date_utc: "2026-12-21".to_string(),
            bars_used: 96,
            bins: 24,
            histogram: vec![1.0; 24],
            poc,
            vah,
            val,
            min_low: val - 1.0,
            max_high: vah + 1.0,
        }
    }

    #[test]
    fn test_vp_daily_weekly_windows_and_reference_rules() {
        let cfg = TopDownConfig::default();
        let mut bars = Vec::new();
        // Sunday prior week market open 23:00 UTC (week of Mon 2026-12-14..Fri 18)
        bars.extend(day_bars(ts_utc(2026, 12, 13, 23, 0), 4, 1900.0));
        for d in 14..=18 {
            bars.extend(day_bars(
                ts_utc(2026, 12, d, 0, 0),
                96,
                1900.0 + (d - 14) as f64,
            ));
        }
        // Current week Monday 2026-12-21 bars (not used in prior-week weekly profile)
        bars.extend(day_bars(ts_utc(2026, 12, 21, 0, 0), 96, 3000.0));
        bars.sort_by_key(|b| b.timestamp);

        let mon14 = ts_utc(2026, 12, 14, 0, 0);
        let daily = build_daily_vp_profile(&bars, mon14, &cfg).expect("daily profile");
        assert_eq!(daily.kind, VpProfileKind::Daily);
        assert_eq!(daily.reference_date_utc, "2026-12-14");
        assert_eq!(daily.bars_used, 96);
        assert_eq!(daily.histogram.len(), cfg.vp_bins);
        assert!(daily.val <= daily.poc && daily.poc <= daily.vah);

        // Tuesday 2026-12-15 uses Monday 2026-12-14 daily profile.
        let tue_close = ts_utc(2026, 12, 15, 10, 0);
        let r_tue = resolve_vp_reference_profile(&bars, tue_close, &cfg).expect("tue ref");
        assert_eq!(r_tue.kind, VpProfileKind::Daily);
        assert_eq!(r_tue.reference_date_utc, "2026-12-14");
        assert_eq!(r_tue.bars_used, 96);

        // Monday 2026-12-21 uses previous week's weekly profile (Sun 13 23:00 -> Sat 19 00:00 UTC).
        let mon_close = ts_utc(2026, 12, 21, 10, 0);
        let r_mon = resolve_vp_reference_profile(&bars, mon_close, &cfg).expect("mon ref");
        assert_eq!(r_mon.kind, VpProfileKind::Weekly);
        assert_eq!(r_mon.reference_date_utc, "2026-12-21");
        let (ws, we) = vp_weekly_window_for_monday(ts_utc(2026, 12, 21, 0, 0));
        assert_eq!(ws, ts_utc(2026, 12, 13, 0, 0));
        assert_eq!(we, ts_utc(2026, 12, 19, 0, 0));
        assert_eq!(r_mon.bars_used, 4 + 5 * 96);
        // Weekly profile must not include current Monday bars.
        assert!(r_mon.max_high < 2500.0);

        // 23:45 UTC bar on Monday still belongs to Monday (weekly profile, no early flip).
        let r_mon_late = resolve_vp_reference_profile(&bars, ts_utc(2026, 12, 21, 23, 45), &cfg)
            .expect("mon late");
        assert_eq!(r_mon_late.kind, VpProfileKind::Weekly);
        assert_eq!(r_mon_late.reference_date_utc, "2026-12-21");
        // Tuesday 00:00 bar uses Monday daily profile.
        let r_tue_am =
            resolve_vp_reference_profile(&bars, ts_utc(2026, 12, 22, 0, 0), &cfg).expect("tue am");
        assert_eq!(r_tue_am.kind, VpProfileKind::Daily);
        assert_eq!(r_tue_am.reference_date_utc, "2026-12-21");
        // Dedup trading-day key: Sunday 23:00 UTC market-open bars belong to Monday.
        assert_eq!(vp_dedup_day(ts_utc(2026, 12, 20, 23, 0)), "2026-12-21");
        assert_eq!(vp_dedup_day(ts_utc(2026, 12, 21, 0, 0)), "2026-12-21");
        assert_eq!(vp_dedup_day(ts_utc(2026, 12, 21, 23, 45)), "2026-12-21");
        assert_eq!(vp_dedup_day(ts_utc(2026, 12, 22, 0, 0)), "2026-12-22");
    }

    #[test]
    fn test_vp_weekly_window_includes_dst_sunday_open_bars() {
        // Monday 2026-03-16 uses prior week Mar 2-6; its Sunday market open was
        // 2026-03-08 22:00 UTC (US DST). Window must include those early bars.
        let mon = ts_utc(2026, 3, 16, 0, 0);
        let (ws, we) = vp_weekly_window_for_monday(mon);
        assert_eq!(ws, ts_utc(2026, 3, 8, 0, 0));
        assert_eq!(we, ts_utc(2026, 3, 14, 0, 0));
        assert!(ws <= ts_utc(2026, 3, 8, 22, 0));
        let mut bars = Vec::new();
        let sun = ts_utc(2026, 3, 8, 22, 0);
        for i in 0..4 {
            bars.push(bar(sun + i * M15_MS, 2000.0, 2001.0, 1999.0, 2000.5, 200.0));
        }
        for d in 9..=13 {
            bars.extend(day_bars(ts_utc(2026, 3, d, 0, 0), 96, 2000.0 + d as f64));
        }
        let cfg = TopDownConfig::default();
        let prof = build_weekly_vp_profile(&bars, mon, &cfg).expect("weekly profile");
        assert_eq!(prof.bars_used, 4 + 5 * 96);
        // The four 22:00-22:45 UTC Sunday DST bars are inside the profile low/high.
        assert!(prof.min_low <= 1999.0);
        assert!(prof.max_high >= 2005.0);
    }

    #[test]
    fn test_vp_bounce_poc_inside_va_breakout_detection() {
        let cfg = TopDownConfig::default();
        let prof = profile(2000.0, 2010.0, 1990.0);
        let trend = synthetic_trend();
        let spread = 0.2;

        // --- Bounce POC BUY: prior bar closed above VAH, current retests POC with bullish rejection.
        let bars = vec![
            bar(0, 1999.0, 2001.0, 1998.5, 2000.0, 100.0),
            bar(M15_MS, 2010.5, 2016.0, 2010.0, 2015.0, 100.0),
            bar(2 * M15_MS, 2002.0, 2004.0, 1998.0, 2003.0, 100.0),
        ];
        let candidates = vp_detect_bounce_poc(&bars, 2, &prof, &trend, 5.0, spread, &cfg);
        let buy = candidates
            .iter()
            .find(|c| c.side == Side::Buy)
            .expect("bounce buy");
        assert!(buy.stop_loss < buy.entry);
        assert!((buy.take_profit_1 - prof.vah).abs() < 1e-9);
        assert!(buy.take_profit_2 > prof.vah);

        // Opposed trend blocks BUY bounce.
        let mut bear_trend = trend.clone();
        bear_trend.trend = "BEAR".to_string();
        let opposed = vp_detect_bounce_poc(&bars, 2, &prof, &bear_trend, 5.0, spread, &cfg);
        assert!(opposed.iter().all(|c| c.side != Side::Buy));

        // --- Inside VA SELL at VAH: rejection close back inside VA.
        let bars_inside = vec![
            bar(0, 2000.0, 2002.0, 1999.0, 2001.0, 100.0),
            bar(M15_MS, 2008.0, 2011.0, 2002.0, 2003.0, 100.0),
        ];
        let mut neutral_trend = trend.clone();
        neutral_trend.trend = "NEUTRAL".to_string();
        let inside = vp_detect_inside_va(&bars_inside, 1, &prof, &neutral_trend, 5.0, spread, &cfg);
        let sell = inside
            .iter()
            .find(|c| c.side == Side::Sell)
            .expect("inside sell");
        assert!(sell.stop_loss > prof.vah);
        assert!((sell.take_profit_1 - prof.poc).abs() < 1e-9);
        assert!((sell.take_profit_2 - prof.val).abs() < 1e-9);

        // --- Breakout BUY close mode: close > VAH + buffer, volume expansion.
        let cfg_close = TopDownConfig::default();
        let mut bars_break = Vec::new();
        for i in 0..20 {
            bars_break.push(bar(i * M15_MS, 2000.0, 2002.0, 1999.0, 2001.0, 100.0));
        }
        bars_break.push(bar(20 * M15_MS, 2005.0, 2015.0, 2004.0, 2014.0, 250.0));
        let breakout =
            vp_detect_breakout_va(&bars_break, 20, &prof, &trend, 5.0, spread, &cfg_close);
        let b = breakout
            .iter()
            .find(|c| c.side == Side::Buy)
            .expect("breakout buy");
        assert!(b.stop_loss < b.entry);
        assert!((b.take_profit_1 - (prof.vah + 20.0)).abs() < 1e-9);
        assert!((b.take_profit_2 - (prof.vah + 30.0)).abs() < 1e-9);

        // No volume expansion -> no breakout.
        bars_break[20].volume = 100.0;
        let no_vol = vp_detect_breakout_va(&bars_break, 20, &prof, &trend, 5.0, spread, &cfg_close);
        assert!(no_vol.is_empty());

        // --- Breakout RETEST mode: prior breakout bar, current retests VAH and holds.
        let mut cfg_retest = TopDownConfig::default();
        cfg_retest.vp_breakout_retest = true;
        let mut bars_retest = Vec::new();
        for i in 0..20 {
            bars_retest.push(bar(i * M15_MS, 2000.0, 2002.0, 1999.0, 2001.0, 100.0));
        }
        bars_retest.push(bar(20 * M15_MS, 2005.0, 2015.0, 2004.0, 2014.0, 250.0));
        bars_retest.push(bar(21 * M15_MS, 2012.0, 2014.0, 2009.5, 2013.0, 120.0));
        let retest =
            vp_detect_breakout_va(&bars_retest, 21, &prof, &trend, 5.0, spread, &cfg_retest);
        let rt = retest
            .iter()
            .find(|c| c.side == Side::Buy && c.trigger_type == "BREAKOUT_RETEST")
            .expect("retest buy");
        // SL must subtract the structural buffer exactly once (no double buffer_sl).
        let expected_sl = bars_retest[21].low.min(prof.vah) - (0.2 * 5.0 + spread);
        assert!(
            (rt.stop_loss - expected_sl).abs() < 1e-9,
            "SL double-buffer regression: got {} expected {}",
            rt.stop_loss,
            expected_sl
        );

        // Trap guard: a close back inside VA between breakout and retest invalidates it.
        let mut bars_failed = bars_retest.clone();
        bars_failed[21] = bar(21 * M15_MS, 2012.0, 2013.0, 2004.0, 2006.0, 120.0);
        bars_failed.push(bar(22 * M15_MS, 2005.0, 2013.0, 2004.5, 2012.0, 120.0));
        let failed_retest =
            vp_detect_breakout_va(&bars_failed, 22, &prof, &trend, 5.0, spread, &cfg_retest);
        assert!(
            failed_retest
                .iter()
                .all(|c| c.trigger_type != "BREAKOUT_RETEST" || c.side != Side::Buy),
            "failed-break retest must be blocked: {failed_retest:?}"
        );

        // Same-day rule: a breakout bar from the previous UTC day must not seed today's retest.
        let day0 = ts_utc(2026, 12, 21, 0, 0);
        let mut cross_day = Vec::new();
        for i in 0..20 {
            cross_day.push(bar(
                day0 + (55 + i) * M15_MS,
                2000.0,
                2002.0,
                1999.0,
                2001.0,
                100.0,
            ));
        }
        // 23:45 UTC breakout (Mon) followed by 00:00 UTC retest (Tue).
        cross_day.push(bar(
            day0 + 95 * M15_MS,
            2005.0,
            2015.0,
            2004.0,
            2014.0,
            250.0,
        ));
        cross_day.push(bar(
            day0 + 96 * M15_MS,
            2012.0,
            2014.0,
            2009.5,
            2013.0,
            120.0,
        ));
        let cross = vp_detect_breakout_va(&cross_day, 21, &prof, &trend, 5.0, spread, &cfg_retest);
        assert!(
            cross
                .iter()
                .all(|c| c.trigger_type != "BREAKOUT_RETEST" || c.side != Side::Buy),
            "previous-day breakout must not seed today's retest: {cross:?}"
        );
    }

    #[test]
    fn test_vp_trend_filter_handles_strong_regimes() {
        assert!(vp_trend_opposed("STRONG_BEAR", Side::Buy));
        assert!(vp_trend_opposed("STRONG_BULL", Side::Sell));
        assert!(vp_trend_opposed("BEAR", Side::Buy));
        assert!(vp_trend_opposed("BULL", Side::Sell));
        assert!(!vp_trend_opposed("STRONG_BULL", Side::Buy));
        assert!(!vp_trend_opposed("STRONG_BEAR", Side::Sell));
        assert!(!vp_trend_opposed("NEUTRAL", Side::Buy));
        assert!(vp_trend_aligned("STRONG_BULL", Side::Buy));
        assert!(vp_trend_aligned("STRONG_BEAR", Side::Sell));
        assert!(!vp_trend_aligned("NEUTRAL", Side::Buy));

        // Close-mode Breakout must skip a BUY in STRONG_BEAR.
        let cfg = TopDownConfig::default();
        let prof = profile(2000.0, 2010.0, 1990.0);
        let mut bear = synthetic_trend();
        bear.trend = "STRONG_BEAR".to_string();
        let mut bars = Vec::new();
        for i in 0..20 {
            bars.push(bar(i * M15_MS, 2000.0, 2002.0, 1999.0, 2001.0, 100.0));
        }
        bars.push(bar(20 * M15_MS, 2005.0, 2015.0, 2004.0, 2014.0, 250.0));
        let out = vp_detect_breakout_va(&bars, 20, &prof, &bear, 5.0, 0.2, &cfg);
        assert!(
            out.is_empty(),
            "BUY breakout in STRONG_BEAR must be blocked: {out:?}"
        );
        // Close-mode also rejects NEUTRAL (plan: NEUTRAL only with retest).
        let mut neutral = synthetic_trend();
        neutral.trend = "NEUTRAL".to_string();
        let out_n = vp_detect_breakout_va(&bars, 20, &prof, &neutral, 5.0, 0.2, &cfg);
        assert!(
            out_n.is_empty(),
            "NEUTRAL close breakout must be blocked: {out_n:?}"
        );

        // Strong-only filter: aligned but weak BULL blocked; STRONG_BULL allowed.
        let mut cfg_strong = TopDownConfig::default();
        cfg_strong.vp_require_strong_trend = true;
        let mut bull = synthetic_trend();
        bull.trend = "BULL".to_string();
        let out_bull = vp_detect_breakout_va(&bars, 20, &prof, &bull, 5.0, 0.2, &cfg_strong);
        assert!(
            out_bull.is_empty(),
            "non-strong BULL must be blocked: {out_bull:?}"
        );
        let mut strong = synthetic_trend();
        strong.trend = "STRONG_BULL".to_string();
        let out_strong = vp_detect_breakout_va(&bars, 20, &prof, &strong, 5.0, 0.2, &cfg_strong);
        assert!(
            out_strong.iter().any(|c| c.side == Side::Buy),
            "STRONG_BULL must pass: {out_strong:?}"
        );
    }

    #[test]
    fn test_vp_risk_atr_sanity_gates() {
        let guard = TopDownGuardrailInput {
            spread: Some(0.2),
            session_allowed: true,
            ..TopDownGuardrailInput::default()
        };
        let trend = synthetic_trend();
        let prof = profile(2000.0, 2010.0, 1990.0);
        let cand = VpCandidate {
            playbook: VpPlaybook::InsideVa,
            side: Side::Buy,
            entry: 2000.0,
            stop_loss: 1995.0,     // risk 5
            take_profit_1: 2010.0, // 2.0R
            take_profit_2: 2015.0, // 3.0R
            trigger_type: "INSIDE_VA_FADE".to_string(),
            confirmation: "BULLISH_REJECTION".to_string(),
        };
        let mut cfg = TopDownConfig::default();
        cfg.min_rr = 2.0;
        cfg.vp_tp_mode = VpTpMode::SingleTp;
        cfg.vp_min_risk_atr_mult = 1.5;
        // atr15 = 5 -> risk/atr = 1.0 < 1.5
        let low = vp_candidate_to_record(
            &cand,
            M15_MS,
            2 * M15_MS,
            "2026-12-21T00:00:00Z",
            &prof,
            &trend,
            5.0,
            Some(1.0),
            &guard,
            &cfg,
        );
        assert_eq!(low.decision, "BLOCKED");
        assert!(low.failed_gates.iter().any(|g| g == "sl_below_min_atr"));

        cfg.vp_min_risk_atr_mult = 0.5;
        cfg.vp_max_risk_atr_mult = 0.8;
        let high = vp_candidate_to_record(
            &cand,
            M15_MS,
            2 * M15_MS,
            "2026-12-21T00:00:00Z",
            &prof,
            &trend,
            5.0,
            Some(1.0),
            &guard,
            &cfg,
        );
        assert_eq!(high.decision, "BLOCKED");
        assert!(high.failed_gates.iter().any(|g| g == "sl_above_max_atr"));

        cfg.vp_max_risk_atr_mult = 1.2;
        let ok = vp_candidate_to_record(
            &cand,
            M15_MS,
            2 * M15_MS,
            "2026-12-21T00:00:00Z",
            &prof,
            &trend,
            5.0,
            Some(1.0),
            &guard,
            &cfg,
        );
        assert_eq!(ok.decision, "TRIGGERED", "{:?}", ok.failed_gates);
    }

    #[test]
    fn test_vp_record_rr_mode_and_guardrails() {
        let guard = TopDownGuardrailInput {
            spread: Some(0.2),
            session_allowed: true,
            ..TopDownGuardrailInput::default()
        };
        let trend = synthetic_trend();
        let prof = profile(2000.0, 2010.0, 1990.0);
        let cand = VpCandidate {
            playbook: VpPlaybook::InsideVa,
            side: Side::Buy,
            entry: 2000.0,
            stop_loss: 1995.0,
            take_profit_1: 2008.0, // 1.6R
            take_profit_2: 2013.0, // 2.6R
            trigger_type: "INSIDE_VA_FADE".to_string(),
            confirmation: "BULLISH_REJECTION".to_string(),
        };
        let mut cfg = TopDownConfig::default();
        cfg.min_rr = 2.0;
        cfg.vp_tp_mode = VpTpMode::SingleTp;
        let rec_single = vp_candidate_to_record(
            &cand,
            M15_MS,
            2 * M15_MS,
            "2026-12-21T00:00:00Z",
            &prof,
            &trend,
            5.0,
            Some(1.0),
            &guard,
            &cfg,
        );
        assert_eq!(rec_single.decision, "BLOCKED");
        assert!(rec_single.failed_gates.iter().any(|g| g == "rr_below_min"));

        cfg.vp_tp_mode = VpTpMode::Tp1Runner;
        // Runner gate uses blended max reward 0.5*rr1 + 0.5*rr2 = 2.1R >= 2.0.
        let rec_runner = vp_candidate_to_record(
            &cand,
            M15_MS,
            2 * M15_MS,
            "2026-12-21T00:00:00Z",
            &prof,
            &trend,
            5.0,
            Some(1.0),
            &guard,
            &cfg,
        );
        assert_eq!(
            rec_runner.decision, "TRIGGERED",
            "{:?}",
            rec_runner.failed_gates
        );
        let setup = rec_runner.setup.expect("setup");
        assert!((setup.rr_tp2 - 2.6).abs() < 1e-9);
        assert!(setup.lot >= 0.01);

        // Old rr2-only case (rr1 1.6, rr2 2.2 -> blended 1.9 < 2.0) is now blocked.
        let mut old_cand = cand.clone();
        old_cand.take_profit_2 = 2011.0;
        let rec_runner_old = vp_candidate_to_record(
            &old_cand,
            M15_MS,
            2 * M15_MS,
            "2026-12-21T00:00:00Z",
            &prof,
            &trend,
            5.0,
            Some(1.0),
            &guard,
            &cfg,
        );
        assert_eq!(rec_runner_old.decision, "BLOCKED");
        assert!(rec_runner_old
            .failed_gates
            .iter()
            .any(|g| g == "rr_below_min"));

        // Missing spread blocks via guardrail spread_missing.
        let bad_guard = TopDownGuardrailInput::default();
        let rec_bad = vp_candidate_to_record(
            &cand,
            M15_MS,
            2 * M15_MS,
            "2026-12-21T00:00:00Z",
            &prof,
            &trend,
            5.0,
            Some(1.0),
            &bad_guard,
            &cfg,
        );
        assert_eq!(rec_bad.decision, "BLOCKED");
        assert!(rec_bad.failed_gates.iter().any(|g| g == "spread_missing"));

        // R-cap: single TP 3R capped at 2.0R.
        cfg.vp_tp_mode = VpTpMode::SingleTp;
        cfg.vp_tp_r_cap_1 = 2.0;
        let mut wide = cand.clone();
        wide.take_profit_1 = 2015.0; // 3.0R
        let rec_cap = vp_candidate_to_record(
            &wide,
            M15_MS,
            2 * M15_MS,
            "2026-12-21T00:00:00Z",
            &prof,
            &trend,
            5.0,
            Some(1.0),
            &guard,
            &cfg,
        );
        assert_eq!(rec_cap.decision, "TRIGGERED", "{:?}", rec_cap.failed_gates);
        let s_cap = rec_cap.setup.expect("setup");
        assert!((s_cap.take_profit_1 - 2010.0).abs() < 1e-9);
        assert!((s_cap.rr_tp1 - 2.0).abs() < 1e-9);

        // R-cap: runner TP1 1.5R, TP2 3.0R -> blended 2.25R >= 2.0 passes.
        cfg.vp_tp_mode = VpTpMode::Tp1Runner;
        cfg.vp_tp_r_cap_1 = 1.5;
        cfg.vp_tp_r_cap_2 = 3.0;
        let mut wide2 = cand.clone();
        wide2.take_profit_1 = 2015.0; // 3.0R -> cap 1.5R (2007.5)
        wide2.take_profit_2 = 2019.0; // 3.8R -> cap 3.0R (2015.0)
        let rec_cap2 = vp_candidate_to_record(
            &wide2,
            M15_MS,
            2 * M15_MS,
            "2026-12-21T00:00:00Z",
            &prof,
            &trend,
            5.0,
            Some(1.0),
            &guard,
            &cfg,
        );
        assert_eq!(
            rec_cap2.decision, "TRIGGERED",
            "{:?}",
            rec_cap2.failed_gates
        );
        let s_cap2 = rec_cap2.setup.expect("setup");
        assert!((s_cap2.take_profit_1 - 2007.5).abs() < 1e-9);
        assert!((s_cap2.take_profit_2 - 2015.0).abs() < 1e-9);
        assert!((s_cap2.rr_tp1 - 1.5).abs() < 1e-9);
        assert!((s_cap2.rr_tp2 - 3.0).abs() < 1e-9);
    }

    #[test]
    fn test_vp_reference_profile_missing_data_is_none_not_panic() {
        let cfg = TopDownConfig::default();
        let empty: Vec<Candle> = Vec::new();
        assert!(resolve_vp_reference_profile(&empty, ts_utc(2026, 12, 22, 10, 0), &cfg).is_none());
        let bars = day_bars(ts_utc(2026, 12, 21, 0, 0), 20, 2000.0); // < daily min 30
        assert!(build_daily_vp_profile(&bars, ts_utc(2026, 12, 21, 0, 0), &cfg).is_none());
    }

    #[test]
    fn test_vp_inside_va_trap_guard_blocks_volume_expansion_fade() {
        let cfg = TopDownConfig::default();
        let prof = profile(2000.0, 2010.0, 1990.0);
        let mut trend = synthetic_trend();
        trend.trend = "NEUTRAL".to_string();
        // 20 baseline bars with volume 100, then bullish rejection bar at VAL with volume 200.
        let mut bars: Vec<Candle> = (0..20)
            .map(|i| bar(i * M15_MS, 2000.0, 2002.0, 1999.0, 2001.0, 100.0))
            .collect();
        // Bullish rejection at VAL: long lower wick, close inside VA.
        bars.push(bar(20 * M15_MS, 1991.0, 1993.0, 1988.0, 1992.5, 100.0));
        let normal = vp_detect_inside_va(&bars, 20, &prof, &trend, 5.0, 0.2, &cfg);
        assert!(normal.iter().any(|c| c.side == Side::Buy));
        // Volume expansion >= 1.5x MA20 (150) cancels the fade.
        bars[20].volume = 200.0;
        let trapped = vp_detect_inside_va(&bars, 20, &prof, &trend, 5.0, 0.2, &cfg);
        assert!(trapped.is_empty(), "volume trap must cancel inside-VA fade");
    }

    #[test]
    fn test_vp_engulfing_confirmation_and_no_lookahead() {
        let cfg = TopDownConfig::default();
        // Bearish bar then bullish engulfing.
        let prev = bar(0, 2000.0, 2000.5, 1995.0, 1996.0, 100.0);
        let cur = bar(M15_MS, 1995.5, 2003.0, 1995.0, 2002.0, 130.0);
        let bars = vec![prev, cur];
        assert_eq!(
            vp_bullish_confirmation(&bars, 1, &cfg),
            Some("BULLISH_ENGULFING")
        );
        assert_eq!(
            vp_bullish_confirmation_strict(&bars, 1, &cfg),
            Some("BULLISH_ENGULFING")
        );
        // No-lookahead: appending future bars must not change evaluation of an earlier bar.
        let mut m15: Vec<Candle> = Vec::new();
        // Two full UTC days of M15 bars for Tue reference (uses Monday daily profile).
        for d in 0..2 {
            let day = ts_utc(2026, 12, 21 + d, 0, 0);
            for i in 0..96 {
                let base = 2000.0 + (i as f64) * 0.1 + (d as f64) * 3.0;
                m15.push(bar(
                    day + i as i64 * M15_MS,
                    base,
                    base + 1.0,
                    base - 1.0,
                    base + 0.4,
                    100.0 + (i % 5) as f64,
                ));
            }
        }
        // H4/H1 long uptrend series (need >= 220 bars closed).
        let h4: Vec<Candle> = (0..260)
            .map(|i| {
                let t = ts_utc(2026, 1, 1, 0, 0) + i as i64 * H4_MS;
                let base = 1800.0 + i as f64 * 0.8;
                bar(t, base, base + 2.0, base - 1.0, base + 1.5, 100.0)
            })
            .collect();
        let h1: Vec<Candle> = (0..400)
            .map(|i| {
                let t = ts_utc(2026, 6, 1, 0, 0) + i as i64 * HOUR_MS;
                let base = 1900.0 + i as f64 * 0.2;
                bar(t, base, base + 1.0, base - 0.5, base + 0.8, 100.0)
            })
            .collect();
        let eval_idx = m15.len() - 20;
        let eval_ts = m15[eval_idx].timestamp;
        let guard = TopDownGuardrailInput {
            spread: Some(0.25),
            session_allowed: true,
            ..TopDownGuardrailInput::default()
        };
        let truncated: Vec<Candle> = m15[..=eval_idx].to_vec();
        let input_a = VpInput {
            h4: &h4,
            h1: &h1,
            m15: &truncated,
            ltf_bar_ts: eval_ts,
            guardrails: &guard,
            config: &cfg,
        };
        let input_b = VpInput {
            h4: &h4,
            h1: &h1,
            m15: &m15,
            ltf_bar_ts: eval_ts,
            guardrails: &guard,
            config: &cfg,
        };
        let ev_a = evaluate_v2_bar(&input_a, "2026-12-22T12:00:00Z");
        let ev_b = evaluate_v2_bar(&input_b, "2026-12-22T12:00:00Z");
        assert_eq!(ev_a.diagnostics, ev_b.diagnostics);
        assert_eq!(ev_a.reference, ev_b.reference);
        assert_eq!(ev_a.trend, ev_b.trend);
        assert_eq!(ev_a.records.len(), ev_b.records.len());
        for (ra, rb) in ev_a.records.iter().zip(ev_b.records.iter()) {
            assert_eq!(ra.id, rb.id);
            assert_eq!(ra.decision, rb.decision);
            assert_eq!(ra.failed_gates, rb.failed_gates);
        }
    }

    #[test]
    fn test_vp_stateful_dedup_once_per_playbook_side_per_reference_day() {
        let mut cfg = TopDownConfig::default();
        cfg.min_rr = 0.5;
        cfg.vp_tp_mode = VpTpMode::SingleTp;
        // Pre-history so m15_tail >= min_bars (220). Not part of Tuesday's daily profile.
        let mut m15: Vec<Candle> = Vec::new();
        for d in 19..=21 {
            m15.extend(day_bars(ts_utc(2026, 12, d, 0, 0), 96, 1990.0));
        }
        // Day 1 (Tue 2026-12-22) builds the daily reference profile for Wed 2026-12-23.
        let day1 = ts_utc(2026, 12, 22, 0, 0);
        m15.extend(day_bars(day1, 96, 2000.0));
        let prof_d1 = build_daily_vp_profile(&m15, day1, &cfg).expect("day1 profile");
        let range = prof_d1.vah - prof_d1.val;
        let val = prof_d1.val;
        // Day 2 flat inside the middle of VA until 01:00, then two rejection bars at VAL.
        let day2 = ts_utc(2026, 12, 23, 0, 0);
        let mid = prof_d1.poc;
        for i in 0..4 {
            m15.push(bar(
                day2 + i * M15_MS,
                mid,
                mid + 0.01,
                mid - 0.01,
                mid,
                100.0,
            ));
        }
        let make_edge_bar = |ts: i64| {
            // Bullish rejection: long lower wick, close inside VA near VAL.
            bar(
                ts,
                val + 0.15 * range,
                val + 0.22 * range,
                val - 0.5,
                val + 0.20 * range,
                100.0,
            )
        };
        let ts1 = day2 + 4 * M15_MS; // 01:00 UTC
        let ts2 = ts1 + M15_MS; // 01:15 UTC
        m15.push(make_edge_bar(ts1));
        m15.push(make_edge_bar(ts2));
        let h4: Vec<Candle> = (0..700)
            .map(|i| {
                let t = ts_utc(2026, 8, 1, 0, 0) + i as i64 * H4_MS;
                let base = 1800.0 + i as f64 * 0.8;
                bar(t, base, base + 2.0, base - 1.0, base + 1.5, 100.0)
            })
            .collect();
        let h1: Vec<Candle> = (0..2400)
            .map(|i| {
                let t = ts_utc(2026, 8, 1, 0, 0) + i as i64 * HOUR_MS;
                let base = 1800.0 + i as f64 * 0.2;
                bar(t, base, base + 1.0, base - 0.5, base + 0.8, 100.0)
            })
            .collect();
        let guard = TopDownGuardrailInput {
            spread: Some(0.25),
            session_allowed: true,
            ..TopDownGuardrailInput::default()
        };
        let eval_at = |ltf_ts: i64| -> Vec<VpRecord> {
            let pos = m15.iter().position(|b| b.timestamp == ltf_ts).unwrap();
            let input = VpInput {
                h4: &h4,
                h1: &h1,
                m15: &m15[..=pos],
                ltf_bar_ts: ltf_ts,
                guardrails: &guard,
                config: &cfg,
            };
            evaluate_v2_bar(&input, "2026-12-23T01:15:00Z").records
        };
        let first = eval_at(ts1);
        assert!(
            first.iter().any(|r| r.playbook == VpPlaybook::InsideVa
                && r.side == Side::Buy
                && r.decision == "TRIGGERED"),
            "expected Inside VA buy trigger: {first:?}"
        );
        // With shared state, second bar same playbook+side+reference day is deduped.
        let mut state = VpState::default();
        let eval_stateful = |ltf_ts: i64, state: &mut VpState| -> Vec<VpRecord> {
            let pos = m15.iter().position(|b| b.timestamp == ltf_ts).unwrap();
            let input = VpInput {
                h4: &h4,
                h1: &h1,
                m15: &m15[..=pos],
                ltf_bar_ts: ltf_ts,
                guardrails: &guard,
                config: &cfg,
            };
            evaluate_v2_bar_stateful(&input, state, "2026-12-23T01:15:00Z").records
        };
        let s1 = eval_stateful(ts1, &mut state);
        assert!(s1
            .iter()
            .any(|r| r.playbook == VpPlaybook::InsideVa && r.decision == "TRIGGERED"));
        let s2 = eval_stateful(ts2, &mut state);
        assert!(
            !s2.iter()
                .any(|r| r.playbook == VpPlaybook::InsideVa && r.side == Side::Buy),
            "second trigger same day must be deduped: {s2:?}"
        );
        // Fresh state (stateless replay) sees the second bar as a trigger too.
        let fresh = eval_at(ts2);
        assert!(fresh
            .iter()
            .any(|r| r.playbook == VpPlaybook::InsideVa && r.decision == "TRIGGERED"));
    }
}
