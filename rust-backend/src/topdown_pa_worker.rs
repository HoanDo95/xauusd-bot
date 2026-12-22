//! Shadow worker for Top-Down PA V2.2 (anchored Volume Profile + V2.2 research
//! candidate: Breakout VA close-mode, single TP, strong-trend-only, min risk
//! ATR 1.0). Reads the local read-only Exness feed, evaluates once per newly
//! closed M15 bar, tracks hypothetical outcomes, persists shadow journal/state
//! and publishes a read-only API snapshot. It never writes live signals,
//! notifications, quota, config or broker execution.

use crate::api::AppState;
use crate::exness_feed::{exness_candles, load_exness_file, ExnessFile, EXNESS_MAX_AGE_SECS};
use crate::models::{BotConfig, Candle, Timeframe};
use crate::topdown_pa::{
    evaluate_v2_bar_stateful, Side, TopDownConfig, TopDownGuardrailInput, VpInput, VpTpMode, M15_MS,
};
use crate::topdown_shadow::{advance_shadow_records, TopDownShadowStore};
use chrono::{TimeZone, Utc};
use chrono_tz::Europe::Prague;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{debug, info, warn};

const H1_MS: i64 = 60 * 60 * 1000;
const H4_MS: i64 = 4 * H1_MS;

/// Shadow-only V2.2 candidate config (approved 2026-12-22):
/// BREAKOUT_VA close-mode + SingleTp + strong-trend-only + SL >= 1.0*ATR15.
/// Live signals/config are never modified by this worker.
pub fn build_topdown_config(bot: &BotConfig) -> TopDownConfig {
    let mut cfg = TopDownConfig::default();
    cfg.account_balance = bot.account_balance;
    cfg.risk_percentage = bot.risk_percentage;
    cfg.min_rr = bot.min_risk_reward;
    cfg.max_signals_per_day = bot.max_signals_per_day;
    cfg.max_concurrent_signals = bot.max_concurrent_signals;
    cfg.max_daily_loss_r = bot.max_daily_loss_r;
    cfg.same_direction_cooldown_minutes = bot.same_direction_cooldown_minutes;
    // Research candidate V2.2 (shadow read-only):
    cfg.vp_breakout_retest = false;
    cfg.vp_tp_mode = VpTpMode::SingleTp;
    cfg.vp_require_strong_trend = true;
    cfg.vp_min_risk_atr_mult = 1.0;
    cfg.vp_max_risk_atr_mult = 0.0;
    cfg.vp_tp_r_cap_1 = 0.0;
    cfg.vp_tp_r_cap_2 = 0.0;
    cfg.vp_sl_buffer_spread = 0.25;
    cfg.sanitized()
}

fn closed_prefix<'a>(bars: &'a [Candle], tf_ms: i64, close_time_ms: i64) -> &'a [Candle] {
    let mut end = bars.len();
    while end > 0 && bars[end - 1].timestamp + tf_ms > close_time_ms {
        end -= 1;
    }
    &bars[..end]
}

fn latest_closed_m15_ts(file: &ExnessFile, now_ms: i64) -> Option<i64> {
    let m15 = exness_candles(file, "M15", Timeframe::M15, 500);
    m15.iter()
        .rev()
        .find(|c| c.timestamp + M15_MS <= now_ms)
        .map(|c| c.timestamp)
}

fn prague_day_of_ms(ms: i64) -> Option<chrono::NaiveDate> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.with_timezone(&Prague).date_naive())
}

/// FTMO-style guardrails derived ONLY from the shadow journal (never from live
/// signals), mirroring the pre-registered backtest overlay:
/// - signals_today: accepted shadow triggers whose entry (next M15 open) falls
///   on today's Prague date;
/// - live_open_signals: shadow records currently OPEN/PENDING (max concurrent);
/// - daily_realized_r: sum outcome_r of shadow records closed today (Prague);
/// - per-side cooldown: latest accepted trigger bar timestamp for BUY / SELL.
/// Session and news filters are left permissive to match the backtested
/// universe; spread/staleness still come from the live read-only feed.
pub fn build_shadow_guardrails(
    store: &TopDownShadowStore,
    file: &ExnessFile,
    ltf_bar_ts: i64,
) -> TopDownGuardrailInput {
    let today = prague_day_of_ms(ltf_bar_ts + M15_MS);
    let mut signals_today = 0usize;
    let mut open_now = 0usize;
    let mut daily_realized_r = 0.0;
    let mut last_buy: Option<i64> = None;
    let mut last_sell: Option<i64> = None;
    for rec in &store.records {
        let accepted = rec.decision == "TRIGGERED" && rec.status != "SKIPPED";
        if accepted {
            let entry_ms = rec.opened_at_ms.unwrap_or(rec.ltf_bar_ts + M15_MS);
            if prague_day_of_ms(entry_ms) == today {
                signals_today += 1;
            }
            match rec.side {
                Side::Buy => {
                    last_buy = Some(last_buy.map_or(rec.ltf_bar_ts, |v| v.max(rec.ltf_bar_ts)))
                }
                Side::Sell => {
                    last_sell = Some(last_sell.map_or(rec.ltf_bar_ts, |v| v.max(rec.ltf_bar_ts)))
                }
            }
        }
        if accepted && (rec.status == "OPEN" || rec.status == "PENDING") {
            open_now += 1;
        }
        if let (Some(closed_ms), Some(r)) = (rec.closed_at_ms, rec.outcome_r) {
            if rec.decision == "TRIGGERED" && prague_day_of_ms(closed_ms) == today {
                daily_realized_r += r;
            }
        }
    }
    let bar_close_secs = (ltf_bar_ts + M15_MS) / 1000;
    let (spread, tick_fresh) = match file.tick.as_ref() {
        Some(t) if t.time > 0 => (
            t.spread(),
            (bar_close_secs - t.time).abs() <= EXNESS_MAX_AGE_SECS,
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
        news_kill_active: false,
        session_allowed: true,
        spread,
        spread_stale: !tick_fresh || spread.is_none(),
    }
}

/// Process one fresh feed snapshot in a single-shot helper (used by tests).
/// In live daemon mode the worker loop below processes every newly closed bar.
pub fn process_feed_with_guardrails(
    store: &mut TopDownShadowStore,
    file: &ExnessFile,
    now_ms: i64,
    config: &TopDownConfig,
    guardrails: &TopDownGuardrailInput,
) -> Result<usize, String> {
    let Some(now_dt) = Utc.timestamp_millis_opt(now_ms).single() else {
        return Ok(0);
    };
    if !file.is_fresh(now_dt, EXNESS_MAX_AGE_SECS) {
        return Ok(0);
    }
    let h4 = exness_candles(file, "H4", Timeframe::H4, 500);
    let h1 = exness_candles(file, "H1", Timeframe::H1, 500);
    let m15 = exness_candles(file, "M15", Timeframe::M15, 500);
    let Some(last_m15) = m15.last() else {
        return Ok(0);
    };
    let ltf_bar_ts = last_m15.timestamp;
    if ltf_bar_ts + M15_MS > now_ms {
        return Ok(0);
    }
    if ltf_bar_ts <= store.last_processed_ltf_bar_ts {
        return Ok(0);
    }
    store.push_m15_bars(&m15);
    let Some(bar) = store
        .m15_history
        .iter()
        .find(|c| c.timestamp == ltf_bar_ts)
        .cloned()
    else {
        return Ok(0);
    };
    let _ = advance_shadow_records(store, &bar);
    let m15_slice: Vec<Candle> = store
        .m15_history
        .iter()
        .filter(|c| c.timestamp <= ltf_bar_ts)
        .cloned()
        .collect();
    let close_ms = ltf_bar_ts + M15_MS;
    let h1_closed = closed_prefix(&h1, H1_MS, close_ms);
    let h4_closed = closed_prefix(&h4, H4_MS, close_ms);
    let input = VpInput {
        h4: h4_closed,
        h1: h1_closed,
        m15: &m15_slice,
        ltf_bar_ts,
        guardrails,
        config,
    };
    let evaluated_at = now_dt.to_rfc3339();
    let ev = evaluate_v2_bar_stateful(&input, &mut store.vp_state, &evaluated_at);
    let count = ev.records.len();
    for rec in ev.records {
        store.push_record(rec)?;
    }
    store.last_processed_ltf_bar_ts = ltf_bar_ts;
    store.updated_at = Some(evaluated_at);
    store.save_state()?;
    Ok(count)
}

#[derive(Debug, Deserialize)]
struct SeedFile {
    bars: Vec<SeedBar>,
}

#[derive(Debug, Deserialize)]
struct SeedBar {
    t: i64,
    o: f64,
    h: f64,
    l: f64,
    c: f64,
    v: f64,
}

/// Load an optional offline M15 seed (`{"bars":[{t,o,h,l,c,v}]}`, t seconds)
/// so a fresh shadow store has full daily/weekly Volume Profile history from
/// its first bar instead of starting with only the feed's 500 M15 bars.
pub fn load_seed_m15(path: &Path) -> Vec<Candle> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<SeedFile>(&raw) else {
        warn!("[TopDownV2] seed file invalid JSON: {}", path.display());
        return Vec::new();
    };
    let mut bars: Vec<Candle> = parsed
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
            timeframe: Timeframe::M15,
        })
        .collect();
    bars.sort_by_key(|c| c.timestamp);
    bars.dedup_by_key(|c| c.timestamp);
    bars
}

/// Select the single pending closed M15 bar that may be evaluated as a new
/// shadow signal: only the newest pending bar, and only when its close is
/// recent (real-time). Older missed bars (worker/WSL downtime, market closed)
/// are advanced for outcome tracking but never replayed as retrogade signals.
pub fn select_eval_bar_ts(pending: &[i64], now_ms: i64) -> Option<i64> {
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

pub fn spawn_topdown_shadow_worker(state: AppState) {
    let enabled = std::env::var("TOPDOWN_SHADOW_ENABLED")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true);
    if !enabled {
        info!("[TopDownV2] shadow worker disabled by TOPDOWN_SHADOW_ENABLED");
        return;
    }
    let feed_path =
        std::env::var("EXNESS_BARS_PATH").unwrap_or_else(|_| "data/exness_bars.json".to_string());
    let data_dir = std::env::var("TOPDOWN_SHADOW_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("data"));
    let seed_path = std::env::var("TOPDOWN_SHADOW_SEED_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| data_dir.join("topdown_v2_m15_seed.json"));
    info!(
        "[TopDownV2] shadow V2.2 worker starting: feed={} data_dir={} seed={} (BreakoutVA single_tp close, strong-trend, minRiskATR1.0, shadow-only)",
        feed_path,
        data_dir.display(),
        seed_path.display()
    );
    tokio::spawn(async move {
        let mut store = TopDownShadowStore::load(&data_dir);
        // Fresh deploy: seed M15 history (offline cache if available), merge the
        // feed's recent M15 bars, then anchor to the latest closed bar so old
        // history is never replayed as retroactive signals.
        if store.last_processed_ltf_bar_ts == 0 {
            let seed = load_seed_m15(&seed_path);
            if !seed.is_empty() {
                info!(
                    "[TopDownV2] seeded {} M15 bars from {}",
                    seed.len(),
                    seed_path.display()
                );
                store.push_m15_bars(&seed);
            }
            if let Some(file) = load_exness_file(Path::new(&feed_path)) {
                let m15 = exness_candles(&file, "M15", Timeframe::M15, 500);
                store.push_m15_bars(&m15);
                let now_ms = Utc::now().timestamp_millis();
                if let Some(latest) = latest_closed_m15_ts(&file, now_ms) {
                    store.last_processed_ltf_bar_ts = latest;
                    store.updated_at = Some(Utc::now().to_rfc3339());
                    if let Err(err) = store.save_state() {
                        warn!("[TopDownV2] initial save failed: {}", err);
                    }
                }
            }
            if store.last_processed_ltf_bar_ts == 0 {
                // Feed not available yet at startup: anchor to the latest closed
                // M15 boundary now so seeded history is never replayed later.
                let now_ms = Utc::now().timestamp_millis();
                store.last_processed_ltf_bar_ts = (now_ms / M15_MS) * M15_MS - M15_MS;
                store.updated_at = Some(Utc::now().to_rfc3339());
                if let Err(err) = store.save_state() {
                    warn!("[TopDownV2] fallback anchor save failed: {}", err);
                }
            }
        }
        {
            let bot = state.config.read().await.clone();
            let cfg = build_topdown_config(&bot);
            *state.topdown_shadow.write().await = store.snapshot(true, &cfg);
        }
        let mut ticker = tokio::time::interval(Duration::from_secs(15));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let Some(file) = load_exness_file(Path::new(&feed_path)) else {
                continue;
            };
            let now_dt = Utc::now();
            if !file.is_fresh(now_dt, EXNESS_MAX_AGE_SECS) {
                debug!("[TopDownV2] feed stale; skipping");
                continue;
            }
            let now_ms = now_dt.timestamp_millis();
            let m15 = exness_candles(&file, "M15", Timeframe::M15, 500);
            store.push_m15_bars(&m15);
            let pending: Vec<i64> = store
                .m15_history
                .iter()
                .filter(|c| {
                    c.timestamp > store.last_processed_ltf_bar_ts && c.timestamp + M15_MS <= now_ms
                })
                .map(|c| c.timestamp)
                .collect();
            if pending.is_empty() {
                continue;
            }
            let eval_ts = select_eval_bar_ts(&pending, now_ms);
            if pending.len() > 1 || eval_ts.is_none() {
                debug!(
                    "[TopDownV2] advance {} missed/stale bar(s) without evaluation (eval={:?}, now={})",
                    pending.len(),
                    eval_ts,
                    now_dt
                );
            }
            let bot = state.config.read().await.clone();
            let cfg = build_topdown_config(&bot);
            let mut changed_snapshot = false;
            let mut last_eval_at: Option<String> = None;
            for bar_ts in pending {
                let Some(bar) = store
                    .m15_history
                    .iter()
                    .find(|c| c.timestamp == bar_ts)
                    .cloned()
                else {
                    continue;
                };
                // Outcome tracking always advances through every newly closed bar.
                advance_shadow_records(&mut store, &bar);
                if Some(bar_ts) == eval_ts {
                    let m15_slice: Vec<Candle> = store
                        .m15_history
                        .iter()
                        .filter(|c| c.timestamp <= bar_ts)
                        .cloned()
                        .collect();
                    let close_ms = bar_ts + M15_MS;
                    let h4 = exness_candles(&file, "H4", Timeframe::H4, 500);
                    let h1 = exness_candles(&file, "H1", Timeframe::H1, 500);
                    let h4_closed = closed_prefix(&h4, H4_MS, close_ms);
                    let h1_closed = closed_prefix(&h1, H1_MS, close_ms);
                    let bar_dt = Utc
                        .timestamp_millis_opt(close_ms)
                        .single()
                        .unwrap_or(now_dt);
                    let guardrails = build_shadow_guardrails(&store, &file, bar_ts);
                    let input = VpInput {
                        h4: h4_closed,
                        h1: h1_closed,
                        m15: &m15_slice,
                        ltf_bar_ts: bar_ts,
                        guardrails: &guardrails,
                        config: &cfg,
                    };
                    let evaluated_at = bar_dt.to_rfc3339();
                    let ev = evaluate_v2_bar_stateful(&input, &mut store.vp_state, &evaluated_at);
                    for rec in &ev.records {
                        info!(
                            "[TopDownV2] {} {} {} {}",
                            rec.playbook.as_str(),
                            rec.side.as_str(),
                            rec.decision,
                            rec.confirmation
                        );
                    }
                    for rec in ev.records {
                        if let Err(err) = store.push_record(rec) {
                            warn!("[TopDownV2] push record failed: {}", err);
                        }
                    }
                    last_eval_at = Some(evaluated_at);
                }
                store.last_processed_ltf_bar_ts = bar_ts;
                changed_snapshot = true;
            }
            if changed_snapshot {
                store.updated_at = Some(last_eval_at.unwrap_or_else(|| now_dt.to_rfc3339()));
                if let Err(err) = store.save_state() {
                    warn!("[TopDownV2] save state failed: {}", err);
                }
                let bot = state.config.read().await.clone();
                let cfg = build_topdown_config(&bot);
                *state.topdown_shadow.write().await = store.snapshot(true, &cfg);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topdown_pa::{
        BiasRegime, GuardrailEvaluation, VpPlaybook, VpProfile, VpProfileKind, VpRecord, VpSetup,
        VpTrendContext,
    };
    use chrono::DateTime;

    fn feed_json(now: DateTime<Utc>, updated_at: DateTime<Utc>) -> String {
        let now_ms = now.timestamp_millis();
        let last_open = (now_ms / M15_MS) * M15_MS - M15_MS;
        let bars: Vec<serde_json::Value> = (0..6)
            .map(|i| {
                let t = (last_open - (5 - i) * M15_MS) / 1000;
                serde_json::json!({"t": t, "o": 2000.0, "h": 2001.0, "l": 1999.0, "c": 2000.0, "v": 100.0})
            })
            .collect();
        serde_json::json!({
            "symbol": "XAUUSD",
            "server": "Exness-API",
            "updated_at": updated_at.format("%Y.%m.%d %H:%M:%S").to_string(),
            "tick": {"bid": 2000.0, "ask": 2000.2, "time": now.timestamp()},
            "timeframes": {"M15": bars, "H1": bars, "H4": bars, "D1": bars}
        })
        .to_string()
    }

    fn shadow_record(
        id: &str,
        side: Side,
        decision: &str,
        status: &str,
        ltf_bar_ts: i64,
        opened_at_ms: Option<i64>,
        closed_at_ms: Option<i64>,
        outcome_r: Option<f64>,
    ) -> VpRecord {
        VpRecord {
            id: id.to_string(),
            evaluated_at: "2026-12-22T00:00:00Z".to_string(),
            ltf_bar_ts,
            playbook: VpPlaybook::BreakoutVa,
            side,
            decision: decision.to_string(),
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
                trend: "STRONG_BULL".to_string(),
            },
            price_location: "ABOVE_VAH".to_string(),
            atr14_m15: 5.0,
            volume_ratio: Some(1.5),
            spread_usd: 0.25,
            guardrails: GuardrailEvaluation::default(),
            setup: Some(VpSetup {
                playbook: VpPlaybook::BreakoutVa,
                side,
                entry: 2000.0,
                stop_loss: 1995.0,
                take_profit_1: 2010.0,
                take_profit_2: 2015.0,
                risk_distance: 5.0,
                reward_tp1: 10.0,
                reward_tp2: 15.0,
                rr_tp1: 2.0,
                rr_tp2: 3.0,
                risk_usd: 70.0,
                lot: 0.14,
                trigger_type: "BREAKOUT_CLOSE".to_string(),
                confirmation: "CLOSE_BREAKOUT_VOLUME".to_string(),
                tp_mode: VpTpMode::SingleTp,
                min_rr: 2.0,
            }),
            status: status.to_string(),
            entry_fill: None,
            opened_at_ms,
            closed_at_ms,
            tp1_hit: false,
            outcome_r,
        }
    }

    #[test]
    fn test_select_eval_bar_ts_only_latest_fresh() {
        let now_ms = 1_792_000_020_000i64; // arbitrary ms timestamp
        let latest = (now_ms / M15_MS) * M15_MS - M15_MS;
        // Bar close = latest + M15_MS = floor(now to M15); fresh within 180s.
        assert_eq!(select_eval_bar_ts(&[latest], now_ms), Some(latest));
        assert_eq!(
            select_eval_bar_ts(&[latest - M15_MS, latest], now_ms),
            Some(latest)
        );
        // Stale (missed) bar after downtime is not evaluated.
        assert_eq!(
            select_eval_bar_ts(&[latest], now_ms + (EXNESS_MAX_AGE_SECS + 1) * 1000),
            None
        );
        assert_eq!(select_eval_bar_ts(&[], now_ms), None);
    }

    #[test]
    fn test_build_topdown_config_v22_candidate_flags() {
        let bot = BotConfig::default();
        let cfg = build_topdown_config(&bot);
        assert!(!cfg.vp_breakout_retest);
        assert_eq!(cfg.vp_tp_mode, VpTpMode::SingleTp);
        assert!(cfg.vp_require_strong_trend);
        assert!((cfg.vp_min_risk_atr_mult - 1.0).abs() < 1e-9);
        assert_eq!(cfg.vp_max_risk_atr_mult, 0.0);
        assert_eq!(cfg.vp_tp_r_cap_1, 0.0);
        assert_eq!(cfg.vp_tp_r_cap_2, 0.0);
    }

    #[test]
    fn test_build_shadow_guardrails_from_records_only() {
        let now = Utc::now();
        // Use a bar whose close is near `now` so tick is fresh.
        let bar_ts = (now.timestamp_millis() / M15_MS) * M15_MS - M15_MS;
        let entry1 = bar_ts + M15_MS;
        let mut file: ExnessFile = serde_json::from_str(&feed_json(now, now)).unwrap();
        file.tick.as_mut().unwrap().time = (bar_ts + M15_MS) / 1000;
        let dir = tempfile::tempdir().unwrap();
        let mut store = TopDownShadowStore::load(dir.path());
        store.records = vec![
            shadow_record(
                "r1",
                Side::Buy,
                "TRIGGERED",
                "OPEN",
                bar_ts,
                Some(entry1),
                None,
                None,
            ),
            shadow_record(
                "r2",
                Side::Buy,
                "BLOCKED",
                "BLOCKED",
                bar_ts,
                None,
                None,
                None,
            ),
            shadow_record(
                "r3",
                Side::Sell,
                "TRIGGERED",
                "TP1",
                bar_ts,
                Some(entry1),
                Some(entry1),
                Some(2.0),
            ),
        ];
        let g = build_shadow_guardrails(&store, &file, bar_ts);
        assert_eq!(g.signals_today, 2, "only TRIGGERED accepted records count");
        assert_eq!(
            g.live_open_signals, 1,
            "OPEN shadow record counts as concurrent"
        );
        assert!((g.daily_realized_r - 2.0).abs() < 1e-9);
        assert_eq!(g.last_buy_signal_ts, Some(bar_ts));
        assert_eq!(g.last_sell_signal_ts, Some(bar_ts));
        assert_eq!(g.last_same_direction_signal_ts, None);
        assert!(!g.opposite_live_signal_exists);
        assert!(g.session_allowed && !g.news_kill_active);
        assert!((g.spread.expect("spread") - 0.2).abs() < 1e-9);
        assert!(!g.spread_stale);
    }

    #[test]
    fn test_load_seed_m15_parses_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed.json");
        let raw = serde_json::json!({"bars": [
            {"t": 200, "o": 2.0, "h": 2.5, "l": 1.5, "c": 2.2, "v": 200.0},
            {"t": 100, "o": 1.0, "h": 1.5, "l": 0.5, "c": 1.2, "v": 100.0},
            {"t": 200, "o": 2.0, "h": 2.5, "l": 1.5, "c": 2.2, "v": 200.0}
        ]});
        std::fs::write(&path, raw.to_string()).unwrap();
        let bars = load_seed_m15(&path);
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].timestamp, 100_000);
        assert_eq!(bars[1].timestamp, 200_000);
        assert_eq!(bars[1].volume, 200.0);
        assert!(load_seed_m15(&dir.path().join("missing.json")).is_empty());
    }

    #[test]
    fn test_process_feed_once_dedup_and_stale_skip() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let file: ExnessFile = serde_json::from_str(&feed_json(now, now)).unwrap();
        let cfg = TopDownConfig::default();
        let guard = TopDownGuardrailInput {
            spread: Some(0.2),
            session_allowed: true,
            ..TopDownGuardrailInput::default()
        };
        let mut store = TopDownShadowStore::load(dir.path());
        let first =
            process_feed_with_guardrails(&mut store, &file, now.timestamp_millis(), &cfg, &guard)
                .expect("process");
        assert_eq!(first, 0, "synthetic feed has too few bars for v2 signals");
        assert_eq!(
            store.last_processed_ltf_bar_ts,
            store.m15_history.last().unwrap().timestamp
        );
        assert!(TopDownShadowStore::state_path(dir.path()).exists());
        // Same bar -> dedup.
        let second =
            process_feed_with_guardrails(&mut store, &file, now.timestamp_millis(), &cfg, &guard)
                .expect("second");
        assert_eq!(second, 0);
        let loaded = TopDownShadowStore::load(dir.path());
        assert_eq!(loaded.total_records, 0);
        assert!(!loaded.m15_history.is_empty());
        // Stale feed -> skipped without changing last processed.
        let stale = now - chrono::Duration::minutes(10);
        let stale_file: ExnessFile = serde_json::from_str(&feed_json(now, stale)).unwrap();
        let before = loaded.last_processed_ltf_bar_ts;
        let mut store2 = TopDownShadowStore::load(dir.path());
        let res = process_feed_with_guardrails(
            &mut store2,
            &stale_file,
            now.timestamp_millis(),
            &cfg,
            &guard,
        )
        .expect("stale");
        assert_eq!(res, 0);
        assert_eq!(store2.last_processed_ltf_bar_ts, before);
    }
}
