//! Offline replay of every strategy in this repository on one Exness dataset.
//!
//! Research only: nothing here is reachable from the live bot. Each strategy
//! calls the same functions as its live/shadow worker, on closed bars only.
//! Outcomes are simulated on M5 bars, stop first when a bar touches both.
//!
//! Not replayable, therefore not modelled: AI review, the economic calendar
//! kill switch and the live multi-source macro scorecard (a FRED proxy is used).

use crate::analyzer::GoldMarketAnalyzer;
use crate::daily_plan::current_slot_with_lead;
use crate::daily_signal::{
    self, actionable_scenarios, carried_plan_expired, failed_side_blocks, plans_match,
    trigger_crossed,
};
use crate::decision_gates::confirmed_signal_with_gates;
use crate::ict_shadow as ict;
use crate::macro_flow::{MacroFlowScorecard, MacroFlowSnapshot};
use crate::macro_history::MacroHistory;
use crate::market_context::{build_market_context, htf_allows_signal, MarketContext};
use crate::models::{BotConfig, Candle, Signal, SignalStatus, SignalType, Timeframe};
use crate::retest_shadow::{RetestTrade, RetestWatch};
use crate::rsi::{rsi_snapshot, RsiDivergence};
use crate::rsi50_shadow::{
    arm_setup, evaluate_armed, LevelsMode, Rsi50ShadowState, Rsi50ShadowStore,
};
use crate::scenario_signal::best_confirmed_scenario;
use crate::scenarios::{build_scenarios, scenario_triggered, Scenario, ScenarioResponse};
use crate::storage::PersistentStore;
use crate::swing_ftmo_shadow::{build_levels, frozen_analyzer_config};
use crate::topdown_pa::{evaluate_v2_bar_stateful, TopDownGuardrailInput, VpInput, VpState};
use crate::tracker::{evaluate_active_signals, PendingConfirmation};
use crate::trigger_journal::TRIGGER_OUTCOME_MAX_BARS;
use chrono::{DateTime, Duration, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

pub const M5_MS: i64 = 5 * 60 * 1000;
pub const M15_MS: i64 = 3 * M5_MS;
const H1_MS: i64 = 4 * M15_MS;
const H4_MS: i64 = 4 * H1_MS;
const D1_MS: i64 = 24 * H1_MS;
const WINDOW: usize = 300;
/// The scanner evaluates within one 30s tick after the bar closes.
const EVAL_DELAY_SECS: i64 = 30;

/// Every stream this suite can replay.
pub const STRATEGIES: &[&str] = &[
    "daily_view",
    "rsi50_swing",
    "rsi50_swing_loose",
    "live_combo",
    "swing_ftmo_filter",
    "swing_ftmo_fixed",
    "swing_ftmo_cap",
    "topdown_v22",
    "legacy_scanner",
    "legacy_htf_h4_d1",
    "legacy_htf_rsi50",
    "scenario_auto",
    "session_shadow",
    "retest_shadow",
    "rsi50_shadow",
    "ict_v2s",
];

#[derive(Debug, Clone, Copy)]
pub struct Bar5 {
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    /// Broker spread in price units.
    pub spread: f64,
}

pub struct Data {
    pub m5: Vec<Bar5>,
    pub m15: Vec<Candle>,
    pub h1: Vec<Candle>,
    pub h4: Vec<Candle>,
    pub d1: Vec<Candle>,
    /// `ctx[n]` is the context after the first `n` H1 bars have closed.
    contexts: HashMap<i64, MarketContext>,
    macro_history: Option<MacroHistory>,
    pub start: usize,
    pub end: usize,
}

#[derive(Deserialize)]
struct RawFile {
    bars: Vec<RawBar>,
}
#[derive(Deserialize)]
struct RawBar {
    t: i64,
    o: f64,
    h: f64,
    l: f64,
    c: f64,
    v: f64,
    s: f64,
}

fn load(dir: &Path, name: &str, from_ms: i64) -> Result<Vec<RawBar>, String> {
    let path = dir.join(format!("{name}.json"));
    let raw = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut file: RawFile = serde_json::from_slice(&raw).map_err(|e| format!("{name}: {e}"))?;
    file.bars.retain(|b| b.t * 1000 >= from_ms);
    if file.bars.windows(2).any(|w| w[1].t <= w[0].t) {
        return Err(format!("{name}: bars are not strictly increasing"));
    }
    Ok(file.bars)
}

fn candles(bars: Vec<RawBar>, tf: Timeframe) -> Vec<Candle> {
    bars.into_iter()
        .map(|b| Candle {
            timestamp: b.t * 1000,
            open: b.o,
            high: b.h,
            low: b.l,
            close: b.c,
            volume: b.v,
            taker_buy_volume: 0.0,
            timeframe: tf,
        })
        .collect()
}

fn closed_tail(all: &[Candle], tf_ms: i64, as_of: i64, limit: usize) -> &[Candle] {
    let end = all.partition_point(|c| c.timestamp + tf_ms <= as_of);
    &all[end.saturating_sub(limit)..end]
}

impl Data {
    /// `point` converts the MT5 spread field to price units. Intraday history
    /// before `intraday_from` holds daily bars only, so it is dropped.
    pub fn load(
        dir: &Path,
        intraday_from: i64,
        start_ms: i64,
        end_ms: i64,
        point: f64,
        use_macro: bool,
    ) -> Result<Self, String> {
        let m5 = load(dir, "M5", intraday_from)?
            .into_iter()
            .map(|b| Bar5 {
                t: b.t * 1000,
                o: b.o,
                h: b.h,
                l: b.l,
                c: b.c,
                spread: b.s * point,
            })
            .collect();
        let m15 = candles(load(dir, "M15", intraday_from)?, Timeframe::M15);
        let h1 = candles(load(dir, "H1", intraday_from)?, Timeframe::H1);
        let h4 = candles(load(dir, "H4", intraday_from)?, Timeframe::H4);
        let d1 = candles(load(dir, "D1", 0)?, Timeframe::H4);
        let start = m15.partition_point(|c| c.timestamp < start_ms);
        let end = m15.partition_point(|c| c.timestamp < end_ms);
        if start < WINDOW + 1 || start >= end {
            return Err("not enough M15 warm-up or empty period".to_string());
        }
        let macro_history = if use_macro {
            Some(MacroHistory::load(dir)?)
        } else {
            None
        };
        let mut data = Self {
            m5,
            m15,
            h1,
            h4,
            d1,
            contexts: HashMap::new(),
            macro_history,
            start,
            end,
        };
        data.build_contexts();
        Ok(data)
    }

    /// Context only changes when an H1 bar closes; key it by the hour boundary.
    fn build_contexts(&mut self) {
        let mut out = HashMap::new();
        for i in self.start.saturating_sub(200)..self.end {
            let hour = (self.m15[i].timestamp + M15_MS).div_euclid(H1_MS) * H1_MS;
            out.entry(hour).or_insert_with(|| {
                build_market_context(
                    closed_tail(&self.d1, D1_MS, hour, WINDOW),
                    closed_tail(&self.h4, H4_MS, hour, WINDOW),
                    closed_tail(&self.h1, H1_MS, hour, WINDOW),
                    "EXNESS",
                    None,
                )
            });
        }
        self.contexts = out;
    }

    fn close_ms(&self, i: usize) -> i64 {
        self.m15[i].timestamp + M15_MS
    }
    fn now(&self, i: usize) -> DateTime<Utc> {
        ms(self.close_ms(i)) + Duration::seconds(EVAL_DELAY_SECS)
    }
    fn window(&self, i: usize) -> &[Candle] {
        &self.m15[i + 1 - WINDOW..=i]
    }
    fn context(&self, i: usize) -> &MarketContext {
        &self.contexts[&(self.close_ms(i).div_euclid(H1_MS) * H1_MS)]
    }
    fn macro_flow(&self, as_of: i64) -> Option<MacroFlowSnapshot> {
        self.macro_history
            .as_ref()
            .map(|history| macro_snapshot(history, as_of))
    }
    fn m5_from(&self, t: i64) -> usize {
        self.m5.partition_point(|b| b.t < t)
    }
}

fn ms(value: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(value)
        .single()
        .expect("valid timestamp")
}

/// Same FRED proxy as `backtest_scenarios`: 5-day change of the 10y real yield
/// and the broad dollar, visible one day after the observation date.
fn macro_snapshot(history: &MacroHistory, as_of: i64) -> MacroFlowSnapshot {
    let bias = history.at(as_of, "BUY").bias;
    let (direction, confidence, quality) = match bias.as_str() {
        "BULLISH" => ("UP", 80, "CONFIRMING"),
        "BEARISH" => ("DOWN", 80, "CONFIRMING"),
        "NEUTRAL" => ("MIXED", 50, "MIXED"),
        _ => ("MIXED", 50, "UNKNOWN"),
    };
    MacroFlowSnapshot {
        updated_at: ms(as_of).to_rfc3339(),
        fred_ok: true,
        yahoo_ok: false,
        cot_ok: false,
        metrics: Vec::new(),
        cot: None,
        scorecard: MacroFlowScorecard {
            macro_bias: bias,
            confidence,
            score: 0,
            direction: direction.to_string(),
            driver: "BACKTEST_FRED".to_string(),
            flow_quality: quality.to_string(),
            risk_regime: "NEUTRAL".to_string(),
            rate_regime: "NEUTRAL".to_string(),
            usd_regime: "NEUTRAL".to_string(),
            vol_regime: "NORMAL".to_string(),
            notes: Vec::new(),
        },
        warnings: Vec::new(),
        sources: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Outcome simulation
// ---------------------------------------------------------------------------

/// Everything needed to follow one position. Prices are absolute.
#[derive(Debug, Clone, Copy)]
pub struct Plan {
    pub buy: bool,
    pub sl: f64,
    pub tp1: f64,
    pub tp2: Option<f64>,
    /// Stop for the runner after TP1.
    pub runner_stop: f64,
    /// Move the stop at the M15 close after TP1, when the bot reports it.
    pub stop_moves_at_m15: bool,
    /// M15 close beyond this level closes the position.
    pub invalidation: Option<f64>,
    /// Time stop, in M15 bars.
    pub cap_bars: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Exit {
    Sl,
    /// Single-target exit.
    Tp1,
    Tp2,
    /// Runner stopped after TP1.
    RunnerStop,
    Invalidated,
    Timeout,
    /// Data ended while the position was open.
    Open,
}

#[derive(Debug, Clone, Copy)]
pub struct Sim {
    pub exit: Exit,
    pub exit_ms: i64,
    pub exit_price: f64,
    pub tp1_ms: Option<i64>,
}

pub fn simulate(m5: &[Bar5], from: usize, plan: &Plan) -> Sim {
    let buy = plan.buy;
    // `x` is at least as bad / as good as `y` for the position.
    let worse = |x: f64, y: f64| if buy { x <= y } else { x >= y };
    let better = |x: f64, y: f64| if buy { x >= y } else { x <= y };
    let mut tp1_ms = None;
    let start = m5.get(from).map(|b| b.t).unwrap_or(0);
    for bar in &m5[from.min(m5.len())..] {
        let done = bar.t + M5_MS;
        let (adverse, favourable) = if buy { (bar.l, bar.h) } else { (bar.h, bar.l) };
        let moved = tp1_ms.is_some_and(|at: i64| {
            !plan.stop_moves_at_m15 || bar.t >= (at + M15_MS - 1).div_euclid(M15_MS) * M15_MS
        });
        let stop = if moved { plan.runner_stop } else { plan.sl };
        if worse(adverse, stop) {
            // A bar that opens beyond the stop fills at the open.
            let price = if worse(bar.o, stop) { bar.o } else { stop };
            return Sim {
                exit: if moved { Exit::RunnerStop } else { Exit::Sl },
                exit_ms: done,
                exit_price: price,
                tp1_ms,
            };
        }
        if tp1_ms.is_none() && better(favourable, plan.tp1) {
            tp1_ms = Some(done);
            let Some(tp2) = plan.tp2 else {
                return Sim {
                    exit: Exit::Tp1,
                    exit_ms: done,
                    exit_price: plan.tp1,
                    tp1_ms,
                };
            };
            // TP2 in the same bar counts only if an active runner stop was untouched.
            if better(favourable, tp2)
                && (plan.stop_moves_at_m15 || !worse(adverse, plan.runner_stop))
            {
                return Sim {
                    exit: Exit::Tp2,
                    exit_ms: done,
                    exit_price: tp2,
                    tp1_ms,
                };
            }
        } else if tp1_ms.is_some() {
            if let Some(tp2) = plan.tp2.filter(|tp2| better(favourable, *tp2)) {
                return Sim {
                    exit: Exit::Tp2,
                    exit_ms: done,
                    exit_price: tp2,
                    tp1_ms,
                };
            }
        }
        if done % M15_MS == 0
            && plan
                .invalidation
                .is_some_and(|level| worse(bar.c, level) && bar.c != level)
        {
            return Sim {
                exit: Exit::Invalidated,
                exit_ms: done,
                exit_price: bar.c,
                tp1_ms,
            };
        }
        if plan
            .cap_bars
            .is_some_and(|cap| done - start >= cap * M15_MS)
        {
            return Sim {
                exit: Exit::Timeout,
                exit_ms: done,
                exit_price: bar.c,
                tp1_ms,
            };
        }
    }
    let last = m5.last();
    Sim {
        exit: Exit::Open,
        exit_ms: i64::MAX,
        exit_price: last.map(|b| b.c).unwrap_or(plan.sl),
        tp1_ms,
    }
}

/// R of the position when `part` of it is closed at TP1.
pub fn r_with_partial(plan: &Plan, fill: f64, sim: &Sim, part: f64) -> f64 {
    let dir = if plan.buy { 1.0 } else { -1.0 };
    let risk = (fill - plan.sl).abs();
    let rest = dir * (sim.exit_price - fill) / risk;
    if sim.tp1_ms.is_some() {
        part * dir * (plan.tp1 - fill) / risk + (1.0 - part) * rest
    } else {
        rest
    }
}

// ---------------------------------------------------------------------------
// Trades and the shared guardrail ledger
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct Trade {
    pub strategy: String,
    pub side: &'static str,
    /// Decision time: close of the signal bar.
    pub time: i64,
    pub time_iso: String,
    /// Price written in the bot message.
    pub signal_entry: f64,
    /// Price available when the message is sent (bar close or next open).
    pub fill: f64,
    pub sl: f64,
    pub tp1: f64,
    pub tp2: Option<f64>,
    pub risk: f64,
    pub spread: f64,
    pub exit: Exit,
    pub exit_time: i64,
    pub hold_hours: f64,
    /// 50% at TP1, runner to TP2 with the stop at entry +/- 1 (gross). This was
    /// the bot's rule until 24 Dec 2026.
    pub r_half: f64,
    /// Whole position closed at TP1 (gross).
    pub r_tp1: f64,
    /// No partial: original stop until the last target (gross).
    pub r_hold: f64,
    /// No partial: the stop moves to TP1 when the bot reports TP1; price already
    /// beyond it fills at the next open (gross).
    pub r_trail: f64,
    /// Headline exits, but entered at the price written in the message.
    pub r_at_signal: f64,
    /// What the bot's own statistics record.
    pub r_booked: f64,
    /// Result under the strategy's own management rule (gross).
    pub r: f64,
    /// Price had already reached TP1 or SL at the time of the message.
    pub missed: bool,
    pub tag: String,
    /// Plan behind `r`, and the share it closes at TP1.
    #[serde(skip)]
    pub plan: Plan,
    #[serde(skip)]
    pub part: f64,
}

#[derive(Debug, Clone)]
struct Booked {
    created: i64,
    buy: bool,
    exit: Exit,
    exit_ms: i64,
    r: f64,
}

/// Mirror of `risk_guardrails` for one ledger, replayed with known outcomes.
#[derive(Default)]
struct Ledger {
    rows: Vec<Booked>,
}

struct Limits {
    concurrent: usize,
    risk_per_trade: f64,
}

fn day(t: i64) -> String {
    PersistentStore::trading_day_key(ms(t))
}

impl Ledger {
    fn open(&self, now: i64) -> impl Iterator<Item = &Booked> {
        self.rows
            .iter()
            .rev()
            .take(40)
            .filter(move |b| b.exit_ms > now)
    }
    fn blocks(&self, now: i64, buy: bool, limits: &Limits) -> bool {
        if self.open(now).count() >= limits.concurrent {
            return true;
        }
        let today = day(now);
        let recent = || self.rows.iter().rev().take(60);
        let realized: f64 = recent()
            // Only closed trades book R; an open TP1 runner counts as zero.
            .filter(|b| b.exit_ms <= now && day(b.exit_ms) == today)
            .map(|b| b.r)
            .sum();
        if realized <= -2.0 {
            return true;
        }
        let used = recent()
            .filter(|b| day(b.created) == today)
            .filter(|b| b.exit_ms > now || !matches!(b.exit, Exit::Invalidated | Exit::Timeout))
            .count() as f64;
        if (used + 1.0) * limits.risk_per_trade > 3.0 + 1e-9 {
            return true;
        }
        recent()
            .filter(|b| b.buy == buy && day(b.created) == today)
            .map(|b| b.created)
            .max()
            .is_some_and(|last| now - last < 60 * 60 * 1000)
    }
}

/// How a strategy's own rules manage the position after TP1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Manage {
    /// `tracker.rs`: "TP1 HIT (runner open, TP1 stop)", stop to TP1, run to TP2.
    Tracker,
    /// RSI50 Swing worker: TP1 is only a milestone. The original stop stays until
    /// TP2 and the books take the actual fill.
    Hold,
    /// The position follows `Tracker`, but the books keep the original stop after
    /// TP1 and still record TP1 when it is hit (FTMO shadow).
    KeepStop,
    /// Everything closes at TP1.
    Full,
    /// Half at TP1, the rest with the stop at entry +/- 1.
    HalfBe,
}

/// Signal as a strategy emits it, before the outcome is known.
struct Emit<'a> {
    strategy: &'a str,
    side: SignalType,
    entry: f64,
    sl: f64,
    tp1: f64,
    tp2: Option<f64>,
    invalidation: Option<f64>,
    cap_bars: Option<i64>,
    manage: Manage,
    /// Fill at the next bar's open instead of the signal bar's close.
    next_open: bool,
    /// Fill exactly at `entry` (limit-style research entry).
    at_entry: bool,
    tag: String,
}

/// Outcome as the bot's own books record it.
#[derive(Debug, Clone, Copy)]
struct Books {
    exit: Exit,
    exit_ms: i64,
    r: f64,
}

impl Data {
    /// Simulate an emitted signal: the real position plus the bot's own books.
    fn trade(&self, i: usize, e: Emit<'_>) -> (Trade, Books) {
        let buy = e.side == SignalType::Buy;
        let dir = if buy { 1.0 } else { -1.0 };
        let time = self.close_ms(i);
        let from = self.m5_from(time);
        let fill = if e.at_entry {
            e.entry
        } else if e.next_open {
            self.m5.get(from).map(|b| b.o).unwrap_or(self.m15[i].close)
        } else {
            self.m15[i].close
        };
        let missed = dir * (fill - e.sl) <= 0.0 || dir * (e.tp1 - fill) <= 0.0;
        let risk = (fill - e.sl).abs();
        let run = |entry: f64, manage: Option<Manage>| {
            let (runner_stop, part) = match manage {
                Some(Manage::Tracker | Manage::KeepStop) => (e.tp1, 0.0),
                Some(Manage::Full) => (e.tp1, 1.0),
                Some(Manage::HalfBe) => (entry + dir, 0.5),
                Some(Manage::Hold) | None => (e.sl, 0.0),
            };
            let plan = Plan {
                buy,
                sl: e.sl,
                tp1: e.tp1,
                tp2: e.tp2.filter(|_| e.manage != Manage::Full),
                runner_stop,
                stop_moves_at_m15: part == 0.0,
                invalidation: e.invalidation,
                cap_bars: e.cap_bars,
            };
            let sim = simulate(&self.m5, from, &plan);
            let r = if missed || risk <= 0.0 {
                0.0
            } else {
                r_with_partial(&plan, entry, &sim, part)
            };
            (r, plan, part, sim)
        };
        let (r, plan, part, sim) = run(fill, Some(e.manage));
        let books = self.books(i, from, &e);
        let last = self.m5.last();
        let exit_time = if sim.exit_ms == i64::MAX {
            last.map_or(time, |b| b.t)
        } else {
            sim.exit_ms
        };
        let trade = Trade {
            strategy: e.strategy.to_string(),
            side: e.side.as_str(),
            time,
            time_iso: ms(time).to_rfc3339(),
            signal_entry: e.entry,
            fill,
            sl: e.sl,
            tp1: e.tp1,
            tp2: e.tp2,
            risk,
            spread: self.m5.get(from).or(last).map_or(0.0, |b| b.spread),
            exit: sim.exit,
            exit_time,
            hold_hours: (exit_time - time) as f64 / 3_600_000.0,
            r_half: run(fill, Some(Manage::HalfBe)).0,
            r_tp1: run(fill, Some(Manage::Full)).0,
            r_hold: run(fill, None).0,
            r_trail: run(fill, Some(Manage::Tracker)).0,
            r_at_signal: run(e.entry, Some(e.manage)).0,
            r_booked: books.r,
            r,
            missed,
            tag: e.tag,
            plan,
            part,
        };
        (trade, books)
    }

    fn books(&self, i: usize, from: usize, e: &Emit<'_>) -> Books {
        let dir = if e.side == SignalType::Buy { 1.0 } else { -1.0 };
        let risk = (e.entry - e.sl).abs();
        let gain = |price: f64| dir * (price - e.entry) / risk;
        let open = Books {
            exit: Exit::Open,
            exit_ms: i64::MAX,
            r: self.m15.last().map_or(0.0, |c| gain(c.close)),
        };
        match e.manage {
            // The live tracker itself, fed one closed M15 candle at a time.
            Manage::Tracker => {
                let mut signal = [self.signal(i, e)];
                for candle in &self.m15[i + 1..] {
                    let bar = std::slice::from_ref(candle);
                    evaluate_active_signals(&mut signal, bar, PendingConfirmation::default());
                    if let Some(r) = crate::pnl::closed_r(&signal[0]) {
                        return Books {
                            exit: match signal[0].status {
                                SignalStatus::StopLossHit => Exit::Sl,
                                SignalStatus::Target2Hit => Exit::Tp2,
                                SignalStatus::Cancelled => Exit::Invalidated,
                                _ => Exit::RunnerStop,
                            },
                            exit_ms: candle.timestamp + M15_MS,
                            r,
                        };
                    }
                }
                open
            }
            // `rsi50_swing::manage_live_signal` / `swing_ftmo_shadow::update_open_records`.
            Manage::Hold | Manage::KeepStop => {
                let tp2 = e.tp2.unwrap_or(e.tp1);
                let mut tp1_hit = false;
                for c in &self.m15[i + 1..] {
                    let (adverse, favourable) = if dir > 0.0 {
                        (c.low, c.high)
                    } else {
                        (c.high, c.low)
                    };
                    let reached = |price: f64| dir * (favourable - price) >= 0.0;
                    let closed = if dir * (adverse - e.sl) <= 0.0 {
                        Some(if e.manage == Manage::Hold {
                            let fill = crate::pnl::stop_fill_price(e.side, c.open, e.sl);
                            (Exit::Sl, gain(fill))
                        } else if tp1_hit {
                            (Exit::RunnerStop, gain(e.tp1))
                        } else {
                            (Exit::Sl, -1.0)
                        })
                    } else if reached(tp2) {
                        Some((Exit::Tp2, gain(tp2)))
                    } else {
                        None
                    };
                    if let Some((exit, r)) = closed {
                        return Books {
                            exit,
                            exit_ms: c.timestamp + M15_MS,
                            r,
                        };
                    }
                    tp1_hit |= reached(e.tp1);
                }
                open
            }
            // Journals: levels are booked at their exact price.
            Manage::Full | Manage::HalfBe => {
                let half = e.manage == Manage::HalfBe;
                let plan = Plan {
                    buy: dir > 0.0,
                    sl: e.sl,
                    tp1: e.tp1,
                    tp2: e.tp2.filter(|_| half),
                    runner_stop: e.entry + dir,
                    stop_moves_at_m15: false,
                    invalidation: e.invalidation,
                    cap_bars: e.cap_bars,
                };
                let sim = simulate(&self.m5, from, &plan);
                let part = if half { 0.5 } else { 1.0 };
                let r = match sim.exit {
                    Exit::Sl => -1.0,
                    Exit::RunnerStop => part * gain(e.tp1),
                    _ => r_with_partial(&plan, e.entry, &sim, part),
                };
                Books {
                    exit: sim.exit,
                    exit_ms: sim.exit_ms,
                    r,
                }
            }
        }
    }

    /// The emitted signal in the shape the live tracker works on.
    fn signal(&self, i: usize, e: &Emit<'_>) -> Signal {
        serde_json::from_value(serde_json::json!({
            "id": "", "symbol": "XAU/USD", "signal_type": e.side, "timeframe": Timeframe::M15,
            "entry_price": e.entry, "stop_loss": e.sl, "take_profit_1": e.tp1,
            "take_profit_2": e.tp2.unwrap_or(e.tp1), "invalidation_price": e.invalidation,
            "risk_points": 0.0, "reward_points_tp1": 0.0, "reward_points_tp2": 0.0,
            "risk_reward_ratio": 0.0, "volume_surge_ratio": 0.0, "recommended_lot_size": 0.0,
            "risk_amount_usd": 0.0, "potential_profit_tp1_usd": 0.0, "potential_profit_tp2_usd": 0.0,
            "price_action_notes": "", "volume_analysis_notes": "", "full_rationale": "",
            "status": SignalStatus::Active, "created_at": self.now(i),
            "candle_timestamp": self.m15[i].timestamp, "is_entry_filled": true,
        }))
        .expect("signal template matches the Signal struct")
    }
}

fn book(ledger: &mut Ledger, trade: &Trade, bot: &Books) {
    ledger.rows.push(Booked {
        created: trade.time,
        buy: trade.plan.buy,
        exit: bot.exit,
        exit_ms: bot.exit_ms,
        r: bot.r,
    });
}

fn side_of(scenario: &Scenario) -> Option<SignalType> {
    match scenario.bias.trim().to_uppercase().as_str() {
        "BULLISH" => Some(SignalType::Buy),
        "BEARISH" => Some(SignalType::Sell),
        _ => None,
    }
}

/// The configuration the bot runs with today (defaults plus the saved
/// overrides that touch signals: risk 0.9% and the EXNESS source).
pub fn live_config() -> BotConfig {
    BotConfig {
        risk_percentage: 0.9,
        data_source: "EXNESS".to_string(),
        ..BotConfig::default()
    }
}

// ---------------------------------------------------------------------------
// Daily View
// ---------------------------------------------------------------------------

struct SlotPlan {
    key: String,
    generated: DateTime<Utc>,
    response: ScenarioResponse,
}

/// Replays `current_scenarios`: one frozen plan per slot, built from the bars
/// closed 15 minutes after the slot.
struct PlanFreezer {
    plan: Option<SlotPlan>,
    slot: Option<crate::daily_plan::PlanSlot>,
}

impl PlanFreezer {
    fn new() -> Self {
        Self {
            plan: None,
            slot: None,
        }
    }
    fn at(&mut self, data: &Data, cfg: &BotConfig, i: usize) -> Option<&SlotPlan> {
        let now = data.now(i);
        if self.slot.as_ref().is_none_or(|s| now >= s.valid_until) {
            self.slot = Some(current_slot_with_lead(now, cfg.session_alert_lead_minutes));
        }
        let slot = self.slot.as_ref()?;
        if self.plan.as_ref().map(|p| p.key.as_str()) != Some(slot.key.as_str())
            && data.close_ms(i) == slot.data_at.timestamp_millis()
        {
            let window = data.window(i);
            let flow = data.macro_flow(slot.data_at.timestamp_millis());
            let response = build_scenarios(
                window,
                cfg,
                window.last().map(|c| c.close),
                Some(data.context(i)),
                flow.as_ref(),
                "EXNESS",
                "EXNESS_TICK",
                slot.generated_at.timestamp_millis(),
            );
            if response.status == "ok" {
                self.plan = Some(SlotPlan {
                    key: slot.key.clone(),
                    generated: slot.generated_at,
                    response,
                });
            }
        }
        self.plan.as_ref().filter(|p| p.key == slot.key)
    }
}

#[derive(Default)]
struct DailyState {
    slot_key: String,
    scenarios: Vec<Scenario>,
    triggered: Vec<String>,
    carried_from: Option<String>,
    origin: Option<DateTime<Utc>>,
    failed_side: Option<String>,
    active: Option<(&'static str, Exit, i64)>,
}

struct DailyView {
    freezer: PlanFreezer,
    st: DailyState,
    /// Stop in points, then TP1 and TP2 in R.
    levels: (f64, f64, f64),
    /// Close early when M15 closes beyond the plan's invalidation level, the
    /// rule the bot dropped on 24 Dec 2026.
    early_exit: bool,
}

impl DailyView {
    fn new() -> Self {
        Self {
            freezer: PlanFreezer::new(),
            st: DailyState::default(),
            levels: (
                daily_signal::DAILY_SIGNAL_SL_POINTS,
                daily_signal::DAILY_SIGNAL_TP1_R,
                daily_signal::DAILY_SIGNAL_TP2_R,
            ),
            early_exit: false,
        }
    }

    fn step(
        &mut self,
        data: &Data,
        cfg: &BotConfig,
        i: usize,
        ledger: &mut Ledger,
        out: &mut Vec<Trade>,
    ) {
        let now = data.now(i);
        let t = data.close_ms(i);
        let Some(plan) = self.freezer.at(data, cfg, i) else {
            return;
        };
        if PersistentStore::is_market_closed_weekend(now)
            || !PersistentStore::is_within_split_session(now, true)
        {
            return;
        }
        // Daily View goes out at slot+15 and the session brief 10 minutes
        // later, so the first bar that can trigger closes at slot+30.
        if t < plan.generated.timestamp_millis() + 30 * 60 * 1000 {
            return;
        }
        let scenarios = &plan.response.scenarios;
        let confidence = scenarios
            .iter()
            .find(|s| s.role.eq_ignore_ascii_case("PRIMARY"))
            .map_or(0, |s| s.confidence);
        if confidence < 60 {
            return;
        }
        let h4_atr = plan
            .response
            .market
            .as_ref()
            .map(|m| m.h4_atr)
            .filter(|v| v.is_finite() && *v > 0.0);
        let st = &mut self.st;
        if st.slot_key != plan.key {
            if t > plan.generated.timestamp_millis() + 30 * 60 * 1000 {
                return; // the arming window was missed (feed gap)
            }
            let fresh = actionable_scenarios(scenarios);
            let carry = !st.scenarios.is_empty() && plans_match(&st.scenarios, &fresh, h4_atr);
            st.scenarios = fresh;
            if carry {
                st.carried_from = Some(st.slot_key.clone());
            } else {
                st.triggered.clear();
                st.carried_from = None;
                st.failed_side = None;
            }
            st.origin = Some(plan.generated);
            st.slot_key = plan.key.clone();
        }
        if let Some((side, exit, exit_ms)) = st.active {
            if exit_ms <= t {
                if exit == Exit::Sl {
                    st.failed_side = Some(side.to_string());
                }
                st.active = None;
            }
        }
        let too_old = carried_plan_expired(st.carried_from.as_deref(), st.origin, now);
        let (previous, candle) = (&data.m15[i - 1], &data.m15[i]);
        for scenario in st.scenarios.clone() {
            if st.triggered.contains(&scenario.id)
                || !trigger_crossed(&scenario, Some(previous), candle)
            {
                continue;
            }
            let Some(side) = side_of(&scenario) else {
                continue;
            };
            if too_old || failed_side_blocks(st.failed_side.as_deref(), side) {
                continue;
            }
            // Any open Daily/RSI50 position blocks: opposite or duplicate side.
            if ledger.open(t).next().is_some() {
                continue;
            }
            if scenario.macro_alignment.eq_ignore_ascii_case("COUNTER") {
                continue;
            }
            if ledger.blocks(
                t,
                side == SignalType::Buy,
                &Limits {
                    concurrent: cfg.max_concurrent_signals,
                    risk_per_trade: cfg.risk_percentage,
                },
            ) {
                continue;
            }
            // Same geometry as `daily_signal::build_signal`.
            let round2 = |v: f64| (v * 100.0).round() / 100.0;
            let entry = round2(candle.close);
            let dir = if side == SignalType::Buy { 1.0 } else { -1.0 };
            let (points, tp1_r, tp2_r) = self.levels;
            let (sl, tp1, tp2) = (
                round2(entry - dir * points),
                round2(entry + dir * points * tp1_r),
                round2(entry + dir * points * tp2_r),
            );
            let (trade, bot) = data.trade(
                i,
                Emit {
                    strategy: "daily_view",
                    side,
                    entry,
                    sl,
                    tp1,
                    tp2: Some(tp2),
                    invalidation: scenario
                        .invalidation_price()
                        .filter(|p| self.early_exit && dir * (entry - p) > 0.0),
                    cap_bars: None,
                    manage: Manage::Tracker,
                    next_open: false,
                    at_entry: false,
                    tag: format!("{}|{}", scenario.role.to_uppercase(), scenario.id),
                },
            );
            book(ledger, &trade, &bot);
            st.triggered.push(scenario.id.clone());
            st.active = Some((side.as_str(), bot.exit, bot.exit_ms));
            out.push(trade);
        }
    }
}

// ---------------------------------------------------------------------------
// RSI50 (live swing and shadow)
// ---------------------------------------------------------------------------

struct Rsi50 {
    store: Rsi50ShadowStore,
    st: Rsi50ShadowState,
    busy_until: i64,
    swing: bool,
    name: &'static str,
}

impl Rsi50 {
    fn new(name: &'static str) -> Self {
        let swing = name != "rsi50_shadow";
        // The state machine persists on every step. A NUL byte makes those
        // writes fail at once, so the replay never touches the disk.
        Self {
            store: Rsi50ShadowStore::from_paths("\0/state", "\0/journal"),
            st: Rsi50ShadowState::default(),
            busy_until: 0,
            swing,
            name,
        }
    }

    fn step(
        &mut self,
        data: &Data,
        cfg: &BotConfig,
        i: usize,
        ledger: &mut Ledger,
        out: &mut Vec<Trade>,
    ) {
        let now = data.now(i);
        let t = data.close_ms(i);
        if PersistentStore::is_market_closed_weekend(now) || t < self.busy_until {
            return;
        }
        let context = data.context(i);
        let bars = data.window(i);
        let mode = if self.swing {
            LevelsMode::SwingSr
        } else {
            LevelsMode::Rsi50
        };
        // The swing worker ticks every 30s on the same bar, so a setup armed
        // now is evaluated on this bar too. The shadow evaluates once per bar.
        let mut armed_now = false;
        if self.st.active.is_none() {
            let flow = data.macro_flow(t);
            arm_setup(
                &self.store,
                &mut self.st,
                context,
                bars,
                cfg,
                flow.as_ref(),
                now,
                "bt",
            );
            armed_now = true;
        }
        if self.st.active.is_some() && (self.swing || !armed_now) {
            let in_session = PersistentStore::is_within_split_session(now, true);
            evaluate_armed(
                &self.store,
                &mut self.st,
                context,
                bars,
                cfg,
                now,
                in_session,
                mode,
                "bt",
            );
        }
        let Some(setup) = self.st.active.clone().filter(|s| s.status == "TRIGGERED") else {
            return;
        };
        self.st.active = None;
        let (Some(side), Some(entry), Some(sl), Some(tp1), Some(tp2)) = (
            setup.side(),
            setup.entry,
            setup.stop_loss,
            setup.take_profit_1,
            setup.take_profit_2,
        ) else {
            return;
        };
        let buy = side == SignalType::Buy;
        if self.swing
            && ((cfg.rsi50_swing_require_htf_alignment
                && !crate::rsi50_swing::swing_htf_allows(context, side))
                || ledger.open(t).any(|b| b.buy != buy)
                || crate::signal_validation::validate_signal_levels(
                    side,
                    entry,
                    sl,
                    tp1,
                    tp2,
                    cfg.min_risk_reward,
                )
                .is_err()
                || ledger.blocks(
                    t,
                    buy,
                    &Limits {
                        concurrent: cfg.max_concurrent_signals,
                        risk_per_trade: cfg.risk_percentage,
                    },
                ))
        {
            return;
        }
        let (trade, bot) = data.trade(
            i,
            Emit {
                strategy: self.name,
                side,
                entry,
                sl,
                tp1,
                tp2: Some(tp2),
                invalidation: None,
                cap_bars: (!self.swing).then_some(crate::rsi50_shadow::MAX_TRADE_BARS),
                manage: if self.swing {
                    Manage::Hold
                } else {
                    Manage::Full
                },
                next_open: false,
                at_entry: false,
                tag: setup.zone_kind.unwrap_or_default(),
            },
        );
        if self.swing {
            book(ledger, &trade, &bot);
        }
        self.busy_until = bot.exit_ms;
        out.push(trade);
    }
}

// ---------------------------------------------------------------------------
// Pinbar scanner family
// ---------------------------------------------------------------------------

fn run_ftmo(data: &Data, variant: &str, name: &str) -> Vec<Trade> {
    let cfg = frozen_analyzer_config();
    let mut out = Vec::new();
    let mut ledger = Ledger::default();
    let mut last_day = String::new();
    for i in data.start..data.end {
        let bar_open = ms(data.m15[i].timestamp);
        let vn_day = (bar_open + Duration::hours(7))
            .format("%Y-%m-%d")
            .to_string();
        if vn_day == last_day || !PersistentStore::is_within_split_session(bar_open, true) {
            continue;
        }
        let Some(signal) = GoldMarketAnalyzer::analyze_market(data.window(i), &cfg) else {
            continue;
        };
        last_day = vn_day;
        let side = signal.signal_type;
        if !htf_allows_signal(side.as_str(), data.context(i), true, true).0 {
            continue;
        }
        let Some(lv) = build_levels(side.as_str(), signal.entry_price, signal.stop_loss, variant)
        else {
            continue;
        };
        let t = data.close_ms(i);
        // 10k account: 0.05 lot = $5 per point (0.05%), live cap_struct_15 0.01 lot.
        if ledger.blocks(
            t,
            side == SignalType::Buy,
            &Limits {
                concurrent: 1,
                risk_per_trade: lv.risk_points
                    * if variant == "cap_struct_15" {
                        0.01
                    } else {
                        0.05
                    },
            },
        ) {
            continue;
        }
        let (trade, bot) = data.trade(
            i,
            Emit {
                strategy: name,
                side,
                entry: lv.entry,
                sl: lv.stop_loss,
                tp1: lv.take_profit_1,
                tp2: Some(lv.take_profit_2),
                invalidation: None,
                cap_bars: None,
                manage: if variant == "cap_struct_15" {
                    Manage::Tracker
                } else {
                    Manage::KeepStop
                },
                next_open: false,
                at_entry: false,
                tag: format!("H4 {}", data.context(i).h4.bias),
            },
        );
        book(&mut ledger, &trade, &bot);
        out.push(trade);
    }
    out
}

fn run_scanner(data: &Data, name: &str, htf: bool, rsi_regime: bool) -> Vec<Trade> {
    let cfg = live_config();
    let limits = Limits {
        concurrent: cfg.max_concurrent_signals,
        risk_per_trade: cfg.risk_percentage,
    };
    let mut out = Vec::new();
    let mut ledger = Ledger::default();
    for i in data.start..data.end {
        let now = data.now(i);
        if !PersistentStore::is_within_split_session(now, true) {
            continue;
        }
        let window = data.window(i);
        let Some(signal) = GoldMarketAnalyzer::analyze_market_with_live_price(
            window,
            &cfg,
            Some(data.m15[i].close),
            now.timestamp_millis(),
        ) else {
            continue;
        };
        let side = signal.signal_type;
        let buy = side == SignalType::Buy;
        let context = data.context(i);
        if htf && !htf_allows_signal(side.as_str(), context, true, true).0 {
            continue;
        }
        if rsi_regime
            && !crate::worker::legacy_swing_rsi_regime_allows(side, window, cfg.rsi_period)
        {
            continue;
        }
        let t = data.close_ms(i);
        let flow = data.macro_flow(t);
        let counter = crate::macro_flow::align_signal_with_macro_flow(side.as_str(), flow.as_ref())
            .alignment
            .eq_ignore_ascii_case("COUNTER");
        let rsi_h1 = context.rsi_h1.as_ref().and_then(|r| r.value);
        if counter
            || (buy && rsi_h1.is_some_and(|v| v < cfg.min_rsi_h1_for_buy))
            || ledger.open(t).any(|b| b.buy != buy)
            || ledger.blocks(t, buy, &limits)
        {
            continue;
        }
        let (trade, bot) = data.trade(
            i,
            Emit {
                strategy: name,
                side,
                entry: signal.entry_price,
                sl: signal.stop_loss,
                tp1: signal.take_profit_1,
                tp2: Some(signal.take_profit_2),
                invalidation: None,
                cap_bars: None,
                manage: Manage::Tracker,
                next_open: false,
                at_entry: false,
                tag: format!("H4 {} / D1 {}", context.h4.bias, context.d1.bias),
            },
        );
        book(&mut ledger, &trade, &bot);
        out.push(trade);
    }
    out
}

// ---------------------------------------------------------------------------
// Scenario family
// ---------------------------------------------------------------------------

fn run_confirmed(data: &Data, name: &str, session_shadow: bool) -> Vec<Trade> {
    let cfg = live_config();
    let limits = Limits {
        concurrent: cfg.max_concurrent_signals,
        risk_per_trade: cfg.risk_percentage,
    };
    let mut out = Vec::new();
    let mut ledger = Ledger::default();
    let mut freezer = PlanFreezer::new();
    for i in data.start..data.end {
        let now = data.now(i);
        let t = data.close_ms(i);
        let candle = &data.m15[i];
        let owned;
        let response = if session_shadow {
            // Frozen Daily View levels, every session.
            let Some(plan) = freezer.at(data, &cfg, i) else {
                continue;
            };
            if PersistentStore::is_market_closed_weekend(now) {
                continue;
            }
            &plan.response
        } else {
            if !PersistentStore::is_within_split_session(now, true) {
                continue;
            }
            // Levels are rebuilt from the bars before the confirming one.
            let window = &data.window(i)[..WINDOW - 1];
            let flow = data.macro_flow(t);
            owned = build_scenarios(
                window,
                &cfg,
                window.last().map(|c| c.close),
                Some(data.context(i)),
                flow.as_ref(),
                "EXNESS",
                "EXNESS_TICK",
                t,
            );
            &owned
        };
        let Some(scenario) = best_confirmed_scenario(response, candle) else {
            continue;
        };
        let rsi = rsi_snapshot(
            data.window(i),
            cfg.rsi_period,
            cfg.rsi_overbought,
            cfg.rsi_oversold,
            cfg.rsi_divergence_lookback,
            cfg.rsi_pivot_k,
        );
        let gates = confirmed_signal_with_gates(
            scenario,
            &cfg,
            data.window(i),
            Some(candle.close),
            rsi.value,
            now,
        );
        let Some(signal) = gates.signal else { continue };
        let side = signal.signal_type;
        let buy = side == SignalType::Buy;
        if !session_shadow {
            let rsi_h1 = data.context(i).rsi_h1.as_ref().and_then(|r| r.value);
            if (buy && rsi_h1.is_some_and(|v| v < cfg.min_rsi_h1_for_buy))
                || ledger.blocks(t, buy, &limits)
            {
                continue;
            }
        }
        // The journal records every confirmed bar; follow one at a time.
        if ledger.open(t).next().is_some() {
            continue;
        }
        let (trade, bot) = data.trade(
            i,
            Emit {
                strategy: name,
                side,
                entry: signal.entry_price,
                sl: signal.stop_loss,
                tp1: signal.take_profit_1,
                tp2: Some(signal.take_profit_2),
                invalidation: None,
                cap_bars: session_shadow.then_some(TRIGGER_OUTCOME_MAX_BARS as i64),
                manage: if session_shadow {
                    Manage::Full
                } else {
                    Manage::Tracker
                },
                next_open: false,
                at_entry: false,
                tag: format!("{}|{}", scenario.role.to_uppercase(), scenario.id),
            },
        );
        book(&mut ledger, &trade, &bot);
        out.push(trade);
    }
    out
}

fn run_retest(data: &Data) -> Vec<Trade> {
    let cfg = live_config();
    let mut out = Vec::new();
    let mut freezer = PlanFreezer::new();
    let mut watch: Option<RetestWatch> = None;
    let mut busy_until = 0;
    for i in data.start..data.end {
        let now = data.now(i);
        let t = data.close_ms(i);
        let candle = &data.m15[i];
        let plan = freezer.at(data, &cfg, i);
        if PersistentStore::is_market_closed_weekend(now) || t < busy_until {
            continue;
        }
        if let Some(active) = watch.clone() {
            if active.is_expired(candle.timestamp) || active.is_invalidated(candle) {
                watch = None;
                continue;
            }
            let Some(levels) = active.retest_levels(candle) else {
                continue;
            };
            watch = None;
            let Some(side) = side_of(&active.scenario) else {
                continue;
            };
            if RetestTrade::from_watch(&active, side.as_str().to_string(), levels, candle.timestamp)
                .is_none()
            {
                continue;
            }
            // The journal assumes a fill at the broken level; the message only
            // exists after the close, so the headline fills at the close.
            let (trade, bot) = data.trade(
                i,
                Emit {
                    strategy: "retest_shadow",
                    side,
                    entry: levels.entry,
                    sl: levels.stop_loss,
                    tp1: levels.take_profit_1,
                    tp2: Some(levels.take_profit_2),
                    invalidation: None,
                    cap_bars: Some(96),
                    manage: Manage::Full,
                    next_open: false,
                    at_entry: false,
                    tag: active.scenario.id.clone(),
                },
            );
            busy_until = bot.exit_ms;
            out.push(trade);
            continue;
        }
        let Some(primary) = plan.and_then(|p| {
            p.response
                .scenarios
                .iter()
                .find(|s| s.role.eq_ignore_ascii_case("PRIMARY"))
        }) else {
            continue;
        };
        let Some(side) = side_of(primary) else {
            continue;
        };
        let context = data.context(i);
        let rsi_h1 = context.rsi_h1.as_ref().and_then(|r| r.value);
        if !primary.valid
            || primary.confidence < 60
            || primary.macro_alignment.eq_ignore_ascii_case("COUNTER")
            || !htf_allows_signal(side.as_str(), context, true, true).0
            || (side == SignalType::Buy && rsi_h1.is_some_and(|v| v < 30.0))
            || !scenario_triggered(primary, candle)
        {
            continue;
        }
        let (Some(level), Some(stop)) =
            (primary.entry.or(primary.trigger_price), primary.stop_loss)
        else {
            continue;
        };
        watch = Some(RetestWatch {
            setup_id: String::new(),
            scenario: primary.clone(),
            broken_level: level,
            original_stop_loss: stop,
            trigger_candle_timestamp: candle.timestamp,
            created_at: now,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Top-Down PA V2.2
// ---------------------------------------------------------------------------

fn run_topdown(data: &Data) -> Vec<Trade> {
    let cfg = crate::topdown_pa_worker::build_topdown_config(
        &crate::risk_guardrails::ftmo_ledger_config(&live_config()),
    );
    let mut out: Vec<Trade> = Vec::new();
    let mut ledger = Ledger::default();
    let mut state = VpState::default();
    for i in data.start..data.end {
        let t = data.close_ms(i);
        let now = ms(t);
        let today = day(t);
        let last_of = |buy: bool| {
            ledger
                .rows
                .iter()
                .rev()
                .find(|b| b.buy == buy)
                .map(|b| b.created - M15_MS)
        };
        let guard = TopDownGuardrailInput {
            signals_today: ledger
                .rows
                .iter()
                .rev()
                .take(10)
                .filter(|b| day(b.created) == today)
                .count(),
            live_open_signals: ledger.open(t).count(),
            daily_realized_r: ledger
                .rows
                .iter()
                .rev()
                .take(10)
                .filter(|b| b.exit_ms <= t && day(b.exit_ms) == today)
                .map(|b| b.r)
                .sum(),
            last_buy_signal_ts: last_of(true),
            last_sell_signal_ts: last_of(false),
            session_allowed: PersistentStore::is_within_split_session(now, true),
            spread: Some(data.m5[data.m5_from(t).min(data.m5.len() - 1)].spread),
            ..TopDownGuardrailInput::default()
        };
        let lo = (i + 1).saturating_sub(2600);
        let ev = evaluate_v2_bar_stateful(
            &VpInput {
                h4: closed_tail(&data.h4, H4_MS, t, 500),
                h1: closed_tail(&data.h1, H1_MS, t, 500),
                m15: &data.m15[lo..=i],
                ltf_bar_ts: data.m15[i].timestamp,
                guardrails: &guard,
                config: &cfg,
            },
            &mut state,
            "",
        );
        for rec in ev.records {
            if rec.decision != "TRIGGERED" || rec.playbook.as_str() != "BREAKOUT_VA" {
                continue;
            }
            let Some(setup) = rec.setup else { continue };
            if ledger.open(t).next().is_some() {
                continue;
            }
            let side = if setup.side.as_str() == "BUY" {
                SignalType::Buy
            } else {
                SignalType::Sell
            };
            let (trade, bot) = data.trade(
                i,
                Emit {
                    strategy: "topdown_v22",
                    side,
                    entry: setup.entry,
                    sl: setup.stop_loss,
                    tp1: setup.take_profit_1,
                    tp2: None,
                    invalidation: None,
                    cap_bars: None,
                    manage: Manage::Full,
                    next_open: true,
                    at_entry: false,
                    tag: rec.trend.trend.clone(),
                },
            );
            book(&mut ledger, &trade, &bot);
            out.push(trade);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// ICT V2-S (port of `ict_shadow::evaluate`, which is bound to AppState)
// ---------------------------------------------------------------------------

struct IctArm {
    detected: i64,
    expires: i64,
    extreme: f64,
    zone: Option<(f64, f64)>,
}

fn run_ict(data: &Data) -> Vec<Trade> {
    let mut out = Vec::new();
    let mut arm: Option<IctArm> = None;
    let mut busy_until = 0;
    let round2 = |v: f64| (v * 100.0).round() / 100.0;
    for i in data.start..data.end {
        let now = data.now(i);
        let t = data.close_ms(i);
        if PersistentStore::is_market_closed_weekend(now) || t < busy_until {
            continue;
        }
        let bars = data.window(i);
        let last = bars.len() - 1;
        let bar = &bars[last];
        let atr = ict::atr14(bars);
        if atr <= 0.0 {
            continue;
        }
        let d1 = closed_tail(&data.d1, D1_MS, t, WINDOW);
        let zone_now = ict::killzone(now);
        if let Some(mut setup) = arm.take() {
            let Some((_, session_start)) = zone_now else {
                continue;
            };
            if bar.timestamp > setup.expires {
                continue;
            }
            if let Some((low, high)) = setup.zone {
                let mid = (low + high) / 2.0;
                if bar.high >= low
                    && bar.close >= low - atr * 0.25
                    && bar.close <= high
                    && bar.close < mid
                    && bar.close < bar.open
                    && bar.close < setup.extreme
                {
                    let sl = setup.extreme + atr * ict::SL_BUFFER_ATR;
                    let risk = sl - bar.close;
                    if (atr * ict::MIN_RISK_ATR..=atr * ict::MAX_RISK_ATR).contains(&risk) {
                        let mut pools = ict::swing_lows(bars, last);
                        pools.extend(ict::previous_day_low(d1, now));
                        pools.extend(ict::session_low(bars, session_start, last));
                        let (trade, bot) = data.trade(
                            i,
                            Emit {
                                strategy: "ict_v2s",
                                side: SignalType::Sell,
                                entry: round2(bar.close),
                                sl: round2(sl),
                                tp1: round2(bar.close - risk),
                                tp2: Some(round2(ict::opposite_target(bar.close, risk, &pools))),
                                invalidation: None,
                                cap_bars: Some(ict::MAX_TRADE_BARS),
                                manage: Manage::HalfBe,
                                next_open: false,
                                at_entry: false,
                                tag: "SELL sweep".to_string(),
                            },
                        );
                        busy_until = bot.exit_ms;
                        out.push(trade);
                        continue;
                    }
                }
                arm = Some(setup);
            } else if (bar.timestamp - setup.detected).div_euclid(M15_MS)
                <= ict::DISPLACEMENT_MAX_BARS
            {
                let sweep = bars.iter().position(|b| b.timestamp == setup.detected);
                if (bar.close - bar.open).abs() >= atr * ict::DISPLACEMENT_BODY_ATR
                    && bar.close < setup.extreme
                {
                    if let Some((low, high)) =
                        sweep.and_then(|s| ict::entry_zone(bars, s, last, atr))
                    {
                        setup.zone = Some((round2(low), round2(high)));
                        setup.expires = bar.timestamp + ict::MAX_ARM_BARS * M15_MS;
                    }
                }
                arm = Some(setup);
            }
            continue;
        }
        let context = data.context(i);
        let Some((_, session_start)) = zone_now else {
            continue;
        };
        if context.d1.bias != "BEARISH" || context.h4.bias != "BEARISH" {
            continue;
        }
        let mut pools = ict::swing_highs(bars, last);
        pools.extend(ict::previous_day_high(d1, now));
        pools.extend(ict::session_high(bars, session_start, last));
        let level = pools
            .into_iter()
            .filter(|l| {
                *l >= bar.close + atr * ict::MIN_POOL_DISTANCE_ATR
                    && *l <= bar.close + atr * ict::MAX_POOL_DISTANCE_ATR
            })
            .reduce(f64::min);
        let Some(level) = level else { continue };
        if bar.high <= level + atr * ict::SWEEP_BUFFER_ATR || bar.close >= level {
            continue;
        }
        arm = Some(IctArm {
            detected: bar.timestamp,
            expires: bar.timestamp + ict::DISPLACEMENT_MAX_BARS * M15_MS,
            extreme: round2(bar.high),
            zone: None,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

pub fn run(data: &Data, strategy: &str) -> Result<Vec<Trade>, String> {
    let cfg = live_config();
    let mut out = Vec::new();
    let mut ledger = Ledger::default();
    match strategy {
        // `daily_view@20:2:3` replays other levels: stop points, TP1 R, TP2 R.
        // `daily_view@20:2:3:exit` adds the old early exit on invalidation.
        name if name == "daily_view" || name.starts_with("daily_view@") => {
            let mut s = DailyView::new();
            if let Some(levels) = name.strip_prefix("daily_view@") {
                s.early_exit = levels.ends_with(":exit");
                let v: Vec<f64> = levels.split(':').filter_map(|x| x.parse().ok()).collect();
                let [points, tp1_r, tp2_r] = v[..] else {
                    return Err(format!("bad levels in {name}"));
                };
                s.levels = (points, tp1_r, tp2_r);
            }
            for i in data.start..data.end {
                s.step(data, &cfg, i, &mut ledger, &mut out);
            }
        }
        "rsi50_swing" | "rsi50_swing_loose" | "rsi50_shadow" => {
            // `_loose`: without the strict H4/H1 gate, as in the README backtest.
            let (name, strict) = match strategy {
                "rsi50_swing" => ("rsi50_swing", true),
                "rsi50_swing_loose" => ("rsi50_swing_loose", false),
                _ => ("rsi50_shadow", true),
            };
            let cfg = BotConfig {
                rsi50_swing_require_htf_alignment: strict,
                ..live_config()
            };
            let mut s = Rsi50::new(name);
            for i in data.start..data.end {
                s.step(data, &cfg, i, &mut ledger, &mut out);
            }
        }
        // What the bot runs today: both live streams on one shared ledger.
        "live_combo" => {
            let mut daily = DailyView::new();
            let mut swing = Rsi50::new("rsi50_swing");
            for i in data.start..data.end {
                daily.step(data, &cfg, i, &mut ledger, &mut out);
                swing.step(data, &cfg, i, &mut ledger, &mut out);
            }
        }
        "swing_ftmo_filter" => out = run_ftmo(data, "filter_struct_15_20", strategy),
        "swing_ftmo_cap" => out = run_ftmo(data, "cap_struct_15", strategy),
        "swing_ftmo_fixed" => out = run_ftmo(data, "fixed_sl_15", strategy),
        "topdown_v22" => out = run_topdown(data),
        "legacy_scanner" => out = run_scanner(data, strategy, false, false),
        "legacy_htf_h4_d1" => out = run_scanner(data, strategy, true, false),
        "legacy_htf_rsi50" => out = run_scanner(data, strategy, true, true),
        "scenario_auto" => out = run_confirmed(data, strategy, false),
        "session_shadow" => out = run_confirmed(data, strategy, true),
        "retest_shadow" => out = run_retest(data),
        "ict_v2s" => out = run_ict(data),
        other => return Err(format!("unknown strategy {other}")),
    }
    Ok(out)
}

/// Frozen Daily View plan per slot, to compare with the plans the live bot saved.
pub fn plans(data: &Data) -> Vec<serde_json::Value> {
    let cfg = live_config();
    let mut freezer = PlanFreezer::new();
    let mut out: Vec<serde_json::Value> = Vec::new();
    let mut last = String::new();
    for i in data.start..data.end {
        let Some(plan) = freezer.at(data, &cfg, i).filter(|p| p.key != last) else {
            continue;
        };
        last = plan.key.clone();
        out.push(
            serde_json::json!({"slot": plan.key, "scenarios": plan.response.scenarios,
            "h4_atr": plan.response.market.as_ref().map(|m| m.h4_atr)}),
        );
    }
    out
}

#[derive(Deserialize)]
pub struct ExternalSignal {
    /// Fill time (open of the entry bar).
    pub opened_at: i64,
    pub buy: bool,
    pub entry: f64,
    pub sl: f64,
    pub tp: f64,
}

/// Re-simulate signals produced by another harness (Top-Down V1) with this
/// engine, so every strategy shares the same fills and outcome rules.
pub fn run_external(data: &Data, name: &str, signals: &[ExternalSignal]) -> Vec<Trade> {
    let mut out = Vec::new();
    let mut busy_until = 0;
    for s in signals {
        let i = data
            .m15
            .partition_point(|c| c.timestamp + M15_MS <= s.opened_at);
        if i == 0 || i - 1 < data.start || i > data.end || s.opened_at < busy_until {
            continue;
        }
        let (trade, bot) = data.trade(
            i - 1,
            Emit {
                strategy: name,
                side: if s.buy {
                    SignalType::Buy
                } else {
                    SignalType::Sell
                },
                entry: s.entry,
                sl: s.sl,
                tp1: s.tp,
                tp2: None,
                invalidation: None,
                cap_bars: None,
                manage: Manage::Full,
                next_open: true,
                at_entry: false,
                tag: String::new(),
            },
        );
        busy_until = bot.exit_ms;
        out.push(trade);
    }
    out
}

/// Total net R of `reps` placebo runs: every trade keeps its side, stop,
/// targets and time of day, but moves to a random day 1-20 days later. Moving
/// it earlier would leak the trend that produced the signal into the baseline.
pub fn placebo(data: &Data, trades: &[Trade], reps: usize, slippage: f64, seed: u64) -> Vec<f64> {
    let mut state = seed | 1;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let live: Vec<&Trade> = trades.iter().filter(|t| !t.missed).collect();
    let last = data.m5.last().map(|b| b.t).unwrap_or(0);
    (0..reps)
        .map(|_| {
            let mut total = 0.0;
            for trade in &live {
                for _ in 0..50 {
                    let shift = (next() % 20) as i64 + 1;
                    let t = trade.time + shift * D1_MS;
                    let from = data.m5_from(t);
                    if t >= last || data.m5[from].t != t {
                        continue;
                    }
                    let fill = data.m5[from].o;
                    let delta = fill - trade.fill;
                    let p = &trade.plan;
                    let plan = Plan {
                        sl: p.sl + delta,
                        tp1: p.tp1 + delta,
                        tp2: p.tp2.map(|v| v + delta),
                        runner_stop: p.runner_stop + delta,
                        invalidation: p.invalidation.map(|v| v + delta),
                        ..*p
                    };
                    let sim = simulate(&data.m5, from, &plan);
                    total += r_with_partial(&plan, fill, &sim, trade.part)
                        - (data.m5[from].spread + slippage) / trade.risk;
                    break;
                }
            }
            total
        })
        .collect()
}

#[derive(Debug, Serialize)]
pub struct DivergenceRow {
    pub tf: &'static str,
    pub kind: String,
    pub time: i64,
    pub buy: bool,
    /// Signed move in the alert's direction, in H4 ATR units.
    pub fwd_4h: f64,
    pub fwd_24h: f64,
    /// Average move of the same window for every bar of that week (drift).
    pub atr: f64,
}

/// Forward move after each RSI divergence alert (60-minute cooldown).
pub fn divergence_study(data: &Data) -> Vec<DivergenceRow> {
    let cfg = live_config();
    let mut out = Vec::new();
    let mut last_sent: HashMap<(&str, String), i64> = HashMap::new();
    for i in data.start..data.end.saturating_sub(96) {
        let t = data.close_ms(i);
        if PersistentStore::is_market_closed_weekend(data.now(i)) {
            continue;
        }
        let context = data.context(i);
        let m15 = rsi_snapshot(
            data.window(i),
            cfg.rsi_period,
            cfg.rsi_overbought,
            cfg.rsi_oversold,
            cfg.rsi_divergence_lookback,
            cfg.rsi_pivot_k,
        )
        .divergence;
        let mut seen = vec![("M15", m15)];
        if t % H1_MS == 0 {
            seen.extend(context.rsi_h1.as_ref().map(|r| ("H1", r.divergence)));
        }
        if t % H4_MS == 0 {
            seen.extend(context.rsi_h4.as_ref().map(|r| ("H4", r.divergence)));
        }
        for (tf, kind) in seen {
            let buy = match kind {
                RsiDivergence::None => continue,
                RsiDivergence::Bullish | RsiDivergence::HiddenBullish => true,
                _ => false,
            };
            let label = crate::rsi::divergence_label(kind);
            let key = (tf, label.clone());
            if last_sent.get(&key).is_some_and(|at| t - at < H1_MS) {
                continue;
            }
            last_sent.insert(key, t);
            let price = data.m15[i].close;
            let dir = if buy { 1.0 } else { -1.0 };
            let atr = context.h4.atr14.max(1e-9);
            let ahead = |h: i64| {
                let k = data
                    .m15
                    .partition_point(|c| c.timestamp + M15_MS <= t + h * H1_MS);
                dir * (data.m15[k.saturating_sub(1)].close - price) / atr
            };
            out.push(DivergenceRow {
                tf,
                kind: label,
                time: t,
                buy,
                fwd_4h: ahead(4),
                fwd_24h: ahead(24),
                atr,
            });
        }
    }
    out
}

/// Average unsigned drift of price over the same horizons, for the baseline.
pub fn drift(data: &Data) -> (f64, f64) {
    let (mut a, mut b, mut n) = (0.0, 0.0, 0.0);
    for i in (data.start..data.end.saturating_sub(96)).step_by(4) {
        let t = data.close_ms(i);
        let atr = data.context(i).h4.atr14.max(1e-9);
        let price = data.m15[i].close;
        let ahead = |h: i64| {
            let k = data
                .m15
                .partition_point(|c| c.timestamp + M15_MS <= t + h * H1_MS);
            (data.m15[k.saturating_sub(1)].close - price) / atr
        };
        a += ahead(4);
        b += ahead(24);
        n += 1.0;
    }
    (a / n, b / n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(n: i64, o: f64, h: f64, l: f64, c: f64) -> Bar5 {
        Bar5 {
            t: n * M5_MS,
            o,
            h,
            l,
            c,
            spread: 0.2,
        }
    }
    fn plan() -> Plan {
        Plan {
            buy: true,
            sl: 90.0,
            tp1: 110.0,
            tp2: Some(120.0),
            runner_stop: 101.0,
            stop_moves_at_m15: false,
            invalidation: None,
            cap_bars: None,
        }
    }

    #[test]
    fn stop_wins_when_one_bar_touches_both() {
        let sim = simulate(&[bar(0, 100.0, 111.0, 89.0, 100.0)], 0, &plan());
        assert_eq!(sim.exit, Exit::Sl);
        assert_eq!(r_with_partial(&plan(), 100.0, &sim, 0.5), -1.0);
    }

    #[test]
    fn gap_through_the_stop_fills_at_the_open() {
        let sim = simulate(&[bar(0, 85.0, 86.0, 80.0, 84.0)], 0, &plan());
        assert_eq!((sim.exit, sim.exit_price), (Exit::Sl, 85.0));
        assert!((r_with_partial(&plan(), 100.0, &sim, 0.5) + 1.5).abs() < 1e-9);
    }

    #[test]
    fn half_at_tp1_then_runner_stop_and_tp2() {
        let tp1 = bar(0, 102.0, 111.0, 101.5, 109.0);
        let back = simulate(&[tp1, bar(1, 109.0, 109.0, 100.0, 100.5)], 0, &plan());
        assert_eq!(back.exit, Exit::RunnerStop);
        assert!((r_with_partial(&plan(), 100.0, &back, 0.5) - 0.55).abs() < 1e-9);
        assert_eq!(r_with_partial(&plan(), 100.0, &back, 1.0), 1.0);
        let on = simulate(&[tp1, bar(1, 109.0, 121.0, 108.0, 120.0)], 0, &plan());
        assert_eq!(on.exit, Exit::Tp2);
        assert_eq!(r_with_partial(&plan(), 100.0, &on, 0.5), 1.5);
    }

    #[test]
    fn sell_side_mirrors_and_invalidation_waits_for_the_m15_close() {
        let sell = Plan {
            buy: false,
            sl: 110.0,
            tp1: 90.0,
            tp2: Some(80.0),
            runner_stop: 99.0,
            stop_moves_at_m15: false,
            invalidation: Some(103.0),
            cap_bars: None,
        };
        let bars = [
            bar(0, 100.0, 105.0, 99.0, 104.0),
            bar(1, 104.0, 105.0, 103.0, 104.0),
            bar(2, 104.0, 106.0, 103.0, 105.0),
        ];
        let sim = simulate(&bars, 0, &sell);
        assert_eq!((sim.exit, sim.exit_price), (Exit::Invalidated, 105.0));
        assert_eq!(sim.exit_ms, 3 * M5_MS);
        assert!((r_with_partial(&sell, 100.0, &sim, 0.5) + 0.5).abs() < 1e-9);
    }

    #[test]
    fn stop_moves_to_tp1_only_when_the_bot_reports_it() {
        let trail = Plan {
            runner_stop: 110.0,
            stop_moves_at_m15: true,
            ..plan()
        };
        // TP1 in the first M5 bar, back below it before the M15 close: the stop
        // is still the original one, then the next open is already below TP1.
        let back = [
            bar(0, 102.0, 111.0, 101.5, 109.0),
            bar(1, 109.0, 109.0, 100.0, 104.0),
            bar(2, 104.0, 106.0, 103.0, 105.0),
            bar(3, 105.0, 107.0, 104.0, 106.0),
        ];
        let sim = simulate(&back, 0, &trail);
        assert_eq!((sim.exit, sim.exit_price), (Exit::RunnerStop, 105.0));
        assert_eq!(sim.exit_ms, 4 * M5_MS);
        assert!((r_with_partial(&trail, 100.0, &sim, 0.0) - 0.5).abs() < 1e-9);
        // A crash through the original stop in the same M15 bar is a full loss.
        let crash = [back[0], bar(1, 109.0, 109.0, 89.0, 95.0)];
        assert_eq!(simulate(&crash, 0, &trail).exit, Exit::Sl);
        // Above TP1 at the M15 close: stopped later exactly at TP1.
        let held = [
            bar(0, 102.0, 111.0, 101.5, 110.5),
            bar(1, 110.5, 113.0, 110.2, 112.0),
            bar(2, 112.0, 114.0, 111.0, 113.0),
            bar(3, 113.0, 113.0, 109.0, 109.5),
        ];
        let sim = simulate(&held, 0, &trail);
        assert_eq!((sim.exit, sim.exit_price), (Exit::RunnerStop, 110.0));
    }

    #[test]
    fn rsi50_runner_keeps_the_original_stop_and_books_the_actual_fill() {
        // Signal at 100, TP1 110 touched, then a gap below the stop at 90.
        let ohlc = [
            (100.0, 101.0, 99.0, 100.0),
            (100.0, 111.0, 99.0, 109.0),
            (84.0, 85.0, 83.0, 84.0),
        ];
        let data = Data {
            m5: (0..9)
                .map(|n| {
                    let (o, h, l, c) = ohlc[n as usize / 3];
                    bar(n, o, h, l, c)
                })
                .collect(),
            m15: ohlc
                .iter()
                .enumerate()
                .map(|(n, &(open, high, low, close))| Candle {
                    timestamp: n as i64 * M15_MS,
                    open,
                    high,
                    low,
                    close,
                    volume: 1.0,
                    taker_buy_volume: 0.0,
                    timeframe: Timeframe::M15,
                })
                .collect(),
            h1: vec![],
            h4: vec![],
            d1: vec![],
            contexts: HashMap::new(),
            macro_history: None,
            start: 0,
            end: 3,
        };
        let run = |manage| {
            data.trade(
                0,
                Emit {
                    strategy: "test",
                    side: SignalType::Buy,
                    entry: 100.0,
                    sl: 90.0,
                    tp1: 110.0,
                    tp2: Some(120.0),
                    invalidation: None,
                    cap_bars: None,
                    manage,
                    next_open: false,
                    at_entry: false,
                    tag: String::new(),
                },
            )
        };
        let (rsi50, books) = run(Manage::Hold);
        assert_eq!(
            (rsi50.r, rsi50.r_booked, books.exit),
            (-1.6, -1.6, Exit::Sl)
        );
        // The FTMO shadow still settles TP1.
        let (_, books) = run(Manage::KeepStop);
        assert_eq!((books.r, books.exit), (1.0, Exit::RunnerStop));
    }

    #[test]
    fn ledger_blocks_by_open_loss_and_cooldown() {
        let limits = Limits {
            concurrent: 1,
            risk_per_trade: 0.9,
        };
        let t0 = 1_700_000_000_000;
        let row = |created: i64, exit_ms: i64, r: f64| Booked {
            created,
            buy: true,
            exit: Exit::Sl,
            exit_ms,
            r,
        };
        let mut ledger = Ledger::default();
        ledger.rows.push(row(t0, t0 + H1_MS, -1.0));
        assert!(ledger.blocks(t0 + M15_MS, false, &limits), "still open");
        assert!(
            !ledger.blocks(t0 + H1_MS, false, &limits),
            "closed, other side"
        );
        ledger.rows.push(row(t0 + H1_MS, t0 + H1_MS + M15_MS, -1.0));
        assert!(
            ledger.blocks(t0 + 2 * H1_MS, false, &limits),
            "daily loss -2R"
        );
    }
}
