//! Read-only forward shadow for the two FTMO 0.05-lot variants that passed
//! the 2026-12-21 trial backtest:
//!   - filter_struct_15_20: structural SL in 15..=20 price points, TP1=2R, TP2=3R
//!   - fixed_sl_15: fixed 15-point SL, TP1=2R, TP2=3R
//!
//! It reads the local Exness feed, evaluates closed M15 bars with the frozen
//! `htf_h4_d1` deterministic analyzer config, persists its own state/journal,
//! and publishes a read-only API snapshot. It never writes live signals,
//! notifications, quota, config or broker state.

use crate::analyzer::GoldMarketAnalyzer;
use crate::api::AppState;
use crate::exness_feed::{exness_candles, load_exness_file, EXNESS_MAX_AGE_SECS, SOURCE_EXNESS};
use crate::market_context::{build_market_context, htf_allows_signal};
use crate::math::round2;
use crate::models::{BotConfig, Candle, SignalType, Timeframe};
use crate::storage::PersistentStore;
use chrono::{TimeZone, Utc};
use chrono_tz::Europe::Prague;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{debug, info, warn};

pub const RECENT_LIMIT: usize = 200;
pub const M15_MS: i64 = 15 * 60 * 1000;
const H1_MS: i64 = 60 * 60 * 1000;
const H4_MS: i64 = 4 * H1_MS;
const D1_MS: i64 = 24 * H1_MS;
const STATE_FILE: &str = "swing_ftmo_shadow_state.json";
const JOURNAL_FILE: &str = "swing_ftmo_shadow_journal.jsonl";
const COST_BASE_USD: f64 = 0.30;
const COST_STRESS_USD: f64 = 0.50;
const LOT: f64 = 0.05;
const USD_PER_PRICE_UNIT: f64 = 5.0;
const START_BALANCE: f64 = 10_000.0;
pub(crate) const WINDOW_SIZE: usize = 300;

pub const VARIANTS: [&str; 3] = ["filter_struct_15_20", "fixed_sl_15", "cap_struct_15"];

pub(crate) fn vn_date(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| (dt + chrono::Duration::hours(7)).date_naive().to_string())
        .unwrap_or_default()
}

fn prague_date(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.with_timezone(&Prague).date_naive().to_string())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwingFtmoRecord {
    pub id: String,
    pub variant: String,
    pub side: String,
    pub ltf_bar_ts: i64,
    pub signal_close_ts: i64,
    pub created_at: String,
    pub entry: f64,
    pub stop_loss: f64,
    pub take_profit_1: f64,
    pub take_profit_2: f64,
    pub risk_points: f64,
    pub tp1_r: f64,
    pub tp2_r: f64,
    pub tp1_hit: bool,
    pub accepted: bool,
    pub blocked_reason: Option<String>,
    pub status: String,
    pub exit_price: Option<f64>,
    pub closed_at: Option<String>,
    pub closed_at_ms: Option<i64>,
    pub gross_r: Option<f64>,
    pub net_r: Option<f64>,
    pub net_r_stress: Option<f64>,
    pub h4_bias: Option<String>,
    pub d1_bias: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwingFtmoShadowState {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub last_processed_m15_ts: i64,
    #[serde(default)]
    pub last_signal_day: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub records: Vec<SwingFtmoRecord>,
}

impl Default for SwingFtmoShadowState {
    fn default() -> Self {
        Self {
            version: 1,
            last_processed_m15_ts: 0,
            last_signal_day: None,
            updated_at: None,
            records: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwingFtmoApiSnapshot {
    pub mode: String,
    pub enabled: bool,
    pub updated_at: Option<String>,
    pub total_records: usize,
    pub summary: Value,
    pub records: Vec<SwingFtmoRecord>,
}

impl Default for SwingFtmoApiSnapshot {
    fn default() -> Self {
        Self {
            mode: "shadow_readonly".to_string(),
            enabled: false,
            updated_at: None,
            total_records: 0,
            summary: json!({}),
            records: Vec::new(),
        }
    }
}

impl SwingFtmoApiSnapshot {
    pub fn with_limit(&self, limit: usize) -> Self {
        let mut copy = self.clone();
        let max = limit.clamp(1, RECENT_LIMIT);
        if copy.records.len() > max {
            copy.records.truncate(max);
        }
        copy
    }
}

pub struct SwingFtmoShadowStore {
    data_dir: PathBuf,
    pub state: SwingFtmoShadowState,
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("write tmp: {e}"))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("rename state: {e}"));
    }
    Ok(())
}

fn append_journal(path: &Path, event: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create data dir: {e}"))?;
    }
    let line = serde_json::to_string(event).map_err(|e| format!("serialize event: {e}"))?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("open journal: {e}"))?;
    writeln!(file, "{line}").map_err(|e| format!("append journal: {e}"))?;
    file.flush().map_err(|e| format!("flush journal: {e}"))?;
    Ok(())
}

impl SwingFtmoShadowStore {
    pub fn state_path(data_dir: &Path) -> PathBuf {
        data_dir.join(STATE_FILE)
    }

    pub fn journal_path(data_dir: &Path) -> PathBuf {
        data_dir.join(JOURNAL_FILE)
    }

    pub fn load(data_dir: &Path) -> Self {
        let state = fs::read_to_string(Self::state_path(data_dir))
            .ok()
            .and_then(|raw| serde_json::from_str::<SwingFtmoShadowState>(&raw).ok())
            .map(|mut state| {
                if state.version == 0 {
                    state.version = 1;
                }
                state
            })
            .unwrap_or_default();
        Self {
            data_dir: data_dir.to_path_buf(),
            state,
        }
    }

    pub fn save_state(&self) -> Result<(), String> {
        let bytes =
            serde_json::to_vec_pretty(&self.state).map_err(|e| format!("serialize state: {e}"))?;
        atomic_write(&Self::state_path(&self.data_dir), &bytes)
    }

    pub fn append_journal(&self, event: &Value) -> Result<(), String> {
        append_journal(&Self::journal_path(&self.data_dir), event)
    }

    pub fn snapshot(&self, enabled: bool) -> SwingFtmoApiSnapshot {
        let mut records: Vec<SwingFtmoRecord> = self.state.records.clone();
        records.sort_by_key(|r| std::cmp::Reverse(r.ltf_bar_ts));
        let summary = compute_summary(&self.state.records);
        SwingFtmoApiSnapshot {
            mode: "shadow_readonly".to_string(),
            enabled,
            updated_at: self.state.updated_at.clone(),
            total_records: self.state.records.len(),
            summary,
            records,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct VariantLevels {
    pub(crate) side: String,
    pub(crate) entry: f64,
    pub(crate) stop_loss: f64,
    pub(crate) take_profit_1: f64,
    pub(crate) take_profit_2: f64,
    pub(crate) risk_points: f64,
    pub(crate) tp1_r: f64,
    pub(crate) tp2_r: f64,
}

pub(crate) fn build_levels(
    side: &str,
    entry: f64,
    raw_sl: f64,
    variant: &str,
) -> Option<VariantLevels> {
    let (side, side_sign) = match side.to_ascii_uppercase().as_str() {
        "BUY" => ("BUY".to_string(), 1),
        "SELL" => ("SELL".to_string(), -1),
        _ => return None,
    };
    if !entry.is_finite() || !raw_sl.is_finite() || entry <= 0.0 {
        return None;
    }
    let raw_risk = (entry - raw_sl).abs();
    if raw_risk <= 1e-9 {
        return None;
    }
    let (stop_loss, risk_points) = match variant {
        "filter_struct_15_20" => {
            if raw_risk < 15.0 - 1e-9 || raw_risk > 20.0 + 1e-9 {
                return None;
            }
            (raw_sl, raw_risk)
        }
        "fixed_sl_15" => {
            let sl = round2(entry - side_sign as f64 * 15.0);
            let risk = (entry - sl).abs();
            if risk <= 1e-9 {
                return None;
            }
            (sl, risk)
        }
        "cap_struct_15" => {
            if raw_risk <= 15.0 + 1e-9 {
                (raw_sl, raw_risk)
            } else {
                let sl = round2(entry - side_sign as f64 * 15.0);
                let risk = (entry - sl).abs();
                if risk <= 1e-9 {
                    return None;
                }
                (sl, risk)
            }
        }
        _ => return None,
    };
    let round_tp = variant == "fixed_sl_15" || variant == "cap_struct_15";
    let take_profit_1 = if round_tp {
        round2(entry + side_sign as f64 * 2.0 * risk_points)
    } else {
        entry + side_sign as f64 * 2.0 * risk_points
    };
    let take_profit_2 = if round_tp {
        round2(entry + side_sign as f64 * 3.0 * risk_points)
    } else {
        entry + side_sign as f64 * 3.0 * risk_points
    };
    if side_sign as f64 * (entry - stop_loss) <= 0.0
        || side_sign as f64 * (take_profit_1 - entry) <= 0.0
        || side_sign as f64 * (take_profit_2 - take_profit_1) <= 0.0
    {
        return None;
    }
    Some(VariantLevels {
        side,
        entry,
        stop_loss,
        take_profit_1,
        take_profit_2,
        risk_points,
        tp1_r: (take_profit_1 - entry).abs() / risk_points,
        tp2_r: (take_profit_2 - entry).abs() / risk_points,
    })
}

pub(crate) fn frozen_analyzer_config() -> BotConfig {
    let mut cfg = BotConfig::default();
    cfg.lookback_period = 30;
    cfg.gold_sl_buffer_points = 10.0;
    cfg.min_risk_reward = 2.0;
    cfg.volume_surge_multiplier = 1.5;
    cfg.rejection_wick_ratio = 2.0;
    cfg.macro_bias = "AUTO".to_string();
    cfg.session_filter_enabled = true;
    cfg.max_signals_per_day = 1;
    cfg.risk_percentage = 1.0;
    cfg.account_balance = 10_000.0;
    cfg.account_leverage = 100.0;
    cfg.entry_mode = "MARKET".to_string();
    cfg.data_source = "BINANCE_PAXG".to_string();
    cfg.sr_atr_fraction = 0.0;
    cfg
}

pub(crate) fn filter_closed(candles: &[Candle], tf_ms: i64, close_ms: i64) -> Vec<Candle> {
    candles
        .iter()
        .filter(|c| c.timestamp + tf_ms <= close_ms)
        .cloned()
        .collect()
}

fn update_open_records(store: &mut SwingFtmoShadowStore, bar: &Candle) -> Vec<SwingFtmoRecord> {
    let mut closed_records = Vec::new();
    let bar_close_ms = bar.timestamp + M15_MS;
    let bar_close = Utc
        .timestamp_millis_opt(bar_close_ms)
        .single()
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default();
    for rec in store
        .state
        .records
        .iter_mut()
        .filter(|r| r.status == "OPEN")
    {
        let is_buy = rec.side == "BUY";
        let hit_sl = if is_buy {
            bar.low <= rec.stop_loss
        } else {
            bar.high >= rec.stop_loss
        };
        let hit_tp2 = if is_buy {
            bar.high >= rec.take_profit_2
        } else {
            bar.low <= rec.take_profit_2
        };
        let hit_tp1 = if is_buy {
            bar.high >= rec.take_profit_1
        } else {
            bar.low <= rec.take_profit_1
        };
        let mut close: Option<(&str, f64, f64)> = None;
        if hit_sl {
            if rec.tp1_hit {
                close = Some(("TP1", rec.take_profit_1, rec.tp1_r));
            } else {
                close = Some(("SL", rec.stop_loss, -1.0));
            }
        } else if hit_tp2 {
            close = Some(("TP2", rec.take_profit_2, rec.tp2_r));
        } else if !rec.tp1_hit && hit_tp1 {
            rec.tp1_hit = true;
        }
        if let Some((status, exit_price, gross_r)) = close {
            rec.status = status.to_string();
            rec.exit_price = Some(exit_price);
            rec.closed_at = Some(bar_close.clone());
            rec.closed_at_ms = Some(bar_close_ms);
            rec.gross_r = Some(gross_r);
            rec.net_r = Some(gross_r - COST_BASE_USD / rec.risk_points);
            rec.net_r_stress = Some(gross_r - COST_STRESS_USD / rec.risk_points);
            closed_records.push(rec.clone());
        }
    }
    closed_records
}

fn overlay_block_reason(
    records: &[SwingFtmoRecord],
    variant: &str,
    side: &str,
    decision_ts_ms: i64,
    risk_points: f64,
) -> Option<String> {
    let scoped: Vec<&SwingFtmoRecord> = records.iter().filter(|r| r.variant == variant).collect();
    let entry_day = prague_date(decision_ts_ms);
    if scoped.iter().any(|r| r.accepted && r.status == "OPEN") {
        return Some("concurrent".to_string());
    }
    let realized_today: f64 = scoped
        .iter()
        .filter(|r| {
            r.accepted
                && r.status != "OPEN"
                && r.closed_at_ms
                    .map(|ms| prague_date(ms) == entry_day && ms <= decision_ts_ms)
                    .unwrap_or(false)
        })
        .filter_map(|r| r.net_r)
        .sum();
    if realized_today <= -2.0 + 1e-9 {
        return Some("daily_loss".to_string());
    }
    let count_today = scoped
        .iter()
        .filter(|r| r.accepted && prague_date(r.signal_close_ts) == entry_day)
        .count();
    if count_today >= 3 {
        return Some("quota".to_string());
    }
    if let Some(last_same) = scoped
        .iter()
        .filter(|r| r.accepted && r.side == side)
        .map(|r| r.signal_close_ts)
        .max()
    {
        if decision_ts_ms - last_same < 60 * 60 * 1000 {
            return Some("cooldown".to_string());
        }
    }
    let risk_pct = risk_points * USD_PER_PRICE_UNIT / START_BALANCE * 100.0;
    let risk_today: f64 = scoped
        .iter()
        .filter(|r| r.accepted && prague_date(r.signal_close_ts) == entry_day)
        .map(|r| r.risk_points * USD_PER_PRICE_UNIT / START_BALANCE * 100.0)
        .sum();
    if risk_today + risk_pct > 3.0 + 1e-9 {
        return Some("risk_budget".to_string());
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn create_record(
    variant: &str,
    levels: &VariantLevels,
    bar_ts: i64,
    created_at: &str,
    accepted: bool,
    blocked_reason: Option<String>,
    h4_bias: Option<String>,
    d1_bias: Option<String>,
) -> SwingFtmoRecord {
    SwingFtmoRecord {
        id: format!("SWFTMO-{variant}-{bar_ts}-{}", levels.side),
        variant: variant.to_string(),
        side: levels.side.clone(),
        ltf_bar_ts: bar_ts,
        signal_close_ts: bar_ts + M15_MS,
        created_at: created_at.to_string(),
        entry: levels.entry,
        stop_loss: levels.stop_loss,
        take_profit_1: levels.take_profit_1,
        take_profit_2: levels.take_profit_2,
        risk_points: levels.risk_points,
        tp1_r: levels.tp1_r,
        tp2_r: levels.tp2_r,
        tp1_hit: false,
        accepted,
        blocked_reason,
        status: "OPEN".to_string(),
        exit_price: None,
        closed_at: None,
        closed_at_ms: None,
        gross_r: None,
        net_r: None,
        net_r_stress: None,
        h4_bias,
        d1_bias,
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProcessOutcome {
    pub new_records: Vec<SwingFtmoRecord>,
    pub closed_records: Vec<SwingFtmoRecord>,
}

/// Process one newly closed M15 bar: update open shadow trades, optionally
/// evaluate a new htf_h4_d1 signal (one analyzer signal per VN day, live split
/// session only), persist state/journal and return newly opened/closed records.
pub fn process_m15_bar(
    store: &mut SwingFtmoShadowStore,
    m15_window: &[Candle],
    h1_closed: &[Candle],
    h4_closed: &[Candle],
    d1_closed: &[Candle],
    bar_ts: i64,
    now: chrono::DateTime<Utc>,
) -> Result<ProcessOutcome, String> {
    let Some(bar) = m15_window.last() else {
        return Ok(ProcessOutcome::default());
    };
    if bar.timestamp != bar_ts || bar_ts + M15_MS > now.timestamp_millis() {
        return Ok(ProcessOutcome::default());
    }
    let closed_records = update_open_records(store, bar);
    let mut events: Vec<Value> = closed_records
        .iter()
        .map(|rec| {
            json!({
                "event": "close",
                "id": rec.id,
                "status": rec.status,
                "closedAt": rec.closed_at,
                "grossR": rec.gross_r,
                "netR": rec.net_r,
                "netRStress": rec.net_r_stress,
            })
        })
        .collect();
    let mut new_records = Vec::new();

    let decision_ts_ms = bar_ts + M15_MS;
    let session_ok = Utc
        .timestamp_millis_opt(bar_ts)
        .single()
        .map(|dt| PersistentStore::is_within_split_session(dt, true))
        .unwrap_or(false);
    let today = vn_date(bar_ts);
    if session_ok
        && store.state.last_signal_day.as_deref() != Some(today.as_str())
        && m15_window.len() >= WINDOW_SIZE
    {
        let cfg = frozen_analyzer_config();
        let window = &m15_window[m15_window.len() - WINDOW_SIZE..];
        if let Some(signal) = GoldMarketAnalyzer::analyze_market(window, &cfg) {
            // Backtest semantics: one analyzer signal per VN day, even if HTF
            // or variant filters later reject it (no backfill that day).
            store.state.last_signal_day = Some(today);
            let context =
                build_market_context(d1_closed, h4_closed, h1_closed, SOURCE_EXNESS, None);
            let (allowed, _reason) =
                htf_allows_signal(signal.signal_type.as_str(), &context, true, true);
            if allowed {
                let side = match signal.signal_type {
                    SignalType::Buy => "BUY",
                    SignalType::Sell => "SELL",
                };
                let created_at = now.to_rfc3339();
                for variant in VARIANTS {
                    let Some(levels) =
                        build_levels(side, signal.entry_price, signal.stop_loss, variant)
                    else {
                        continue;
                    };
                    let blocked = overlay_block_reason(
                        &store.state.records,
                        variant,
                        &levels.side,
                        decision_ts_ms,
                        levels.risk_points,
                    );
                    let accepted = blocked.is_none();
                    let record = create_record(
                        variant,
                        &levels,
                        bar_ts,
                        &created_at,
                        accepted,
                        blocked,
                        Some(context.h4.bias.clone()),
                        Some(context.d1.bias.clone()),
                    );
                    events.push(json!({"event": "open", "record": record}));
                    new_records.push(record.clone());
                    store.state.records.push(record);
                }
            }
        }
    }

    store.state.last_processed_m15_ts = bar_ts;
    store.state.updated_at = Some(now.to_rfc3339());
    store.save_state()?;
    for event in events {
        store.append_journal(&event)?;
    }
    Ok(ProcessOutcome {
        new_records,
        closed_records,
    })
}

fn variant_label(variant: &str) -> &str {
    match variant {
        "filter_struct_15_20" => "Filter SL cấu trúc 15–20 giá",
        "fixed_sl_15" => "Fixed SL 15 giá",
        "cap_struct_15" => "Cap SL cấu trúc ≤ 15 giá",
        other => other,
    }
}

/// Telegram-chat style notification payload for a newly triggered shadow record.
pub fn shadow_open_notification(rec: &SwingFtmoRecord) -> (String, String) {
    let status = if rec.accepted { "ACCEPTED" } else { "BLOCKED" };
    let title = format!(
        "SHADOW {} · {} · {} · {}",
        status,
        rec.variant,
        rec.side,
        if rec.accepted { "OPEN" } else { "GUARDRAIL" }
    );
    let risk_usd = rec.risk_points * USD_PER_PRICE_UNIT;
    let risk_pct = risk_usd / START_BALANCE * 100.0;
    let h4 = rec.h4_bias.as_deref().unwrap_or("?");
    let d1 = rec.d1_bias.as_deref().unwrap_or("?");
    let guardrail = if rec.accepted {
        "ACCEPTED — mở shadow trade".to_string()
    } else {
        format!(
            "BLOCKED — {} (vẫn lưu raw để đối chiếu)",
            rec.blocked_reason.as_deref().unwrap_or("unknown")
        )
    };
    let body = format!(
        "Thời điểm: {}\n\
         Bước 1 — Quét nến M15 đã đóng: tín hiệu htf_h4_d1 (một tín hiệu/ngày VN).\n\
         Bước 2 — HTF filter: H4 {} · D1 {}.\n\
         Bước 3 — Variant {}: {} Entry {:.2} · SL {:.2} · TP1 {:.2} ({:.2}R) · TP2 {:.2} ({:.2}R).\n\
         Bước 4 — Risk 0.05 lot: {:.2} giá ≈ ${:.2} ({:.2}%).\n\
         Bước 5 — Guardrail: {}.\n\
         Workflow: M15 CLOSE → HTF FILTER → TRIGGER → GUARDRAIL → OPEN → CHỜ TP1/TP2/SL",
        rec.created_at,
        h4,
        d1,
        variant_label(&rec.variant),
        rec.side,
        rec.entry,
        rec.stop_loss,
        rec.take_profit_1,
        rec.tp1_r,
        rec.take_profit_2,
        rec.tp2_r,
        rec.risk_points,
        risk_usd,
        risk_pct,
        guardrail
    );
    (title, body)
}

/// Telegram-chat style notification payload when a shadow record closes.
pub fn shadow_close_notification(rec: &SwingFtmoRecord) -> (String, String) {
    let gross = rec.gross_r.unwrap_or(0.0);
    let net = rec.net_r.unwrap_or(0.0);
    let stress = rec.net_r_stress.unwrap_or(0.0);
    let usd = net * rec.risk_points * USD_PER_PRICE_UNIT;
    let title = format!(
        "SHADOW {}OUTCOME · {} · {} · {}",
        if rec.accepted { "" } else { "RAW " },
        rec.variant,
        rec.side,
        rec.status
    );
    let body = format!(
        "Đóng lúc: {}\n\
         Variant {} · {} · Entry {:.2} · SL {:.2} · TP1 {:.2} · TP2 {:.2}.\n\
         Kết quả: {} · gross {:+.2}R · net {:+.2}R (cost 0.30 USD/oz) · stress {:+.2}R (cost 0.50 USD/oz).\n\
         Quy đổi 0.05 lot: {:+.2}$ (risk ${:.2}/lệnh, {:.2} giá).\n\
         Workflow: OPEN → THEO DÕI M15 → {} → ĐÓNG{}",
        rec.closed_at.as_deref().unwrap_or("?"),
        variant_label(&rec.variant),
        rec.side,
        rec.entry,
        rec.stop_loss,
        rec.take_profit_1,
        rec.take_profit_2,
        rec.status,
        gross,
        net,
        stress,
        usd,
        rec.risk_points * USD_PER_PRICE_UNIT,
        rec.risk_points,
        rec.status,
        if rec.accepted {
            ""
        } else {
            " (raw — bị guardrail chặn, không tính guarded)"
        }
    );
    (title, body)
}

fn compute_metrics(records: &[SwingFtmoRecord], accepted_only: bool, stress: bool) -> Value {
    let mut closed: Vec<&SwingFtmoRecord> = records
        .iter()
        .filter(|r| r.status != "OPEN" && (r.accepted || !accepted_only))
        .filter(|r| {
            if stress {
                r.net_r_stress.is_some()
            } else {
                r.net_r.is_some()
            }
        })
        .collect();
    closed.sort_by_key(|r| r.closed_at_ms.unwrap_or(i64::MAX));
    let n = closed.len();
    let value_of = |r: &SwingFtmoRecord| {
        if stress {
            r.net_r_stress.unwrap_or(0.0)
        } else {
            r.net_r.unwrap_or(0.0)
        }
    };
    let wins = closed.iter().filter(|r| value_of(r) > 0.0).count();
    let losses = closed.iter().filter(|r| value_of(r) < 0.0).count();
    let gross_win: f64 = closed
        .iter()
        .map(|r| value_of(r))
        .filter(|v| *v > 0.0)
        .sum();
    let gross_loss: f64 = closed
        .iter()
        .map(|r| value_of(r))
        .filter(|v| *v < 0.0)
        .sum();
    let net: f64 = closed.iter().map(|r| value_of(r)).sum();
    let pf = if gross_loss < 0.0 {
        Some(gross_win / gross_loss.abs())
    } else if gross_win > 0.0 {
        None
    } else {
        Some(0.0)
    };
    let mut eq = 0.0f64;
    let mut peak = 0.0f64;
    let mut max_dd = 0.0f64;
    let mut equity_usd = START_BALANCE;
    let mut peak_usd = START_BALANCE;
    let mut max_dd_usd = 0.0f64;
    for r in &closed {
        let v = value_of(r);
        eq += v;
        if eq > peak {
            peak = eq;
        }
        let dd = peak - eq;
        if dd > max_dd {
            max_dd = dd;
        }
        equity_usd += v * r.risk_points * USD_PER_PRICE_UNIT;
        if equity_usd > peak_usd {
            peak_usd = equity_usd;
        }
        let dd_usd = peak_usd - equity_usd;
        if dd_usd > max_dd_usd {
            max_dd_usd = dd_usd;
        }
    }
    json!({
        "trades": n,
        "wins": wins,
        "losses": losses,
        "winRate": if n > 0 { Some(wins as f64 / n as f64) } else { None },
        "netR": net,
        "avgR": if n > 0 { Some(net / n as f64) } else { None },
        "profitFactor": pf,
        "maxDrawdownR": max_dd,
        "netUsd": equity_usd - START_BALANCE,
        "returnPct": (equity_usd - START_BALANCE) / START_BALANCE * 100.0,
        "maxDrawdownUsd": max_dd_usd,
        "maxDrawdownPct": max_dd_usd / START_BALANCE * 100.0,
    })
}

pub fn compute_summary(records: &[SwingFtmoRecord]) -> Value {
    let mut variants = serde_json::Map::new();
    for variant in VARIANTS {
        let subset: Vec<&SwingFtmoRecord> =
            records.iter().filter(|r| r.variant == variant).collect();
        let owned: Vec<SwingFtmoRecord> = subset.iter().map(|r| (*r).clone()).collect();
        let open = owned.iter().filter(|r| r.status == "OPEN").count();
        let accepted_open = owned
            .iter()
            .filter(|r| r.status == "OPEN" && r.accepted)
            .count();
        let blocked = owned.iter().filter(|r| !r.accepted).count();
        variants.insert(
            variant.to_string(),
            json!({
                "raw": compute_metrics(&owned, false, false),
                "rawStress": compute_metrics(&owned, false, true),
                "guarded": compute_metrics(&owned, true, false),
                "guardedStress": compute_metrics(&owned, true, true),
                "open": open,
                "acceptedOpen": accepted_open,
                "blocked": blocked,
            }),
        );
    }
    json!({
        "lot": LOT,
        "usdPerPriceUnit": USD_PER_PRICE_UNIT,
        "costUsdBase": COST_BASE_USD,
        "costUsdStress": COST_STRESS_USD,
        "variants": variants,
    })
}

fn latest_closed_m15_ts(file: &crate::exness_feed::ExnessFile, now_ms: i64) -> Option<i64> {
    let m15 = exness_candles(file, "M15", Timeframe::M15, 500);
    m15.iter()
        .rev()
        .find(|c| c.timestamp + M15_MS <= now_ms)
        .map(|c| c.timestamp)
}

pub fn spawn_swing_ftmo_shadow_worker(state: AppState) {
    let enabled = std::env::var("SWING_FTMO_SHADOW_ENABLED")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true);
    if !enabled {
        info!("[SwingFTMO] shadow worker disabled by SWING_FTMO_SHADOW_ENABLED");
        return;
    }
    let feed_path =
        std::env::var("EXNESS_BARS_PATH").unwrap_or_else(|_| "data/exness_bars.json".to_string());
    let data_dir = std::env::var("SWING_FTMO_SHADOW_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("data"));
    info!(
        "[SwingFTMO] shadow worker starting: feed={} data_dir={} variants={:?} (read-only)",
        feed_path,
        data_dir.display(),
        VARIANTS
    );
    tokio::spawn(async move {
        let mut store = SwingFtmoShadowStore::load(&data_dir);
        // Fresh deployment: anchor to the latest closed bar so old feed bars are
        // not replayed as retroactive forward-shadow signals.
        if store.state.last_processed_m15_ts == 0 {
            if let Some(file) = load_exness_file(Path::new(&feed_path)) {
                let now_ms = Utc::now().timestamp_millis();
                if let Some(latest) = latest_closed_m15_ts(&file, now_ms) {
                    store.state.last_processed_m15_ts = latest;
                    store.state.updated_at = Some(Utc::now().to_rfc3339());
                    if let Err(err) = store.save_state() {
                        warn!("[SwingFTMO] initial save failed: {}", err);
                    }
                }
            }
        }
        *state.swing_ftmo_shadow.write().await = store.snapshot(true);
        let mut ticker = tokio::time::interval(Duration::from_secs(15));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let Some(file) = load_exness_file(Path::new(&feed_path)) else {
                continue;
            };
            let now_dt = Utc::now();
            if !file.is_fresh(now_dt, EXNESS_MAX_AGE_SECS) {
                debug!("[SwingFTMO] feed stale; skipping");
                continue;
            }
            let now_ms = now_dt.timestamp_millis();
            let m15 = exness_candles(&file, "M15", Timeframe::M15, 500);
            let Some(latest) = latest_closed_m15_ts(&file, now_ms) else {
                continue;
            };
            if latest <= store.state.last_processed_m15_ts {
                continue;
            }
            let h1 = exness_candles(&file, "H1", Timeframe::H1, 500);
            let h4 = exness_candles(&file, "H4", Timeframe::H4, 500);
            let d1 = exness_candles(&file, "D1", Timeframe::H4, 500);
            let pending: Vec<i64> = m15
                .iter()
                .filter(|c| {
                    c.timestamp > store.state.last_processed_m15_ts
                        && c.timestamp + M15_MS <= now_ms
                })
                .map(|c| c.timestamp)
                .collect();
            for bar_ts in pending {
                let Some(idx) = m15.iter().position(|c| c.timestamp == bar_ts) else {
                    continue;
                };
                let start = idx.saturating_sub(WINDOW_SIZE - 1);
                let window = &m15[start..=idx];
                let close_ms = bar_ts + M15_MS;
                let h1_closed = filter_closed(&h1, H1_MS, close_ms);
                let h4_closed = filter_closed(&h4, H4_MS, close_ms);
                let d1_closed = filter_closed(&d1, D1_MS, close_ms);
                match process_m15_bar(
                    &mut store, window, &h1_closed, &h4_closed, &d1_closed, bar_ts, now_dt,
                ) {
                    Ok(outcome) => {
                        let live_enabled = state.config.read().await.swing_ftmo_live_enabled;
                        if !live_enabled {
                            for rec in &outcome.new_records {
                                let (title, body) = shadow_open_notification(rec);
                                let _ = state
                                    .notifications
                                    .push_plain("scalp", "shadow", &title, &body, Some(&rec.id))
                                    .await;
                            }
                            for rec in &outcome.closed_records {
                                let (title, body) = shadow_close_notification(rec);
                                let _ = state
                                    .notifications
                                    .push_plain(
                                        "scalp",
                                        "shadow_outcome",
                                        &title,
                                        &body,
                                        Some(&rec.id),
                                    )
                                    .await;
                            }
                        }
                        if !outcome.new_records.is_empty() || !outcome.closed_records.is_empty() {
                            info!(
                                "[SwingFTMO] bar {} -> {} open, {} closed shadow record(s)",
                                bar_ts,
                                outcome.new_records.len(),
                                outcome.closed_records.len()
                            );
                        }
                    }
                    Err(err) => warn!("[SwingFTMO] process error: {}", err),
                }
            }
            *state.swing_ftmo_shadow.write().await = store.snapshot(true);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exness_feed::{ExnessBar, ExnessFile, ExnessTick};
    use std::collections::HashMap;

    fn candle(ts: i64, o: f64, h: f64, l: f64, c: f64) -> Candle {
        Candle {
            timestamp: ts,
            open: o,
            high: h,
            low: l,
            close: c,
            volume: 100.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }
    }

    fn sample_record(variant: &str, side: &str, accepted: bool) -> SwingFtmoRecord {
        let levels = build_levels(side, 2000.0, 1985.0, variant).unwrap();
        create_record(
            variant,
            &levels,
            1_700_000_000_000,
            "2026-12-21T00:00:00Z",
            accepted,
            None,
            None,
            None,
        )
    }

    #[test]
    fn test_cap_struct_variant_is_tracked_in_summary() {
        assert!(VARIANTS.contains(&"cap_struct_15"));
        let rec = sample_record("cap_struct_15", "BUY", true);
        let summary = compute_summary(std::slice::from_ref(&rec));
        assert!(summary["variants"]["cap_struct_15"]["raw"]["trades"]
            .as_u64()
            .is_some());
        assert_eq!(variant_label("cap_struct_15"), "Cap SL cấu trúc ≤ 15 giá");
    }

    #[test]
    fn test_variant_levels_filter_and_fixed() {
        assert!(build_levels("BUY", 2000.0, 1985.0, "filter_struct_15_20").is_some());
        assert!(build_levels("BUY", 2000.0, 1980.0, "filter_struct_15_20").is_some());
        assert!(build_levels("BUY", 2000.0, 1985.1, "filter_struct_15_20").is_none());
        assert!(build_levels("BUY", 2000.0, 1979.9, "filter_struct_15_20").is_none());
        let lv = build_levels("BUY", 2000.0, 1970.0, "fixed_sl_15").unwrap();
        assert!((lv.risk_points - 15.0).abs() < 1e-9);
        assert!((lv.tp1_r - 2.0).abs() < 1e-9);
        assert!((lv.tp2_r - 3.0).abs() < 1e-9);
        let sell = build_levels("SELL", 2000.0, 1990.0, "fixed_sl_15").unwrap();
        assert_eq!(sell.side, "SELL");
        assert!(sell.stop_loss > sell.entry);
        assert!(sell.take_profit_1 < sell.entry);
        assert!(sell.take_profit_2 < sell.take_profit_1);

        let inside_buy = build_levels("BUY", 2000.0, 1987.0, "cap_struct_15").unwrap();
        assert!((inside_buy.stop_loss - 1987.0).abs() < 1e-9);
        assert!((inside_buy.risk_points - 13.0).abs() < 1e-9);
        assert!((inside_buy.take_profit_1 - 2026.0).abs() < 1e-9);
        assert!((inside_buy.take_profit_2 - 2039.0).abs() < 1e-9);
        let wide_buy = build_levels("BUY", 2000.0, 1970.0, "cap_struct_15").unwrap();
        assert!((wide_buy.stop_loss - 1985.0).abs() < 1e-9);
        assert!((wide_buy.risk_points - 15.0).abs() < 1e-9);
        let inside_sell = build_levels("SELL", 2000.0, 2013.0, "cap_struct_15").unwrap();
        assert!((inside_sell.stop_loss - 2013.0).abs() < 1e-9);
        assert!((inside_sell.risk_points - 13.0).abs() < 1e-9);
        assert!((inside_sell.take_profit_1 - 1974.0).abs() < 1e-9);
        assert!((inside_sell.take_profit_2 - 1961.0).abs() < 1e-9);
        let wide_sell = build_levels("SELL", 2000.0, 2030.0, "cap_struct_15").unwrap();
        assert!((wide_sell.stop_loss - 2015.0).abs() < 1e-9);
        assert!((wide_sell.risk_points - 15.0).abs() < 1e-9);
    }

    #[test]
    fn test_outcome_standard_sl_first_tp1_then_sl_and_tp2() {
        let mut store = SwingFtmoShadowStore {
            data_dir: std::env::temp_dir().join("swing_ftmo_shadow_unit_test"),
            state: SwingFtmoShadowState::default(),
        };
        let r1 = sample_record("fixed_sl_15", "BUY", true);
        let r2 = sample_record("fixed_sl_15", "SELL", true);
        let r3 = sample_record("fixed_sl_15", "BUY", true);
        let mut r2 = r2;
        r2.ltf_bar_ts = r1.ltf_bar_ts + M15_MS;
        let mut r3 = r3;
        r3.ltf_bar_ts = r1.ltf_bar_ts + 2 * M15_MS;
        store.state.records = vec![r1.clone(), r2, r3];
        // Bar touches both SL and TP2 for BUY #1 -> SL wins (conservative).
        let bar = candle(r1.ltf_bar_ts + M15_MS, 2000.0, 2100.0, 1900.0, 2000.0);
        let closed = update_open_records(&mut store, &bar);
        assert!(!closed.is_empty());
        assert_eq!(store.state.records[0].status, "SL");
        assert_eq!(store.state.records[0].gross_r, Some(-1.0));
        // SELL #2: TP1 then later SL -> settles TP1 (+2R gross).
        let mut r = sample_record("fixed_sl_15", "SELL", true);
        r.ltf_bar_ts = 1_700_001_000_000;
        let r_ts = r.ltf_bar_ts;
        store.state.records = vec![r];
        let b1 = candle(r_ts + M15_MS, 2000.0, 2000.0, 1969.0, 1970.0); // TP1 at 1970
        update_open_records(&mut store, &b1);
        assert_eq!(store.state.records[0].status, "OPEN");
        assert!(store.state.records[0].tp1_hit);
        let b2 = candle(r_ts + 2 * M15_MS, 1970.0, 2016.0, 1970.0, 2000.0); // SL at 2015
        update_open_records(&mut store, &b2);
        assert_eq!(store.state.records[0].status, "TP1");
        assert!((store.state.records[0].gross_r.unwrap() - 2.0).abs() < 1e-9);
        assert!((store.state.records[0].net_r.unwrap() - (2.0 - 0.30 / 15.0)).abs() < 1e-9);
    }

    #[test]
    fn test_overlay_concurrent_and_daily_loss() {
        let mut rec = sample_record("fixed_sl_15", "BUY", true);
        rec.status = "OPEN".to_string();
        // 2023-11-15 10:13 UTC (~11:13 Prague) so all synthetic closes stay on one Prague day.
        rec.signal_close_ts = 1_700_043_200_000 + M15_MS;
        assert_eq!(
            overlay_block_reason(
                &[rec.clone()],
                "fixed_sl_15",
                "SELL",
                rec.signal_close_ts + M15_MS,
                15.0
            ),
            Some("concurrent".to_string())
        );
        let mut closed1 = rec.clone();
        closed1.status = "SL".to_string();
        closed1.net_r = Some(-1.0);
        closed1.closed_at_ms = Some(rec.signal_close_ts + M15_MS);
        let mut closed2 = closed1.clone();
        closed2.id = "SWFTMO-second".to_string();
        closed2.closed_at_ms = Some(rec.signal_close_ts + 5 * M15_MS);
        closed2.signal_close_ts = rec.signal_close_ts + 4 * M15_MS;
        let decision = rec.signal_close_ts + 10 * M15_MS;
        assert_eq!(
            overlay_block_reason(&[closed1, closed2], "fixed_sl_15", "SELL", decision, 15.0),
            Some("daily_loss".to_string())
        );
    }

    #[test]
    fn test_overlay_is_scoped_per_variant() {
        let mut filter = sample_record("filter_struct_15_20", "BUY", true);
        filter.status = "OPEN".to_string();
        filter.signal_close_ts = 1_700_043_200_000 + M15_MS;
        let decision = filter.signal_close_ts + M15_MS;
        assert_eq!(
            overlay_block_reason(
                std::slice::from_ref(&filter),
                "filter_struct_15_20",
                "SELL",
                decision,
                15.0,
            ),
            Some("concurrent".to_string())
        );
        assert_eq!(
            overlay_block_reason(
                std::slice::from_ref(&filter),
                "fixed_sl_15",
                "SELL",
                decision,
                15.0,
            ),
            None,
            "an open filter_struct trade must not block the independent fixed_sl_15 variant"
        );
    }

    #[test]
    fn test_blocked_raw_outcome_is_labelled_and_excluded_from_guarded() {
        let mut rec = sample_record("fixed_sl_15", "SELL", false);
        rec.status = "TP2".to_string();
        rec.blocked_reason = Some("concurrent".to_string());
        rec.closed_at = Some("2026-12-22T13:15:00+00:00".to_string());
        rec.closed_at_ms = Some(rec.signal_close_ts + M15_MS);
        rec.gross_r = Some(3.0);
        rec.net_r = Some(3.0 - 0.30 / 15.0);
        rec.net_r_stress = Some(3.0 - 0.50 / 15.0);
        let (title, body) = shadow_close_notification(&rec);
        assert!(title.contains("RAW OUTCOME"), "got title: {title}");
        assert!(
            body.to_lowercase().contains("raw") && body.to_lowercase().contains("guardrail"),
            "got body: {body}"
        );
        let summary = compute_summary(std::slice::from_ref(&rec));
        let fixed = &summary["variants"]["fixed_sl_15"];
        assert_eq!(fixed["guarded"]["trades"].as_u64(), Some(0));
        assert_eq!(fixed["raw"]["trades"].as_u64(), Some(1));
        assert!(
            (fixed["raw"]["netR"].as_f64().unwrap() - rec.net_r.unwrap()).abs() < 1e-9,
            "raw stats should include blocked hypothetical outcome"
        );
    }

    #[test]
    fn test_store_roundtrip_and_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SwingFtmoShadowStore::load(dir.path());
        assert_eq!(store.state.records.len(), 0);
        let mut rec = sample_record("filter_struct_15_20", "BUY", true);
        rec.status = "TP2".to_string();
        rec.gross_r = Some(3.0);
        rec.net_r = Some(3.0 - 0.30 / 15.0);
        rec.net_r_stress = Some(3.0 - 0.50 / 15.0);
        rec.closed_at_ms = Some(rec.ltf_bar_ts + 5 * M15_MS);
        store.state.records.push(rec.clone());
        store.state.last_processed_m15_ts = rec.ltf_bar_ts;
        store.save_state().unwrap();
        store
            .append_journal(&json!({"event":"open","record":rec}))
            .unwrap();
        let loaded = SwingFtmoShadowStore::load(dir.path());
        assert_eq!(loaded.state.records.len(), 1);
        assert_eq!(loaded.state.last_processed_m15_ts, rec.ltf_bar_ts);
        let snap = loaded.snapshot(true);
        assert_eq!(snap.mode, "shadow_readonly");
        assert_eq!(snap.total_records, 1);
        assert_eq!(snap.records[0].variant, "filter_struct_15_20");
        let limited = snap.with_limit(1);
        assert_eq!(limited.records.len(), 1);
        assert!(SwingFtmoShadowStore::journal_path(dir.path()).exists());
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn test_latest_closed_m15_skips_forming_bar() {
        let mut timeframes = HashMap::new();
        timeframes.insert(
            "M15".to_string(),
            vec![
                ExnessBar {
                    t: 1000,
                    o: 1.0,
                    h: 1.0,
                    l: 1.0,
                    c: 1.0,
                    v: 1.0,
                },
                ExnessBar {
                    t: 1900,
                    o: 1.0,
                    h: 1.0,
                    l: 1.0,
                    c: 1.0,
                    v: 1.0,
                },
            ],
        );
        let file = ExnessFile {
            symbol: "XAUUSD".to_string(),
            server: "test".to_string(),
            updated_at: String::new(),
            tick: None::<ExnessTick>,
            timeframes,
        };
        let now_ms = 1900 * 1000 + 10 * 60 * 1000; // forming bar not closed yet
        assert_eq!(latest_closed_m15_ts(&file, now_ms), Some(1000 * 1000));
    }
}
