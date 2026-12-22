//! Backtest harness for the Top-Down PA + Momentum V1 shadow engine.
//! Reads cached Exness history (M15/H1/H4 JSON) and replays closed M15 bars.
//!
//! Usage:
//!   backtest_topdown_pa --data-dir=<dir> [--mode=raw|guarded|both]
//!     [--entry-mode=next_open|trigger_close] [--exit-mode=single_tp|be_1r|trail_m15]
//!     [--spread=0.25] [--slippage=0.05] [--min-rr=2.0] [--sideway-k=0.4]
//!     [--poi-mult=0.5] [--body-ratio=0.7] [--vol-ratio=0.8]
//!     [--no-exhaustion] [--no-ratio] [--no-rsi-sma9] [--no-poi-proximity]
//!     [--fill-cost=<price units>] [--from=YYYY-MM-DD] [--to=YYYY-MM-DD] [--json-out=<path>]
//! `--fill-cost` overrides `spread/2 + slippage` for fills while keeping `--spread` for the
//! engine's SL buffer/guardrail decisions (pure fill-cost audit without changing the trade set).

use chrono::{NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Prague;
use gold_signal_bot::models::{Candle, Timeframe};
use gold_signal_bot::topdown_pa::{
    evaluate_bar, last_confirmed_pivot_high, last_confirmed_pivot_low, Decision, Side,
    TopDownConfig, TopDownGuardrailInput, TopDownInput, TopDownState, H1_MS, H4_MS, M15_MS,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
struct BarsFile {
    bars: Vec<RawBar>,
}

#[derive(Debug, Deserialize)]
struct RawBar {
    t: i64,
    o: f64,
    h: f64,
    l: f64,
    c: f64,
    v: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
enum Mode {
    Raw,
    Guarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryMode {
    NextOpen,
    TriggerClose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitMode {
    SingleTp,
    BeAfter1R,
    TrailM15,
}

#[derive(Debug, Clone)]
struct Args {
    data_dir: PathBuf,
    mode: String,
    entry_mode: EntryMode,
    exit_mode: ExitMode,
    spread: f64,
    slippage: f64,
    min_rr: f64,
    sideway_k: f64,
    body_ratio: Option<f64>,
    vol_ratio: Option<f64>,
    poi_mult: Option<f64>,
    no_exhaustion: bool,
    no_ratio: bool,
    no_rsi_sma9: bool,
    no_poi_proximity: bool,
    fill_cost: Option<f64>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    json_out: Option<PathBuf>,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut args = Args {
            data_dir: PathBuf::from("data/backtest/exness_xauusd"),
            mode: "both".to_string(),
            entry_mode: EntryMode::NextOpen,
            exit_mode: ExitMode::SingleTp,
            spread: 0.25,
            slippage: 0.05,
            min_rr: 2.0,
            sideway_k: 0.4,
            body_ratio: None,
            vol_ratio: None,
            poi_mult: None,
            no_exhaustion: false,
            no_ratio: false,
            no_rsi_sma9: false,
            no_poi_proximity: false,
            fill_cost: None,
            from: None,
            to: None,
            json_out: None,
        };
        for arg in std::env::args().skip(1) {
            if arg == "--no-exhaustion" {
                args.no_exhaustion = true;
                continue;
            }
            if arg == "--no-ratio" {
                args.no_ratio = true;
                continue;
            }
            if arg == "--no-rsi-sma9" {
                args.no_rsi_sma9 = true;
                continue;
            }
            if arg == "--no-poi-proximity" {
                args.no_poi_proximity = true;
                continue;
            }
            let (k, v) = arg
                .split_once('=')
                .ok_or_else(|| format!("invalid argument: {arg}"))?;
            match k {
                "--data-dir" => args.data_dir = PathBuf::from(v),
                "--mode" => args.mode = v.to_string(),
                "--entry-mode" => {
                    args.entry_mode = match v {
                        "next_open" => EntryMode::NextOpen,
                        "trigger_close" => EntryMode::TriggerClose,
                        _ => return Err("--entry-mode must be next_open|trigger_close".to_string()),
                    }
                }
                "--exit-mode" => {
                    args.exit_mode = match v {
                        "single_tp" => ExitMode::SingleTp,
                        "be_1r" => ExitMode::BeAfter1R,
                        "trail_m15" => ExitMode::TrailM15,
                        _ => {
                            return Err("--exit-mode must be single_tp|be_1r|trail_m15".to_string())
                        }
                    }
                }
                "--spread" => args.spread = v.parse().map_err(|_| "bad spread")?,
                "--slippage" => args.slippage = v.parse().map_err(|_| "bad slippage")?,
                "--min-rr" => args.min_rr = v.parse().map_err(|_| "bad min-rr")?,
                "--sideway-k" => args.sideway_k = v.parse().map_err(|_| "bad sideway-k")?,
                "--body-ratio" => args.body_ratio = Some(v.parse().map_err(|_| "bad body-ratio")?),
                "--vol-ratio" => args.vol_ratio = Some(v.parse().map_err(|_| "bad vol-ratio")?),
                "--poi-mult" => args.poi_mult = Some(v.parse().map_err(|_| "bad poi-mult")?),
                "--fill-cost" => args.fill_cost = Some(v.parse().map_err(|_| "bad fill-cost")?),
                "--from" => {
                    args.from =
                        Some(NaiveDate::parse_from_str(v, "%Y-%m-%d").map_err(|_| "bad from")?)
                }
                "--to" => {
                    args.to = Some(NaiveDate::parse_from_str(v, "%Y-%m-%d").map_err(|_| "bad to")?)
                }
                "--json-out" => args.json_out = Some(PathBuf::from(v)),
                _ => return Err(format!("unknown argument: {k}")),
            }
        }
        if !["raw", "guarded", "both"].contains(&args.mode.as_str()) {
            return Err("--mode must be raw|guarded|both".to_string());
        }
        Ok(args)
    }

    fn entry_mode_str(&self) -> &'static str {
        match self.entry_mode {
            EntryMode::NextOpen => "next_open",
            EntryMode::TriggerClose => "trigger_close",
        }
    }

    fn exit_mode_str(&self) -> &'static str {
        match self.exit_mode {
            ExitMode::SingleTp => "single_tp",
            ExitMode::BeAfter1R => "be_1r",
            ExitMode::TrailM15 => "trail_m15",
        }
    }
}

fn load_bars(dir: &Path, tf: &str, timeframe: Timeframe) -> Result<Vec<Candle>, String> {
    let file = dir.join(format!("{tf}.json"));
    let raw =
        fs::read_to_string(&file).map_err(|e| format!("could not read {}: {e}", file.display()))?;
    let parsed: BarsFile =
        serde_json::from_str(&raw).map_err(|e| format!("invalid {}: {e}", file.display()))?;
    let mut out: Vec<Candle> = parsed
        .bars
        .into_iter()
        .map(|b| Candle {
            timestamp: b.t * 1000,
            open: b.o,
            high: b.h,
            low: b.l,
            close: b.c,
            volume: b.v,
            taker_buy_volume: 0.0,
            timeframe,
        })
        .collect();
    out.sort_by_key(|c| c.timestamp);
    out.dedup_by_key(|c| c.timestamp);
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
struct Trade {
    side: Side,
    trigger_type: String,
    trigger_bar_ts: i64,
    opened_at: i64,
    closed_at: Option<i64>,
    trigger_close: f64,
    entry: f64,
    sl: f64,
    tp: f64,
    planned_rr: f64,
    actual_rr: f64,
    outcome_r: Option<f64>,
    exit_reason: Option<String>,
    both_touched_same_bar: bool,
    lot: f64,
    /// Audit fields: initial risk distance after fill (price units), applied cost, adverse gap vs trigger close.
    risk_distance: f64,
    cost_per_unit: f64,
    cost_r: f64,
    gap_adverse: f64,
}

struct OpenTrade {
    trade: Trade,
    risk: f64,
    initial_sl: f64,
    be_armed: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
struct Metrics {
    mode: String,
    triggered_signals: usize,
    filled_trades: usize,
    skipped_gap_trades: usize,
    closed_trades: usize,
    open_trades: usize,
    wins: usize,
    losses: usize,
    win_rate: f64,
    net_r: f64,
    avg_r: f64,
    profit_factor: f64,
    max_drawdown_r: f64,
    same_bar_both_touched: usize,
    be_or_trail_exits: usize,
    breakeven_trades: usize,
    exit_reasons: HashMap<String, usize>,
    gross_profit_r: f64,
    gross_loss_r: f64,
    avg_risk_distance: f64,
    avg_cost_r: f64,
    total_cost_r_estimate: f64,
    total_adverse_gap_r: f64,
    long_trades: usize,
    long_net_r: f64,
    short_trades: usize,
    short_net_r: f64,
    rejection_trades: usize,
    rejection_net_r: f64,
    micro_bos_trades: usize,
    micro_bos_net_r: f64,
    decisions_armed: usize,
    decisions_wait: usize,
    decisions_triggered: usize,
    decisions_no_trade: usize,
    decisions_invalidated: usize,
    decisions_expired: usize,
    failed_gate_counts: HashMap<String, usize>,
    by_month: HashMap<String, MonthMetrics>,
}

#[derive(Debug, Clone, Serialize, Default)]
struct MonthMetrics {
    trades: usize,
    net_r: f64,
    wins: usize,
    losses: usize,
}

fn compute_metrics(mode: Mode, trades: &[Trade], open_count: usize) -> Metrics {
    let mut m = Metrics {
        mode: match mode {
            Mode::Raw => "raw".to_string(),
            Mode::Guarded => "guarded".to_string(),
        },
        open_trades: open_count,
        ..Default::default()
    };
    let mut closed: Vec<&Trade> = trades.iter().filter(|t| t.outcome_r.is_some()).collect();
    closed.sort_by_key(|t| t.closed_at.unwrap_or(i64::MAX));
    m.closed_trades = closed.len();
    let mut gross_win = 0.0;
    let mut gross_loss = 0.0;
    let mut equity = 0.0;
    let mut peak = 0.0;
    let mut max_dd = 0.0;
    for t in &closed {
        let r = t.outcome_r.unwrap_or(0.0);
        if r > 0.0 {
            m.wins += 1;
            gross_win += r;
        } else if r < 0.0 {
            m.losses += 1;
            gross_loss += r;
        } else {
            // Flat exits (e.g. BE with zero slippage) are tracked separately, not as wins/losses.
            m.breakeven_trades += 1;
        }
        if t.both_touched_same_bar {
            m.same_bar_both_touched += 1;
        }
        if matches!(t.exit_reason.as_deref(), Some("BE") | Some("TRAIL")) {
            m.be_or_trail_exits += 1;
        }
        if let Some(reason) = t.exit_reason.as_ref() {
            *m.exit_reasons.entry(reason.clone()).or_insert(0) += 1;
        }
        m.avg_risk_distance += t.risk_distance;
        m.avg_cost_r += t.cost_r;
        m.total_cost_r_estimate += t.cost_r;
        m.total_adverse_gap_r += t.gap_adverse / t.risk_distance.max(1e-9);
        m.net_r += r;
        match t.side {
            Side::Buy => {
                m.long_trades += 1;
                m.long_net_r += r;
            }
            Side::Sell => {
                m.short_trades += 1;
                m.short_net_r += r;
            }
        }
        if t.trigger_type == "REJECTION" {
            m.rejection_trades += 1;
            m.rejection_net_r += r;
        } else {
            m.micro_bos_trades += 1;
            m.micro_bos_net_r += r;
        }
        equity += r;
        if equity > peak {
            peak = equity;
        }
        let dd = peak - equity;
        if dd > max_dd {
            max_dd = dd;
        }
        if let Some(closed_at) = t.closed_at {
            if let Some(dt) = Utc.timestamp_millis_opt(closed_at).single() {
                let key = dt.format("%Y-%m").to_string();
                let entry = m.by_month.entry(key).or_default();
                entry.trades += 1;
                entry.net_r += r;
                if r > 0.0 {
                    entry.wins += 1;
                } else if r < 0.0 {
                    entry.losses += 1;
                }
            }
        }
    }
    m.win_rate = if m.closed_trades > 0 {
        m.wins as f64 / m.closed_trades as f64
    } else {
        0.0
    };
    m.avg_r = if m.closed_trades > 0 {
        m.net_r / m.closed_trades as f64
    } else {
        0.0
    };
    m.profit_factor = if gross_loss < 0.0 {
        gross_win / gross_loss.abs()
    } else if gross_win > 0.0 {
        f64::INFINITY
    } else {
        0.0
    };
    m.max_drawdown_r = max_dd;
    m.gross_profit_r = gross_win;
    m.gross_loss_r = gross_loss;
    if m.closed_trades > 0 {
        m.avg_risk_distance /= m.closed_trades as f64;
        m.avg_cost_r /= m.closed_trades as f64;
    }
    m
}

fn prague_day(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.with_timezone(&Prague).date_naive().to_string())
        .unwrap_or_default()
}

struct RunConfig {
    cfg: TopDownConfig,
    mode: Mode,
    spread: f64,
    slippage: f64,
}

struct PendingEntry {
    side: Side,
    sl: f64,
    tp: f64,
    planned_rr: f64,
    lot: f64,
    trigger_type: String,
    trigger_bar_ts: i64,
    trigger_close: f64,
}

#[allow(clippy::too_many_arguments)]
fn make_open_trade(
    side: Side,
    fill: f64,
    sl: f64,
    tp: f64,
    planned_rr: f64,
    lot: f64,
    trigger_type: String,
    trigger_bar_ts: i64,
    opened_at: i64,
    trigger_close: f64,
    cost_per_unit: f64,
) -> Option<OpenTrade> {
    let gap_invalid = match side {
        Side::Buy => fill <= sl || fill >= tp,
        Side::Sell => fill >= sl || fill <= tp,
    };
    if gap_invalid {
        return None;
    }
    let risk = match side {
        Side::Buy => fill - sl,
        Side::Sell => sl - fill,
    };
    let reward = match side {
        Side::Buy => tp - fill,
        Side::Sell => fill - tp,
    };
    if risk <= 0.0 || reward <= 0.0 || !risk.is_finite() || !reward.is_finite() {
        return None;
    }
    let actual_rr = reward / risk;
    let gap_adverse = match side {
        Side::Buy => fill - trigger_close - cost_per_unit,
        Side::Sell => trigger_close - fill - cost_per_unit,
    };
    let trade = Trade {
        side,
        trigger_type,
        trigger_bar_ts,
        opened_at,
        closed_at: None,
        trigger_close,
        entry: fill,
        sl,
        tp,
        planned_rr,
        actual_rr,
        outcome_r: None,
        exit_reason: None,
        both_touched_same_bar: false,
        lot,
        risk_distance: risk,
        cost_per_unit,
        cost_r: cost_per_unit / risk,
        gap_adverse: if cost_per_unit > 0.0 {
            gap_adverse
        } else {
            0.0
        },
    };
    Some(OpenTrade {
        trade,
        risk,
        initial_sl: sl,
        be_armed: false,
    })
}

fn replay(
    m15: &[Candle],
    h1: &[Candle],
    h4: &[Candle],
    args: &Args,
    run: &RunConfig,
) -> (Metrics, Vec<Trade>) {
    let mut h1_end = 0usize;
    let mut h4_end = 0usize;
    let mut state = TopDownState::Idle;
    let mut pending: Vec<PendingEntry> = Vec::new();
    let mut open: Vec<OpenTrade> = Vec::new();
    let mut trades: Vec<Trade> = Vec::new();
    let mut signals_today: HashMap<String, usize> = HashMap::new();
    let mut realized_by_day: HashMap<String, f64> = HashMap::new();
    let mut last_signal_ts: Option<i64> = None;
    let mut metrics = Metrics {
        mode: match run.mode {
            Mode::Raw => "raw".to_string(),
            Mode::Guarded => "guarded".to_string(),
        },
        ..Default::default()
    };
    let cost = args
        .fill_cost
        .unwrap_or(run.spread / 2.0 + run.slippage)
        .max(0.0);

    let from_ms = args
        .from
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| Utc.from_utc_datetime(&dt).timestamp_millis());
    let to_ms = args
        .to
        .and_then(|d| d.and_hms_opt(23, 59, 59))
        .map(|dt| Utc.from_utc_datetime(&dt).timestamp_millis());

    let start_idx = run.cfg.min_bars.saturating_sub(1);

    for i in 0..m15.len() {
        let bar = &m15[i];
        let ltf_bar_ts = bar.timestamp;
        let ltf_close = ltf_bar_ts + M15_MS;
        if let Some(f) = from_ms {
            if ltf_bar_ts < f {
                continue;
            }
        }
        if let Some(t) = to_ms {
            if ltf_bar_ts > t {
                break;
            }
        }
        while h1_end < h1.len() && h1[h1_end].timestamp + H1_MS <= ltf_close {
            h1_end += 1;
        }
        while h4_end < h4.len() && h4[h4_end].timestamp + H4_MS <= ltf_close {
            h4_end += 1;
        }

        // 1) Fill pending next-open entries from previous bar at this bar's open.
        if args.entry_mode == EntryMode::NextOpen {
            for p in pending.drain(..) {
                let fill = match p.side {
                    Side::Buy => bar.open + cost,
                    Side::Sell => bar.open - cost,
                };
                match make_open_trade(
                    p.side,
                    fill,
                    p.sl,
                    p.tp,
                    p.planned_rr,
                    p.lot,
                    p.trigger_type,
                    p.trigger_bar_ts,
                    ltf_bar_ts,
                    p.trigger_close,
                    cost,
                ) {
                    Some(ot) => {
                        metrics.filled_trades += 1;
                        open.push(ot);
                    }
                    None => metrics.skipped_gap_trades += 1,
                }
            }
        }

        // 2) Manage open trades on this bar (SL priority if both touched; BE/trailing variants).
        let mut still_open = Vec::new();
        for mut ot in open.drain(..) {
            let hit_sl = match ot.trade.side {
                Side::Buy => bar.low <= ot.trade.sl,
                Side::Sell => bar.high >= ot.trade.sl,
            };
            let hit_tp = match ot.trade.side {
                Side::Buy => bar.high >= ot.trade.tp,
                Side::Sell => bar.low <= ot.trade.tp,
            };
            let both = hit_sl && hit_tp;
            if hit_sl {
                let outcome = match ot.trade.side {
                    Side::Buy => (ot.trade.sl - ot.trade.entry) / ot.risk,
                    Side::Sell => (ot.trade.entry - ot.trade.sl) / ot.risk,
                };
                let moved = (ot.trade.sl - ot.initial_sl).abs() > 1e-9;
                let reason = if !moved {
                    "SL"
                } else if (ot.trade.sl - ot.trade.entry).abs() < 1e-6 {
                    "BE"
                } else {
                    "TRAIL"
                };
                ot.trade.outcome_r = Some(outcome);
                ot.trade.closed_at = Some(ltf_close);
                ot.trade.exit_reason = Some(reason.to_string());
                ot.trade.both_touched_same_bar = both;
            } else if hit_tp {
                ot.trade.outcome_r = Some(ot.trade.actual_rr);
                ot.trade.closed_at = Some(ltf_close);
                ot.trade.exit_reason = Some("TP".to_string());
                ot.trade.both_touched_same_bar = false;
            }
            if let Some(r) = ot.trade.outcome_r {
                if run.mode == Mode::Guarded {
                    let day = prague_day(ot.trade.closed_at.unwrap_or(ltf_close));
                    *realized_by_day.entry(day).or_insert(0.0) += r;
                }
                trades.push(ot.trade);
            } else {
                if args.exit_mode == ExitMode::BeAfter1R && !ot.be_armed {
                    let reached_1r = match ot.trade.side {
                        Side::Buy => bar.high >= ot.trade.entry + ot.risk,
                        Side::Sell => bar.low <= ot.trade.entry - ot.risk,
                    };
                    if reached_1r {
                        ot.be_armed = true;
                        ot.trade.sl = ot.trade.entry;
                    }
                }
                if args.exit_mode == ExitMode::TrailM15 {
                    match ot.trade.side {
                        Side::Buy => {
                            if let Some(p) = last_confirmed_pivot_low(m15, i, 3, 3, 60) {
                                if p.price > ot.trade.sl && p.price < bar.close {
                                    ot.trade.sl = p.price;
                                }
                            }
                        }
                        Side::Sell => {
                            if let Some(p) = last_confirmed_pivot_high(m15, i, 3, 3, 60) {
                                if p.price < ot.trade.sl && p.price > bar.close {
                                    ot.trade.sl = p.price;
                                }
                            }
                        }
                    }
                }
                still_open.push(ot);
            }
        }
        open = still_open;

        // 3) Evaluate strategy at this closed M15 bar.
        if i < start_idx || h1_end < run.cfg.min_bars || h4_end < run.cfg.min_bars {
            continue;
        }
        let day = prague_day(ltf_close);
        let guardrails = if run.mode == Mode::Raw {
            TopDownGuardrailInput {
                spread: Some(run.spread),
                session_allowed: true,
                ..TopDownGuardrailInput::default()
            }
        } else {
            TopDownGuardrailInput {
                signals_today: *signals_today.get(&day).unwrap_or(&0),
                live_open_signals: open.len(),
                daily_realized_r: *realized_by_day.get(&day).unwrap_or(&0.0),
                last_same_direction_signal_ts: last_signal_ts,
                last_buy_signal_ts: None,
                last_sell_signal_ts: None,
                opposite_live_signal_exists: false,
                news_kill_active: false,
                session_allowed: true,
                spread: Some(run.spread),
                spread_stale: false,
            }
        };
        let input = TopDownInput {
            h4: &h4[..h4_end],
            h1: &h1[..h1_end],
            m15: &m15[..=i],
            ltf_bar_ts,
            guardrails: &guardrails,
            config: &run.cfg,
        };
        let evaluated_at = Utc
            .timestamp_millis_opt(ltf_close)
            .single()
            .map(|dt| dt.to_rfc3339())
            .unwrap_or_default();
        let ev = evaluate_bar(&input, &state, &evaluated_at);
        state = ev.next_state;
        match ev.record.decision {
            Decision::Armed => metrics.decisions_armed += 1,
            Decision::Wait => metrics.decisions_wait += 1,
            Decision::Triggered => metrics.decisions_triggered += 1,
            Decision::NoTrade => metrics.decisions_no_trade += 1,
            Decision::Invalidated => metrics.decisions_invalidated += 1,
            Decision::Expired => metrics.decisions_expired += 1,
        }
        for gate in &ev.record.failed_gates {
            *metrics.failed_gate_counts.entry(gate.clone()).or_insert(0) += 1;
        }
        if ev.record.decision == Decision::Triggered {
            if let Some(setup) = ev.record.setup {
                metrics.triggered_signals += 1;
                if run.mode == Mode::Guarded {
                    *signals_today.entry(day).or_insert(0) += 1;
                    last_signal_ts = Some(ltf_bar_ts);
                }
                if args.entry_mode == EntryMode::NextOpen {
                    pending.push(PendingEntry {
                        side: setup.side,
                        sl: setup.sl,
                        tp: setup.tp,
                        planned_rr: setup.rr,
                        lot: setup.lot,
                        trigger_type: setup.trigger_type,
                        trigger_bar_ts: ltf_bar_ts,
                        trigger_close: setup.entry,
                    });
                } else {
                    let fill = match setup.side {
                        Side::Buy => setup.entry + cost,
                        Side::Sell => setup.entry - cost,
                    };
                    match make_open_trade(
                        setup.side,
                        fill,
                        setup.sl,
                        setup.tp,
                        setup.rr,
                        setup.lot,
                        setup.trigger_type,
                        ltf_bar_ts,
                        ltf_bar_ts,
                        setup.entry,
                        cost,
                    ) {
                        Some(ot) => {
                            metrics.filled_trades += 1;
                            open.push(ot);
                        }
                        None => metrics.skipped_gap_trades += 1,
                    }
                }
            }
        }
    }

    metrics.open_trades = open.len();
    let mut final_metrics = {
        let mut base = compute_metrics(run.mode, &trades, open.len());
        base.triggered_signals = metrics.triggered_signals;
        base.skipped_gap_trades = metrics.skipped_gap_trades;
        base.decisions_armed = metrics.decisions_armed;
        base.decisions_wait = metrics.decisions_wait;
        base.decisions_triggered = metrics.decisions_triggered;
        base.decisions_no_trade = metrics.decisions_no_trade;
        base.decisions_invalidated = metrics.decisions_invalidated;
        base.decisions_expired = metrics.decisions_expired;
        base.failed_gate_counts = metrics.failed_gate_counts;
        base
    };
    final_metrics.filled_trades = trades.len() + open.len();
    (final_metrics, trades)
}

fn make_config(args: &Args) -> TopDownConfig {
    let mut cfg = TopDownConfig::default();
    cfg.min_rr = args.min_rr;
    cfg.sideway_k_atr = args.sideway_k;
    if let Some(v) = args.body_ratio {
        cfg.pullback_body_ratio = v;
    }
    if let Some(v) = args.vol_ratio {
        cfg.pullback_volume_ratio = v;
    }
    if let Some(v) = args.poi_mult {
        cfg.poi_atr_mult = v;
    }
    cfg.exhaustion_required = !args.no_exhaustion;
    cfg.ratio_exhaustion_enabled = !args.no_ratio;
    cfg.rsi_sma9_recovery_enabled = !args.no_rsi_sma9;
    cfg.require_htf_poi_proximity = !args.no_poi_proximity;
    cfg.sanitized()
}

fn print_metrics(m: &Metrics) {
    let pf = if m.profit_factor.is_finite() {
        format!("{:.3}", m.profit_factor)
    } else {
        "inf".to_string()
    };
    println!(
        "[{}] triggered={} filled={} closed={} open={} skipped_gap={} | win={} loss={} wr={:.2}% netR={:.2} avgR={:.3} PF={} maxDD_R={:.2} both_touched={} be_trail={} | L={} ({:.2}R) S={} ({:.2}R) | REJ={} ({:.2}R) BOS={} ({:.2}R) | decisions A={} W={} T={} N={} I={} E={}",
        m.mode,
        m.triggered_signals,
        m.filled_trades,
        m.closed_trades,
        m.open_trades,
        m.skipped_gap_trades,
        m.wins,
        m.losses,
        m.win_rate * 100.0,
        m.net_r,
        m.avg_r,
        pf,
        m.max_drawdown_r,
        m.same_bar_both_touched,
        m.be_or_trail_exits,
        m.long_trades,
        m.long_net_r,
        m.short_trades,
        m.short_net_r,
        m.rejection_trades,
        m.rejection_net_r,
        m.micro_bos_trades,
        m.micro_bos_net_r,
        m.decisions_armed,
        m.decisions_wait,
        m.decisions_triggered,
        m.decisions_no_trade,
        m.decisions_invalidated,
        m.decisions_expired,
    );
    println!(
        "  audit: breakeven={} exits={:?} avg_risk_dist={:.3} avg_cost_r={:.4} sum_cost_r_est={:.2} sum_gap_r_est={:.2}",
        m.breakeven_trades,
        m.exit_reasons,
        m.avg_risk_distance,
        m.avg_cost_r,
        m.total_cost_r_estimate,
        m.total_adverse_gap_r,
    );
    let mut gates: Vec<(&String, &usize)> = m.failed_gate_counts.iter().collect();
    gates.sort_by(|a, b| b.1.cmp(a.1));
    let top: Vec<String> = gates
        .into_iter()
        .take(12)
        .map(|(k, v)| format!("{k}:{v}"))
        .collect();
    println!("  top gate failures: {}", top.join(", "));
}

fn main() {
    if let Err(err) = run() {
        eprintln!("backtest_topdown_pa error: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = Args::parse()?;
    let m15 = load_bars(&args.data_dir, "M15", Timeframe::M15)?;
    let h1 = load_bars(&args.data_dir, "H1", Timeframe::H1)?;
    let h4 = load_bars(&args.data_dir, "H4", Timeframe::H4)?;
    if m15.is_empty() || h1.is_empty() || h4.is_empty() {
        return Err("empty cached bars".to_string());
    }
    let cfg = make_config(&args);
    println!(
        "data: M15={} H1={} H4={} range={}..{} | spread={} slippage={} min_rr={} sideway_k={} mode={} entry={} exit={} flags[no_exh={} no_ratio={} no_rsi_sma9={} no_poi={}]",
        m15.len(),
        h1.len(),
        h4.len(),
        Utc.timestamp_millis_opt(m15[0].timestamp).single().map(|d| d.to_rfc3339()).unwrap_or_default(),
        Utc.timestamp_millis_opt(m15.last().unwrap().timestamp).single().map(|d| d.to_rfc3339()).unwrap_or_default(),
        args.spread,
        args.slippage,
        cfg.min_rr,
        cfg.sideway_k_atr,
        args.mode,
        args.entry_mode_str(),
        args.exit_mode_str(),
        args.no_exhaustion,
        args.no_ratio,
        args.no_rsi_sma9,
        args.no_poi_proximity,
    );
    if let Some(fc) = args.fill_cost {
        println!(
            "fill-cost override: {fc} (engine spread still {})",
            args.spread
        );
    }
    let modes: Vec<Mode> = match args.mode.as_str() {
        "raw" => vec![Mode::Raw],
        "guarded" => vec![Mode::Guarded],
        _ => vec![Mode::Raw, Mode::Guarded],
    };
    let mut all_metrics = Vec::new();
    let mut all_trades = HashMap::new();
    for mode in modes {
        let run_cfg = RunConfig {
            cfg: cfg.clone(),
            mode,
            spread: args.spread,
            slippage: args.slippage,
        };
        let (metrics, trades) = replay(&m15, &h1, &h4, &args, &run_cfg);
        print_metrics(&metrics);
        all_metrics.push(metrics);
        all_trades.insert(format!("{mode:?}"), trades);
    }
    if let Some(out) = &args.json_out {
        if let Some(parent) = out.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let payload = serde_json::json!({
            "generated_at": Utc::now().to_rfc3339(),
            "args": {
                "spread": args.spread,
                "slippage": args.slippage,
                "min_rr": cfg.min_rr,
                "sideway_k_atr": cfg.sideway_k_atr,
                "poi_atr_mult": cfg.poi_atr_mult,
                "mode": args.mode,
                "entry_mode": args.entry_mode_str(),
                "exit_mode": args.exit_mode_str(),
                "no_exhaustion": args.no_exhaustion,
                "no_ratio": args.no_ratio,
                "no_rsi_sma9": args.no_rsi_sma9,
                "no_poi_proximity": args.no_poi_proximity,
                "fill_cost": args.fill_cost,
            },
            "metrics": all_metrics,
            "trades": all_trades,
        });
        fs::write(out, serde_json::to_vec_pretty(&payload).unwrap_or_default())
            .map_err(|e| format!("write json: {e}"))?;
        println!("json saved -> {}", out.display());
    }
    Ok(())
}
