//! Backtest harness for Top-Down PA V2 (anchored daily/weekly Volume Profile
//! + Bounce POC / Inside VA / Breakout VA playbooks).
//!
//! Usage:
//!   backtest_topdown_v2 --data-dir=<dir> [--mode=raw|guarded|both]
//!     [--tp-mode=single_tp|tp1_runner] [--breakout-mode=close|retest]
//!     [--playbook=ALL|BOUNCE_POC|INSIDE_VA|BREAKOUT_VA]
//!     [--min-rr=2.0] [--spread=0.25] [--slippage=0.05]
//!     [--from=YYYY-MM-DD] [--to=YYYY-MM-DD] [--json-out=<path>]

use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Prague;
use gold_signal_bot::models::{Candle, Timeframe};
use gold_signal_bot::topdown_pa::{
    evaluate_v2_bar_stateful, TopDownConfig, TopDownGuardrailInput, VpInput, VpState, VpTpMode,
    M15_MS,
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

#[derive(Debug, Clone)]
struct Args {
    data_dir: PathBuf,
    mode: String,
    tp_mode: VpTpMode,
    breakout_retest: bool,
    playbook: String,
    min_rr: f64,
    spread: f64,
    slippage: f64,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    json_out: Option<PathBuf>,
    vp_bins: Option<usize>,
    vp_va: Option<f64>,
    vp_vol_mult: Option<f64>,
    vp_retest_ttl: Option<i64>,
    vp_break_buf_atr: Option<f64>,
    vp_break_buf_range: Option<f64>,
    vp_max_ext: Option<f64>,
    vp_cap1: Option<f64>,
    vp_cap2: Option<f64>,
    vp_strong: bool,
    vp_min_risk_atr: Option<f64>,
    vp_max_risk_atr: Option<f64>,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut args = Args {
            data_dir: PathBuf::from("data/backtest/exness_xauusd"),
            mode: "both".to_string(),
            tp_mode: VpTpMode::Tp1Runner,
            breakout_retest: false,
            playbook: "ALL".to_string(),
            min_rr: 2.0,
            spread: 0.25,
            slippage: 0.05,
            from: None,
            to: None,
            json_out: None,
            vp_bins: None,
            vp_va: None,
            vp_vol_mult: None,
            vp_retest_ttl: None,
            vp_break_buf_atr: None,
            vp_break_buf_range: None,
            vp_max_ext: None,
            vp_cap1: None,
            vp_cap2: None,
            vp_strong: false,
            vp_min_risk_atr: None,
            vp_max_risk_atr: None,
        };
        for arg in std::env::args().skip(1) {
            let (k, v) = arg
                .split_once('=')
                .ok_or_else(|| format!("invalid argument: {arg}"))?;
            match k {
                "--data-dir" => args.data_dir = PathBuf::from(v),
                "--mode" => args.mode = v.to_string(),
                "--tp-mode" => {
                    args.tp_mode = match v {
                        "single_tp" => VpTpMode::SingleTp,
                        "tp1_runner" => VpTpMode::Tp1Runner,
                        _ => return Err("--tp-mode single_tp|tp1_runner".to_string()),
                    }
                }
                "--breakout-mode" => {
                    args.breakout_retest = match v {
                        "close" => false,
                        "retest" => true,
                        _ => return Err("--breakout-mode close|retest".to_string()),
                    }
                }
                "--playbook" => args.playbook = v.to_ascii_uppercase(),
                "--min-rr" => args.min_rr = v.parse().map_err(|_| "bad min-rr")?,
                "--spread" => args.spread = v.parse().map_err(|_| "bad spread")?,
                "--slippage" => args.slippage = v.parse().map_err(|_| "bad slippage")?,
                "--from" => {
                    args.from =
                        Some(NaiveDate::parse_from_str(v, "%Y-%m-%d").map_err(|_| "bad from")?)
                }
                "--to" => {
                    args.to = Some(NaiveDate::parse_from_str(v, "%Y-%m-%d").map_err(|_| "bad to")?)
                }
                "--json-out" => args.json_out = Some(PathBuf::from(v)),
                "--vp-bins" => args.vp_bins = Some(v.parse().map_err(|_| "bad vp-bins")?),
                "--vp-va" => args.vp_va = Some(v.parse().map_err(|_| "bad vp-va")?),
                "--vp-vol-mult" => {
                    args.vp_vol_mult = Some(v.parse().map_err(|_| "bad vp-vol-mult")?)
                }
                "--vp-retest-ttl" => {
                    args.vp_retest_ttl = Some(v.parse().map_err(|_| "bad vp-retest-ttl")?)
                }
                "--vp-break-buf-atr" => {
                    args.vp_break_buf_atr = Some(v.parse().map_err(|_| "bad vp-break-buf-atr")?)
                }
                "--vp-break-buf-range" => {
                    args.vp_break_buf_range = Some(v.parse().map_err(|_| "bad vp-break-buf-range")?)
                }
                "--vp-max-ext" => args.vp_max_ext = Some(v.parse().map_err(|_| "bad vp-max-ext")?),
                "--vp-cap1" => args.vp_cap1 = Some(v.parse().map_err(|_| "bad vp-cap1")?),
                "--vp-cap2" => args.vp_cap2 = Some(v.parse().map_err(|_| "bad vp-cap2")?),
                "--vp-strong-trend" => {
                    args.vp_strong = match v {
                        "1" | "true" | "yes" => true,
                        "0" | "false" | "no" => false,
                        _ => return Err("--vp-strong-trend true|false".to_string()),
                    }
                }
                "--vp-min-risk-atr" => {
                    args.vp_min_risk_atr = Some(v.parse().map_err(|_| "bad vp-min-risk-atr")?)
                }
                "--vp-max-risk-atr" => {
                    args.vp_max_risk_atr = Some(v.parse().map_err(|_| "bad vp-max-risk-atr")?)
                }
                _ => return Err(format!("unknown argument: {k}")),
            }
        }
        if !["raw", "guarded", "both"].contains(&args.mode.as_str()) {
            return Err("--mode raw|guarded|both".to_string());
        }
        Ok(args)
    }
}

fn load_bars(dir: &Path, tf: &str, timeframe: Timeframe) -> Result<Vec<Candle>, String> {
    let file = dir.join(format!("{tf}.json"));
    let raw = fs::read_to_string(&file).map_err(|e| format!("read {}: {e}", file.display()))?;
    let parsed: BarsFile =
        serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", file.display()))?;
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
    playbook: String,
    side: String,
    trigger_type: String,
    confirmation: String,
    trigger_bar_ts: i64,
    opened_at: i64,
    closed_at: Option<i64>,
    reference_kind: String,
    reference_date: String,
    reference_poc: f64,
    reference_vah: f64,
    reference_val: f64,
    trend: String,
    entry: f64,
    sl: f64,
    tp1: f64,
    tp2: f64,
    planned_rr_tp1: f64,
    planned_rr_tp2: f64,
    outcome: Option<String>,
    outcome_r: Option<f64>,
    entry_skipped: bool,
    risk_points: f64,
}

struct OpenSim {
    trade: Trade,
    tp1_r: f64,
    tp2_r: f64,
    tp1_hit: bool,
    tp_mode: VpTpMode,
}

#[derive(Debug, Clone, Serialize, Default)]
struct Metrics {
    label: String,
    closed: usize,
    wins: usize,
    losses: usize,
    breakeven: usize,
    win_rate: f64,
    net_r: f64,
    avg_r: f64,
    gross_profit_r: f64,
    gross_loss_r: f64,
    profit_factor: f64,
    max_drawdown_r: f64,
    by_playbook: HashMap<String, PlaybookMetrics>,
    by_year: HashMap<String, PlaybookMetrics>,
    by_side: HashMap<String, PlaybookMetrics>,
}

#[derive(Debug, Clone, Serialize, Default)]
struct PlaybookMetrics {
    trades: usize,
    wins: usize,
    losses: usize,
    net_r: f64,
    profit_factor: f64,
}

fn calc_playbook(ts: &[&Trade]) -> PlaybookMetrics {
    let mut out = PlaybookMetrics {
        trades: ts.len(),
        ..Default::default()
    };
    let mut gp = 0.0;
    let mut gl = 0.0;
    for t in ts {
        let r = t.outcome_r.unwrap_or(0.0);
        if r > 0.0 {
            out.wins += 1;
            gp += r;
        } else if r < 0.0 {
            out.losses += 1;
            gl += r;
        }
        out.net_r += r;
    }
    out.profit_factor = if gl < 0.0 {
        gp / gl.abs()
    } else if gp > 0.0 {
        f64::INFINITY
    } else {
        0.0
    };
    out
}

fn compute_metrics(label: &str, trades: &[Trade]) -> Metrics {
    let closed: Vec<&Trade> = trades
        .iter()
        .filter(|t| t.outcome_r.is_some() && !t.entry_skipped)
        .collect();
    let mut m = Metrics {
        label: label.to_string(),
        closed: closed.len(),
        ..Default::default()
    };
    let mut ordered = closed.clone();
    ordered.sort_by_key(|t| t.closed_at.unwrap_or(i64::MAX));
    let mut eq = 0.0;
    let mut peak = 0.0;
    for t in &ordered {
        let r = t.outcome_r.unwrap_or(0.0);
        if r > 0.0 {
            m.wins += 1;
            m.gross_profit_r += r;
        } else if r < 0.0 {
            m.losses += 1;
            m.gross_loss_r += r;
        } else {
            m.breakeven += 1;
        }
        m.net_r += r;
        eq += r;
        if eq > peak {
            peak = eq;
        }
        m.max_drawdown_r = m.max_drawdown_r.max(peak - eq);
    }
    if m.closed > 0 {
        m.win_rate = m.wins as f64 / m.closed as f64;
        m.avg_r = m.net_r / m.closed as f64;
    }
    m.profit_factor = if m.gross_loss_r < 0.0 {
        m.gross_profit_r / m.gross_loss_r.abs()
    } else if m.gross_profit_r > 0.0 {
        f64::INFINITY
    } else {
        0.0
    };
    for pb in ["BOUNCE_POC", "INSIDE_VA", "BREAKOUT_VA"] {
        let sel: Vec<&Trade> = closed
            .iter()
            .copied()
            .filter(|t| t.playbook == pb)
            .collect();
        if !sel.is_empty() {
            m.by_playbook.insert(pb.to_string(), calc_playbook(&sel));
        }
    }
    for y in [2024, 2025, 2026] {
        let sel: Vec<&Trade> = closed
            .iter()
            .copied()
            .filter(|t| {
                Utc.timestamp_millis_opt(t.trigger_bar_ts)
                    .single()
                    .map(|d| d.year() == y)
                    .unwrap_or(false)
            })
            .collect();
        if !sel.is_empty() {
            m.by_year.insert(y.to_string(), calc_playbook(&sel));
        }
    }
    for side in ["BUY", "SELL"] {
        let sel: Vec<&Trade> = closed.iter().copied().filter(|t| t.side == side).collect();
        if !sel.is_empty() {
            m.by_side.insert(side.to_string(), calc_playbook(&sel));
        }
    }
    m
}

fn prague_day(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|d| d.with_timezone(&Prague).date_naive().to_string())
        .unwrap_or_default()
}

fn apply_overlay(raw: &[Trade]) -> Vec<Trade> {
    let mut accepted: Vec<Trade> = Vec::new();
    let mut open_until = i64::MIN;
    let mut last_same_dir_by_side: HashMap<String, i64> = HashMap::new();
    let mut accepted_today: HashMap<String, usize> = HashMap::new();
    // raw is in trigger order; entry_time = next bar open ts, decision time = entry_time.
    for t in raw {
        if t.entry_skipped {
            continue;
        }
        let entry_ts = t.opened_at;
        let day = prague_day(entry_ts);
        if entry_ts < open_until {
            continue;
        }
        let realized_today: f64 = accepted
            .iter()
            .filter(|a| {
                a.closed_at
                    .map(|c| prague_day(c) == day && c <= entry_ts)
                    .unwrap_or(false)
            })
            .filter_map(|a| a.outcome_r)
            .sum();
        if realized_today <= -2.0 + 1e-9 {
            continue;
        }
        if accepted_today.get(&day).copied().unwrap_or(0) >= 3 {
            continue;
        }
        if let Some(&last_ts) = last_same_dir_by_side.get(&t.side) {
            if entry_ts - last_ts < 60 * 60 * 1000 {
                continue;
            }
        }
        *accepted_today.entry(day).or_insert(0) += 1;
        last_same_dir_by_side.insert(t.side.clone(), entry_ts);
        if let Some(closed) = t.closed_at {
            open_until = closed;
        }
        accepted.push(t.clone());
    }
    accepted
}

fn hit_sl(bar: &Candle, buy: bool, sl: f64) -> bool {
    if buy {
        bar.low <= sl
    } else {
        bar.high >= sl
    }
}
fn hit_tp(bar: &Candle, buy: bool, tp: f64) -> bool {
    if buy {
        bar.high >= tp
    } else {
        bar.low <= tp
    }
}

#[allow(clippy::too_many_arguments)]
fn simulate_from_entry(
    m15: &[Candle],
    entry_index: usize,
    mut trade: Trade,
    buy: bool,
    tp_mode: VpTpMode,
    cost_side: f64,
) -> Trade {
    let entry = trade.entry;
    let risk = (entry - trade.sl).abs();
    if risk <= 0.0 || !risk.is_finite() {
        trade.entry_skipped = true;
        return trade;
    }
    let dir = if buy { 1.0 } else { -1.0 };
    // Round-trip cost: entry already paid `cost_side` in `trade.entry`; exits also
    // pay `cost_side` adverse (spread/2 + slippage per side).
    let exit_fill = |price: f64| -> f64 {
        if buy {
            price - cost_side
        } else {
            price + cost_side
        }
    };
    let tp1_r = dir * (exit_fill(trade.tp1) - entry) / risk;
    let tp2_r = dir * (exit_fill(trade.tp2) - entry) / risk;
    trade.risk_points = risk;
    trade.planned_rr_tp1 = tp1_r;
    trade.planned_rr_tp2 = tp2_r;
    // BE stop is offset by the exit cost so a BE exit nets 0R on the runner leg.
    let be_stop = entry + dir * cost_side;
    let mut sim = OpenSim {
        trade,
        tp1_r,
        tp2_r,
        tp1_hit: false,
        tp_mode,
    };
    for bar in &m15[entry_index..] {
        let runner = sim.tp_mode == VpTpMode::Tp1Runner;
        let current_stop = if runner && sim.tp1_hit {
            be_stop
        } else {
            sim.trade.sl
        };
        // Gap through stop fills at bar open (worse than stop price).
        let stop_gap = if buy {
            bar.open <= current_stop
        } else {
            bar.open >= current_stop
        };
        let hit_stop = stop_gap || hit_sl(bar, buy, current_stop);
        let hit_t1 = hit_tp(bar, buy, sim.trade.tp1);
        let hit_t2 = hit_tp(bar, buy, sim.trade.tp2);
        if hit_stop {
            let raw_exit = if stop_gap { bar.open } else { current_stop };
            let stop_r = dir * (exit_fill(raw_exit) - entry) / risk;
            if runner && sim.tp1_hit {
                sim.trade.outcome = Some("BE".to_string());
                sim.trade.outcome_r = Some(0.5 * sim.tp1_r + 0.5 * stop_r);
            } else {
                sim.trade.outcome = Some("SL".to_string());
                sim.trade.outcome_r = Some(stop_r);
            }
            sim.trade.closed_at = Some(bar.timestamp + M15_MS);
            return sim.trade;
        }
        if sim.tp_mode == VpTpMode::SingleTp {
            if hit_t1 {
                sim.trade.outcome = Some("TP1".to_string());
                sim.trade.outcome_r = Some(sim.tp1_r);
                sim.trade.closed_at = Some(bar.timestamp + M15_MS);
                return sim.trade;
            }
        } else {
            if !sim.tp1_hit && hit_t1 {
                sim.tp1_hit = true;
            }
            if sim.tp1_hit && hit_t2 {
                sim.trade.outcome = Some("TP2".to_string());
                sim.trade.outcome_r = Some(0.5 * sim.tp1_r + 0.5 * sim.tp2_r);
                sim.trade.closed_at = Some(bar.timestamp + M15_MS);
                return sim.trade;
            }
        }
    }
    let last = m15.last().unwrap();
    let close_r = dir * (exit_fill(last.close) - entry) / risk;
    sim.trade.outcome = Some("TIME_EXIT".to_string());
    sim.trade.outcome_r = Some(if sim.tp_mode == VpTpMode::Tp1Runner && sim.tp1_hit {
        0.5 * sim.tp1_r + 0.5 * close_r
    } else {
        close_r
    });
    sim.trade.closed_at = Some(last.timestamp + M15_MS);
    sim.trade
}

fn print_metrics(m: &Metrics) {
    let pf = if m.profit_factor.is_finite() {
        format!("{:.3}", m.profit_factor)
    } else {
        "inf".to_string()
    };
    println!(
        "[{}] closed={} W/L/BE={}/{}/{} wr={:.2}% netR={:+.2} avgR={:+.3} PF={} maxDD_R={:.2}",
        m.label,
        m.closed,
        m.wins,
        m.losses,
        m.breakeven,
        m.win_rate * 100.0,
        m.net_r,
        m.avg_r,
        pf,
        m.max_drawdown_r
    );
    for pb in ["BOUNCE_POC", "INSIDE_VA", "BREAKOUT_VA"] {
        if let Some(p) = m.by_playbook.get(pb) {
            println!(
                "  {}: n={} W/L={}/{} netR={:+.2} PF={:.3}",
                pb, p.trades, p.wins, p.losses, p.net_r, p.profit_factor
            );
        }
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
    let mut cfg = TopDownConfig::default();
    cfg.min_rr = args.min_rr;
    cfg.vp_tp_mode = args.tp_mode;
    cfg.vp_breakout_retest = args.breakout_retest;
    if let Some(v) = args.vp_bins {
        cfg.vp_bins = v;
    }
    if let Some(v) = args.vp_va {
        cfg.vp_va_percent = v;
    }
    if let Some(v) = args.vp_vol_mult {
        cfg.vp_break_vol_mult = v;
    }
    if let Some(v) = args.vp_retest_ttl {
        cfg.vp_retest_ttl_bars = v;
    }
    if let Some(v) = args.vp_break_buf_atr {
        cfg.vp_break_buffer_atr_mult = v;
    }
    if let Some(v) = args.vp_break_buf_range {
        cfg.vp_break_buffer_range_frac = v;
    }
    if let Some(v) = args.vp_max_ext {
        cfg.vp_max_extension_range_frac = v;
    }
    if let Some(v) = args.vp_cap1 {
        cfg.vp_tp_r_cap_1 = v;
    }
    if let Some(v) = args.vp_cap2 {
        cfg.vp_tp_r_cap_2 = v;
    }
    cfg.vp_require_strong_trend = args.vp_strong;
    if let Some(v) = args.vp_min_risk_atr {
        cfg.vp_min_risk_atr_mult = v;
    }
    if let Some(v) = args.vp_max_risk_atr {
        cfg.vp_max_risk_atr_mult = v;
    }
    let cfg = cfg.sanitized();
    let from_ms = args
        .from
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| Utc.from_utc_datetime(&dt).timestamp_millis());
    let to_ms = args
        .to
        .and_then(|d| d.and_hms_opt(23, 59, 59))
        .map(|dt| Utc.from_utc_datetime(&dt).timestamp_millis());
    let permissive = TopDownGuardrailInput {
        spread: Some(args.spread),
        session_allowed: true,
        ..TopDownGuardrailInput::default()
    };
    let cost_per_side = args.spread / 2.0 + args.slippage;
    println!(
        "data M15={} H1={} H4={} | tp_mode={:?} breakout_retest={} playbook={} min_rr={} spread={} slippage={}",
        m15.len(), h1.len(), h4.len(), args.tp_mode, args.breakout_retest, args.playbook, args.min_rr, args.spread, args.slippage
    );

    let mut h1_end = 0usize;
    let mut h4_end = 0usize;
    let mut raw_trades: Vec<Trade> = Vec::new();
    let mut vp_state = VpState::default();
    let mut trigger_count = 0usize;
    let mut skipped_count = 0usize;
    let mut records_emitted = 0usize;

    for i in 0..m15.len() {
        let bar = &m15[i];
        let ltf_bar_ts = bar.timestamp;
        let close_ms = ltf_bar_ts + M15_MS;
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
        while h1_end < h1.len() && h1[h1_end].timestamp + 3_600_000 <= close_ms {
            h1_end += 1;
        }
        while h4_end < h4.len() && h4[h4_end].timestamp + 14_400_000 <= close_ms {
            h4_end += 1;
        }
        if h1_end == 0 || h4_end == 0 || i + 1 >= m15.len() {
            continue;
        }
        let input = VpInput {
            h4: &h4[..h4_end],
            h1: &h1[..h1_end],
            m15: &m15[..=i],
            ltf_bar_ts,
            guardrails: &permissive,
            config: &cfg,
        };
        let evaluated_at = Utc
            .timestamp_millis_opt(close_ms)
            .single()
            .map(|d| d.to_rfc3339())
            .unwrap_or_default();
        let ev = evaluate_v2_bar_stateful(&input, &mut vp_state, &evaluated_at);
        for rec in ev.records {
            records_emitted += 1;
            if rec.decision != "TRIGGERED" {
                continue;
            }
            if args.playbook != "ALL" && rec.playbook.as_str() != args.playbook {
                continue;
            }
            let Some(setup) = rec.setup else {
                continue;
            };
            trigger_count += 1;
            let entry_bar = &m15[i + 1];
            let buy = setup.side.as_str() == "BUY";
            let fill = if buy {
                entry_bar.open + cost_per_side
            } else {
                entry_bar.open - cost_per_side
            };
            let gap_invalid = if buy {
                fill <= setup.stop_loss || fill >= setup.take_profit_1
            } else {
                fill >= setup.stop_loss || fill <= setup.take_profit_1
            };
            let trade = Trade {
                playbook: rec.playbook.as_str().to_string(),
                side: setup.side.as_str().to_string(),
                trigger_type: setup.trigger_type.clone(),
                confirmation: rec.confirmation.clone(),
                trigger_bar_ts: ltf_bar_ts,
                opened_at: entry_bar.timestamp,
                closed_at: None,
                reference_kind: format!("{:?}", rec.reference.kind),
                reference_date: rec.reference.reference_date_utc.clone(),
                reference_poc: rec.reference.poc,
                reference_vah: rec.reference.vah,
                reference_val: rec.reference.val,
                trend: rec.trend.trend.clone(),
                entry: fill,
                sl: setup.stop_loss,
                tp1: setup.take_profit_1,
                tp2: setup.take_profit_2,
                planned_rr_tp1: setup.rr_tp1,
                planned_rr_tp2: setup.rr_tp2,
                outcome: None,
                outcome_r: None,
                entry_skipped: gap_invalid,
                risk_points: 0.0,
            };
            if gap_invalid {
                skipped_count += 1;
                raw_trades.push(trade);
                continue;
            }
            let sim = simulate_from_entry(&m15, i + 1, trade, buy, args.tp_mode, cost_per_side);
            raw_trades.push(sim);
        }
    }

    let raw_metrics = compute_metrics("raw", &raw_trades);
    let guarded_trades = apply_overlay(&raw_trades);
    let guarded_metrics = compute_metrics("guarded", &guarded_trades);
    println!(
        "evaluated records={} triggered={} gap_skipped={}",
        records_emitted, trigger_count, skipped_count
    );
    if args.mode != "guarded" {
        print_metrics(&raw_metrics);
    }
    if args.mode != "raw" {
        print_metrics(&guarded_metrics);
    }
    if let Some(out) = &args.json_out {
        if let Some(parent) = out.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let payload = serde_json::json!({
            "generated_at": Utc::now().to_rfc3339(),
            "args": {
                "tp_mode": format!("{:?}", args.tp_mode),
                "breakout_retest": args.breakout_retest,
                "playbook": args.playbook,
                "min_rr": args.min_rr,
                "spread": args.spread,
                "slippage": args.slippage,
                "vp_bins": cfg.vp_bins,
                "vp_va_percent": cfg.vp_va_percent,
                "vp_break_vol_mult": cfg.vp_break_vol_mult,
                "vp_retest_ttl_bars": cfg.vp_retest_ttl_bars,
                "vp_break_buffer_atr_mult": cfg.vp_break_buffer_atr_mult,
                "vp_break_buffer_range_frac": cfg.vp_break_buffer_range_frac,
                "vp_max_extension_range_frac": cfg.vp_max_extension_range_frac,
                "vp_sl_buffer_spread": cfg.vp_sl_buffer_spread,
                "vp_tp_r_cap_1": cfg.vp_tp_r_cap_1,
                "vp_tp_r_cap_2": cfg.vp_tp_r_cap_2,
                "vp_require_strong_trend": cfg.vp_require_strong_trend,
                "vp_min_risk_atr_mult": cfg.vp_min_risk_atr_mult,
                "vp_max_risk_atr_mult": cfg.vp_max_risk_atr_mult,
                "from": args.from.map(|d| d.to_string()),
                "to": args.to.map(|d| d.to_string()),
            },
            "raw": raw_metrics,
            "guarded": guarded_metrics,
            "raw_trades": raw_trades,
            "guarded_trades": guarded_trades,
        });
        fs::write(out, serde_json::to_vec_pretty(&payload).unwrap_or_default())
            .map_err(|e| format!("write json: {e}"))?;
        println!("json saved -> {}", out.display());
    }
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("backtest_topdown_v2 error: {err}");
        std::process::exit(1);
    }
}
