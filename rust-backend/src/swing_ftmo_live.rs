//! Live view-only Swing FTMO 0.01 worker (1 variant cap_struct_15, isolated FTMO ledger).
//!
//! Mirrors the approved `htf_h4_d1` research/shadow logic with live risk reduced
//! from 0.05 to 0.01 lot for forward safety:
//! - one analyzer signal per VN day (consumed even if HTF/variant gate rejects);
//! - M15 split session 08:00–05:00 VN + HTF H4/D1 filter;
//! - `cap_struct_15`: structural SL if risk <= 15 points, cap to 15 if wider; TP1 2R / TP2 3R;
//! - fixed 0.01 lot ($1/price point), its own FTMO ledger
//!   (max 1 open, 3 fills/day, daily loss -2R, daily risk 3%, 60m cooldown).
//!
//! Only the newest fresh closed M15 bar (close age <= 180s) is evaluated, so a
//! restart after downtime or a fresh deploy never replays historical bars.

use crate::analyzer::GoldMarketAnalyzer;
use crate::api::{persist_state, AppState};
use crate::exness_feed::{
    exness_candles, load_exness_file, ExnessFile, EXNESS_MAX_AGE_SECS, SOURCE_EXNESS,
};
use crate::market_context::{build_market_context, htf_allows_signal, MarketContext};
use crate::models::{
    BotConfig, Candle, EntryType, Signal, SignalStatus, SignalType, Timeframe,
    LEDGER_SWING_FTMO_FILTER, LEDGER_SWING_FTMO_FIXED,
};
use crate::risk_guardrails::ftmo_ledger_block_reason;
use crate::storage::PersistentStore;
use crate::swing_ftmo_shadow::{
    build_levels, filter_closed, frozen_analyzer_config, vn_date, VariantLevels, WINDOW_SIZE,
};
use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{debug, info, warn};

const H1_MS: i64 = 60 * 60 * 1000;
const H4_MS: i64 = 4 * H1_MS;
const D1_MS: i64 = 24 * H1_MS;
const M15_MS: i64 = 15 * 60 * 1000;
const STATE_FILE: &str = "swing_ftmo_live_state.json";
const LIVE_VARIANTS: [&str; 1] = ["cap_struct_15"];
const USD_PER_PRICE_UNIT: f64 = 1.0;
const FIXED_LOT: f64 = 0.01;
const ENGINE_BALANCE_REF: f64 = 10_000.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SwingFtmoLiveState {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    last_processed_m15_ts: i64,
    #[serde(default)]
    last_signal_day: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
}

fn default_version() -> u32 {
    1
}

impl Default for SwingFtmoLiveState {
    fn default() -> Self {
        Self {
            version: 1,
            last_processed_m15_ts: 0,
            last_signal_day: None,
            updated_at: None,
        }
    }
}

pub fn ledger_for_variant(variant: &str) -> &'static str {
    match variant {
        "filter_struct_15_20" => LEDGER_SWING_FTMO_FILTER,
        "fixed_sl_15" | "cap_struct_15" => LEDGER_SWING_FTMO_FIXED,
        other => {
            if other == LEDGER_SWING_FTMO_FIXED {
                LEDGER_SWING_FTMO_FIXED
            } else {
                LEDGER_SWING_FTMO_FILTER
            }
        }
    }
}

pub fn variant_label(variant: &str) -> &str {
    match variant {
        "filter_struct_15_20" => "Filter SL cấu trúc 15-20",
        "fixed_sl_15" => "Fixed SL 15",
        "cap_struct_15" => "Cap SL cấu trúc ≤15",
        other => other,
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

fn load_state(data_dir: &Path) -> SwingFtmoLiveState {
    fs::read_to_string(state_path(data_dir))
        .ok()
        .and_then(|raw| serde_json::from_str::<SwingFtmoLiveState>(&raw).ok())
        .map(|mut state| {
            if state.version == 0 {
                state.version = 1;
            }
            state
        })
        .unwrap_or_default()
}

fn save_state(data_dir: &Path, state: &SwingFtmoLiveState) -> Result<(), String> {
    let bytes =
        serde_json::to_vec_pretty(state).map_err(|e| format!("serialize live state: {e}"))?;
    atomic_write(&state_path(data_dir), &bytes)
}

fn latest_closed_m15_ts(file: &ExnessFile, now_ms: i64) -> Option<i64> {
    let m15 = exness_candles(file, "M15", Timeframe::M15, 500);
    m15.iter()
        .rev()
        .find(|c| c.timestamp + M15_MS <= now_ms)
        .map(|c| c.timestamp)
}

/// Only the newest pending closed M15 bar that closed within `EXNESS_MAX_AGE_SECS`
/// may be evaluated. Missed/stale bars after downtime are never replayed.
pub fn select_fresh_eval_bar(pending: &[i64], now_ms: i64) -> Option<i64> {
    let &latest = pending.last()?;
    let close_ms = latest + M15_MS;
    if close_ms > now_ms {
        return None;
    }
    if now_ms - close_ms > EXNESS_MAX_AGE_SECS * 1000 {
        return None;
    }
    Some(latest)
}

fn side_str(side: SignalType) -> &'static str {
    match side {
        SignalType::Buy => "BUY",
        SignalType::Sell => "SELL",
    }
}

/// Build the live view-only Signal for one variant from validated levels.
#[allow(clippy::too_many_arguments)]
fn build_live_signal(
    variant: &str,
    ledger: &str,
    levels: &VariantLevels,
    analyzer: &Signal,
    bar: &Candle,
    context: &MarketContext,
    data_source: &str,
    created_at: DateTime<Utc>,
) -> Signal {
    let side = match levels.side.as_str() {
        "SELL" => SignalType::Sell,
        _ => SignalType::Buy,
    };
    let side = side_str(side);
    let label = variant_label(variant);
    let risk_usd = levels.risk_points * USD_PER_PRICE_UNIT;
    let reward_tp1 = (levels.take_profit_1 - levels.entry).abs();
    let reward_tp2 = (levels.take_profit_2 - levels.entry).abs();
    let risk_reward_ratio = if levels.risk_points > 0.0 {
        ((reward_tp2 / levels.risk_points) * 100.0).round() / 100.0
    } else {
        0.0
    };
    let analyzer_entry_line = analyzer
        .price_action_notes
        .lines()
        .next()
        .unwrap_or("")
        .trim();
    let entry_reason = format!(
        "{}: tín hiệu htf_h4_d1 xác nhận trên M15 close {:.2} (Pinbar/S-R rejection + volume/EMA trend){}; HTF H4 {} / D1 {} thuận hướng.",
        side,
        bar.close,
        if analyzer_entry_line.is_empty() {
            String::new()
        } else {
            format!(" — {analyzer_entry_line}")
        },
        context.h4.bias,
        context.d1.bias
    );
    let sl_reason = match variant {
        "cap_struct_15" => format!(
            "SL cấu trúc tối đa 15 tại {:.2} = entry {:.2} {} {:.2} giá; TP1 2R / TP2 3R.",
            levels.stop_loss,
            levels.entry,
            if side == "BUY" { "-" } else { "+" },
            levels.risk_points
        ),
        "fixed_sl_15" => format!(
            "SL cố định 15 giá tại {:.2} = entry {:.2} {} 15 giá; TP1 2R / TP2 3R.",
            levels.stop_loss,
            levels.entry,
            if side == "BUY" { "−" } else { "+" }
        ),
        _ => format!(
            "SL cấu trúc {:.2} cách entry {:.2} {} giá (trong khung 15–20 giá + buffer 10 điểm); TP1 2R / TP2 3R.",
            levels.stop_loss,
            levels.risk_points,
            if side == "BUY" { "−" } else { "+" }
        ),
    };
    let bar_ts = bar.timestamp;
    Signal {
        id: format!("SIG-SWFTMO-{variant}-{bar_ts}-{side}"),
        symbol: analyzer.symbol.clone(),
        signal_type: match levels.side.as_str() {
            "SELL" => SignalType::Sell,
            _ => SignalType::Buy,
        },
        timeframe: Timeframe::M15,
        entry_price: levels.entry,
        stop_loss: levels.stop_loss,
        take_profit_1: levels.take_profit_1,
        take_profit_2: levels.take_profit_2,
        risk_points: levels.risk_points,
        reward_points_tp1: reward_tp1,
        reward_points_tp2: reward_tp2,
        risk_reward_ratio,
        volume_surge_ratio: analyzer.volume_surge_ratio,
        recommended_lot_size: FIXED_LOT,
        risk_amount_usd: risk_usd,
        potential_profit_tp1_usd: reward_tp1 * USD_PER_PRICE_UNIT,
        potential_profit_tp2_usd: reward_tp2 * USD_PER_PRICE_UNIT,
        price_action_notes: format!(
            "[SWING FTMO 0.01 · {}] {} · H4 {} / D1 {}",
            label,
            if analyzer_entry_line.is_empty() {
                "htf_h4_d1 deterministic setup"
            } else {
                analyzer_entry_line
            },
            context.h4.bias,
            context.d1.bias
        ),
        volume_analysis_notes: format!(
            "Fixed 0.01 lot ($1/giá); TP1 2R / TP2 3R; ledger riêng {ledger}; standard management SL-first."
        ),
        full_rationale: format!(
            "Swing FTMO 0.01 · {}: {}. HTF H4 {} / D1 {} thuận hướng. Risk ${:.2} ({} giá × $1/giá). View-only, không auto-trade.",
            label,
            analyzer.full_rationale,
            context.h4.bias,
            context.d1.bias,
            risk_usd,
            levels.risk_points
        ),
        status: SignalStatus::Active,
        created_at,
        telegram_message_id: None,
        dedup_key: format!("SWFTMO_{variant}_{bar_ts}_{side}"),
        candle_timestamp: bar_ts,
        tp1_hit_candle_timestamp: None,
        is_simulated: false,
        ledger_key: ledger.to_string(),
        entry_reason,
        sl_reason,
        confluence_score: analyzer.confluence_score,
        outcome_at: None,
        invalidation_price: None,
        exit_price: None,
        entry_type: EntryType::Market,
        candle_close_price: bar.close,
        live_market_price: Some(bar.close),
        retest_limit_price: None,
        data_source: data_source.to_string(),
        is_entry_filled: true,
        ai_verdict: analyzer.ai_verdict.clone(),
        ai_confidence: analyzer.ai_confidence,
        ai_reason: analyzer.ai_reason.clone(),
        delta_ratio: None,
        cvd: None,
        delta: None,
        rsi_value: analyzer.rsi_value,
        rsi_state: analyzer.rsi_state.clone(),
        rsi_divergence: analyzer.rsi_divergence.clone(),
        macro_flow_alignment: analyzer.macro_flow_alignment.clone(),
        macro_flow_note: Some(format!(
            "Swing FTMO 0.01 · {label} · live view-only · ledger {ledger}"
        )),
        cancel_reason: None,
        management_note: Some(format!(
            "Swing FTMO 0.01 · {label}: fixed 0.01 lot, TP1 2R / TP2 3R, ledger riêng {ledger}; view-only, không auto-trade."
        )),
    }
}

/// Build the dashboard notification HTML for a newly opened Swing FTMO signal.
fn live_signal_notification_html(signal: &Signal) -> String {
    let variant = if signal.id.starts_with("SIG-SWFTMO-cap_struct_15-") {
        "cap_struct_15"
    } else if signal.ledger() == LEDGER_SWING_FTMO_FIXED {
        "fixed_sl_15"
    } else {
        "filter_struct_15_20"
    };
    let risk_pct = signal.risk_amount_usd / ENGINE_BALANCE_REF * 100.0;
    format!(
        "🎯 <b>LIVE · SWING FTMO 0.01 — {} {} · {}</b>\n\
         Entry <code>{:.2}</code> · SL <code>{:.2}</code> · TP1 <code>{:.2}</code> (2.0R) · TP2 <code>{:.2}</code> (3.0R)\n\
         0.01 lot ($1/giá) · risk ${:.2} ({:.2}%) · R:R 1:{:.2}\n\
         • Vì sao Entry: {}\n\
         • Vì sao SL: {}\n\
         Workflow: M15 CLOSE → HTF H4/D1 → htf_h4_d1 → {} → FTMO LEDGER → LIVE → TP1/TP2/SL\n\
         ⚠️ View-only, không auto-trade; ledger riêng {}.",
        signal.symbol,
        signal.signal_type.as_str(),
        variant_label(variant),
        signal.entry_price,
        signal.stop_loss,
        signal.take_profit_1,
        signal.take_profit_2,
        signal.risk_amount_usd,
        risk_pct,
        signal.risk_reward_ratio,
        signal.entry_reason,
        signal.sl_reason,
        variant_label(variant),
        signal.ledger()
    )
}

fn create_candidates_for_analyzer(
    live_state: &mut SwingFtmoLiveState,
    existing_signals: &[Signal],
    config: &BotConfig,
    news_allows: bool,
    analyzer_signal: Option<Signal>,
    context: &MarketContext,
    bar: &Candle,
    bar_ts: i64,
    created_at: DateTime<Utc>,
    data_source: &str,
) -> Vec<Signal> {
    if !news_allows {
        debug!("[SwingFTMO-Live] tin đỏ High-Impact USD đang trong cửa sổ chặn — bỏ qua bar, không tiêu ngày.");
        return Vec::new();
    }
    let session_ok = Utc
        .timestamp_millis_opt(bar_ts)
        .single()
        .map(|dt| PersistentStore::is_within_split_session(dt, true))
        .unwrap_or(false);
    if !session_ok {
        return Vec::new();
    }
    let today = vn_date(bar_ts);
    if live_state.last_signal_day.as_deref() == Some(today.as_str()) {
        return Vec::new();
    }
    let Some(analyzer) = analyzer_signal else {
        return Vec::new();
    };
    // Backtest semantics: one analyzer signal per VN day, even if HTF or a
    // variant guardrail rejects it (no backfill later the same day).
    live_state.last_signal_day = Some(today);
    let side = match analyzer.signal_type {
        SignalType::Buy => "BUY",
        SignalType::Sell => "SELL",
    };
    let (allowed, reason) = htf_allows_signal(side, context, true, true);
    if !allowed {
        debug!("[SwingFTMO-Live] HTF filter chặn {}: {}", side, reason);
        return Vec::new();
    }
    let mut out = Vec::new();
    for variant in LIVE_VARIANTS {
        let Some(levels) = build_levels(side, analyzer.entry_price, analyzer.stop_loss, variant)
        else {
            continue;
        };
        let ledger = ledger_for_variant(variant);
        let risk_usd = levels.risk_points * USD_PER_PRICE_UNIT;
        if let Some(blocked) = ftmo_ledger_block_reason(
            config,
            existing_signals,
            ledger,
            analyzer.signal_type,
            risk_usd,
            true,
            created_at,
        ) {
            info!(
                "[SwingFTMO-Live] {} {} bị chặn bởi ledger {}: {}",
                variant, side, ledger, blocked
            );
            continue;
        }
        out.push(build_live_signal(
            variant,
            ledger,
            &levels,
            &analyzer,
            bar,
            context,
            data_source,
            created_at,
        ));
    }
    out
}

/// Plan live signals for one newly closed M15 bar (pure apart from state).
#[allow(clippy::too_many_arguments)]
fn plan_bar_signals(
    live_state: &mut SwingFtmoLiveState,
    existing_signals: &[Signal],
    config: &BotConfig,
    m15_window: &[Candle],
    h1_closed: &[Candle],
    h4_closed: &[Candle],
    d1_closed: &[Candle],
    bar_ts: i64,
    created_at: DateTime<Utc>,
    data_source: &str,
    news_allows: bool,
) -> Vec<Signal> {
    if !news_allows {
        debug!("[SwingFTMO-Live] tin đỏ High-Impact USD đang trong cửa sổ chặn — bỏ qua bar, không tiêu ngày.");
        return Vec::new();
    }
    let Some(bar) = m15_window.last() else {
        return Vec::new();
    };
    if bar.timestamp != bar_ts || m15_window.len() < WINDOW_SIZE {
        return Vec::new();
    }
    let session_ok = Utc
        .timestamp_millis_opt(bar_ts)
        .single()
        .map(|dt| PersistentStore::is_within_split_session(dt, true))
        .unwrap_or(false);
    if !session_ok {
        return Vec::new();
    }
    let today = vn_date(bar_ts);
    if live_state.last_signal_day.as_deref() == Some(today.as_str()) {
        return Vec::new();
    }
    let cfg = frozen_analyzer_config();
    let window = &m15_window[m15_window.len() - WINDOW_SIZE..];
    let analyzer_signal = GoldMarketAnalyzer::analyze_market(window, &cfg);
    let context = build_market_context(d1_closed, h4_closed, h1_closed, SOURCE_EXNESS, None);
    create_candidates_for_analyzer(
        live_state,
        existing_signals,
        config,
        news_allows,
        analyzer_signal,
        &context,
        bar,
        bar_ts,
        created_at,
        data_source,
    )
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
                "[SwingFTMO-Live] signal {} notification failed: {}",
                signal.id, delivery_detail
            );
        }
        crate::workflow_events::record_live_open(
            signal,
            "Swing FTMO 0.01",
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
        warn!("[SwingFTMO-Live] persist signals failed: {}", err);
    }
    count
}

pub fn spawn_swing_ftmo_live_worker(state: AppState) {
    let feed_path =
        std::env::var("EXNESS_BARS_PATH").unwrap_or_else(|_| "data/exness_bars.json".to_string());
    let data_dir = std::env::var("SWING_FTMO_LIVE_DATA_DIR")
        .or_else(|_| std::env::var("SWING_FTMO_SHADOW_DATA_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("data"));
    info!(
        "[SwingFTMO-Live] worker starting: feed={} data_dir={} variants={:?} (view-only, 1 ledger cap_struct_15)",
        feed_path,
        data_dir.display(),
        LIVE_VARIANTS
    );
    tokio::spawn(async move {
        let mut live_state = load_state(&data_dir);
        if live_state.last_processed_m15_ts == 0 {
            let now_ms = Utc::now().timestamp_millis();
            let anchor = load_exness_file(Path::new(&feed_path))
                .and_then(|file| latest_closed_m15_ts(&file, now_ms))
                .unwrap_or_else(|| (now_ms / M15_MS) * M15_MS - M15_MS);
            live_state.last_processed_m15_ts = anchor;
            live_state.updated_at = Some(Utc::now().to_rfc3339());
            if let Err(err) = save_state(&data_dir, &live_state) {
                warn!("[SwingFTMO-Live] initial state save failed: {}", err);
            }
        }
        let mut ticker = tokio::time::interval(Duration::from_secs(15));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let config = state.config.read().await.clone();
            if !config.is_active || !config.swing_ftmo_live_enabled {
                continue;
            }
            let Some(file) = load_exness_file(Path::new(&feed_path)) else {
                continue;
            };
            let now_dt = Utc::now();
            if !file.is_fresh(now_dt, EXNESS_MAX_AGE_SECS) {
                debug!("[SwingFTMO-Live] feed stale; skipping");
                continue;
            }
            let now_ms = now_dt.timestamp_millis();
            let m15 = exness_candles(&file, "M15", Timeframe::M15, 500);
            let pending: Vec<i64> = m15
                .iter()
                .filter(|c| {
                    c.timestamp > live_state.last_processed_m15_ts && c.timestamp + M15_MS <= now_ms
                })
                .map(|c| c.timestamp)
                .collect();
            if pending.is_empty() {
                continue;
            }
            let eval_ts = select_fresh_eval_bar(&pending, now_ms);
            if Some(*pending.last().unwrap()) != eval_ts {
                debug!(
                    "[SwingFTMO-Live] advance {} missed/stale bar(s) without evaluation (eval={:?})",
                    pending.len(),
                    eval_ts
                );
            }
            if let Some(bar_ts) = eval_ts {
                let Some(idx) = m15.iter().position(|c| c.timestamp == bar_ts) else {
                    live_state.last_processed_m15_ts = *pending.last().unwrap();
                    continue;
                };
                let start = idx.saturating_sub(WINDOW_SIZE - 1);
                let window = &m15[start..=idx];
                let bar_close_ms = bar_ts + M15_MS;
                let Some(created_at) = Utc.timestamp_millis_opt(bar_close_ms).single() else {
                    live_state.last_processed_m15_ts = *pending.last().unwrap();
                    continue;
                };
                let h1 = exness_candles(&file, "H1", Timeframe::H1, 500);
                let h4 = exness_candles(&file, "H4", Timeframe::H4, 500);
                let d1 = exness_candles(&file, "D1", Timeframe::H4, 500);
                let h1_closed = filter_closed(&h1, H1_MS, bar_close_ms);
                let h4_closed = filter_closed(&h4, H4_MS, bar_close_ms);
                let d1_closed = filter_closed(&d1, D1_MS, bar_close_ms);
                let news_allows = state
                    .news_filter
                    .read()
                    .await
                    .check_kill_switch(created_at, &config);
                let existing = state.signals.read().await.clone();
                let planned = plan_bar_signals(
                    &mut live_state,
                    &existing,
                    &config,
                    window,
                    &h1_closed,
                    &h4_closed,
                    &d1_closed,
                    bar_ts,
                    created_at,
                    &crate::exness_feed::SOURCE_EXNESS,
                    news_allows,
                );
                if !planned.is_empty() {
                    let inserted = insert_live_signals(&state, planned).await;
                    if inserted > 0 {
                        info!(
                            "[SwingFTMO-Live] bar {} -> {} live signal(s) inserted",
                            bar_ts, inserted
                        );
                    }
                }
            }
            live_state.last_processed_m15_ts = *pending.last().unwrap();
            live_state.updated_at = Some(now_dt.to_rfc3339());
            if let Err(err) = save_state(&data_dir, &live_state) {
                warn!("[SwingFTMO-Live] save state failed: {}", err);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::SignalType;
    use chrono::Duration as ChronoDuration;
    use std::collections::HashMap;

    fn base_bar(ts: i64, close: f64) -> Candle {
        let mut c = Candle {
            timestamp: ts,
            open: close - 0.5,
            high: close + 1.0,
            low: close - 1.0,
            close,
            volume: 1200.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        };
        c.timeframe = Timeframe::M15;
        c
    }

    fn sample_analyzer_signal() -> Signal {
        let ts = Utc
            .with_ymd_and_hms(2026, 12, 22, 7, 0, 0)
            .unwrap()
            .timestamp_millis();
        let mut s =
            crate::storage::tests::sample_signal("SIG-ANALYZER", Utc::now(), false, "ANALYZER");
        s.signal_type = SignalType::Buy;
        s.entry_price = 4000.0;
        s.stop_loss = 3983.0; // risk 17 -> filter_struct + fixed both valid
        s.price_action_notes = "Pinbar rút chân tại hỗ trợ 3990".to_string();
        s.full_rationale = "Pinbar rejection + volume".to_string();
        s.confluence_score = 85;
        s.volume_surge_ratio = 1.8;
        s.candle_timestamp = ts;
        s
    }

    fn context_with_trend(h4: &str, d1: &str) -> MarketContext {
        let mut ctx = build_market_context(&[], &[], &[], SOURCE_EXNESS, None);
        ctx.h4.bias = h4.to_string();
        ctx.d1.bias = d1.to_string();
        ctx
    }

    #[test]
    fn select_fresh_eval_bar_only_latest_and_not_stale() {
        let now_ms = 1_792_000_020_000i64;
        let latest = (now_ms / M15_MS) * M15_MS - M15_MS;
        assert_eq!(select_fresh_eval_bar(&[latest], now_ms), Some(latest));
        assert_eq!(
            select_fresh_eval_bar(&[latest - M15_MS, latest], now_ms),
            Some(latest)
        );
        assert_eq!(
            select_fresh_eval_bar(&[latest], now_ms + (EXNESS_MAX_AGE_SECS + 1) * 1000),
            None
        );
        assert_eq!(select_fresh_eval_bar(&[], now_ms), None);
    }

    #[test]
    fn build_live_signal_maps_variant_ledger_levels_reasons_and_fixed_lot() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 7, 15, 0).unwrap();
        let bar_ts = now.timestamp_millis() - M15_MS;
        let bar = base_bar(bar_ts, 4000.0);
        let analyzer = sample_analyzer_signal();
        let ctx = context_with_trend("BULLISH", "BULLISH");

        let filter_levels = build_levels("BUY", 4000.0, 3983.0, "filter_struct_15_20").unwrap();
        let filter = build_live_signal(
            "filter_struct_15_20",
            LEDGER_SWING_FTMO_FILTER,
            &filter_levels,
            &analyzer,
            &bar,
            &ctx,
            SOURCE_EXNESS,
            now,
        );
        assert_eq!(filter.ledger(), LEDGER_SWING_FTMO_FILTER);
        assert_eq!(filter.recommended_lot_size, 0.01);
        assert_eq!(filter.risk_points, 17.0);
        assert!((filter.risk_amount_usd - 17.0).abs() < 1e-9);
        assert!((filter.take_profit_1 - 4034.0).abs() < 1e-9);
        assert!((filter.take_profit_2 - 4051.0).abs() < 1e-9);
        assert!(!filter.entry_reason.is_empty() && !filter.sl_reason.is_empty());
        assert!(filter.entry_reason.contains("htf_h4_d1"));
        assert!(filter.sl_reason.contains("15–20"));
        assert!(filter.dedup_key.starts_with("SWFTMO_filter_struct_15_20_"));
        assert!(filter.is_entry_filled && !filter.is_simulated);
        assert_eq!(filter.entry_type, EntryType::Market);
        assert!(filter.id.starts_with("SIG-SWFTMO-filter_struct_15_20-"));

        let fixed_levels = build_levels("BUY", 4000.0, 3983.0, "fixed_sl_15").unwrap();
        let fixed = build_live_signal(
            "fixed_sl_15",
            LEDGER_SWING_FTMO_FIXED,
            &fixed_levels,
            &analyzer,
            &bar,
            &ctx,
            SOURCE_EXNESS,
            now,
        );
        assert_eq!(fixed.ledger(), LEDGER_SWING_FTMO_FIXED);
        assert_eq!(fixed.recommended_lot_size, 0.01);
        assert_eq!(fixed.risk_points, 15.0);
        assert!((fixed.risk_amount_usd - 15.0).abs() < 1e-9);
        assert!(fixed.sl_reason.contains("cố định 15"));
        assert_ne!(filter.dedup_key, fixed.dedup_key);
    }

    #[test]
    fn live_signal_notification_contains_entry_and_sl_reason() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 7, 15, 0).unwrap();
        let bar = base_bar(now.timestamp_millis() - M15_MS, 4000.0);
        let analyzer = sample_analyzer_signal();
        let ctx = context_with_trend("BULLISH", "BULLISH");
        let levels = build_levels("BUY", 4000.0, 3983.0, "filter_struct_15_20").unwrap();
        let signal = build_live_signal(
            "filter_struct_15_20",
            LEDGER_SWING_FTMO_FILTER,
            &levels,
            &analyzer,
            &bar,
            &ctx,
            SOURCE_EXNESS,
            now,
        );
        let html = live_signal_notification_html(&signal);
        assert!(html.contains("LIVE · SWING FTMO 0.01"));
        assert!(html.contains("Vì sao Entry"));
        assert!(html.contains("Vì sao SL"));
        assert!(html.contains(&signal.entry_reason));
        assert!(html.contains(&signal.sl_reason));
    }

    #[test]
    fn candidates_emit_single_fixed_variant_and_consume_day() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 7, 15, 0).unwrap();
        let bar_ts = now.timestamp_millis() - M15_MS; // 07:00 UTC = 14:00 VN (in session)
        let bar = base_bar(bar_ts, 4000.0);
        let mut live_state = SwingFtmoLiveState::default();
        let analyzer = sample_analyzer_signal();
        let ctx = context_with_trend("BULLISH", "BULLISH");
        let config = BotConfig {
            account_balance: 10_000.0,
            risk_percentage: 0.8,
            ..BotConfig::default()
        };

        let signals = create_candidates_for_analyzer(
            &mut live_state,
            &[],
            &config,
            true,
            Some(analyzer.clone()),
            &ctx,
            &bar,
            bar_ts,
            now,
            SOURCE_EXNESS,
        );
        assert_eq!(signals.len(), 1, "live only emits cap_struct_15");
        assert_eq!(signals[0].ledger(), LEDGER_SWING_FTMO_FIXED);
        assert!(signals[0].dedup_key.starts_with("SWFTMO_cap_struct_15_"));
        assert!(signals[0].id.starts_with("SIG-SWFTMO-cap_struct_15-"));
        assert_eq!(signals[0].risk_points, 15.0);
        assert!(signals[0].sl_reason.contains("tối đa 15"));
        assert!(live_state.last_signal_day.is_some());

        // Same VN day is consumed: no new analyzer signal/backfill.
        let again = create_candidates_for_analyzer(
            &mut live_state,
            &signals,
            &config,
            true,
            Some(analyzer.clone()),
            &ctx,
            &bar,
            bar_ts + M15_MS,
            now + ChronoDuration::minutes(15),
            SOURCE_EXNESS,
        );
        assert!(again.is_empty());
    }

    #[test]
    fn candidates_skip_htf_opposed_and_existing_fixed_ledger_blocks_same_stream() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 7, 15, 0).unwrap();
        let bar_ts = now.timestamp_millis() - M15_MS;
        let bar = base_bar(bar_ts, 4000.0);
        let analyzer = sample_analyzer_signal();
        let config = BotConfig {
            account_balance: 10_000.0,
            risk_percentage: 0.8,
            ..BotConfig::default()
        };

        // D1 BULLISH blocks SELL; use SELL analyzer to verify no signal is emitted.
        let mut sell = analyzer.clone();
        sell.signal_type = SignalType::Sell;
        let mut state_bear = SwingFtmoLiveState::default();
        let blocked = create_candidates_for_analyzer(
            &mut state_bear,
            &[],
            &config,
            true,
            Some(sell),
            &context_with_trend("BULLISH", "BULLISH"),
            &bar,
            bar_ts,
            now,
            SOURCE_EXNESS,
        );
        assert!(blocked.is_empty());

        // The only live stream is fixed_sl_15; an existing open fixed signal blocks it.
        let mut existing_state = SwingFtmoLiveState::default();
        let ctx = context_with_trend("BULLISH", "BULLISH");
        let initial = create_candidates_for_analyzer(
            &mut existing_state,
            &[],
            &config,
            true,
            Some(analyzer.clone()),
            &ctx,
            &bar,
            bar_ts,
            now,
            SOURCE_EXNESS,
        );
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].ledger(), LEDGER_SWING_FTMO_FIXED);
        let fixed_signal = initial[0].clone();
        let mut next_state = SwingFtmoLiveState::default();
        let next = create_candidates_for_analyzer(
            &mut next_state,
            std::slice::from_ref(&fixed_signal),
            &config,
            true,
            Some(analyzer),
            &ctx,
            &bar,
            bar_ts + 4 * M15_MS,
            now + ChronoDuration::hours(1),
            SOURCE_EXNESS,
        );
        assert!(
            next.is_empty(),
            "existing fixed ledger blocks the only live stream"
        );
    }

    #[test]
    fn cap_live_variant_keeps_structural_sl_within_15_and_caps_wider_sl() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 7, 15, 0).unwrap();
        let bar_ts = now.timestamp_millis() - M15_MS;
        let bar = base_bar(bar_ts, 4000.0);
        let mut analyzer = sample_analyzer_signal();
        analyzer.stop_loss = 3987.0; // risk 13 <= 15: keep structural SL
        let ctx = context_with_trend("BULLISH", "BULLISH");
        let config = BotConfig {
            account_balance: 10_000.0,
            risk_percentage: 0.8,
            ..BotConfig::default()
        };
        let mut state = SwingFtmoLiveState::default();
        let signals = create_candidates_for_analyzer(
            &mut state,
            &[],
            &config,
            true,
            Some(analyzer),
            &ctx,
            &bar,
            bar_ts,
            now,
            SOURCE_EXNESS,
        );
        assert_eq!(signals.len(), 1);
        let signal = &signals[0];
        assert_eq!(signal.risk_points, 13.0);
        assert_eq!(signal.stop_loss, 3987.0);
        assert!((signal.take_profit_1 - 4026.0).abs() < 1e-9);
        assert!((signal.take_profit_2 - 4039.0).abs() < 1e-9);
        assert!((signal.risk_amount_usd - 13.0).abs() < 1e-9);
        assert_eq!(signal.ledger(), LEDGER_SWING_FTMO_FIXED);
        assert!(signal.id.starts_with("SIG-SWFTMO-cap_struct_15-"));
        assert!(signal.dedup_key.starts_with("SWFTMO_cap_struct_15_"));
        assert!(signal.sl_reason.contains("tối đa 15"));
        let html = live_signal_notification_html(signal);
        assert!(html.contains("Cap SL cấu trúc"));
    }

    #[test]
    fn worker_state_roundtrip_and_anchor_has_no_tmp_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = SwingFtmoLiveState::default();
        state.last_processed_m15_ts = 1_792_000_000_000;
        state.last_signal_day = Some("2026-12-22".to_string());
        save_state(dir.path(), &state).unwrap();
        let loaded = load_state(dir.path());
        assert_eq!(loaded.last_processed_m15_ts, state.last_processed_m15_ts);
        assert_eq!(loaded.last_signal_day, state.last_signal_day);
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn fresh_feed_anchor_skips_old_history() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 7, 16, 0).unwrap();
        let now_ms = now.timestamp_millis();
        let last_closed = (now_ms / M15_MS) * M15_MS - M15_MS;
        let mut bars = Vec::new();
        for i in 0..6 {
            let t = (last_closed - (5 - i) * M15_MS) / 1000;
            bars.push(serde_json::json!({
                "t": t, "o": 4000.0, "h": 4001.0, "l": 3999.0, "c": 4000.0, "v": 100.0
            }));
        }
        let mut tfs = HashMap::new();
        tfs.insert(
            "M15".to_string(),
            serde_json::from_value(serde_json::Value::Array(bars)).unwrap(),
        );
        let file = ExnessFile {
            symbol: "XAUUSDm".to_string(),
            server: "Exness-MT5Real28".to_string(),
            updated_at: now.format("%Y.%m.%d %H:%M:%S").to_string(),
            tick: None,
            timeframes: tfs,
        };
        let anchor = latest_closed_m15_ts(&file, now_ms).unwrap();
        assert!(anchor <= now_ms - M15_MS);
        let fresh = select_fresh_eval_bar(&[anchor], now_ms);
        assert_eq!(
            fresh,
            Some(anchor),
            "newest closed M15 closes 60s ago in this fixture and is fresh"
        );
        let old = anchor - 2 * M15_MS;
        assert_eq!(
            select_fresh_eval_bar(&[old], now_ms),
            None,
            "missed older bar is never evaluated retroactively"
        );
    }

    #[test]
    fn news_kill_blocks_candidates_without_consuming_day() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 7, 15, 0).unwrap();
        let bar_ts = now.timestamp_millis() - M15_MS;
        let bar = base_bar(bar_ts, 4000.0);
        let analyzer = sample_analyzer_signal();
        let ctx = context_with_trend("BULLISH", "BULLISH");
        let config = BotConfig {
            account_balance: 10_000.0,
            risk_percentage: 0.8,
            ..BotConfig::default()
        };
        let mut live_state = SwingFtmoLiveState::default();

        let blocked = create_candidates_for_analyzer(
            &mut live_state,
            &[],
            &config,
            false,
            Some(analyzer.clone()),
            &ctx,
            &bar,
            bar_ts,
            now,
            SOURCE_EXNESS,
        );
        assert!(blocked.is_empty(), "news kill window must block live entry");
        assert!(
            live_state.last_signal_day.is_none(),
            "news-blocked bar must not consume the one-signal-per-day slot"
        );

        let allowed = create_candidates_for_analyzer(
            &mut live_state,
            &[],
            &config,
            true,
            Some(analyzer),
            &ctx,
            &bar,
            bar_ts,
            now,
            SOURCE_EXNESS,
        );
        assert_eq!(
            allowed.len(),
            1,
            "same day can still trigger one cap_struct_15 signal after news window"
        );
        assert_eq!(allowed[0].ledger(), LEDGER_SWING_FTMO_FIXED);
    }
}
