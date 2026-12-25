//! ICT intraday-swing forward shadow — V2-S research only.
//!
//! Pre-registered variant (2026-12-01):
//! - SELL only.
//! - Strict D1 BEARISH + H4 BEARISH.
//! - London 08:00–11:00 or NY 09:30–12:00 local killzone.
//! - M15 liquidity sweep → displacement → FVG/OB retest → M15 close entry.
//! - SL beyond sweep + 0.25 ATR; TP1 1R (50%, BE+1); TP2 opposite liquidity.
//!
//! This module never inserts a Signal, sends Telegram, consumes quota, calls AI
//! or sizes a position. It writes `data/ict_shadow.jsonl` and is exposed
//! read-only at `/api/ict-shadow`.

use crate::api::AppState;
use crate::daily_plan::candles_include_last_closed_m15;
use crate::models::Candle;
use crate::rsi50_shadow::m15_candles;
use crate::storage::PersistentStore;
use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use chrono_tz::{America::New_York, Europe::London};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration as StdDuration;
use tracing::{info, warn};

pub const ICT_SHADOW_INTERVAL_SECS: u64 = 30;
const SCHEMA: u32 = 1;
const M15_MS: i64 = 15 * 60 * 1000;
pub(crate) const MAX_ARM_BARS: i64 = 12;
pub(crate) const MAX_TRADE_BARS: i64 = 96;
pub(crate) const SWEEP_BUFFER_ATR: f64 = 0.05;
pub(crate) const MIN_POOL_DISTANCE_ATR: f64 = 0.25;
pub(crate) const MAX_POOL_DISTANCE_ATR: f64 = 2.0;
pub(crate) const DISPLACEMENT_BODY_ATR: f64 = 0.60;
pub(crate) const DISPLACEMENT_MAX_BARS: i64 = 3;
pub(crate) const SL_BUFFER_ATR: f64 = 0.25;
pub(crate) const MIN_RISK_ATR: f64 = 0.20;
pub(crate) const MAX_RISK_ATR: f64 = 1.50;

const STATUS_ARMED: &str = "ARMED";
const STATUS_TRIGGERED: &str = "TRIGGERED";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IctSetup {
    pub id: String,
    pub direction: String,
    pub status: String,
    pub detected_at: DateTime<Utc>,
    pub detected_candle: i64,
    pub expires_candle: i64,
    pub sweep_level: f64,
    pub sweep_extreme: f64,
    pub entry_zone_low: Option<f64>,
    pub entry_zone_high: Option<f64>,
    pub entry: Option<f64>,
    pub stop_loss: Option<f64>,
    pub take_profit_1: Option<f64>,
    pub take_profit_2: Option<f64>,
    pub risk: Option<f64>,
    pub trigger_candle: Option<i64>,
    pub trigger_at: Option<DateTime<Utc>>,
    pub tp1_hit: bool,
    pub outcome: Option<String>,
    pub outcome_at: Option<DateTime<Utc>>,
    pub r_multiple: Option<f64>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IctShadowState {
    #[serde(default)]
    pub active: Option<IctSetup>,
    #[serde(default)]
    pub last_eval_candle: Option<i64>,
    #[serde(default)]
    pub last_skip_reason: Option<String>,
    #[serde(default)]
    pub last_skip_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IctShadowEvent {
    pub schema: u32,
    pub event: String,
    pub setup_id: String,
    pub side: String,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub detected_candle: Option<i64>,
    #[serde(default)]
    pub entry: Option<f64>,
    #[serde(default)]
    pub stop_loss: Option<f64>,
    #[serde(default)]
    pub take_profit_1: Option<f64>,
    #[serde(default)]
    pub take_profit_2: Option<f64>,
    #[serde(default)]
    pub risk: Option<f64>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub r_multiple: Option<f64>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct IctShadowStore {
    state_path: PathBuf,
    journal_path: PathBuf,
}

impl IctShadowStore {
    pub fn from_env() -> Self {
        Self::from_paths(
            std::env::var("ICT_SHADOW_STATE_PATH")
                .unwrap_or_else(|_| "data/ict_shadow_state.json".to_string()),
            std::env::var("ICT_SHADOW_JOURNAL_PATH")
                .unwrap_or_else(|_| "data/ict_shadow.jsonl".to_string()),
        )
    }

    pub fn from_paths(state_path: impl Into<PathBuf>, journal_path: impl Into<PathBuf>) -> Self {
        Self {
            state_path: state_path.into(),
            journal_path: journal_path.into(),
        }
    }

    pub fn load_state(&self) -> IctShadowState {
        fs::read_to_string(&self.state_path)
            .ok()
            .and_then(|content| serde_json::from_str(&content).ok())
            .unwrap_or_default()
    }

    pub fn save_state(&self, state: &IctShadowState) -> Result<(), String> {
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

    pub fn append(&self, event: &IctShadowEvent) -> Result<(), String> {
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

    pub fn load_events(&self) -> Vec<IctShadowEvent> {
        fs::read_to_string(&self.journal_path)
            .ok()
            .map(|content| {
                content
                    .lines()
                    .filter_map(|line| serde_json::from_str::<IctShadowEvent>(line).ok())
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

pub(crate) fn atr14(bars: &[Candle]) -> f64 {
    if bars.is_empty() {
        return 0.0;
    }
    let start = bars.len().saturating_sub(14);
    let mut sum = 0.0;
    let mut count = 0usize;
    for index in start..bars.len() {
        let previous_close = if index > 0 {
            bars[index - 1].close
        } else {
            bars[index].close
        };
        let candle = &bars[index];
        let tr = (candle.high - candle.low)
            .max((candle.high - previous_close).abs())
            .max((candle.low - previous_close).abs());
        if tr.is_finite() {
            sum += tr;
            count += 1;
        }
    }
    if count == 0 {
        0.0
    } else {
        sum / count as f64
    }
}

pub(crate) fn swing_highs(bars: &[Candle], end_idx: usize) -> Vec<f64> {
    let mut out = Vec::new();
    let start = end_idx.saturating_sub(50).max(2);
    let end = end_idx.saturating_sub(2);
    for index in start..end {
        let c = &bars[index];
        if c.high > bars[index - 1].high
            && c.high > bars[index - 2].high
            && c.high >= bars[index + 1].high
            && c.high >= bars[index + 2].high
        {
            out.push(c.high);
        }
    }
    out
}

pub(crate) fn swing_lows(bars: &[Candle], end_idx: usize) -> Vec<f64> {
    let mut out = Vec::new();
    let start = end_idx.saturating_sub(50).max(2);
    let end = end_idx.saturating_sub(2);
    for index in start..end {
        let c = &bars[index];
        if c.low < bars[index - 1].low
            && c.low < bars[index - 2].low
            && c.low <= bars[index + 1].low
            && c.low <= bars[index + 2].low
        {
            out.push(c.low);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Killzone {
    London,
    NewYork,
}

pub(crate) fn killzone(now: DateTime<Utc>) -> Option<(Killzone, DateTime<Utc>)> {
    let london = now.with_timezone(&London);
    if !matches!(
        london.weekday(),
        chrono::Weekday::Sat | chrono::Weekday::Sun
    ) && (8..11).contains(&london.hour())
    {
        let start = London
            .with_ymd_and_hms(london.year(), london.month(), london.day(), 8, 0, 0)
            .single()?
            .with_timezone(&Utc);
        return Some((Killzone::London, start));
    }
    let ny = now.with_timezone(&New_York);
    let minutes = ny.hour() as i64 * 60 + ny.minute() as i64;
    if !matches!(ny.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun)
        && (9 * 60 + 30..12 * 60).contains(&minutes)
    {
        let start = New_York
            .with_ymd_and_hms(ny.year(), ny.month(), ny.day(), 9, 30, 0)
            .single()?
            .with_timezone(&Utc);
        return Some((Killzone::NewYork, start));
    }
    None
}

pub(crate) fn session_high(
    bars: &[Candle],
    start: DateTime<Utc>,
    latest_idx: usize,
) -> Option<f64> {
    let start_ms = start.timestamp_millis();
    let end_ms = bars.get(latest_idx)?.timestamp;
    bars.iter()
        .filter(|bar| bar.timestamp >= start_ms && bar.timestamp < end_ms)
        .map(|bar| bar.high)
        .reduce(f64::max)
}

pub(crate) fn session_low(bars: &[Candle], start: DateTime<Utc>, latest_idx: usize) -> Option<f64> {
    let start_ms = start.timestamp_millis();
    let end_ms = bars.get(latest_idx)?.timestamp;
    bars.iter()
        .filter(|bar| bar.timestamp >= start_ms && bar.timestamp < end_ms)
        .map(|bar| bar.low)
        .reduce(f64::min)
}

pub(crate) fn previous_day_high(d1: &[Candle], now: DateTime<Utc>) -> Option<f64> {
    let now_ms = now.timestamp_millis();
    d1.iter()
        .rev()
        .find(|bar| bar.timestamp + 24 * 60 * 60 * 1000 <= now_ms)
        .map(|bar| bar.high)
}

pub(crate) fn previous_day_low(d1: &[Candle], now: DateTime<Utc>) -> Option<f64> {
    let now_ms = now.timestamp_millis();
    d1.iter()
        .rev()
        .find(|bar| bar.timestamp + 24 * 60 * 60 * 1000 <= now_ms)
        .map(|bar| bar.low)
}

pub(crate) fn entry_zone(
    bars: &[Candle],
    sweep_idx: usize,
    disp_idx: usize,
    atr: f64,
) -> Option<(f64, f64)> {
    let mut zone = None;
    let start = (sweep_idx + 2).max(disp_idx.saturating_sub(2));
    for k in start..=disp_idx {
        let a = bars.get(k.checked_sub(2)?)?;
        let c = bars.get(k)?;
        if a.low > c.high + atr * 0.10 {
            zone = Some((c.high, a.low));
        }
    }
    if let Some((low, high)) = zone {
        if high > low {
            return Some((low, high));
        }
    }
    for k in (sweep_idx..=disp_idx).rev() {
        let bar = bars.get(k)?;
        if bar.close <= bar.open {
            continue;
        }
        let (mut low, mut high) = (bar.open.min(bar.close), bar.open.max(bar.close));
        if high - low < atr * 0.15 {
            low = bar.low;
            high = bar.high;
        }
        return Some((low, high));
    }
    None
}

pub(crate) fn opposite_target(entry: f64, risk: f64, pools: &[f64]) -> f64 {
    let target = pools
        .iter()
        .copied()
        .filter(|level| *level <= entry - risk * 1.5)
        .reduce(f64::max);
    target.unwrap_or(entry - risk * 2.0)
}

fn journal(store: &IctShadowStore, event: IctShadowEvent) {
    let mut event = event;
    event.schema = SCHEMA;
    if let Err(err) = store.append(&event) {
        warn!("⚠️ [ICT Shadow] Không ghi được journal: {}", err);
    }
}

fn save(store: &IctShadowStore, state: &mut IctShadowState) {
    state.updated_at = Some(Utc::now());
    if let Err(err) = store.save_state(state) {
        warn!("⚠️ [ICT Shadow] Không lưu được state: {}", err);
    }
}

fn to_event(setup: &IctSetup, event: &str, reason: Option<String>) -> IctShadowEvent {
    IctShadowEvent {
        schema: SCHEMA,
        event: event.to_string(),
        setup_id: setup.id.clone(),
        side: setup.direction.clone(),
        created_at: Utc::now(),
        detected_candle: Some(setup.detected_candle),
        entry: setup.entry,
        stop_loss: setup.stop_loss,
        take_profit_1: setup.take_profit_1,
        take_profit_2: setup.take_profit_2,
        risk: setup.risk,
        outcome: setup.outcome.clone(),
        r_multiple: setup.r_multiple,
        reason,
    }
}

pub fn spawn_ict_shadow_worker(state: AppState) {
    tokio::spawn(async move {
        info!(
            "🧪 [ICT Shadow] Worker V2-S đã khởi chạy (30s; SELL-only strict D1/H4; journal-only)."
        );
        let store = IctShadowStore::from_env();
        let mut interval = tokio::time::interval(StdDuration::from_secs(ICT_SHADOW_INTERVAL_SECS));
        loop {
            interval.tick().await;
            evaluate(&state, &store).await;
        }
    });
}

async fn evaluate(state: &AppState, store: &IctShadowStore) {
    let config = state.config.read().await.clone();
    if !config.ict_shadow_enabled {
        return;
    }
    let now = Utc::now();
    if PersistentStore::is_market_closed_weekend(now) {
        return;
    }
    let candles = state.candles.read().await.clone();
    if !candles_include_last_closed_m15(&candles, now) {
        return;
    }
    let bars = m15_candles(&candles);
    let Some(latest) = bars.last() else {
        return;
    };
    let mut shadow = store.load_state();
    if shadow.last_eval_candle == Some(latest.timestamp) {
        return;
    }
    let context = state.market_context.read().await.clone();
    let d1 = state.htf_d1_candles.read().await.clone();
    let latest_idx = bars.len() - 1;
    let atr = atr14(&bars);
    if atr <= 0.0 {
        return;
    }

    if let Some(mut setup) = shadow.active.clone() {
        let triggered = setup.status == STATUS_TRIGGERED;
        let trigger_ms = setup.trigger_candle.unwrap_or(setup.detected_candle);
        let bars_since = (latest.timestamp - trigger_ms).div_euclid(M15_MS);
        let mut keep = true;
        if triggered {
            let entry = setup.entry.unwrap_or(0.0);
            let sl = setup.stop_loss.unwrap_or(0.0);
            let tp1 = setup.take_profit_1.unwrap_or(0.0);
            let tp2 = setup.take_profit_2.unwrap_or(0.0);
            let risk = setup.risk.unwrap_or(0.0);
            if risk > 0.0 {
                let mut closed = false;
                let mut gross = None;
                let mut outcome = None;
                if latest.high >= sl {
                    gross = Some(if setup.tp1_hit { 0.5 } else { -1.0 });
                    outcome = Some(if setup.tp1_hit { "BE" } else { "SL" });
                    closed = true;
                } else if !setup.tp1_hit && latest.low <= tp1 {
                    setup.tp1_hit = true;
                    if latest.low <= tp2 {
                        gross = Some(0.5 + 0.5 * (entry - tp2) / risk);
                        outcome = Some("TP2");
                        closed = true;
                    }
                } else if setup.tp1_hit && latest.high >= entry - 1.0 {
                    gross = Some(0.5);
                    outcome = Some("BE");
                    closed = true;
                } else if setup.tp1_hit && latest.low <= tp2 {
                    gross = Some(0.5 + 0.5 * (entry - tp2) / risk);
                    outcome = Some("TP2");
                    closed = true;
                }
                if !closed && bars_since >= MAX_TRADE_BARS {
                    let runner = (entry - latest.close) / risk;
                    gross = Some(if setup.tp1_hit {
                        0.5 + 0.5 * runner
                    } else {
                        runner
                    });
                    outcome = Some("TIMEOUT");
                    closed = true;
                }
                if closed {
                    if let (Some(gross), Some(outcome)) = (gross, outcome) {
                        setup.outcome = Some(outcome.to_string());
                        setup.outcome_at = Some(now);
                        setup.r_multiple = Some(gross);
                        setup.status = "CLOSED".to_string();
                        journal(store, to_event(&setup, "ict_outcome", None));
                        keep = false;
                    }
                }
            }
        } else if killzone(now).is_none() {
            journal(
                store,
                to_event(
                    &setup,
                    "ict_cancelled",
                    Some("OUTSIDE_KILLZONE".to_string()),
                ),
            );
            keep = false;
        } else if latest.timestamp > setup.expires_candle {
            journal(
                store,
                to_event(&setup, "ict_cancelled", Some("ARM_EXPIRED".to_string())),
            );
            keep = false;
        } else if let (Some(low), Some(high)) = (setup.entry_zone_low, setup.entry_zone_high) {
            let mid = (low + high) / 2.0;
            if latest.high >= low
                && latest.close >= low - atr * 0.25
                && latest.close <= high
                && latest.close < mid
                && latest.close < latest.open
                && latest.close < setup.sweep_extreme
            {
                let sl = setup.sweep_extreme + atr * SL_BUFFER_ATR;
                let risk = sl - latest.close;
                if (atr * MIN_RISK_ATR..=atr * MAX_RISK_ATR).contains(&risk) {
                    let mut lows = swing_lows(&bars, latest_idx);
                    if let Some(pdl) = previous_day_low(&d1, now) {
                        lows.push(pdl);
                    }
                    let session_start = killzone(now)
                        .map(|(_, start)| start)
                        .unwrap_or(now - chrono::Duration::minutes(180));
                    if let Some(low) = session_low(&bars, session_start, latest_idx) {
                        lows.push(low);
                    }
                    let tp1 = latest.close - risk;
                    let tp2 = opposite_target(latest.close, risk, &lows);
                    setup.status = STATUS_TRIGGERED.to_string();
                    setup.entry = Some(round2(latest.close));
                    setup.stop_loss = Some(round2(sl));
                    setup.take_profit_1 = Some(round2(tp1));
                    setup.take_profit_2 = Some(round2(tp2));
                    setup.risk = Some(risk);
                    setup.trigger_candle = Some(latest.timestamp);
                    setup.trigger_at = Some(now);
                    journal(store, to_event(&setup, "ict_triggered", None));
                }
            }
        } else {
            // Displacement check after the sweep.
            let sweep_idx = bars
                .iter()
                .position(|bar| bar.timestamp == setup.detected_candle);
            if let Some(sweep_idx) = sweep_idx {
                let since = (latest.timestamp - setup.detected_candle).div_euclid(M15_MS);
                if since <= DISPLACEMENT_MAX_BARS {
                    let body = (latest.close - latest.open).abs();
                    if body >= atr * DISPLACEMENT_BODY_ATR && latest.close < setup.sweep_extreme {
                        if let Some((low, high)) = entry_zone(&bars, sweep_idx, latest_idx, atr) {
                            setup.entry_zone_low = Some(round2(low));
                            setup.entry_zone_high = Some(round2(high));
                            setup.expires_candle = latest.timestamp + MAX_ARM_BARS * M15_MS;
                            journal(store, to_event(&setup, "ict_displacement", None));
                        }
                    }
                } else {
                    journal(
                        store,
                        to_event(&setup, "ict_cancelled", Some("NO_DISPLACEMENT".to_string())),
                    );
                    keep = false;
                }
            }
        }
        shadow.active = keep.then_some(setup);
        shadow.last_eval_candle = Some(latest.timestamp);
        save(store, &mut shadow);
        return;
    }

    // New setup: strict D1/H4 BEARISH, killzone, SELL sweep.
    let (Some(context), Some((_zone, session_start))) = (context.as_ref(), killzone(now)) else {
        shadow.last_skip_reason = Some("NO_BIAS_OR_KILLZONE".to_string());
        shadow.last_skip_at = Some(now);
        shadow.last_eval_candle = Some(latest.timestamp);
        save(store, &mut shadow);
        return;
    };
    if context.d1.bias != "BEARISH" || context.h4.bias != "BEARISH" {
        shadow.last_skip_reason = Some("HTF_NOT_STRICT_BEARISH".to_string());
        shadow.last_skip_at = Some(now);
        shadow.last_eval_candle = Some(latest.timestamp);
        save(store, &mut shadow);
        return;
    }
    let mut levels = swing_highs(&bars, latest_idx);
    if let Some(pdh) = previous_day_high(&d1, now) {
        levels.push(pdh);
    }
    if let Some(high) = session_high(&bars, session_start, latest_idx) {
        levels.push(high);
    }
    let level = levels
        .into_iter()
        .filter(|level| {
            *level >= latest.close + atr * MIN_POOL_DISTANCE_ATR
                && *level <= latest.close + atr * MAX_POOL_DISTANCE_ATR
        })
        .reduce(f64::min);
    let Some(level) = level else {
        shadow.last_skip_reason = Some("NO_LIQUIDITY_POOL".to_string());
        shadow.last_skip_at = Some(now);
        shadow.last_eval_candle = Some(latest.timestamp);
        save(store, &mut shadow);
        return;
    };
    if latest.high <= level + atr * SWEEP_BUFFER_ATR || latest.close >= level {
        shadow.last_skip_reason = Some("NO_SWEEP".to_string());
        shadow.last_skip_at = Some(now);
        shadow.last_eval_candle = Some(latest.timestamp);
        save(store, &mut shadow);
        return;
    }

    let setup = IctSetup {
        id: format!("ICTSHADOW-{}-SELL", latest.timestamp),
        direction: "SELL".to_string(),
        status: STATUS_ARMED.to_string(),
        detected_at: now,
        detected_candle: latest.timestamp,
        expires_candle: latest.timestamp + DISPLACEMENT_MAX_BARS * M15_MS,
        sweep_level: round2(level),
        sweep_extreme: round2(latest.high),
        entry_zone_low: None,
        entry_zone_high: None,
        entry: None,
        stop_loss: None,
        take_profit_1: None,
        take_profit_2: None,
        risk: None,
        trigger_candle: None,
        trigger_at: None,
        tp1_hit: false,
        outcome: None,
        outcome_at: None,
        r_multiple: None,
        notes: vec![format!(
            "strict D1/H4 BEARISH · sweep {:.2} · killzone {}",
            level,
            if killzone(now)
                .map(|(k, _)| k == Killzone::London)
                .unwrap_or(false)
            {
                "London"
            } else {
                "NY"
            }
        )],
    };
    journal(store, to_event(&setup, "ict_armed", None));
    shadow.active = Some(setup);
    shadow.last_eval_candle = Some(latest.timestamp);
    shadow.last_skip_reason = None;
    save(store, &mut shadow);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Timeframe;

    fn candle(ts: i64, open: f64, high: f64, low: f64, close: f64) -> Candle {
        Candle {
            timestamp: ts,
            open,
            high,
            low,
            close,
            volume: 100.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }
    }

    #[test]
    fn killzone_london_and_new_york_winter() {
        let london = Utc
            .with_ymd_and_hms(2026, 11, 30, 8, 30, 0)
            .single()
            .unwrap();
        let (zone, start) = killzone(london).expect("London killzone");
        assert_eq!(zone, Killzone::London);
        assert_eq!(
            start,
            Utc.with_ymd_and_hms(2026, 11, 30, 8, 0, 0)
                .single()
                .unwrap()
        );

        let ny = Utc
            .with_ymd_and_hms(2026, 11, 30, 14, 30, 0)
            .single()
            .unwrap();
        let (zone, start) = killzone(ny).expect("NY killzone");
        assert_eq!(zone, Killzone::NewYork);
        assert_eq!(
            start,
            Utc.with_ymd_and_hms(2026, 11, 30, 14, 30, 0)
                .single()
                .unwrap()
        );

        assert!(killzone(
            Utc.with_ymd_and_hms(2026, 11, 30, 13, 0, 0)
                .single()
                .unwrap()
        )
        .is_none());
    }

    #[test]
    fn killzone_is_dst_aware() {
        let summer = Utc
            .with_ymd_and_hms(2026, 7, 15, 7, 30, 0)
            .single()
            .unwrap();
        let (zone, start) = killzone(summer).expect("London BST killzone");
        assert_eq!(zone, Killzone::London);
        assert_eq!(
            start,
            Utc.with_ymd_and_hms(2026, 7, 15, 7, 0, 0).single().unwrap()
        );
    }

    #[test]
    fn atr14_is_positive_and_stable() {
        let bars: Vec<_> = (0..20)
            .map(|i| candle(i * M15_MS, 100.0, 102.0, 98.0, 101.0))
            .collect();
        let atr = atr14(&bars);
        assert!((4.0..=5.0).contains(&atr), "atr={atr}");
    }

    #[test]
    fn bearish_fvg_is_used_for_entry_zone() {
        let bars = vec![
            candle(0, 101.0, 105.0, 100.0, 102.0),
            candle(M15_MS, 102.0, 103.0, 99.0, 100.0),
            candle(2 * M15_MS, 98.0, 98.5, 96.0, 97.0),
        ];
        let zone = entry_zone(&bars, 0, 2, 1.0).expect("fvg zone");
        assert!((zone.0 - 98.5).abs() < 0.01);
        assert!((zone.1 - 100.0).abs() < 0.01);
    }

    #[test]
    fn opposite_target_uses_liquidity_or_two_r() {
        let target = opposite_target(100.0, 10.0, &[95.0, 80.0, 90.0]);
        assert_eq!(target, 80.0);
        let fallback = opposite_target(100.0, 10.0, &[]);
        assert_eq!(fallback, 80.0);
    }
}
