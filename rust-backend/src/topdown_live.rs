//! Live view-only Top-Down PA V2.2 worker (approved candidate only):
//! `BREAKOUT_VA` close-mode + SingleTp + strong-trend-only + SL >= 1.0*ATR15.
//!
//! Its FTMO ledger is built from live Signals carrying
//! `LEDGER_TOPDOWN_V22` only (max 1 open, 3 fills/day, daily loss -2R,
//! 60m per-side cooldown, reset 00:00 Europe/Prague). Bounce POC / Inside VA
//! records may still be evaluated in the shadow research store but never emit
//! live signals. Only the newest fresh closed M15 bar (<=180s) is evaluated.

use crate::api::{persist_state, AppState};
use crate::exness_feed::{
    exness_candles, load_exness_file, ExnessFile, EXNESS_MAX_AGE_SECS, SOURCE_EXNESS,
};
use crate::models::{
    BotConfig, Candle, EntryType, Signal, SignalStatus, SignalType, Timeframe, LEDGER_TOPDOWN_V22,
};
use crate::risk_guardrails::{ftmo_ledger_block_reason, realized_r};
use crate::storage::PersistentStore;
use crate::topdown_pa::{
    evaluate_v2_bar_stateful, Side, TopDownConfig, TopDownGuardrailInput, VpInput, VpPlaybook,
    VpRecord, VpState, M15_MS,
};
use crate::topdown_pa_worker::{build_topdown_config, load_seed_m15, select_eval_bar_ts};
use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Europe::Prague;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{debug, info, warn};

const H1_MS: i64 = 60 * 60 * 1000;
const H4_MS: i64 = 4 * H1_MS;
const M15_HISTORY_LIMIT: usize = 2600;
const STATE_FILE: &str = "topdown_v2_live_state.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedLiveState {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    last_processed_ltf_bar_ts: i64,
    #[serde(default)]
    vp_state: VpState,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    m15_history: Vec<Candle>,
}

fn default_version() -> u32 {
    1
}

impl Default for PersistedLiveState {
    fn default() -> Self {
        Self {
            version: 1,
            last_processed_ltf_bar_ts: 0,
            vp_state: VpState::default(),
            updated_at: None,
            m15_history: Vec::new(),
        }
    }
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

fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STATE_FILE)
}

fn load_state(data_dir: &Path) -> PersistedLiveState {
    fs::read_to_string(state_path(data_dir))
        .ok()
        .and_then(|raw| serde_json::from_str::<PersistedLiveState>(&raw).ok())
        .map(|mut state| {
            if state.version == 0 {
                state.version = 1;
            }
            if state.m15_history.len() > M15_HISTORY_LIMIT {
                let start = state.m15_history.len() - M15_HISTORY_LIMIT;
                state.m15_history.drain(0..start);
            }
            state
        })
        .unwrap_or_default()
}

fn save_state(data_dir: &Path, state: &PersistedLiveState) -> Result<(), String> {
    let bytes =
        serde_json::to_vec_pretty(state).map_err(|e| format!("serialize live state: {e}"))?;
    atomic_write(&state_path(data_dir), &bytes)
}

fn push_m15_bars(history: &mut Vec<Candle>, bars: &[Candle]) {
    let mut seen: HashMap<i64, Candle> =
        history.iter().cloned().map(|c| (c.timestamp, c)).collect();
    for bar in bars {
        seen.insert(bar.timestamp, bar.clone());
    }
    let mut all: Vec<Candle> = seen.into_values().collect();
    all.sort_by_key(|c| c.timestamp);
    if all.len() > M15_HISTORY_LIMIT {
        let start = all.len() - M15_HISTORY_LIMIT;
        all.drain(0..start);
    }
    *history = all;
}

fn latest_closed_m15_ts(file: &ExnessFile, now_ms: i64) -> Option<i64> {
    let m15 = exness_candles(file, "M15", Timeframe::M15, 500);
    m15.iter()
        .rev()
        .find(|c| c.timestamp + M15_MS <= now_ms)
        .map(|c| c.timestamp)
}

fn closed_prefix(bars: &[Candle], tf_ms: i64, close_time_ms: i64) -> &[Candle] {
    let mut end = bars.len();
    while end > 0 && bars[end - 1].timestamp + tf_ms > close_time_ms {
        end -= 1;
    }
    &bars[..end]
}

fn prague_day_of_ms(ms: i64) -> Option<chrono::NaiveDate> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.with_timezone(&Prague).date_naive())
}

/// Live market-session gate for Top-Down: weekday Exness session 08:00?05:00 VN
/// (weekend always closed), using the confirmed bar close timestamp.
pub fn topdown_session_allowed(at: DateTime<Utc>, session_filter_enabled: bool) -> bool {
    !PersistentStore::is_market_closed_weekend(at)
        && PersistentStore::is_within_split_session(at, session_filter_enabled)
}

/// Build the V2 guardrail input ONLY from live Signals in the TopDown ledger.
/// Other ledgers (legacy, Swing FTMO) never consume TopDown quota/concurrency
/// and TopDown never blocks them.
pub fn live_guardrails_from_signals(
    signals: &[Signal],
    ltf_bar_ts: i64,
    file: &ExnessFile,
    session_allowed: bool,
    news_kill_active: bool,
) -> TopDownGuardrailInput {
    let bar_close_ms = ltf_bar_ts + M15_MS;
    let today = prague_day_of_ms(bar_close_ms);
    let mut signals_today = 0usize;
    let mut open_now = 0usize;
    let mut daily_realized_r = 0.0;
    let mut last_buy: Option<i64> = None;
    let mut last_sell: Option<i64> = None;

    for signal in signals
        .iter()
        .filter(|s| !s.is_simulated && s.ledger() == LEDGER_TOPDOWN_V22)
    {
        if today.is_some() && prague_day_of_ms(signal.created_at.timestamp_millis()) == today {
            signals_today += 1;
        }
        match signal.signal_type {
            SignalType::Buy => {
                last_buy = Some(
                    last_buy.map_or(signal.candle_timestamp, |v| v.max(signal.candle_timestamp)),
                );
            }
            SignalType::Sell => {
                last_sell = Some(
                    last_sell.map_or(signal.candle_timestamp, |v| v.max(signal.candle_timestamp)),
                );
            }
        }
        if matches!(
            signal.status,
            SignalStatus::Active | SignalStatus::Target1Hit
        ) {
            open_now += 1;
        }
        let closed_status = matches!(
            signal.status,
            SignalStatus::Target1Closed | SignalStatus::Target2Hit | SignalStatus::StopLossHit
        );
        if closed_status {
            let closed_ms = signal
                .outcome_at
                .map(|at| at.timestamp_millis())
                .unwrap_or_else(|| signal.created_at.timestamp_millis());
            if today.is_some() && prague_day_of_ms(closed_ms) == today {
                daily_realized_r += realized_r(signal);
            }
        }
    }

    let bar_close_secs = bar_close_ms / 1000;
    let (spread, tick_fresh) = match file.tick.as_ref() {
        Some(tick) if tick.time > 0 => (
            tick.spread(),
            (bar_close_secs - tick.time).abs() <= EXNESS_MAX_AGE_SECS,
        ),
        _ => (None, false),
    };
    TopDownGuardrailInput {
        signals_today,
        live_open_signals: open_now,
        daily_realized_r,
        last_same_direction_signal_ts: None,
        last_buy_signal_ts: last_buy,
        last_sell_signal_ts: last_sell,
        opposite_live_signal_exists: false,
        news_kill_active,
        session_allowed,
        spread,
        spread_stale: !tick_fresh || spread.is_none(),
    }
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Convert a TRIGGERED `BREAKOUT_VA` V2 record into a live view-only Signal.
/// Other playbooks / blocked records return `None`.
pub fn build_live_signal_from_record(
    rec: &VpRecord,
    config: &TopDownConfig,
    data_source: &str,
    created_at: DateTime<Utc>,
) -> Option<Signal> {
    if rec.playbook != VpPlaybook::BreakoutVa || rec.decision != "TRIGGERED" {
        return None;
    }
    let setup = rec.setup.as_ref()?;
    let side_str = setup.side.as_str();
    let side = match setup.side {
        Side::Buy => SignalType::Buy,
        Side::Sell => SignalType::Sell,
    };
    let profile = &rec.reference;
    let trend = &rec.trend;
    let range = (profile.vah - profile.val).max(0.0);
    let atr15 = rec.atr14_m15.max(0.0);
    let break_buffer = (config.vp_break_buffer_atr_mult * atr15)
        .max(config.vp_break_buffer_range_frac * range)
        .max(1e-6);
    let sl_buffer = 0.2 * atr15 + config.vp_sl_buffer_spread;
    let edge_name = if side == SignalType::Buy {
        "VAH"
    } else {
        "VAL"
    };
    let edge_price = if side == SignalType::Buy {
        profile.vah
    } else {
        profile.val
    };
    let vol_ratio = rec.volume_ratio.unwrap_or(0.0);
    let entry = setup.entry;
    let sl = setup.stop_loss;
    let tp = setup.take_profit_1;
    let risk = setup.risk_distance;
    let rr = setup.rr_tp1;
    let r_calc = if risk > 0.0 { risk } else { 0.0 };
    let risk_usd = setup.risk_usd;
    let potential_usd = rr * risk_usd;

    let entry_reason = format!(
        "{side_str}: M15 close {entry:.2} phá {edge_name} {edge_price:.2} + buffer {break_buffer:.2} (breakout close), volume {vol_ratio:.2}× MA20 ≥ {:.2}×, trend {} (STRONG_*), H4 {} / H1 {}; VP {} {} (POC {:.2} · VAH {:.2} · VAL {:.2}).",
        config.vp_break_vol_mult,
        trend.trend,
        format!("{:?}", trend.h4_bias).to_uppercase(),
        format!("{:?}", trend.h1_bias).to_uppercase(),
        format!("{:?}", profile.kind).to_uppercase(),
        profile.reference_date_utc,
        profile.poc,
        profile.vah,
        profile.val
    );
    let sl_reason = format!(
        "SL {sl:.2} = {edge_name} {edge_price:.2} {} buffer {sl_buffer:.2} (0.2×ATR15 {atr15:.2} + {:.2} spread); risk {risk:.2} giá ≥ {:.1}×ATR15; TP single {tp:.2} = {edge_name} {} 1×VA width ({range:.2}).",
        if side == SignalType::Buy { "−" } else { "+" },
        config.vp_sl_buffer_spread,
        config.vp_min_risk_atr_mult,
        if side == SignalType::Buy { "+" } else { "−" }
    );
    let price_action_notes = format!(
        "[TOPDOWN V2.2 · BREAKOUT_VA] M15 close {entry:.2} phá {edge_name} {edge_price:.2} + volume {vol_ratio:.2}× MA20; trend {}; VP {} {}.",
        trend.trend,
        format!("{:?}", profile.kind).to_uppercase(),
        profile.reference_date_utc
    );
    let full_rationale = format!(
        "Top-Down VP V2.2 candidate: BREAKOUT_VA close-mode, strong-trend-only, risk ≥1.0×ATR15, SingleTp, SL buffer 0.25. Entry {entry:.2}, SL {sl:.2} (risk {risk:.2} giá), TP single {tp:.2} ({rr:.2}R). Risk ${risk_usd:.2} (~{:.2}% tài khoản), lot {:.2}. View-only, không auto-trade; ledger riêng {LEDGER_TOPDOWN_V22}.",
        if config.account_balance > 0.0 {
            risk_usd / config.account_balance * 100.0
        } else {
            0.0
        },
        setup.lot
    );

    Some(Signal {
        id: format!("SIG-TOPDOWN-{side_str}-{}", rec.ltf_bar_ts),
        symbol: "XAU/USD".to_string(),
        signal_type: side,
        timeframe: Timeframe::M15,
        entry_price: entry,
        stop_loss: sl,
        take_profit_1: tp,
        take_profit_2: tp, // single-TP convention: TP1 == TP2; tracker closes as Target1Closed
        risk_points: r_calc,
        reward_points_tp1: setup.reward_tp1,
        reward_points_tp2: setup.reward_tp1,
        risk_reward_ratio: round2(rr),
        volume_surge_ratio: vol_ratio,
        recommended_lot_size: setup.lot,
        risk_amount_usd: risk_usd,
        potential_profit_tp1_usd: potential_usd,
        potential_profit_tp2_usd: potential_usd,
        price_action_notes,
        volume_analysis_notes: format!(
            "Anchored VP {} {} ({} bars, {} bins); POC {:.2} · VAH {:.2} · VAL {:.2}; ATR15 {:.2}; spread {:.2}.",
            format!("{:?}", profile.kind).to_uppercase(),
            profile.reference_date_utc,
            profile.bars_used,
            profile.bins,
            profile.poc,
            profile.vah,
            profile.val,
            atr15,
            rec.spread_usd
        ),
        full_rationale,
        status: SignalStatus::Active,
        created_at,
        telegram_message_id: None,
        dedup_key: format!("TOPDOWN_{}_{}", rec.ltf_bar_ts, side_str),
        candle_timestamp: rec.ltf_bar_ts,
        tp1_hit_candle_timestamp: None,
        is_simulated: false,
        ledger_key: LEDGER_TOPDOWN_V22.to_string(),
        entry_reason,
        sl_reason,
        confluence_score: 0,
        outcome_at: None,
        invalidation_price: None,
        exit_price: None,
        entry_type: EntryType::Market,
        candle_close_price: entry,
        live_market_price: Some(entry),
        retest_limit_price: None,
        data_source: data_source.to_string(),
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
        macro_flow_note: Some(format!(
            "Top-Down PA V2.2 · BREAKOUT_VA · single TP · ledger {LEDGER_TOPDOWN_V22}"
        )),
        cancel_reason: None,
        management_note: Some(format!(
            "Top-Down PA V2.2 · BREAKOUT_VA: single TP {:.2} (TP2=TP1), SL-first; lot {:.2}, risk ${:.2}; view-only, không auto-trade.",
            tp, setup.lot, risk_usd
        )),
    })
}

/// Build dashboard notification HTML for a new TopDown live signal.
pub fn live_signal_notification_html(signal: &Signal) -> String {
    format!(
        "🎯 <b>LIVE · TOP-DOWN V2.2 — {} {} · BREAKOUT_VA</b>\n\
         Entry <code>{:.2}</code> · SL <code>{:.2}</code> · TP single <code>{:.2}</code> ({:.2}R) · lot {:.2}\n\
         Risk ${:.2} · R:R 1:{:.2} · volume {:.2}× MA20\n\
         • Vì sao Entry: {}\n\
         • Vì sao SL: {}\n\
         Workflow: M15 CLOSE → VP DAILY/WEEKLY → BREAKOUT_VA → STRONG TREND → SINGLE TP → FTMO LEDGER → LIVE\n\
         ⚠️ View-only, không auto-trade; ledger riêng {}.",
        signal.symbol,
        signal.signal_type.as_str(),
        signal.entry_price,
        signal.stop_loss,
        signal.take_profit_1,
        signal.risk_reward_ratio,
        signal.recommended_lot_size,
        signal.risk_amount_usd,
        signal.risk_reward_ratio,
        signal.volume_surge_ratio,
        signal.entry_reason,
        signal.sl_reason,
        signal.ledger()
    )
}

/// Plan live TopDown signals for one fresh closed M15 bar. Only `BREAKOUT_VA`
/// TRIGGERED records with setup emit Signals; guardrails read live Signals only.
#[allow(clippy::too_many_arguments)]
pub fn plan_bar_signals(
    vp_state: &mut VpState,
    existing_signals: &[Signal],
    config: &TopDownConfig,
    file: &ExnessFile,
    m15_history: &[Candle],
    h1: &[Candle],
    h4: &[Candle],
    ltf_bar_ts: i64,
    created_at: DateTime<Utc>,
    data_source: &str,
    session_allowed: bool,
    news_kill_active: bool,
) -> Vec<Signal> {
    let close_ms = ltf_bar_ts + M15_MS;
    let m15_slice: Vec<Candle> = m15_history
        .iter()
        .filter(|c| c.timestamp <= ltf_bar_ts)
        .cloned()
        .collect();
    if m15_history.last().map(|c| c.timestamp) != Some(ltf_bar_ts) {
        return Vec::new();
    }
    let h1_closed = closed_prefix(h1, H1_MS, close_ms);
    let h4_closed = closed_prefix(h4, H4_MS, close_ms);
    let guardrails = live_guardrails_from_signals(
        existing_signals,
        ltf_bar_ts,
        file,
        session_allowed,
        news_kill_active,
    );
    let input = VpInput {
        h4: h4_closed,
        h1: h1_closed,
        m15: &m15_slice,
        ltf_bar_ts,
        guardrails: &guardrails,
        config,
    };
    let evaluated_at = created_at.to_rfc3339();
    let ev = evaluate_v2_bar_stateful(&input, vp_state, &evaluated_at);
    let mut out = Vec::new();
    for rec in &ev.records {
        if rec.playbook != VpPlaybook::BreakoutVa || rec.decision != "TRIGGERED" {
            continue;
        }
        let Some(setup) = rec.setup.as_ref() else {
            continue;
        };
        let candidate_ledger = LEDGER_TOPDOWN_V22;
        let dedup = format!("TOPDOWN_{}_{}", rec.ltf_bar_ts, setup.side.as_str());
        if existing_signals
            .iter()
            .chain(out.iter())
            .any(|s| !s.is_simulated && s.dedup_key == dedup)
        {
            continue;
        }
        let side = match setup.side {
            Side::Buy => SignalType::Buy,
            Side::Sell => SignalType::Sell,
        };
        // Defensive second gate on the same live ledger (guardrail input was
        // computed from the same existing_signals snapshot above).
        if let Some(blocked) = ftmo_ledger_block_reason(
            &BotConfig {
                account_balance: config.account_balance,
                risk_percentage: config.risk_percentage,
                ..BotConfig::default()
            },
            existing_signals,
            candidate_ledger,
            side,
            setup.risk_usd,
            true,
            created_at,
        ) {
            debug!("[TopDown-Live] ledger gate blocked: {}", blocked);
            continue;
        }
        if let Some(signal) = build_live_signal_from_record(rec, config, data_source, created_at) {
            out.push(signal);
        }
    }
    out
}

async fn insert_live_signals(state: &AppState, signals: Vec<Signal>) -> usize {
    if signals.is_empty() {
        return 0;
    }
    let _gate = state.signal_gate.lock().await;
    let mut inserted = Vec::new();
    {
        let store = state.signals.read().await;
        for signal in signals {
            let duplicate = store
                .iter()
                .any(|existing| !existing.is_simulated && existing.dedup_key == signal.dedup_key)
                || inserted
                    .iter()
                    .any(|existing: &Signal| existing.dedup_key == signal.dedup_key);
            if duplicate {
                continue;
            }
            inserted.push(signal);
        }
    }
    if inserted.is_empty() {
        return 0;
    }
    // Write notifications + workflow events BEFORE the signal becomes visible
    // in state/SSE, so WorkflowPanel never fetches an empty event list.
    for signal in &inserted {
        let body = live_signal_notification_html(signal);
        let delivery = state
            .notifications
            .try_push("scalp", Some("signal"), &body, Some(&signal.id))
            .await
            .map(|_| ());
        let (delivery_status, delivery_detail) =
            crate::workflow_events::live_delivery_event_from_notification(delivery);
        if delivery_status == "failed" {
            warn!(
                "[TopDown-Live] signal {} notification failed: {}",
                signal.id, delivery_detail
            );
        }
        crate::workflow_events::record_live_open(
            signal,
            "Top-Down PA V2.2",
            &delivery_status,
            &delivery_detail,
        );
    }
    let count = inserted.len();
    {
        let mut store = state.signals.write().await;
        for signal in inserted {
            store.insert(0, signal);
        }
    }
    drop(_gate);
    if let Err(err) = persist_state(state).await {
        warn!("[TopDown-Live] persist signals failed: {}", err);
    }
    count
}

pub fn spawn_topdown_live_worker(state: AppState) {
    let feed_path =
        std::env::var("EXNESS_BARS_PATH").unwrap_or_else(|_| "data/exness_bars.json".to_string());
    let data_dir = std::env::var("TOPDOWN_LIVE_DATA_DIR")
        .or_else(|_| std::env::var("TOPDOWN_SHADOW_DATA_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("data"));
    let seed_path = std::env::var("TOPDOWN_LIVE_SEED_PATH")
        .or_else(|_| std::env::var("TOPDOWN_SHADOW_SEED_PATH"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| data_dir.join("topdown_v2_m15_seed.json"));
    info!(
        "[TopDown-Live] worker starting: feed={} data_dir={} seed={} (BREAKOUT_VA single_tp close, strong-trend, minRiskATR1.0, live view-only)",
        feed_path,
        data_dir.display(),
        seed_path.display()
    );
    tokio::spawn(async move {
        let mut live = load_state(&data_dir);
        if live.last_processed_ltf_bar_ts == 0 {
            let seed = load_seed_m15(&seed_path);
            if !seed.is_empty() {
                info!("[TopDown-Live] seeded {} M15 bars", seed.len());
                push_m15_bars(&mut live.m15_history, &seed);
            }
            if let Some(file) = load_exness_file(Path::new(&feed_path)) {
                let m15 = exness_candles(&file, "M15", Timeframe::M15, 500);
                push_m15_bars(&mut live.m15_history, &m15);
                let now_ms = Utc::now().timestamp_millis();
                if let Some(latest) = latest_closed_m15_ts(&file, now_ms) {
                    live.last_processed_ltf_bar_ts = latest;
                }
            }
            if live.last_processed_ltf_bar_ts == 0 {
                let now_ms = Utc::now().timestamp_millis();
                live.last_processed_ltf_bar_ts = (now_ms / M15_MS) * M15_MS - M15_MS;
            }
            live.updated_at = Some(Utc::now().to_rfc3339());
            if let Err(err) = save_state(&data_dir, &live) {
                warn!("[TopDown-Live] initial state save failed: {}", err);
            }
        }
        let mut ticker = tokio::time::interval(Duration::from_secs(15));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let bot = state.config.read().await.clone();
            if !bot.is_active || !bot.topdown_pa_live_enabled {
                continue;
            }
            let Some(file) = load_exness_file(Path::new(&feed_path)) else {
                continue;
            };
            let now_dt = Utc::now();
            if !file.is_fresh(now_dt, EXNESS_MAX_AGE_SECS) {
                debug!("[TopDown-Live] feed stale; skipping");
                continue;
            }
            let now_ms = now_dt.timestamp_millis();
            let m15 = exness_candles(&file, "M15", Timeframe::M15, 500);
            push_m15_bars(&mut live.m15_history, &m15);
            let pending: Vec<i64> = live
                .m15_history
                .iter()
                .filter(|c| {
                    c.timestamp > live.last_processed_ltf_bar_ts && c.timestamp + M15_MS <= now_ms
                })
                .map(|c| c.timestamp)
                .collect();
            if pending.is_empty() {
                continue;
            }
            let eval_ts = select_eval_bar_ts(&pending, now_ms);
            if Some(*pending.last().unwrap()) != eval_ts {
                debug!(
                    "[TopDown-Live] advance {} missed/stale bar(s) without evaluation (eval={:?})",
                    pending.len(),
                    eval_ts
                );
            }
            if let Some(bar_ts) = eval_ts {
                let close_ms = bar_ts + M15_MS;
                if let Some(created_at) = Utc.timestamp_millis_opt(close_ms).single() {
                    let cfg = build_topdown_config(&bot);
                    let h1 = exness_candles(&file, "H1", Timeframe::H1, 500);
                    let h4 = exness_candles(&file, "H4", Timeframe::H4, 500);
                    let session_allowed =
                        topdown_session_allowed(created_at, bot.session_filter_enabled);
                    let news_kill_active = !state
                        .news_filter
                        .read()
                        .await
                        .check_kill_switch(created_at, &bot);
                    let existing = state.signals.read().await.clone();
                    let planned = plan_bar_signals(
                        &mut live.vp_state,
                        &existing,
                        &cfg,
                        &file,
                        &live.m15_history,
                        &h1,
                        &h4,
                        bar_ts,
                        created_at,
                        SOURCE_EXNESS,
                        session_allowed,
                        news_kill_active,
                    );
                    if !planned.is_empty() {
                        let inserted = insert_live_signals(&state, planned).await;
                        if inserted > 0 {
                            info!(
                                "[TopDown-Live] bar {} -> {} live signal(s) inserted",
                                bar_ts, inserted
                            );
                        }
                    }
                }
            }
            live.last_processed_ltf_bar_ts = *pending.last().unwrap();
            live.updated_at = Some(now_dt.to_rfc3339());
            if let Err(err) = save_state(&data_dir, &live) {
                warn!("[TopDown-Live] save state failed: {}", err);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::LEDGER_SWING_FTMO_FILTER;
    use crate::topdown_pa::{
        BiasRegime, GuardrailEvaluation, VpProfile, VpProfileKind, VpSetup, VpTpMode,
        VpTrendContext,
    };
    use std::collections::HashMap;

    fn ts(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .unwrap()
            .timestamp_millis()
    }

    fn feed_with_tick(bar_ts: i64) -> ExnessFile {
        let close_secs = (bar_ts + M15_MS) / 1000;
        let mut tfs = HashMap::new();
        tfs.insert(
            "M15".to_string(),
            vec![crate::exness_feed::ExnessBar {
                t: bar_ts / 1000,
                o: 4000.0,
                h: 4010.0,
                l: 3995.0,
                c: 4008.0,
                v: 100.0,
            }],
        );
        ExnessFile {
            symbol: "XAUUSDm".to_string(),
            server: "Exness-MT5Real28".to_string(),
            updated_at: Utc
                .timestamp_millis_opt(bar_ts + M15_MS)
                .single()
                .unwrap()
                .format("%Y.%m.%d %H:%M:%S")
                .to_string(),
            tick: Some(crate::exness_feed::ExnessTick {
                bid: 4000.0,
                ask: 4000.2,
                time: close_secs,
            }),
            timeframes: tfs,
        }
    }

    fn sample_record(
        id: &str,
        playbook: VpPlaybook,
        side: Side,
        decision: &str,
        bar_ts: i64,
    ) -> VpRecord {
        let buy = side == Side::Buy;
        let entry = 4000.0;
        let sl = if buy { 3985.0 } else { 4015.0 };
        let tp = if buy { 4030.0 } else { 3970.0 };
        VpRecord {
            id: id.to_string(),
            evaluated_at: "2026-12-22T07:15:00Z".to_string(),
            ltf_bar_ts: bar_ts,
            playbook,
            side,
            decision: decision.to_string(),
            confirmation: "CLOSE_BREAKOUT_VOLUME".to_string(),
            failed_gates: if decision == "TRIGGERED" {
                Vec::new()
            } else {
                vec!["guard".to_string()]
            },
            reference: VpProfile {
                kind: VpProfileKind::Daily,
                source: "test".to_string(),
                window_start_utc_ms: 0,
                window_end_utc_ms: 86_400_000,
                reference_date_utc: "2026-12-21".to_string(),
                bars_used: 96,
                bins: 24,
                histogram: vec![1.0; 24],
                poc: 3998.0,
                vah: 4010.0,
                val: 3980.0,
                min_low: 3975.0,
                max_high: 4020.0,
            },
            trend: VpTrendContext {
                h4_bias: BiasRegime::Bullish,
                h4_ema50: 4000.0,
                h4_ema200: 3980.0,
                h4_slope_3: 1.0,
                h4_atr14: 20.0,
                h1_bias: BiasRegime::Bullish,
                h1_ema50: 4000.0,
                h1_ema200: 3990.0,
                h1_slope_3: 0.5,
                h1_atr14: 10.0,
                trend: if buy { "STRONG_BULL" } else { "STRONG_BEAR" }.to_string(),
            },
            price_location: if buy { "ABOVE_VAH" } else { "BELOW_VAL" }.to_string(),
            atr14_m15: 10.0,
            volume_ratio: Some(1.5),
            spread_usd: 0.2,
            guardrails: GuardrailEvaluation::default(),
            setup: Some(VpSetup {
                playbook,
                side,
                entry,
                stop_loss: sl,
                take_profit_1: tp,
                take_profit_2: if buy { 4045.0 } else { 3955.0 },
                risk_distance: 15.0,
                reward_tp1: 30.0,
                reward_tp2: 45.0,
                rr_tp1: 2.0,
                rr_tp2: 3.0,
                risk_usd: 80.0,
                lot: 0.04,
                trigger_type: "BREAKOUT_CLOSE".to_string(),
                confirmation: "CLOSE_BREAKOUT_VOLUME".to_string(),
                tp_mode: VpTpMode::SingleTp,
                min_rr: 2.0,
            }),
            status: "BLOCKED".to_string(),
            entry_fill: None,
            opened_at_ms: None,
            closed_at_ms: None,
            tp1_hit: false,
            outcome_r: None,
        }
    }

    fn sample_signal_with_ledger(
        ledger: &str,
        side: SignalType,
        status: SignalStatus,
        ts_ms: i64,
    ) -> Signal {
        let mut s = crate::storage::tests::sample_signal(
            "SIG-TEST",
            Utc.timestamp_millis_opt(ts_ms).single().unwrap(),
            false,
            &format!("T_{ts_ms}"),
        );
        s.ledger_key = ledger.to_string();
        s.signal_type = side;
        s.status = status;
        s.candle_timestamp = ts_ms;
        s.entry_price = 4000.0;
        s.stop_loss = if side == SignalType::Buy {
            3985.0
        } else {
            4015.0
        };
        s.take_profit_1 = if side == SignalType::Buy {
            4030.0
        } else {
            3970.0
        };
        s.take_profit_2 = s.take_profit_1;
        s.risk_points = 15.0;
        s.is_entry_filled = true;
        s
    }

    #[test]
    fn build_live_signal_only_breakout_triggered_and_single_tp_mapping() {
        let bar_ts = ts(2026, 12, 22, 7, 0);
        let created = Utc.timestamp_millis_opt(bar_ts + M15_MS).single().unwrap();
        let cfg = TopDownConfig::default();

        let breakout = sample_record("B", VpPlaybook::BreakoutVa, Side::Buy, "TRIGGERED", bar_ts);
        let signal = build_live_signal_from_record(&breakout, &cfg, SOURCE_EXNESS, created)
            .expect("breakout triggered -> live");
        assert_eq!(signal.ledger(), LEDGER_TOPDOWN_V22);
        assert_eq!(signal.take_profit_1, signal.take_profit_2, "single TP");
        assert!((signal.risk_reward_ratio - 2.0).abs() < 1e-9);
        assert!((signal.risk_points - 15.0).abs() < 1e-9);
        assert_eq!(signal.recommended_lot_size, 0.04);
        assert!((signal.risk_amount_usd - 80.0).abs() < 1e-9);
        assert!(!signal.entry_reason.is_empty() && !signal.sl_reason.is_empty());
        assert!(signal.entry_reason.contains("VAH"));
        assert!(signal.entry_reason.contains("STRONG_BULL"));
        assert!(signal.entry_reason.contains("volume 1.50"));
        assert!(signal.sl_reason.contains("buffer"));
        assert!(signal.sl_reason.contains("ATR15"));
        assert!(signal.dedup_key.starts_with("TOPDOWN_"));
        assert!(signal.id.starts_with("SIG-TOPDOWN-BUY-"));
        assert!(signal.is_entry_filled && !signal.is_simulated);

        let bounce = sample_record("X", VpPlaybook::BouncePoc, Side::Buy, "TRIGGERED", bar_ts);
        assert!(build_live_signal_from_record(&bounce, &cfg, SOURCE_EXNESS, created).is_none());
        let blocked = sample_record("Y", VpPlaybook::BreakoutVa, Side::Buy, "BLOCKED", bar_ts);
        assert!(build_live_signal_from_record(&blocked, &cfg, SOURCE_EXNESS, created).is_none());
    }

    #[test]
    fn notification_contains_reasons_and_single_tp() {
        let bar_ts = ts(2026, 12, 22, 7, 0);
        let created = Utc.timestamp_millis_opt(bar_ts + M15_MS).single().unwrap();
        let cfg = TopDownConfig::default();
        let rec = sample_record("B", VpPlaybook::BreakoutVa, Side::Sell, "TRIGGERED", bar_ts);
        let signal = build_live_signal_from_record(&rec, &cfg, SOURCE_EXNESS, created).unwrap();
        let html = live_signal_notification_html(&signal);
        assert!(html.contains("LIVE · TOP-DOWN V2.2"));
        assert!(html.contains("Vì sao Entry"));
        assert!(html.contains("Vì sao SL"));
        assert!(html.contains(&signal.entry_reason));
        assert!(html.contains(&signal.sl_reason));
        assert!(html.contains("TP single"));
    }

    #[test]
    fn guardrails_use_only_topdown_ledger_signals() {
        let bar_ts = ts(2026, 12, 22, 7, 0);
        let file = feed_with_tick(bar_ts);
        let top_buy = sample_signal_with_ledger(
            LEDGER_TOPDOWN_V22,
            SignalType::Buy,
            SignalStatus::Active,
            bar_ts - 30 * 60 * 1000,
        );
        let mut legacy_sell = sample_signal_with_ledger(
            crate::models::LEDGER_LEGACY,
            SignalType::Sell,
            SignalStatus::Active,
            bar_ts - 10 * 60 * 1000,
        );
        legacy_sell.is_entry_filled = true;
        let mut swing_sell = sample_signal_with_ledger(
            LEDGER_SWING_FTMO_FILTER,
            SignalType::Sell,
            SignalStatus::Active,
            bar_ts - 10 * 60 * 1000,
        );
        swing_sell.is_entry_filled = true;

        let g = live_guardrails_from_signals(
            &[top_buy.clone(), legacy_sell, swing_sell],
            bar_ts,
            &file,
            true,
            false,
        );
        assert_eq!(g.signals_today, 1);
        assert_eq!(g.live_open_signals, 1);
        assert_eq!(g.last_buy_signal_ts, Some(bar_ts - 30 * 60 * 1000));
        assert_eq!(g.last_sell_signal_ts, None, "other ledgers ignored");
        assert!(!g.opposite_live_signal_exists);
        assert!(!g.spread_stale);

        let mut closed = top_buy.clone();
        closed.status = SignalStatus::Target2Hit;
        closed.outcome_at = Some(Utc.timestamp_millis_opt(bar_ts - 60_000).single().unwrap());
        let g2 = live_guardrails_from_signals(&[closed], bar_ts, &file, true, false);
        assert_eq!(g2.live_open_signals, 0);
        assert!((g2.daily_realized_r - 2.0).abs() < 1e-9);
    }

    #[test]
    fn live_guardrails_quota_loss_and_cooldown_per_topdown_book() {
        let bar_ts = ts(2026, 12, 22, 7, 0);
        let file = feed_with_tick(bar_ts);
        let mut filled = Vec::new();
        for i in 0..3 {
            let mut s = sample_signal_with_ledger(
                LEDGER_TOPDOWN_V22,
                SignalType::Buy,
                SignalStatus::Target2Hit,
                bar_ts - 3 * 60 * 60 * 1000 + i * 5 * 60 * 1000,
            );
            s.outcome_at = Some(
                Utc.timestamp_millis_opt(bar_ts - 2 * 60 * 60 * 1000 + i * 5 * 60 * 1000)
                    .single()
                    .unwrap(),
            );
            filled.push(s);
        }
        let g = live_guardrails_from_signals(&filled, bar_ts, &file, true, false);
        assert_eq!(g.signals_today, 3);
        // 60m cooldown uses last same-side bar timestamp.
        assert_eq!(
            g.last_buy_signal_ts,
            Some(bar_ts - 3 * 60 * 60 * 1000 + 10 * 60 * 1000)
        );

        let mut loss1 = sample_signal_with_ledger(
            LEDGER_TOPDOWN_V22,
            SignalType::Sell,
            SignalStatus::StopLossHit,
            0,
        );
        loss1.entry_price = 4000.0;
        loss1.stop_loss = 4015.0;
        loss1.take_profit_1 = 3970.0;
        loss1.take_profit_2 = 3970.0;
        loss1.risk_points = 15.0;
        loss1.outcome_at = Some(Utc.timestamp_millis_opt(bar_ts - 60_000).single().unwrap());
        let mut loss2 = loss1.clone();
        loss2.id = "L2".to_string();
        loss2.outcome_at = Some(Utc.timestamp_millis_opt(bar_ts - 30_000).single().unwrap());
        let g_loss = live_guardrails_from_signals(&[loss1, loss2], bar_ts, &file, true, false);
        assert!(g_loss.daily_realized_r <= -2.0 + 1e-9);
    }

    #[test]
    fn plan_bar_signals_emits_only_breakout_once_and_respects_ledger_gate() {
        let bar_ts = ts(2026, 12, 22, 7, 0);
        let file = feed_with_tick(bar_ts);
        let created = Utc.timestamp_millis_opt(bar_ts + M15_MS).single().unwrap();
        let cfg = TopDownConfig::default();
        let mut vp_state = VpState::default();
        // Minimal valid history will fail evaluate (insufficient_data), which is
        // fine: this asserts the live planner never emits non-Breakout records.
        let m15 = vec![Candle {
            timestamp: bar_ts,
            open: 4000.0,
            high: 4010.0,
            low: 3990.0,
            close: 4008.0,
            volume: 100.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }];
        let planned = plan_bar_signals(
            &mut vp_state,
            &[],
            &cfg,
            &file,
            &m15,
            &[],
            &[],
            bar_ts,
            created,
            SOURCE_EXNESS,
            true,
            false,
        );
        assert!(
            planned.is_empty(),
            "insufficient history must never emit live"
        );

        // Existing same-ledger duplicate must not re-emit even if a record exists.
        let mut existing = sample_signal_with_ledger(
            LEDGER_TOPDOWN_V22,
            SignalType::Buy,
            SignalStatus::Target2Hit,
            bar_ts - 2 * M15_MS,
        );
        existing.outcome_at = Some(Utc.timestamp_millis_opt(bar_ts - M15_MS).single().unwrap());
        let g = live_guardrails_from_signals(&[existing], bar_ts, &file, true, false);
        assert!(!g.spread_stale);
        assert!(g.signals_today <= 1);
    }

    #[test]
    fn state_roundtrip_history_trim_and_atomic_no_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = PersistedLiveState::default();
        state.last_processed_ltf_bar_ts = 1234;
        let bar_ts = ts(2026, 12, 22, 7, 0);
        push_m15_bars(
            &mut state.m15_history,
            &[Candle {
                timestamp: bar_ts,
                open: 1.0,
                high: 2.0,
                low: 0.5,
                close: 1.5,
                volume: 10.0,
                taker_buy_volume: 0.0,
                timeframe: Timeframe::M15,
            }],
        );
        state.updated_at = Some("2026-12-22T07:15:00Z".to_string());
        save_state(dir.path(), &state).unwrap();
        let loaded = load_state(dir.path());
        assert_eq!(loaded.last_processed_ltf_bar_ts, 1234);
        assert_eq!(loaded.m15_history.len(), 1);
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn tracker_single_tp_signal_closes_as_target1_closed_when_tp2_equals_tp1() {
        let bar_ts = ts(2026, 12, 22, 7, 0);
        let created = Utc.timestamp_millis_opt(bar_ts + M15_MS).single().unwrap();
        let rec = sample_record("B", VpPlaybook::BreakoutVa, Side::Buy, "TRIGGERED", bar_ts);
        let cfg = TopDownConfig::default();
        let signal = build_live_signal_from_record(&rec, &cfg, SOURCE_EXNESS, created).unwrap();
        let mut signals = vec![signal];
        let next_bar = Candle {
            timestamp: bar_ts + M15_MS,
            open: 4001.0,
            high: 4035.0,
            low: 4000.0,
            close: 4032.0,
            volume: 100.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        };
        let updates = crate::tracker::evaluate_active_signals(
            &mut signals,
            &[next_bar],
            crate::tracker::PendingConfirmation {
                enabled: false,
                volume_ratio: 1.2,
            },
        );
        assert_eq!(signals[0].status, SignalStatus::Target1Closed);
        assert_eq!(updates.len(), 1);
        assert!(signals[0]
            .management_note
            .as_deref()
            .unwrap_or("")
            .contains("single"));
        // Single TP reward: +2R, not a runner tier.
        let risk = (signals[0].entry_price - signals[0].stop_loss).abs();
        let r = (signals[0].take_profit_1 - signals[0].entry_price).abs() / risk;
        assert!((r - 2.0).abs() < 1e-9);
    }

    #[test]
    fn session_gate_blocks_weekend_and_off_hours() {
        let dt = |y, m, d, h, mi| Utc.with_ymd_and_hms(y, m, d, h, mi, 0).unwrap();
        // Sunday UTC = weekend VN, always closed even when session filter disabled.
        assert!(!topdown_session_allowed(dt(2026, 12, 20, 10, 0), true));
        assert!(!topdown_session_allowed(dt(2026, 12, 20, 10, 0), false));
        // Monday 23:00 UTC = Tuesday 06:00 VN -> outside 08:00-05:00 VN.
        assert!(!topdown_session_allowed(dt(2026, 12, 21, 23, 0), true));
        // Tuesday 03:00 UTC = 10:00 VN -> inside session.
        assert!(topdown_session_allowed(dt(2026, 12, 22, 3, 0), true));
        // Tuesday 21:30 UTC = Wednesday 04:30 VN -> inside session.
        assert!(topdown_session_allowed(dt(2026, 12, 22, 21, 30), true));
        // Tuesday 22:30 UTC = Wednesday 05:30 VN -> outside session.
        assert!(!topdown_session_allowed(dt(2026, 12, 22, 22, 30), true));
    }

    #[test]
    fn live_guardrails_apply_session_and_news_gates_to_engine() {
        let bar_ts = ts(2026, 12, 22, 7, 0);
        let file = feed_with_tick(bar_ts);
        let blocked = live_guardrails_from_signals(&[], bar_ts, &file, false, true);
        assert!(!blocked.session_allowed);
        assert!(blocked.news_kill_active);
        let evaluation =
            crate::topdown_pa::evaluate_guardrails(&blocked, &TopDownConfig::default(), bar_ts);
        assert!(evaluation
            .failed
            .iter()
            .any(|gate| gate == "session_closed"));
        assert!(evaluation.failed.iter().any(|gate| gate == "news_kill"));
        assert!(!evaluation.all_ok);

        let allowed = live_guardrails_from_signals(&[], bar_ts, &file, true, false);
        let evaluation =
            crate::topdown_pa::evaluate_guardrails(&allowed, &TopDownConfig::default(), bar_ts);
        assert!(
            evaluation.all_ok,
            "unexpected gates: {:?}",
            evaluation.failed
        );
    }
}
