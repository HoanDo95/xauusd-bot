//! Backtest for the RSI50 divergence-pullback shadow strategy.
//!
//! Data: `data/backtest/XAUUSDm_M5.json` (Exness XAUUSDm M5, 2014–2026).
//! M5 is aggregated to M15/H1/H4/D1. HTF context uses only closed candles.
//!
//! This is a research replay of the same rules as `rsi50_shadow.rs`:
//! H1/H4 divergence -> M15 RSI 45–55 -> EMA50/S/R rejection -> M15 close entry.
//!
//! Usage:
//!   cargo run --release --bin backtest_rsi50_shadow -- \
//!     --start 2022-01-01 --end 2026-11-19 \
//!     --input data/backtest/XAUUSDm_M5.json \
//!     --out data/backtest/rsi50_shadow_2022_2026

use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use gold_signal_bot::analyzer::GoldMarketAnalyzer;
use gold_signal_bot::market_context::{build_market_context, MarketContext};
use gold_signal_bot::models::{Candle, SignalType, SupportResistanceZone, Timeframe};
use gold_signal_bot::rsi::{divergence_label, rsi_series};
use gold_signal_bot::rsi50_shadow::{
    build_levels, direction_for, htf_allows, macro_allows, rejection_at_zone, select_divergence,
    select_zone, MAX_ARM_BARS, MAX_TRADE_BARS, RSI_PULLBACK_MAX, RSI_PULLBACK_MIN,
    ZONE_TOLERANCE_ATR, ZONE_TOLERANCE_MAX_POINTS,
};
use gold_signal_bot::storage::PersistentStore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

const M15_MS: i64 = 15 * 60 * 1000;
const H1_MS: i64 = 60 * 60 * 1000;
const H4_MS: i64 = 4 * H1_MS;
const D1_MS: i64 = 24 * H1_MS;
const CONTEXT_CANDLES: usize = 300;
const COST_R: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionWindow {
    Current,
    Full,
}

impl SessionWindow {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "current" | "split" => Some(Self::Current),
            "full" | "overlap" => Some(Self::Full),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Full => "full",
        }
    }
}

#[derive(Debug)]
struct Args {
    input: PathBuf,
    out_prefix: PathBuf,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    cost_r: f64,
    tf_filter: Option<String>,
    regime: String,
    level_mode: LevelMode,
    max_hold_bars: usize,
    session_window: SessionWindow,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            input: PathBuf::from("data/backtest/XAUUSDm_M5.json"),
            out_prefix: PathBuf::from("data/backtest/rsi50_shadow_2022_2026"),
            start: Utc
                .with_ymd_and_hms(2022, 1, 1, 0, 0, 0)
                .single()
                .expect("start"),
            end: Utc
                .with_ymd_and_hms(2026, 11, 19, 0, 0, 0)
                .single()
                .expect("end"),
            cost_r: COST_R,
            tf_filter: None,
            regime: "none".to_string(),
            level_mode: LevelMode::Rsi50,
            max_hold_bars: MAX_TRADE_BARS as usize,
            session_window: SessionWindow::Current,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LevelMode {
    Rsi50,
    SwingSr,
    Swing20,
}

impl LevelMode {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "rsi50" | "shadow" => Some(Self::Rsi50),
            "swing_sr" | "structural" => Some(Self::SwingSr),
            "swing20" | "swing" => Some(Self::Swing20),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Rsi50 => "rsi50",
            Self::SwingSr => "swing_sr",
            Self::Swing20 => "swing20",
        }
    }

    fn uses_swing_exits(self) -> bool {
        self != Self::Rsi50
    }
}

#[derive(Debug, Deserialize)]
struct Export {
    bars: Vec<Bar>,
}

#[derive(Debug, Deserialize)]
struct Bar {
    t: i64,
    o: f64,
    h: f64,
    l: f64,
    c: f64,
    v: f64,
}

#[derive(Debug, Clone, Serialize)]
struct Trade {
    direction: String,
    divergence_tf: String,
    detected_at: String,
    trigger_at: String,
    exit_at: String,
    entry: f64,
    stop_loss: f64,
    take_profit_1: f64,
    take_profit_2: f64,
    risk_points: f64,
    zone_kind: String,
    zone_price: f64,
    rsi_at_detect: f64,
    result: String,
    gross_r: f64,
    net_r: f64,
    hold_bars: usize,
    year: i32,
}

#[derive(Debug, Default, Serialize)]
struct Bucket {
    trades: usize,
    wins: usize,
    losses: usize,
    timeouts: usize,
    total_net_r: f64,
    avg_net_r: f64,
    win_rate: Option<f64>,
    profit_factor: Option<f64>,
}

#[derive(Debug, Serialize)]
struct Report {
    generated_at: String,
    period: String,
    input: String,
    cost_r: f64,
    tf_filter: Option<String>,
    regime: String,
    level_mode: String,
    max_hold_bars: usize,
    session_window: String,
    m15_bars: usize,
    setups_armed: usize,
    setups_expired: usize,
    setups_triggered: usize,
    trades: Vec<Trade>,
    summary: Bucket,
    by_year: BTreeMap<String, Bucket>,
    by_direction: BTreeMap<String, Bucket>,
    by_divergence_tf: BTreeMap<String, Bucket>,
    max_drawdown_r: f64,
    ci95_net_r: Option<(f64, f64)>,
    notes: Vec<String>,
}

#[derive(Debug, Clone)]
struct Armed {
    side: SignalType,
    divergence_tf: String,
    detected_at: DateTime<Utc>,
    expires_idx: usize,
    rsi_at_detect: f64,
    pullback_seen: bool,
    triggered: bool,
    trigger_idx: Option<usize>,
    trigger_at: Option<DateTime<Utc>>,
    entry: f64,
    stop_loss: f64,
    take_profit_1: f64,
    take_profit_2: f64,
    risk: f64,
    zone_kind: String,
    zone_price: f64,
    tp1_hit: bool,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("backtest_rsi50_shadow failed: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    eprintln!(
        "Loading {} | period {} .. {}",
        args.input.display(),
        args.start.format("%Y-%m-%d"),
        args.end.format("%Y-%m-%d")
    );
    let export: Export = serde_json::from_str(
        &fs::read_to_string(&args.input).map_err(|err| format!("read input: {err}"))?,
    )
    .map_err(|err| format!("parse input: {err}"))?;
    let mut m5: Vec<Candle> = export
        .bars
        .into_iter()
        .filter(|bar| bar.o > 0.0 && bar.h > 0.0 && bar.l > 0.0 && bar.c > 0.0)
        .map(|bar| Candle {
            timestamp: bar.t.saturating_mul(1000),
            open: bar.o,
            high: bar.h,
            low: bar.l,
            close: bar.c,
            volume: bar.v,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        })
        .collect();
    m5.sort_by_key(|candle| candle.timestamp);
    m5.dedup_by_key(|candle| candle.timestamp);
    eprintln!("M5 bars: {}", m5.len());

    let m15 = aggregate(&m5, M15_MS, Timeframe::M15);
    let h1 = aggregate(&m15, H1_MS, Timeframe::H1);
    let h4 = aggregate(&m15, H4_MS, Timeframe::H4);
    let d1 = aggregate(&m15, D1_MS, Timeframe::H4);
    eprintln!(
        "Aggregated: M15={} H1={} H4={} D1={}",
        m15.len(),
        h1.len(),
        h4.len(),
        d1.len()
    );

    let start_ms = args.start.timestamp_millis();
    let end_ms = args.end.timestamp_millis();
    let start_idx = m15.partition_point(|candle| candle.timestamp + M15_MS <= start_ms);
    let end_idx = m15.partition_point(|candle| candle.timestamp + M15_MS <= end_ms);
    if end_idx <= start_idx {
        return Err("no M15 bars in period".to_string());
    }
    let rsi = rsi_series(&m15, 14);

    let mut trades = Vec::new();
    let mut setups_armed = 0usize;
    let mut setups_expired = 0usize;
    let mut setups_triggered = 0usize;
    let mut active: Option<Armed> = None;
    let mut last_divergence_key: Option<String> = None;
    let mut last_divergence_at: Option<DateTime<Utc>> = None;
    let mut current_context: Option<MarketContext> = None;
    let mut context_h1_key: Option<i64> = None;

    for i in start_idx..end_idx {
        let candle = &m15[i];
        let close_time = candle.timestamp + M15_MS;
        let now = Utc
            .timestamp_millis_opt(close_time)
            .single()
            .unwrap_or_else(Utc::now);
        if PersistentStore::is_market_closed_weekend(now) {
            continue;
        }
        let in_session = match args.session_window {
            SessionWindow::Current => is_in_current_split(now),
            SessionWindow::Full => is_in_full_overlap(now),
        };

        // Rebuild HTF context only when a new H1 bar has closed.
        let h1_end = h1.partition_point(|bar| bar.timestamp + H1_MS <= close_time);
        if h1_end == 0 {
            continue;
        }
        let h1_key = h1[h1_end - 1].timestamp;
        if context_h1_key != Some(h1_key) {
            let h4_end = h4.partition_point(|bar| bar.timestamp + H4_MS <= close_time);
            let d1_end = d1.partition_point(|bar| bar.timestamp + D1_MS <= close_time);
            if h4_end >= 2 && d1_end >= 2 {
                let h1_slice = &h1[h1_end.saturating_sub(CONTEXT_CANDLES)..h1_end];
                let h4_slice = &h4[h4_end.saturating_sub(CONTEXT_CANDLES)..h4_end];
                let d1_slice = &d1[d1_end.saturating_sub(CONTEXT_CANDLES)..d1_end];
                current_context = Some(build_market_context(
                    d1_slice,
                    h4_slice,
                    h1_slice,
                    "EXNESS_BACKTEST",
                    None,
                ));
                context_h1_key = Some(h1_key);
            }
        }
        let Some(context) = current_context.as_ref() else {
            continue;
        };

        // 1. Manage an open shadow trade first.
        if let Some(setup) = active.clone() {
            if setup.triggered {
                let trigger_idx = setup.trigger_idx.unwrap_or(i);
                let mut updated = setup.clone();
                if i > trigger_idx {
                    if let Some((result, gross_r)) =
                        manage_exit(&mut updated, candle, args.level_mode)
                    {
                        push_trade(
                            &mut trades,
                            &updated,
                            now,
                            result,
                            gross_r,
                            i - trigger_idx,
                            args.cost_r,
                        );
                        active = None;
                        continue;
                    }
                    if i > trigger_idx.saturating_add(args.max_hold_bars) {
                        let (result, gross_r) =
                            if args.level_mode.uses_swing_exits() && updated.tp1_hit {
                                ("TP1", 2.0)
                            } else {
                                let gross_r = match updated.side {
                                    SignalType::Buy => {
                                        (candle.close - updated.entry) / updated.risk.max(1e-9)
                                    }
                                    SignalType::Sell => {
                                        (updated.entry - candle.close) / updated.risk.max(1e-9)
                                    }
                                };
                                ("TIMEOUT", gross_r)
                            };
                        push_trade(
                            &mut trades,
                            &updated,
                            now,
                            result,
                            gross_r,
                            i - trigger_idx,
                            args.cost_r,
                        );
                        active = None;
                        continue;
                    }
                }
                active = Some(updated);
                continue;
            }

            // 2. Armed setup: expire / pullback / rejection.
            if i > setup.expires_idx {
                setups_expired += 1;
                active = None;
                continue;
            }
            let mut updated = setup.clone();
            if !updated.pullback_seen
                && rsi[i]
                    .is_some_and(|value| (RSI_PULLBACK_MIN..=RSI_PULLBACK_MAX).contains(&value))
            {
                updated.pullback_seen = true;
            }
            if updated.pullback_seen && in_session {
                let side = updated.side;
                let h4_atr = context.h4.atr14;
                if let Some(zone) = select_zone(context, side, candle.close, h4_atr) {
                    let tolerance =
                        (h4_atr * ZONE_TOLERANCE_ATR).clamp(3.0, ZONE_TOLERANCE_MAX_POINTS);
                    if rejection_at_zone(
                        candle,
                        m15.get(i.saturating_sub(1)),
                        &zone,
                        side,
                        tolerance,
                    ) {
                        let levels = if args.level_mode == LevelMode::Rsi50 {
                            build_levels(&m15[..=i], side, candle.close, zone.price, h4_atr)
                                .map(|(entry, sl, tp1, tp2, risk, _rr)| (entry, sl, tp1, tp2, risk))
                        } else {
                            build_swing_levels(&m15[..=i], side, candle.close, args.level_mode)
                        };
                        if let Some((entry, sl, tp1, tp2, risk)) = levels {
                            updated.triggered = true;
                            updated.trigger_idx = Some(i);
                            updated.trigger_at = Some(now);
                            updated.entry = entry;
                            updated.stop_loss = sl;
                            updated.take_profit_1 = tp1;
                            updated.take_profit_2 = tp2;
                            updated.risk = risk;
                            updated.tp1_hit = false;
                            updated.zone_kind = zone.kind.clone();
                            updated.zone_price = zone.price;
                            setups_triggered += 1;
                        }
                    }
                }
            }
            active = Some(updated);
            continue;
        }

        // 3. Arm a new setup on a new H1/H4 divergence episode.
        let h4_only = args.tf_filter.as_deref() == Some("H4");
        let Some((tf, divergence)) = select_divergence(context, h4_only) else {
            continue;
        };
        let Some(side) = direction_for(divergence) else {
            continue;
        };
        if !htf_allows(context, side) || !macro_allows(None, side) {
            continue;
        }
        if let Some(tf_filter) = args.tf_filter.as_deref() {
            if !tf.eq_ignore_ascii_case(tf_filter) {
                continue;
            }
        }
        let side_bias = match side {
            SignalType::Buy => "BULLISH",
            SignalType::Sell => "BEARISH",
        };
        if args.regime == "h4-aligned" {
            if !context.h4.bias.eq_ignore_ascii_case(side_bias) {
                continue;
            }
            let d1_opposite = match side {
                SignalType::Buy => context.d1.bias.eq_ignore_ascii_case("BEARISH"),
                SignalType::Sell => context.d1.bias.eq_ignore_ascii_case("BULLISH"),
            };
            if d1_opposite {
                continue;
            }
        }
        if args.regime == "h4-or-h1" {
            // Mirror the live RSI50 Swing strict filter: H4 confirms the
            // direction, or H1 is not opposing it.
            let h4_aligned = context.h4.bias.eq_ignore_ascii_case(side_bias);
            let h1_opposite = match side {
                SignalType::Buy => context.h1.bias.eq_ignore_ascii_case("BEARISH"),
                SignalType::Sell => context.h1.bias.eq_ignore_ascii_case("BULLISH"),
            };
            if !h4_aligned && h1_opposite {
                continue;
            }
        }
        if args.regime == "d1-aligned" && !context.d1.bias.eq_ignore_ascii_case(side_bias) {
            continue;
        }
        let Some(rsi_value) = rsi[i] else {
            continue;
        };
        let key = format!("{}:{}", tf, divergence_label(divergence));
        if last_divergence_key.as_deref() == Some(&key)
            && last_divergence_at
                .map(|at| (now - at).num_minutes() < 12 * 60)
                .unwrap_or(false)
        {
            continue;
        }
        let pullback_seen = (RSI_PULLBACK_MIN..=RSI_PULLBACK_MAX).contains(&rsi_value);
        active = Some(Armed {
            side,
            divergence_tf: tf.clone(),
            detected_at: now,
            expires_idx: i + MAX_ARM_BARS as usize,
            rsi_at_detect: rsi_value,
            pullback_seen,
            triggered: false,
            trigger_idx: None,
            trigger_at: None,
            entry: 0.0,
            stop_loss: 0.0,
            take_profit_1: 0.0,
            take_profit_2: 0.0,
            risk: 0.0,
            zone_kind: String::new(),
            zone_price: 0.0,
            tp1_hit: false,
        });
        last_divergence_key = Some(key);
        last_divergence_at = Some(now);
        setups_armed += 1;
    }

    let summary = bucket(&trades);
    let by_year = group_by(&trades, |trade| trade.year.to_string());
    let by_direction = group_by(&trades, |trade| trade.direction.clone());
    let by_divergence_tf = group_by(&trades, |trade| trade.divergence_tf.clone());
    let (max_drawdown_r, ci95_net_r) = risk_stats(&trades);

    let report = Report {
        generated_at: Utc::now().to_rfc3339(),
        period: format!(
            "{} .. {}",
            args.start.format("%Y-%m-%d"),
            args.end.format("%Y-%m-%d")
        ),
        input: args.input.display().to_string(),
        cost_r: args.cost_r,
        tf_filter: args.tf_filter.clone(),
        regime: args.regime.clone(),
        level_mode: args.level_mode.as_str().to_string(),
        max_hold_bars: args.max_hold_bars,
        session_window: args.session_window.as_str().to_string(),
        m15_bars: end_idx.saturating_sub(start_idx),
        setups_armed,
        setups_expired,
        setups_triggered,
        summary,
        by_year,
        by_direction,
        by_divergence_tf,
        max_drawdown_r,
        ci95_net_r,
        trades,
        notes: vec![
            "Entry at M15 close after rejection at EMA50 H1/H4 or dynamic S/R.".to_string(),
            format!(
                "Level mode {}; TP1 = 2R; max hold = {} M15 bars.",
                args.level_mode.as_str(),
                args.max_hold_bars
            ),
            if args.level_mode.uses_swing_exits() {
                "SL/TP2 use legacy swing structural levels; risk 3..45; TP2 structural or 3R; TP1 books 2R if the runner later stops.".to_string()
            } else {
                "SL = zone/swing + buffer; risk 3..35 points; TP1-only exit.".to_string()
            },
            "HTF context uses closed D1/H4/H1 candles; M15 RSI is 45-55 pullback gate."
                .to_string(),
            "Historical macro/news state is unavailable; macro filter is treated as UNKNOWN and news gate is not replayed.".to_string(),
            format!(
                "Cost {:.2}R per trade is deducted from gross R.",
                args.cost_r
            ),
            "If SL and TP print in the same M15 bar, SL wins (conservative).".to_string(),
            "One open shadow trade at a time; no new setup while a trade is open.".to_string(),
            "Pre-registered variant: optional H4-only filter + H4 bias aligned with trade, D1 not opposite.".to_string(),
        ],
    };

    let json_path = args.out_prefix.with_extension("json");
    let md_path = args.out_prefix.with_extension("md");
    if let Some(parent) = json_path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("create output dir: {err}"))?;
    }
    fs::write(
        &json_path,
        serde_json::to_string_pretty(&report).map_err(|err| format!("serialize report: {err}"))?,
    )
    .map_err(|err| format!("write json: {err}"))?;
    fs::write(&md_path, markdown(&report)).map_err(|err| format!("write markdown: {err}"))?;
    println!("{}", markdown(&report));
    eprintln!("Wrote {} and {}", json_path.display(), md_path.display());
    Ok(())
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut iter = std::env::args().skip(1);
    while let Some(flag) = iter.next() {
        let value = iter
            .next()
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--input" => args.input = PathBuf::from(value),
            "--out" => args.out_prefix = PathBuf::from(value),
            "--start" => args.start = parse_date(&value)?,
            "--end" => args.end = parse_date(&value)?,
            "--cost" => {
                args.cost_r = value
                    .parse::<f64>()
                    .map_err(|err| format!("cost {value}: {err}"))?
            }
            "--tf" => args.tf_filter = Some(value.trim().to_uppercase()),
            "--regime" => args.regime = value.trim().to_lowercase(),
            "--level-mode" => {
                args.level_mode =
                    LevelMode::parse(&value).ok_or_else(|| format!("unknown level mode {value}"))?
            }
            "--max-hold-bars" => {
                args.max_hold_bars = value
                    .parse::<usize>()
                    .map_err(|err| format!("max hold bars {value}: {err}"))?
            }
            "--session-window" => {
                args.session_window = SessionWindow::parse(&value)
                    .ok_or_else(|| format!("unknown session window {value}"))?
            }
            other => return Err(format!("unknown flag {other}")),
        }
    }
    Ok(args)
}

/// Historical current split, kept fixed for backtest reproducibility even
/// after the live filter changes to the full overlap.
fn is_in_current_split(now: DateTime<Utc>) -> bool {
    let vn = now + chrono::Duration::hours(7);
    if matches!(vn.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) {
        return false;
    }
    let hour = vn.hour() as i64;
    (7..20).contains(&hour) || !(5..22).contains(&hour)
}

fn is_in_full_overlap(now: DateTime<Utc>) -> bool {
    let vn = now + chrono::Duration::hours(7);
    if matches!(vn.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) {
        return false;
    }
    let hour = vn.hour() as i64;
    (7..24).contains(&hour) || hour < 5
}

fn parse_date(value: &str) -> Result<DateTime<Utc>, String> {
    let date = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|err| format!("date {value}: {err}"))?;
    Ok(Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).ok_or("invalid date")?))
}

fn aggregate(candles: &[Candle], bucket_ms: i64, timeframe: Timeframe) -> Vec<Candle> {
    let mut out = Vec::new();
    let mut iter = candles.iter().peekable();
    while let Some(first) = iter.next() {
        let bucket = first.timestamp.div_euclid(bucket_ms) * bucket_ms;
        let mut high = first.high;
        let mut low = first.low;
        let mut close = first.close;
        let mut volume = first.volume;
        while let Some(next) = iter.peek() {
            if next.timestamp.div_euclid(bucket_ms) * bucket_ms != bucket {
                break;
            }
            let next = iter.next().expect("peeked");
            high = high.max(next.high);
            low = low.min(next.low);
            close = next.close;
            volume += next.volume;
        }
        out.push(Candle {
            timestamp: bucket,
            open: first.open,
            high,
            low,
            close,
            volume,
            taker_buy_volume: 0.0,
            timeframe,
        });
    }
    out
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Nearest opposite S/R beyond TP1, or a 3R fallback. This mirrors the
/// legacy analyzer's `select_tp2` rule.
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

/// Legacy swing structural levels for an RSI50 entry:
/// - `swing_sr`: trigger candle + nearest M15 S/R + 10-point buffer.
/// - `swing20`: 20-bar swing extreme + 2.5-point buffer.
///
/// TP1 is fixed at 2R; TP2 is the nearest structural target or 3R.
fn build_swing_levels(
    candles: &[Candle],
    side: SignalType,
    entry: f64,
    mode: LevelMode,
) -> Option<(f64, f64, f64, f64, f64)> {
    if candles.len() < 35 || !entry.is_finite() || entry <= 0.0 {
        return None;
    }
    let current = candles.last()?;
    let previous = &candles[..candles.len() - 1];
    let is_buy = matches!(side, SignalType::Buy);
    let (supports, resistances) = GoldMarketAnalyzer::detect_dynamic_sr_zones(previous, 30, 2.5);

    let (stop_loss, tp1, tp2) = if is_buy {
        let base_sl = match mode {
            LevelMode::SwingSr => {
                let support = supports
                    .iter()
                    .filter(|zone| zone.price <= entry)
                    .max_by(|a, b| a.price.total_cmp(&b.price));
                current
                    .low
                    .min(support.map(|zone| zone.min_price).unwrap_or(current.low))
                    - 10.0
            }
            LevelMode::Swing20 => {
                let window = &candles[candles.len().saturating_sub(20)..];
                window
                    .iter()
                    .map(|candle| candle.low)
                    .fold(f64::INFINITY, f64::min)
                    - 2.5
            }
            LevelMode::Rsi50 => return None,
        };
        let stop_loss = round2(base_sl);
        let risk = entry - stop_loss;
        if !(3.0..=45.0).contains(&risk) {
            return None;
        }
        let tp1 = round2(entry + risk * 2.0);
        let tp2 = select_structural_tp2(true, entry, tp1, risk, &resistances);
        (stop_loss, tp1, tp2)
    } else {
        let base_sl = match mode {
            LevelMode::SwingSr => {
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
            LevelMode::Swing20 => {
                let window = &candles[candles.len().saturating_sub(20)..];
                window
                    .iter()
                    .map(|candle| candle.high)
                    .fold(f64::NEG_INFINITY, f64::max)
                    + 2.5
            }
            LevelMode::Rsi50 => return None,
        };
        let stop_loss = round2(base_sl);
        let risk = stop_loss - entry;
        if !(3.0..=45.0).contains(&risk) {
            return None;
        }
        let tp1 = round2(entry - risk * 2.0);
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
    Some((round2(entry), stop_loss, tp1, tp2, round2(risk)))
}

/// Check one closed M15 bar against the open trade. Returns the outcome and
/// gross R when the trade closes. In swing mode TP1 can be banked while the
/// runner stays open for TP2; a later stop then books TP1 at 2R.
fn manage_exit(setup: &mut Armed, candle: &Candle, mode: LevelMode) -> Option<(&'static str, f64)> {
    let is_buy = matches!(setup.side, SignalType::Buy);
    let hit_stop = if is_buy {
        candle.low <= setup.stop_loss
    } else {
        candle.high >= setup.stop_loss
    };
    if hit_stop {
        if mode.uses_swing_exits() && setup.tp1_hit {
            return Some(("TP1", 2.0));
        }
        return Some(("SL", -1.0));
    }

    if mode.uses_swing_exits() {
        let hit_tp2 = if is_buy {
            candle.high >= setup.take_profit_2
        } else {
            candle.low <= setup.take_profit_2
        };
        if hit_tp2 {
            let gross = (setup.take_profit_2 - setup.entry).abs() / setup.risk.max(1e-9);
            return Some(("TP2", gross));
        }
        let hit_tp1 = if is_buy {
            candle.high >= setup.take_profit_1
        } else {
            candle.low <= setup.take_profit_1
        };
        if hit_tp1 {
            setup.tp1_hit = true;
        }
    } else {
        let hit_tp1 = if is_buy {
            candle.high >= setup.take_profit_1
        } else {
            candle.low <= setup.take_profit_1
        };
        if hit_tp1 {
            return Some(("TP1", 2.0));
        }
    }
    None
}

fn push_trade(
    trades: &mut Vec<Trade>,
    setup: &Armed,
    exit_at: DateTime<Utc>,
    result: &str,
    gross_r: f64,
    hold_bars: usize,
    cost_r: f64,
) {
    trades.push(Trade {
        direction: setup.side.as_str().to_string(),
        divergence_tf: setup.divergence_tf.clone(),
        detected_at: setup.detected_at.to_rfc3339(),
        trigger_at: setup
            .trigger_at
            .map(|at| at.to_rfc3339())
            .unwrap_or_default(),
        exit_at: exit_at.to_rfc3339(),
        entry: setup.entry,
        stop_loss: setup.stop_loss,
        take_profit_1: setup.take_profit_1,
        take_profit_2: setup.take_profit_2,
        risk_points: setup.risk,
        zone_kind: setup.zone_kind.clone(),
        zone_price: setup.zone_price,
        rsi_at_detect: setup.rsi_at_detect,
        result: result.to_string(),
        gross_r,
        net_r: gross_r - cost_r,
        hold_bars,
        year: exit_at.year(),
    });
}

fn bucket(trades: &[Trade]) -> Bucket {
    let wins = trades.iter().filter(|trade| trade.net_r > 0.0).count();
    let losses = trades.iter().filter(|trade| trade.net_r < 0.0).count();
    let timeouts = trades
        .iter()
        .filter(|trade| trade.result == "TIMEOUT")
        .count();
    let total_net_r: f64 = trades.iter().map(|trade| trade.net_r).sum();
    let gross_win: f64 = trades
        .iter()
        .filter(|trade| trade.net_r > 0.0)
        .map(|trade| trade.net_r)
        .sum();
    let gross_loss: f64 = trades
        .iter()
        .filter(|trade| trade.net_r < 0.0)
        .map(|trade| trade.net_r.abs())
        .sum();
    Bucket {
        trades: trades.len(),
        wins,
        losses,
        timeouts,
        total_net_r,
        avg_net_r: if trades.is_empty() {
            0.0
        } else {
            total_net_r / trades.len() as f64
        },
        win_rate: (!trades.is_empty()).then(|| wins as f64 / trades.len() as f64),
        profit_factor: (gross_loss > 0.0).then(|| gross_win / gross_loss),
    }
}

fn group_by<F>(trades: &[Trade], key: F) -> BTreeMap<String, Bucket>
where
    F: Fn(&Trade) -> String,
{
    let mut groups: BTreeMap<String, Vec<Trade>> = BTreeMap::new();
    for trade in trades {
        groups.entry(key(trade)).or_default().push(trade.clone());
    }
    groups
        .into_iter()
        .map(|(key, trades)| (key, bucket(&trades)))
        .collect()
}

fn risk_stats(trades: &[Trade]) -> (f64, Option<(f64, f64)>) {
    let mut equity: f64 = 0.0;
    let mut peak: f64 = 0.0;
    let mut max_dd: f64 = 0.0;
    for trade in trades {
        equity += trade.net_r;
        peak = peak.max(equity);
        max_dd = max_dd.max(peak - equity);
    }
    if trades.len() < 2 {
        return (max_dd, None);
    }
    let n = trades.len() as f64;
    let mean = trades.iter().map(|trade| trade.net_r).sum::<f64>() / n;
    let variance = trades
        .iter()
        .map(|trade| (trade.net_r - mean).powi(2))
        .sum::<f64>()
        / (n - 1.0);
    let se = (variance / n).sqrt();
    (max_dd, Some((mean - 1.96 * se, mean + 1.96 * se)))
}

fn markdown(report: &Report) -> String {
    let mut out = String::new();
    out.push_str("# RSI50 Divergence-Pullback — Backtest\n\n");
    out.push_str(&format!("- Period: **{}**\n", report.period));
    out.push_str(&format!("- Input: `{}`\n", report.input));
    out.push_str(&format!("- M15 bars: {}\n", report.m15_bars));
    out.push_str(&format!("- Cost: {:.2}R/trade\n", report.cost_r));
    out.push_str(&format!(
        "- Session window: **{}**\n",
        report.session_window
    ));
    out.push_str(&format!(
        "- Variant: tf={} · regime={}\n",
        report.tf_filter.as_deref().unwrap_or("ALL"),
        report.regime
    ));
    out.push_str(&format!(
        "- Setups armed: {} · expired: {} · triggered: {}\n",
        report.setups_armed, report.setups_expired, report.setups_triggered
    ));
    out.push_str(&format!(
        "- Trades: {} · wins {} · losses {} · timeouts {}\n",
        report.summary.trades, report.summary.wins, report.summary.losses, report.summary.timeouts
    ));
    out.push_str(&format!(
        "- Win rate: {} · Avg net R: {:+.3} · Total net R: {:+.2} · PF: {}\n",
        report
            .summary
            .win_rate
            .map(|value| format!("{:.1}%", value * 100.0))
            .unwrap_or_else(|| "n/a".to_string()),
        report.summary.avg_net_r,
        report.summary.total_net_r,
        report
            .summary
            .profit_factor
            .map(|value| format!("{value:.2}"))
            .unwrap_or_else(|| "n/a".to_string())
    ));
    out.push_str(&format!(
        "- Max drawdown: {:.2}R · 95% CI net R: {}\n",
        report.max_drawdown_r,
        report
            .ci95_net_r
            .map(|(low, high)| format!("{low:+.3} .. {high:+.3}"))
            .unwrap_or_else(|| "n/a".to_string())
    ));
    out.push_str("\n## By year\n\n| Year | Trades | Wins | Losses | Timeouts | Avg net R | Total net R | PF |\n|---|---:|---:|---:|---:|---:|---:|---:|\n");
    for (year, bucket) in &report.by_year {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {:+.3} | {:+.2} | {} |\n",
            year,
            bucket.trades,
            bucket.wins,
            bucket.losses,
            bucket.timeouts,
            bucket.avg_net_r,
            bucket.total_net_r,
            bucket
                .profit_factor
                .map(|value| format!("{value:.2}"))
                .unwrap_or_else(|| "n/a".to_string())
        ));
    }
    out.push_str("\n## By direction\n\n| Side | Trades | Wins | Losses | Timeouts | Avg net R | Total net R | PF |\n|---|---:|---:|---:|---:|---:|---:|---:|\n");
    for (side, bucket) in &report.by_direction {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {:+.3} | {:+.2} | {} |\n",
            side,
            bucket.trades,
            bucket.wins,
            bucket.losses,
            bucket.timeouts,
            bucket.avg_net_r,
            bucket.total_net_r,
            bucket
                .profit_factor
                .map(|value| format!("{value:.2}"))
                .unwrap_or_else(|| "n/a".to_string())
        ));
    }
    out.push_str("\n## Notes\n\n");
    for note in &report.notes {
        out.push_str(&format!("- {note}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use gold_signal_bot::models::{Timeframe, ZoneType};

    fn candle(low: f64, high: f64, close: f64, i: i64) -> Candle {
        Candle {
            timestamp: 1_700_000_000_000 + i * M15_MS,
            open: close,
            high,
            low,
            close,
            volume: 1_000.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }
    }

    #[test]
    fn level_mode_parse_accepts_expected_names() {
        assert_eq!(LevelMode::parse("rsi50"), Some(LevelMode::Rsi50));
        assert_eq!(LevelMode::parse("swing_sr"), Some(LevelMode::SwingSr));
        assert_eq!(LevelMode::parse("swing20"), Some(LevelMode::Swing20));
        assert_eq!(LevelMode::parse("bogus"), None);
    }

    #[test]
    fn swing_sr_levels_are_ordered_and_risk_bounded() {
        let mut candles = Vec::new();
        for i in 0..40 {
            let base = 100.0 + i as f64 * 0.1;
            candles.push(candle(base, base + 1.0, base + 0.8, i));
        }
        let last = candles.last_mut().expect("last");
        last.open = 104.0;
        last.high = 105.0;
        last.low = 100.0;
        last.close = 105.0;

        let levels = build_swing_levels(&candles, SignalType::Buy, 105.0, LevelMode::SwingSr)
            .expect("levels");
        let (entry, sl, tp1, tp2, risk) = levels;
        assert_eq!(entry, 105.0);
        assert!(sl < entry);
        assert!(tp1 > entry);
        assert!(tp2 > tp1);
        assert!((3.0..=45.0).contains(&risk));
        assert!((sl - (entry - risk)).abs() < 0.02);
    }

    #[test]
    fn structural_tp2_prefers_nearest_zone() {
        let zones = vec![
            SupportResistanceZone {
                level_type: ZoneType::Resistance,
                price: 120.0,
                min_price: 119.0,
                max_price: 121.0,
                touch_count: 2,
                timeframe: Timeframe::M15,
                strength_score: 0.8,
            },
            SupportResistanceZone {
                level_type: ZoneType::Resistance,
                price: 130.0,
                min_price: 129.0,
                max_price: 131.0,
                touch_count: 2,
                timeframe: Timeframe::M15,
                strength_score: 0.8,
            },
        ];
        assert_eq!(
            select_structural_tp2(true, 100.0, 110.0, 5.0, &zones),
            119.0
        );
        assert_eq!(
            select_structural_tp2(true, 100.0, 125.0, 5.0, &zones),
            129.0
        );
        assert_eq!(
            select_structural_tp2(true, 100.0, 140.0, 5.0, &zones),
            140.5
        );
    }

    fn armed_buy() -> Armed {
        Armed {
            side: SignalType::Buy,
            divergence_tf: "H4".to_string(),
            detected_at: Utc::now(),
            expires_idx: 100,
            rsi_at_detect: 50.0,
            pullback_seen: true,
            triggered: true,
            trigger_idx: Some(10),
            trigger_at: Some(Utc::now()),
            entry: 100.0,
            stop_loss: 95.0,
            take_profit_1: 110.0,
            take_profit_2: 120.0,
            risk: 5.0,
            zone_kind: "test".to_string(),
            zone_price: 100.0,
            tp1_hit: false,
        }
    }

    #[test]
    fn swing_exit_banks_tp1_then_runner_stop() {
        let mut setup = armed_buy();
        let tp1_bar = candle(99.0, 111.0, 110.0, 11);
        assert_eq!(manage_exit(&mut setup, &tp1_bar, LevelMode::SwingSr), None);
        assert!(setup.tp1_hit);

        let stop_bar = candle(94.0, 100.0, 95.0, 12);
        assert_eq!(
            manage_exit(&mut setup, &stop_bar, LevelMode::SwingSr),
            Some(("TP1", 2.0))
        );
    }

    #[test]
    fn swing_exit_runner_reaches_tp2() {
        let mut setup = armed_buy();
        let tp2_bar = candle(99.0, 121.0, 120.0, 12);
        assert_eq!(
            manage_exit(&mut setup, &tp2_bar, LevelMode::SwingSr),
            Some(("TP2", 4.0))
        );
    }

    #[test]
    fn rsi50_mode_keeps_tp1_only_exit() {
        let mut setup = armed_buy();
        let tp1_bar = candle(99.0, 111.0, 110.0, 11);
        assert_eq!(
            manage_exit(&mut setup, &tp1_bar, LevelMode::Rsi50),
            Some(("TP1", 2.0))
        );
        assert!(!setup.tp1_hit);
    }
}
