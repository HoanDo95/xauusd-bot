//! Shadow persistence + read-only API snapshot for Top-Down PA V2
//! (anchored daily/weekly Volume Profile + 3 playbooks).
//! Never touches live signals, notifications, quota or broker execution.

use crate::models::Candle;
use crate::topdown_pa::{TopDownConfig, VpRecord, VpState, VpTpMode, M15_MS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const RECENT_LIMIT: usize = 200;
pub const MAX_STORED_RECORDS: usize = 500;
pub const M15_HISTORY_LIMIT: usize = 2600;
const STATE_FILE: &str = "topdown_v2_shadow_state.json";
const JOURNAL_FILE: &str = "topdown_v2_shadow_journal.jsonl";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopDownApiSnapshot {
    pub mode: String,
    pub enabled: bool,
    pub updated_at: Option<String>,
    pub state: VpState,
    pub config: TopDownConfig,
    pub total_records: usize,
    pub summary: Value,
    pub records: Vec<VpRecord>,
}

impl Default for TopDownApiSnapshot {
    fn default() -> Self {
        Self {
            mode: "shadow".to_string(),
            enabled: false,
            updated_at: None,
            state: VpState::default(),
            config: TopDownConfig::default(),
            total_records: 0,
            summary: json!({}),
            records: Vec::new(),
        }
    }
}

impl TopDownApiSnapshot {
    pub fn with_limit(&self, limit: usize) -> Self {
        let mut copy = self.clone();
        let max = limit.clamp(1, RECENT_LIMIT);
        if copy.records.len() > max {
            copy.records.truncate(max);
        }
        copy
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedState {
    version: u32,
    last_processed_ltf_bar_ts: i64,
    #[serde(default)]
    vp_state: VpState,
    updated_at: Option<String>,
    #[serde(default)]
    m15_history: Vec<Candle>,
    #[serde(default)]
    records: Vec<VpRecord>,
    #[serde(default)]
    total_records: usize,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            version: 2,
            last_processed_ltf_bar_ts: 0,
            vp_state: VpState::default(),
            updated_at: None,
            m15_history: Vec::new(),
            records: Vec::new(),
            total_records: 0,
        }
    }
}

pub struct TopDownShadowStore {
    data_dir: PathBuf,
    pub vp_state: VpState,
    pub last_processed_ltf_bar_ts: i64,
    pub updated_at: Option<String>,
    pub m15_history: Vec<Candle>,
    pub records: Vec<VpRecord>,
    pub total_records: usize,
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

impl TopDownShadowStore {
    pub fn state_path(data_dir: &Path) -> PathBuf {
        data_dir.join(STATE_FILE)
    }

    pub fn journal_path(data_dir: &Path) -> PathBuf {
        data_dir.join(JOURNAL_FILE)
    }

    pub fn load(data_dir: &Path) -> Self {
        let mut store = Self {
            data_dir: data_dir.to_path_buf(),
            vp_state: VpState::default(),
            last_processed_ltf_bar_ts: 0,
            updated_at: None,
            m15_history: Vec::new(),
            records: Vec::new(),
            total_records: 0,
        };
        if let Ok(raw) = fs::read_to_string(Self::state_path(data_dir)) {
            if let Ok(state) = serde_json::from_str::<PersistedState>(&raw) {
                store.vp_state = state.vp_state;
                store.last_processed_ltf_bar_ts = state.last_processed_ltf_bar_ts;
                store.updated_at = state.updated_at;
                store.m15_history = state.m15_history;
                store.records = state.records;
                store.total_records = state.total_records.max(store.records.len());
                store.trim_records();
            }
        }
        store
    }

    fn trim_records(&mut self) {
        if self.records.len() > MAX_STORED_RECORDS {
            let start = self.records.len() - MAX_STORED_RECORDS;
            self.records.drain(0..start);
        }
    }

    pub fn save_state(&self) -> Result<(), String> {
        let persisted = PersistedState {
            version: 2,
            last_processed_ltf_bar_ts: self.last_processed_ltf_bar_ts,
            vp_state: self.vp_state.clone(),
            updated_at: self.updated_at.clone(),
            m15_history: self.m15_history.clone(),
            records: self.records.clone(),
            total_records: self.total_records,
        };
        let bytes =
            serde_json::to_vec_pretty(&persisted).map_err(|e| format!("serialize state: {e}"))?;
        atomic_write(&Self::state_path(&self.data_dir), &bytes)
    }

    pub fn append_journal(&self, event: &Value) -> Result<(), String> {
        let journal = Self::journal_path(&self.data_dir);
        if let Some(parent) = journal.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create data dir: {e}"))?;
        }
        let line = serde_json::to_string(event).map_err(|e| format!("serialize event: {e}"))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&journal)
            .map_err(|e| format!("open journal: {e}"))?;
        writeln!(file, "{line}").map_err(|e| format!("append journal: {e}"))?;
        file.flush().map_err(|e| format!("flush journal: {e}"))?;
        Ok(())
    }

    /// Append a newly evaluated record (TRIGGERED or BLOCKED).
    pub fn push_record(&mut self, record: VpRecord) -> Result<(), String> {
        self.append_journal(&json!({"event": "open", "record": record}))?;
        self.total_records += 1;
        self.updated_at = Some(record.evaluated_at.clone());
        self.records.push(record);
        self.trim_records();
        Ok(())
    }

    pub fn push_m15_bars(&mut self, bars: &[Candle]) {
        let mut seen: HashMap<i64, Candle> = self
            .m15_history
            .iter()
            .cloned()
            .map(|c| (c.timestamp, c))
            .collect();
        for b in bars {
            seen.insert(b.timestamp, b.clone());
        }
        let mut all: Vec<Candle> = seen.into_values().collect();
        all.sort_by_key(|c| c.timestamp);
        if all.len() > M15_HISTORY_LIMIT {
            let start = all.len() - M15_HISTORY_LIMIT;
            all.drain(0..start);
        }
        self.m15_history = all;
    }

    pub fn merge_records(&mut self, incoming: &[VpRecord], append_journal: bool) {
        let mut idx: HashMap<String, usize> = self
            .records
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.clone(), i))
            .collect();
        for rec in incoming {
            if let Some(&i) = idx.get(&rec.id) {
                self.records[i] = rec.clone();
            } else {
                self.records.push(rec.clone());
                idx.insert(rec.id.clone(), self.records.len() - 1);
            }
            if append_journal {
                let _ = self.append_journal(&json!({"event": "update", "record": rec}));
            }
        }
        self.updated_at = incoming
            .last()
            .map(|r| r.evaluated_at.clone())
            .or_else(|| self.updated_at.clone());
        self.trim_records();
    }

    pub fn snapshot(&self, enabled: bool, config: &TopDownConfig) -> TopDownApiSnapshot {
        let mut records = self.records.clone();
        records.sort_by_key(|r| std::cmp::Reverse(r.ltf_bar_ts));
        let summary = compute_v2_summary(&self.records);
        TopDownApiSnapshot {
            mode: "shadow".to_string(),
            enabled,
            updated_at: self.updated_at.clone(),
            state: self.vp_state.clone(),
            config: config.clone(),
            total_records: self.total_records,
            summary,
            records,
        }
    }
}

fn compute_v2_summary(records: &[VpRecord]) -> Value {
    let mut by_playbook_wins: HashMap<&'static str, (usize, f64, f64, f64)> = HashMap::new();
    let mut by_playbook_open: HashMap<&'static str, usize> = HashMap::new();
    let mut by_playbook_blocked: HashMap<&'static str, usize> = HashMap::new();
    let mut total_triggered = 0usize;
    let mut total_blocked = 0usize;
    let mut total_closed = 0usize;
    for rec in records {
        let key = rec.playbook.as_str();
        if rec.decision != "TRIGGERED" {
            total_blocked += 1;
            *by_playbook_blocked.entry(key).or_insert(0) += 1;
        } else {
            total_triggered += 1;
        }
        if rec.outcome_r.is_some() {
            total_closed += 1;
            let entry = by_playbook_wins.entry(key).or_insert((0, 0.0, 0.0, 0.0));
            let r = rec.outcome_r.unwrap_or(0.0);
            entry.0 += 1;
            if r > 0.0 {
                entry.1 += r;
            } else if r < 0.0 {
                entry.2 += r;
            }
            entry.3 += r;
        } else if rec.status == "OPEN" || rec.status == "PENDING" {
            *by_playbook_open.entry(key).or_insert(0) += 1;
        }
    }
    let mut playbooks = serde_json::Map::new();
    for pb in ["BOUNCE_POC", "INSIDE_VA", "BREAKOUT_VA"] {
        let (closed, gp, gl, net) = by_playbook_wins
            .get(pb)
            .copied()
            .unwrap_or((0, 0.0, 0.0, 0.0));
        let pf = if gl < 0.0 {
            Some(gp / gl.abs())
        } else if gp > 0.0 {
            None
        } else {
            Some(0.0)
        };
        playbooks.insert(
            pb.to_string(),
            json!({
                "triggered": records.iter().filter(|r| r.playbook.as_str() == pb && r.decision == "TRIGGERED").count(),
                "blocked": by_playbook_blocked.get(pb).copied().unwrap_or(0),
                "open": by_playbook_open.get(pb).copied().unwrap_or(0),
                "closed": closed,
                "netR": net,
                "profitFactor": pf,
            }),
        );
    }
    json!({
        "totalTriggered": total_triggered,
        "totalBlocked": total_blocked,
        "totalClosed": total_closed,
        "playbooks": playbooks,
    })
}

fn vp_hit_stop(bar: &Candle, buy: bool, stop: f64) -> bool {
    if buy {
        bar.low <= stop
    } else {
        bar.high >= stop
    }
}

fn vp_hit_target(bar: &Candle, buy: bool, target: f64) -> bool {
    if buy {
        bar.high >= target
    } else {
        bar.low <= target
    }
}

fn vp_advance_record(rec: &mut VpRecord, bar: &Candle, cost_override: Option<f64>) {
    let Some(setup) = rec.setup.as_ref() else {
        return;
    };
    let buy = setup.side.as_str() == "BUY";
    let bar_close_ms = bar.timestamp + M15_MS;
    // Cost per side (entry already includes it in entry_fill; exit pays it too).
    let cost = cost_override.unwrap_or(rec.spread_usd / 2.0 + 0.05);
    if rec.decision == "TRIGGERED" && rec.status == "PENDING" {
        let fill = if buy {
            bar.open + cost
        } else {
            bar.open - cost
        };
        let invalid = if buy {
            fill <= setup.stop_loss || fill >= setup.take_profit_1
        } else {
            fill >= setup.stop_loss || fill <= setup.take_profit_1
        };
        if invalid || !fill.is_finite() {
            rec.status = "SKIPPED".to_string();
            rec.closed_at_ms = Some(bar_close_ms);
            return;
        }
        rec.entry_fill = Some(fill);
        rec.opened_at_ms = Some(bar.timestamp);
        rec.status = "OPEN".to_string();
    }
    if rec.status != "OPEN" {
        return;
    }
    let Some(fill) = rec.entry_fill else {
        return;
    };
    let risk = (fill - setup.stop_loss).abs();
    if risk <= 0.0 || !risk.is_finite() {
        rec.status = "SKIPPED".to_string();
        rec.closed_at_ms = Some(bar_close_ms);
        return;
    }
    let dir = if buy { 1.0 } else { -1.0 };
    let exit_fill = |price: f64| -> f64 {
        if buy {
            price - cost
        } else {
            price + cost
        }
    };
    let tp1_r = dir * (exit_fill(setup.take_profit_1) - fill) / risk;
    let tp2_r = dir * (exit_fill(setup.take_profit_2) - fill) / risk;
    let runner = setup.tp_mode == VpTpMode::Tp1Runner;
    // BE stop offset by exit cost so a BE exit nets 0R on the runner leg.
    let be_stop = fill + dir * cost;
    let current_stop = if runner && rec.tp1_hit {
        be_stop
    } else {
        setup.stop_loss
    };
    let stop_gap = if buy {
        bar.open <= current_stop
    } else {
        bar.open >= current_stop
    };
    if stop_gap || vp_hit_stop(bar, buy, current_stop) {
        let raw_exit = if stop_gap { bar.open } else { current_stop };
        let stop_r = dir * (exit_fill(raw_exit) - fill) / risk;
        if runner && rec.tp1_hit {
            rec.status = "BE".to_string();
            rec.outcome_r = Some(0.5 * tp1_r + 0.5 * stop_r);
        } else {
            rec.status = "SL".to_string();
            rec.outcome_r = Some(stop_r);
        }
        rec.closed_at_ms = Some(bar_close_ms);
        return;
    }
    if !runner {
        if vp_hit_target(bar, buy, setup.take_profit_1) {
            rec.status = "TP1".to_string();
            rec.outcome_r = Some(tp1_r);
            rec.closed_at_ms = Some(bar_close_ms);
        }
        return;
    }
    if !rec.tp1_hit && vp_hit_target(bar, buy, setup.take_profit_1) {
        rec.tp1_hit = true;
    }
    if rec.tp1_hit && vp_hit_target(bar, buy, setup.take_profit_2) {
        rec.status = "TP2".to_string();
        rec.outcome_r = Some(0.5 * tp1_r + 0.5 * tp2_r);
        rec.closed_at_ms = Some(bar_close_ms);
    }
}

/// Update PENDING/OPEN records with a newly closed M15 bar. Returns changes
/// (records whose state/outcome changed) for journaling / snapshot refresh.
pub fn advance_shadow_records(store: &mut TopDownShadowStore, bar: &Candle) -> Vec<VpRecord> {
    let mut changed = Vec::new();
    for rec in store.records.iter_mut() {
        let before_status = rec.status.clone();
        let before_outcome = rec.outcome_r;
        vp_advance_record(rec, bar, None);
        if rec.status != before_status || rec.outcome_r != before_outcome {
            changed.push(rec.clone());
        }
    }
    for rec in &changed {
        if rec.status != "PENDING" && rec.outcome_r.is_some() {
            let _ = store.append_journal(&json!({"event": "close", "record": rec}));
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Timeframe;
    use crate::topdown_pa::{
        GuardrailEvaluation, Side, VpPlaybook, VpProfile, VpProfileKind, VpSetup, VpTrendContext,
    };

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

    fn sample_record(id: &str, buy: bool) -> VpRecord {
        let side = if buy { Side::Buy } else { Side::Sell };
        let entry = 2000.0;
        let sl = if buy { 1995.0 } else { 2005.0 };
        let tp1 = if buy { 2010.0 } else { 1990.0 };
        let tp2 = if buy { 2015.0 } else { 1985.0 };
        VpRecord {
            id: id.to_string(),
            evaluated_at: "2026-12-21T00:00:00Z".to_string(),
            ltf_bar_ts: 1_700_000_000_000,
            playbook: VpPlaybook::BreakoutVa,
            side,
            decision: "TRIGGERED".to_string(),
            confirmation: "CLOSE_BREAKOUT_VOLUME".to_string(),
            failed_gates: Vec::new(),
            reference: VpProfile {
                kind: VpProfileKind::Daily,
                source: "test".to_string(),
                window_start_utc_ms: 0,
                window_end_utc_ms: 86_400_000,
                reference_date_utc: "2026-12-21".to_string(),
                bars_used: 96,
                bins: 24,
                histogram: vec![1.0; 24],
                poc: 2000.0,
                vah: 2010.0,
                val: 1990.0,
                min_low: 1985.0,
                max_high: 2015.0,
            },
            trend: VpTrendContext {
                h4_bias: crate::topdown_pa::BiasRegime::Bullish,
                h4_ema50: 2000.0,
                h4_ema200: 1980.0,
                h4_slope_3: 1.0,
                h4_atr14: 20.0,
                h1_bias: crate::topdown_pa::BiasRegime::Bullish,
                h1_ema50: 2000.0,
                h1_ema200: 1990.0,
                h1_slope_3: 0.5,
                h1_atr14: 10.0,
                trend: "BULL".to_string(),
            },
            price_location: "ABOVE_VAH".to_string(),
            atr14_m15: 5.0,
            volume_ratio: Some(1.5),
            spread_usd: 0.25,
            guardrails: GuardrailEvaluation::default(),
            setup: Some(VpSetup {
                playbook: VpPlaybook::BreakoutVa,
                side,
                entry,
                stop_loss: sl,
                take_profit_1: tp1,
                take_profit_2: tp2,
                risk_distance: (entry - sl).abs(),
                reward_tp1: (tp1 - entry).abs(),
                reward_tp2: (tp2 - entry).abs(),
                rr_tp1: 2.0,
                rr_tp2: 3.0,
                risk_usd: 70.0,
                lot: 0.14,
                trigger_type: "BREAKOUT_RETEST".to_string(),
                confirmation: "BULLISH_REJECTION".to_string(),
                tp_mode: VpTpMode::Tp1Runner,
                min_rr: 2.0,
            }),
            status: "PENDING".to_string(),
            entry_fill: None,
            opened_at_ms: None,
            closed_at_ms: None,
            tp1_hit: false,
            outcome_r: None,
        }
    }

    #[test]
    fn test_store_roundtrip_snapshot_and_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TopDownShadowStore::load(dir.path());
        assert_eq!(store.total_records, 0);
        store.push_record(sample_record("VP2-A", true)).unwrap();
        store.push_m15_bars(&[candle(1000, 1.0, 1.0, 1.0, 1.0)]);
        store.last_processed_ltf_bar_ts = 1000;
        store.save_state().unwrap();
        let loaded = TopDownShadowStore::load(dir.path());
        assert_eq!(loaded.total_records, 1);
        assert_eq!(loaded.records.len(), 1);
        assert_eq!(loaded.records[0].id, "VP2-A");
        assert_eq!(loaded.m15_history.len(), 1);
        let snap = loaded.snapshot(true, &TopDownConfig::default());
        assert_eq!(snap.mode, "shadow");
        assert_eq!(snap.total_records, 1);
        assert_eq!(snap.records.len(), 1);
        assert!(snap.summary["playbooks"]["BREAKOUT_VA"].is_object());
        let limited = snap.with_limit(0);
        assert_eq!(limited.records.len(), 1);
        assert!(TopDownShadowStore::journal_path(dir.path()).exists());
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn test_advance_pending_open_sl_tp1_tp2() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TopDownShadowStore::load(dir.path());
        store.push_record(sample_record("VP2-B", true)).unwrap();
        let t0 = 1_700_000_000_000 + M15_MS;
        // Next bar opens 2001; fill = 2001 + 0.175 = 2001.175; no SL/TP yet.
        advance_shadow_records(&mut store, &candle(t0, 2001.0, 2003.0, 2000.0, 2002.0));
        assert_eq!(store.records[0].status, "OPEN");
        let fill = store.records[0].entry_fill.unwrap();
        assert!((fill - 2001.175).abs() < 1e-9);
        // TP1 hit -> tp1_hit true for runner.
        advance_shadow_records(
            &mut store,
            &candle(t0 + M15_MS, 2002.0, 2011.0, 2001.0, 2010.0),
        );
        assert!(store.records[0].tp1_hit);
        assert_eq!(store.records[0].status, "OPEN");
        // TP2 hit -> closed TP2 with 50/50 R.
        advance_shadow_records(
            &mut store,
            &candle(t0 + 2 * M15_MS, 2010.0, 2016.0, 2009.0, 2015.0),
        );
        assert_eq!(store.records[0].status, "TP2");
        assert!(store.records[0].outcome_r.unwrap() > 1.8);
        assert!(store.records[0].closed_at_ms.is_some());

        // Second record: SL before TP -> -1R.
        let mut store2 = TopDownShadowStore::load(dir.path());
        store2.records.clear();
        store2.push_record(sample_record("VP2-C", true)).unwrap();
        advance_shadow_records(&mut store2, &candle(t0, 2001.0, 2003.0, 2000.0, 2002.0));
        advance_shadow_records(
            &mut store2,
            &candle(t0 + M15_MS, 2000.0, 2001.0, 1994.0, 1995.0),
        );
        assert_eq!(store2.records[0].status, "SL");
        // SL exit includes exit cost: roughly -(1 + cost/risk), worse than -1R.
        let sl_r = store2.records[0].outcome_r.unwrap();
        assert!(sl_r < -1.0 && sl_r > -1.1, "sl_r={sl_r}");
    }

    #[test]
    fn test_summary_computes_closed_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TopDownShadowStore::load(dir.path());
        let mut r1 = sample_record("1", true);
        r1.status = "TP2".to_string();
        r1.outcome_r = Some(2.5);
        let mut r2 = sample_record("2", true);
        r2.status = "SL".to_string();
        r2.outcome_r = Some(-1.0);
        store.records = vec![r1, r2];
        let snap = store.snapshot(true, &TopDownConfig::default());
        let pb = &snap.summary["playbooks"]["BREAKOUT_VA"];
        assert_eq!(pb["closed"], 2);
        assert!((pb["netR"].as_f64().unwrap() - 1.5).abs() < 1e-9);
        assert!(pb["profitFactor"].as_f64().unwrap() > 2.0);
    }
}
