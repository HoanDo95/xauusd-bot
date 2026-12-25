//! RSI50 Swing — live view-only signal stream.
//!
//! This is a separate strategy from the RSI50 journal shadow:
//! - Entry: H4 RSI divergence -> M15 RSI 45-55 pullback -> EMA/S/R rejection.
//! - Exit: legacy swing structural SL/TP, no time cap.
//! - One open trade at a time; view-only (no lot/risk/auto-trade).
//! - Telegram scalp only, title `RSI50 SWING SIGNAL`.
//! - Blocked when an active Daily View signal is opposite, unless the
//!   direction lock is disabled.

use crate::api::{persist_state, AppState};
use crate::macro_flow::align_signal_with_macro_flow;
use crate::math::round2;
use crate::models::{BotConfig, Candle, EntryType, Signal, SignalStatus, SignalType, Timeframe};
use crate::rsi50_shadow::{
    arm_setup, evaluate_armed, m15_candles, LevelsMode, Rsi50Setup, Rsi50ShadowState,
    Rsi50ShadowStore,
};
use crate::signal_validation::allowed_risk_bounds;
use crate::storage::PersistentStore;
use chrono::{DateTime, FixedOffset, Utc};
use std::time::Duration as StdDuration;
use tracing::{info, warn};

const INTERVAL_SECS: u64 = 30;
const STALE_MINUTES: i64 = 20;
const STREAM_LABEL: &str = "RSI50 Swing";

fn store_from_env() -> Rsi50ShadowStore {
    Rsi50ShadowStore::from_paths(
        std::env::var("RSI50_SWING_STATE_PATH")
            .unwrap_or_else(|_| "data/rsi50_swing_state.json".to_string()),
        std::env::var("RSI50_SWING_JOURNAL_PATH")
            .unwrap_or_else(|_| "data/rsi50_swing.jsonl".to_string()),
    )
}

pub fn spawn_rsi50_swing_worker(state: AppState) {
    tokio::spawn(async move {
        let store = store_from_env();
        info!(
            "⚡ [RSI50 Swing] Worker khởi động (30s; H4 divergence + RSI 45-55 + structural swing exits; view-only live)."
        );
        let mut ticker = tokio::time::interval(StdDuration::from_secs(INTERVAL_SECS));
        loop {
            ticker.tick().await;
            evaluate(&state, &store).await;
        }
    });
}

async fn evaluate(state: &AppState, store: &Rsi50ShadowStore) {
    let config = state.config.read().await.clone();
    if !config.rsi50_swing_enabled {
        return;
    }
    let now = Utc::now();
    if PersistentStore::is_market_closed_weekend(now) {
        return;
    }
    let candles = state.candles.read().await.clone();
    if !crate::daily_plan::candles_include_last_closed_m15(&candles, now) {
        return;
    }
    let bars = m15_candles(&candles);
    let Some(last) = bars.last().cloned() else {
        return;
    };
    let close_at = last.timestamp + Timeframe::M15.duration_millis();
    if (now.timestamp_millis() - close_at).max(0) > STALE_MINUTES * 60 * 1000 {
        return;
    }

    let mut swing_state = store.load_state();

    // 1. One live signal at a time. This worker owns the RSI50 Swing outcome
    // semantics: TP1 is a milestone, the runner keeps the original stop and a
    // later stop closes the trade at its actual fill.
    if swing_state.live_signal_id.is_some() {
        if manage_live_signal(state, store, &mut swing_state, &bars, &config, now).await {
            return;
        }
    } else if recover_live_signal(&mut swing_state, state.signals.read().await.as_slice()) {
        let _ = store.save_state(&swing_state);
        return;
    }

    let Some(context) = state.market_context.read().await.clone() else {
        return;
    };
    let macro_flow = state.macro_flow.read().await.clone();

    // 2. Advance the shared RSI50 setup state machine using structural levels.
    match swing_state.active.clone() {
        None => arm_setup(
            store,
            &mut swing_state,
            &context,
            &bars,
            &config,
            macro_flow.as_ref(),
            now,
            STREAM_LABEL,
        ),
        Some(setup) if setup.status == "ARMED" => {
            let news_safe = state
                .news_filter
                .read()
                .await
                .check_kill_switch(now, &config);
            let in_session =
                PersistentStore::is_within_split_session(now, config.session_filter_enabled)
                    && news_safe;
            evaluate_armed(
                store,
                &mut swing_state,
                &context,
                &bars,
                &config,
                now,
                in_session,
                LevelsMode::SwingSr,
                STREAM_LABEL,
            );
        }
        Some(setup) if setup.status == "TRIGGERED" => {
            // The trigger may have been persisted before a restart; create the
            // live signal below if it is still missing.
            let _ = setup;
        }
        Some(_) => {
            swing_state.active = None;
        }
    }

    // 3. Turn a structural trigger into a live view-only Signal.
    let Some(setup) = swing_state.active.clone() else {
        let _ = store.save_state(&swing_state);
        return;
    };
    if setup.status != "TRIGGERED" || swing_state.live_signal_id.is_some() {
        swing_state.updated_at = Some(now);
        let _ = store.save_state(&swing_state);
        return;
    }

    let Some(side) = setup.side() else {
        swing_state.active = None;
        let _ = store.save_state(&swing_state);
        return;
    };

    if config.rsi50_swing_require_htf_alignment && !swing_htf_allows(&context, side) {
        warn!(
            "⚡ [RSI50 Swing] Blocked {} {} — H4 {} / H1 {} chưa xác nhận hướng.",
            setup.direction, setup.id, context.h4.bias, context.h1.bias
        );
        swing_state.active = None;
        swing_state.last_skip_reason = Some("HTF_STRICT".to_string());
        swing_state.last_skip_at = Some(now);
        let _ = store.save_state(&swing_state);
        return;
    }

    if config.rsi50_swing_direction_lock {
        let opposite = {
            let signals = state.signals.read().await;
            crate::risk_guardrails::opposite_live_signal_exists(&signals, side)
        };
        if opposite {
            warn!(
                "⚡ [RSI50 Swing] Blocked {} {} — có live signal đang active ngược chiều.",
                setup.direction, setup.id
            );
            swing_state.active = None;
            swing_state.last_skip_reason = Some("OPPOSITE_LIVE_ACTIVE".to_string());
            swing_state.last_skip_at = Some(now);
            let _ = store.save_state(&swing_state);
            return;
        }
    }

    let data_source = state.active_data_source.read().await.clone();
    let Some(signal) = build_live_signal(
        &config,
        &setup,
        &last,
        &data_source,
        &context,
        macro_flow.as_ref(),
        now,
    ) else {
        swing_state.active = None;
        let _ = store.save_state(&swing_state);
        return;
    };

    let citation = signal.price_action_notes.clone();
    let (_message_id, telegram_status, telegram_detail) =
        match send_and_insert(state, &config, signal.clone(), &citation).await {
            Some(delivery) => delivery,
            None => {
                // Duplicate (already inserted) or failed before insert; keep the setup
                // clear so it can re-arm instead of freezing forever.
                swing_state.active = None;
                let _ = store.save_state(&swing_state);
                return;
            }
        };
    crate::workflow_events::record_at(
        &signal.id,
        "ARMED",
        setup.detected_at,
        "done",
        format!(
            "H4 divergence {} · {}",
            setup.divergence_tf, setup.divergence_direction
        ),
    );
    if let Some(pullback_at) = setup.pullback_at {
        crate::workflow_events::record_at(
            &signal.id,
            "PULLBACK",
            pullback_at,
            "done",
            format!("M15 RSI {:.1} vào vùng 45–55", setup.rsi_at_detect),
        );
    }
    if let Some(trigger_at) = setup.trigger_at {
        crate::workflow_events::record_at(
            &signal.id,
            "TRIGGER",
            trigger_at,
            "done",
            format!(
                "Rejection tại {} · entry {:.2}",
                setup.zone_kind.as_deref().unwrap_or("EMA/S-R"),
                setup.entry.unwrap_or(signal.entry_price)
            ),
        );
    }
    crate::workflow_events::record(
        &signal.id,
        "LEVELS",
        "done",
        format!(
            "Structural SL {:.2} · TP1 {:.2} · TP2 {:.2}",
            signal.stop_loss, signal.take_profit_1, signal.take_profit_2
        ),
    );
    crate::workflow_events::record(&signal.id, "TELEGRAM", telegram_status, telegram_detail);
    let signal_id = signal.id.clone();
    swing_state.live_signal_id = Some(signal_id);
    swing_state.live_tp1_hit = false;
    swing_state.live_last_candle = Some(last.timestamp);
    swing_state.updated_at = Some(now);
    let _ = store.save_state(&swing_state);
    info!(
        "⚡ [RSI50 Swing] LIVE SIGNAL {} {} @ {:.2} · structural SL {:.2}",
        signal.id, setup.direction, signal.entry_price, signal.stop_loss
    );
}

fn is_terminal(status: SignalStatus) -> bool {
    matches!(
        status,
        SignalStatus::Target1Closed
            | SignalStatus::Target2Hit
            | SignalStatus::StopLossHit
            | SignalStatus::Cancelled
    )
}

/// Crash recovery when the signal was saved before its Swing state.
fn recover_live_signal(swing_state: &mut Rsi50ShadowState, signals: &[Signal]) -> bool {
    let Some(signal) = signals.iter().find(|signal| {
        !signal.is_simulated
            && signal.dedup_key.starts_with("RSI50SWING_")
            && !is_terminal(signal.status)
    }) else {
        return false;
    };
    swing_state.live_signal_id = Some(signal.id.clone());
    swing_state.live_tp1_hit = signal.status == SignalStatus::Target1Hit;
    swing_state.live_last_candle = Some(
        signal
            .tp1_hit_candle_timestamp
            .unwrap_or(signal.candle_timestamp),
    );
    true
}

fn close_stopped_runner(
    signal: &mut Signal,
    swing_state: &mut Rsi50ShadowState,
    candle_open: f64,
    hit_sl: bool,
    outcome_time: DateTime<Utc>,
) -> bool {
    if signal.status != SignalStatus::Target1Hit || !hit_sl {
        return false;
    }
    let fill = crate::pnl::stop_fill_price(signal.signal_type, candle_open, signal.stop_loss);
    signal.status = SignalStatus::StopLossHit;
    signal.exit_price = Some(fill);
    signal.outcome_at = Some(outcome_time);
    signal.management_note = Some(format!(
        "RSI50 Swing — runner stopped at original structural SL {:.2} (fill {:.2}) after TP1; TP1 is a milestone only, no 2R lock, view-only.",
        signal.stop_loss, fill
    ));
    reset_live_state(swing_state);
    true
}

async fn manage_live_signal(
    state: &AppState,
    store: &Rsi50ShadowStore,
    swing_state: &mut Rsi50ShadowState,
    bars: &[Candle],
    config: &BotConfig,
    now: DateTime<Utc>,
) -> bool {
    let Some(signal_id) = swing_state.live_signal_id.clone() else {
        return false;
    };
    let Some(mut signal) = state
        .signals
        .read()
        .await
        .iter()
        .find(|signal| signal.id == signal_id)
        .cloned()
    else {
        clear_live_state(store, swing_state);
        return false;
    };
    if is_terminal(signal.status) {
        clear_live_state(store, swing_state);
        return false;
    }
    let cutoff = swing_state
        .live_last_candle
        .unwrap_or(signal.candle_timestamp);
    let pending: Vec<Candle> = bars
        .iter()
        .filter(|candle| candle.timestamp > cutoff)
        .cloned()
        .collect();
    if pending.is_empty() {
        return true;
    }

    let side = signal.signal_type;
    for candle in pending {
        if candle.timestamp <= signal.candle_timestamp {
            continue;
        }
        let outcome_time = DateTime::<Utc>::from_timestamp_millis(
            candle.timestamp + Timeframe::M15.duration_millis(),
        )
        .unwrap_or(now);
        let hit_sl = match side {
            SignalType::Buy => candle.low <= signal.stop_loss,
            SignalType::Sell => candle.high >= signal.stop_loss,
        };
        let hit_tp1 = match side {
            SignalType::Buy => candle.high >= signal.take_profit_1,
            SignalType::Sell => candle.low <= signal.take_profit_1,
        };
        let hit_tp2 = match side {
            SignalType::Buy => candle.high >= signal.take_profit_2,
            SignalType::Sell => candle.low <= signal.take_profit_2,
        };

        if signal.status == SignalStatus::Active && hit_sl {
            let fill = crate::pnl::stop_fill_price(side, candle.open, signal.stop_loss);
            signal.status = SignalStatus::StopLossHit;
            signal.exit_price = Some(fill);
            signal.outcome_at = Some(outcome_time);
            signal.management_note = Some(format!(
                "RSI50 Swing — structural stop hit before TP1; actual fill {:.2}; view-only, no lot/risk.",
                fill
            ));
            send_outcome(state, config, &signal).await;
            set_signal(state, &signal).await;
            crate::workflow_events::record_at(
                &signal.id,
                "SL",
                outcome_time,
                "done",
                format!("Structural SL hit before TP1 · fill {:.2}", fill),
            );
            clear_live_state(store, swing_state);
            return false;
        }
        if close_stopped_runner(&mut signal, swing_state, candle.open, hit_sl, outcome_time) {
            send_outcome(state, config, &signal).await;
            set_signal(state, &signal).await;
            crate::workflow_events::record_at(
                &signal.id,
                "RUNNER_STOP",
                outcome_time,
                "done",
                "Runner stopped at original structural SL after TP1",
            );
            let _ = store.save_state(swing_state);
            return false;
        }
        if hit_tp2 {
            signal.status = SignalStatus::Target2Hit;
            signal.exit_price = Some(signal.take_profit_2);
            signal.outcome_at = Some(outcome_time);
            signal.management_note = Some(format!(
                "RSI50 Swing — structural TP2 {:.2} hit; view-only, no lot/risk.",
                signal.take_profit_2
            ));
            send_outcome(state, config, &signal).await;
            set_signal(state, &signal).await;
            crate::workflow_events::record_at(
                &signal.id,
                "TP2",
                outcome_time,
                "done",
                format!("Structural TP2 {:.2} hit", signal.take_profit_2),
            );
            clear_live_state(store, swing_state);
            return false;
        }
        if signal.status == SignalStatus::Active && hit_tp1 {
            signal.status = SignalStatus::Target1Hit;
            signal.tp1_hit_candle_timestamp = Some(candle.timestamp);
            signal.outcome_at = Some(outcome_time);
            signal.management_note = Some(format!(
                "RSI50 Swing — TP1 {:.2} hit; runner keeps original structural SL {:.2} until TP2 {:.2} (no 2R lock, no partial booking).",
                signal.take_profit_1, signal.stop_loss, signal.take_profit_2
            ));
            send_outcome(state, config, &signal).await;
            set_signal(state, &signal).await;
            crate::workflow_events::record_at(
                &signal.id,
                "TP1",
                outcome_time,
                "done",
                format!(
                    "TP1 {:.2} hit · runner keeps original SL",
                    signal.take_profit_1
                ),
            );
            swing_state.live_tp1_hit = true;
        }

        swing_state.live_last_candle = Some(candle.timestamp);
        swing_state.updated_at = Some(outcome_time);
        let _ = store.save_state(swing_state);
    }
    true
}

async fn send_outcome(state: &AppState, config: &BotConfig, signal: &Signal) {
    if !config.rsi50_swing_telegram_enabled {
        return;
    }
    let chat_ids = crate::telegram::parse_chat_ids(&config.telegram_alert_chat_ids);
    let telegram = state.telegram.read().await.clone();
    if !crate::telegram::should_attempt_delivery(telegram.has_dashboard(), true, chat_ids.len()) {
        return;
    }
    if let Err(err) = telegram
        .send_outcome_alert_to_chats(signal, &chat_ids)
        .await
    {
        warn!("⚠️ [RSI50 Swing] Không gửi được outcome Telegram: {}", err);
    }
}

async fn set_signal(state: &AppState, signal: &Signal) {
    {
        let mut signals = state.signals.write().await;
        if let Some(existing) = signals.iter_mut().find(|item| item.id == signal.id) {
            *existing = signal.clone();
        }
    }
    if let Err(err) = persist_state(state).await {
        warn!("⚠️ [RSI50 Swing] Không lưu được outcome: {}", err);
    }
}

fn clear_live_state(store: &Rsi50ShadowStore, swing_state: &mut Rsi50ShadowState) {
    reset_live_state(swing_state);
    let _ = store.save_state(swing_state);
}

fn reset_live_state(swing_state: &mut Rsi50ShadowState) {
    swing_state.active = None;
    swing_state.live_signal_id = None;
    swing_state.live_tp1_hit = false;
    swing_state.live_last_candle = None;
    swing_state.last_skip_reason = None;
    swing_state.updated_at = Some(Utc::now());
}

/// Strict HTF alignment for the live RSI50 Swing stream.
///
/// The legacy `htf_allows` only blocks when D1 and H4 are both opposite. That
/// is too loose for entries: a SELL with H4 NEUTRAL and H1 BULLISH is a
/// counter-trend entry in the active H1 leg. Require H4 confirmation, or at
/// minimum H1 not opposing the trade.
pub(crate) fn swing_htf_allows(
    context: &crate::market_context::MarketContext,
    side: SignalType,
) -> bool {
    match side {
        SignalType::Sell => {
            context.h4.bias.eq_ignore_ascii_case("BEARISH")
                || !context.h1.bias.eq_ignore_ascii_case("BULLISH")
        }
        SignalType::Buy => {
            context.h4.bias.eq_ignore_ascii_case("BULLISH")
                || !context.h1.bias.eq_ignore_ascii_case("BEARISH")
        }
    }
}

fn build_live_signal(
    config: &BotConfig,
    setup: &Rsi50Setup,
    last: &Candle,
    data_source: &str,
    context: &crate::market_context::MarketContext,
    macro_flow: Option<&crate::macro_flow::MacroFlowSnapshot>,
    now: DateTime<Utc>,
) -> Option<Signal> {
    let side = setup.side()?;
    let entry = round2(setup.entry?);
    let stop_loss = round2(setup.stop_loss?);
    let risk = (entry - stop_loss).abs();
    let (min_risk, max_risk) = allowed_risk_bounds(entry);
    if !(min_risk..=max_risk).contains(&risk) {
        return None;
    }
    let min_tp1 =
        crate::rsi50_shadow::round_tp1_outward(entry, stop_loss, side, config.min_risk_reward);
    let requested_tp1 = round2(setup.take_profit_1?);
    let take_profit_1 = match side {
        SignalType::Buy => requested_tp1.max(min_tp1),
        SignalType::Sell => requested_tp1.min(min_tp1),
    };
    let requested_tp2 = round2(setup.take_profit_2?);
    let take_profit_2 = match side {
        SignalType::Buy => requested_tp2.max(round2(take_profit_1 + 0.02)),
        SignalType::Sell => requested_tp2.min(round2(take_profit_1 - 0.02)),
    };
    let reward_tp1 = (take_profit_1 - entry).abs();
    let reward_tp2 = (take_profit_2 - entry).abs();
    let rr = reward_tp2 / risk.max(1e-9);
    let citation = format!(
        "Nguồn: RSI50 Swing · {} divergence · {} · M15 close {}\nZone: {} {:.2} · trigger {}",
        setup.divergence_tf,
        setup.divergence_direction,
        vn_time(last.timestamp + Timeframe::M15.duration_millis()),
        setup.zone_kind.as_deref().unwrap_or("EMA/S-R"),
        setup.zone_price.unwrap_or(entry),
        setup
            .trigger_at
            .map(vn_datetime)
            .unwrap_or_else(|| vn_datetime(now))
    );
    if crate::signal_validation::validate_signal_levels(
        side,
        entry,
        stop_loss,
        take_profit_1,
        take_profit_2,
        config.min_risk_reward,
    )
    .is_err()
    {
        return None;
    }
    let rsi_state = if setup.rsi_at_detect.is_finite() {
        Some(
            if setup.rsi_at_detect >= 70.0 {
                "Overbought"
            } else if setup.rsi_at_detect <= 30.0 {
                "Oversold"
            } else {
                "Neutral"
            }
            .to_string(),
        )
    } else {
        None
    };
    let macro_alignment =
        macro_flow.map(|flow| align_signal_with_macro_flow(side.as_str(), Some(flow)).alignment);
    let dedup_key = format!("RSI50SWING_{}_{}", last.timestamp, side.as_str());
    let id = format!(
        "SIG-RSI50SWING-{}-{}",
        now.timestamp_millis(),
        side.as_str()
    );
    Some(Signal {
        id,
        symbol: config.symbol.clone(),
        signal_type: side,
        timeframe: Timeframe::M15,
        entry_price: entry,
        stop_loss,
        take_profit_1,
        take_profit_2,
        risk_points: round2(risk),
        reward_points_tp1: round2(reward_tp1),
        reward_points_tp2: round2(reward_tp2),
        risk_reward_ratio: (rr * 100.0).round() / 100.0,
        volume_surge_ratio: 0.0,
        recommended_lot_size: 0.0,
        risk_amount_usd: 0.0,
        potential_profit_tp1_usd: 0.0,
        potential_profit_tp2_usd: 0.0,
        price_action_notes: citation,
        volume_analysis_notes:
            "RSI50 H4 divergence pullback + EMA/S-R rejection; structural swing SL/TP; no time cap."
                .to_string(),
        full_rationale: format!(
            "RSI50 Swing: H4 RSI divergence, M15 RSI 45-55 pullback, rejection at {}. Structural SL/TP from swing model. H1 bias {} · H4 bias {}.",
            setup.zone_kind.as_deref().unwrap_or("EMA/S-R"),
            context.h1.bias,
            context.h4.bias
        ),
        status: SignalStatus::Active,
        created_at: now,
        telegram_message_id: None,
        dedup_key,
        candle_timestamp: last.timestamp,
        tp1_hit_candle_timestamp: None,
        is_simulated: false,
        ledger_key: String::new(),
        entry_reason: format!(
            "{}: H4 RSI {} divergence → M15 RSI 45–55 pullback → rejection tại {}; H1 {} / H4 {} thuận hướng.",
            side.as_str(),
            setup.divergence_direction,
            setup.zone_kind.as_deref().unwrap_or("EMA/S-R"),
            context.h1.bias,
            context.h4.bias
        ),
        sl_reason: format!(
            "SL cấu trúc swing {:.2} (cách entry {:.2} giá) — bảo vệ dưới/trên swing + vùng rejection {}; TP1 {:.2} / TP2 {:.2}.",
            stop_loss,
            risk,
            setup.zone_kind.as_deref().unwrap_or("EMA/S-R"),
            take_profit_1,
            take_profit_2
        ),
        confluence_score: 70,
        outcome_at: None,
        invalidation_price: None,
        exit_price: None,
        entry_type: EntryType::Market,
        candle_close_price: last.close,
        live_market_price: Some(last.close),
        retest_limit_price: None,
        data_source: data_source.to_string(),
        is_entry_filled: true,
        ai_verdict: None,
        ai_confidence: None,
        ai_reason: None,
        delta_ratio: None,
        cvd: None,
        delta: None,
        rsi_value: Some(round2(setup.rsi_at_detect)),
        rsi_state,
        rsi_divergence: Some(setup.divergence_direction.clone()),
        macro_flow_alignment: macro_alignment,
        macro_flow_note: Some("RSI50 Swing · view-only live stream".to_string()),
        cancel_reason: None,
        management_note: Some(
            "RSI50 Swing — structural swing SL/TP; TP1 is a milestone, runner keeps original SL until TP2; no time cap; view-only, no lot/risk/auto-trade."
                .to_string(),
        ),
    })
}

async fn send_and_insert(
    state: &AppState,
    config: &BotConfig,
    mut signal: Signal,
    citation: &str,
) -> Option<(Option<i64>, &'static str, String)> {
    let chat_ids = crate::telegram::parse_chat_ids(&config.telegram_alert_chat_ids);
    let _gate = state.signal_gate.lock().await;
    let duplicate = state
        .signals
        .read()
        .await
        .iter()
        .any(|existing| !existing.is_simulated && existing.dedup_key == signal.dedup_key);
    if duplicate {
        info!(
            "⚡ [RSI50 Swing] Duplicate dedup_key {}, bỏ qua.",
            signal.dedup_key
        );
        return None;
    }

    if let Some(reason) = crate::api::live_signal_block_reason(state, config, &signal, false).await
    {
        warn!(
            "⚡ [RSI50 Swing] Blocked {} {} bởi guardrail: {}",
            signal.signal_type.as_str(),
            signal.id,
            reason
        );
        return None;
    }

    let telegram = state.telegram.read().await.clone();
    let (message_id, telegram_status, telegram_detail) = if crate::telegram::should_attempt_delivery(
        telegram.has_dashboard(),
        config.rsi50_swing_telegram_enabled,
        chat_ids.len(),
    ) {
        let result = telegram
            .send_rsi50_swing_signal_alert(&signal, citation, &chat_ids)
            .await;
        let delivery = crate::telegram::telegram_delivery_from_result(result);
        if delivery.1 == "failed" {
            warn!("⚠️ [RSI50 Swing] {}", delivery.2);
        }
        delivery
    } else if !config.rsi50_swing_telegram_enabled {
        info!("⚡ [RSI50 Swing] Telegram đang tắt — signal chỉ lên dashboard.");
        (None, "skipped", "Telegram disabled".to_string())
    } else {
        warn!("⚠️ [RSI50 Swing] telegram_alert_chat_ids rỗng — signal chỉ lên dashboard.");
        (None, "skipped", "no Telegram chat configured".to_string())
    };
    signal.telegram_message_id = message_id;
    state.signals.write().await.insert(0, signal);
    if let Err(err) = persist_state(state).await {
        warn!("⚠️ [RSI50 Swing] Không lưu được signal: {}", err);
    }
    Some((message_id, telegram_status, telegram_detail))
}

fn vn_time(timestamp_ms: i64) -> String {
    let offset = FixedOffset::east_opt(7 * 3600).expect("valid offset");
    DateTime::<Utc>::from_timestamp_millis(timestamp_ms)
        .map(|at| {
            at.with_timezone(&offset)
                .format("%H:%M %d/%m/%Y")
                .to_string()
        })
        .unwrap_or_else(|| "--".to_string())
}

fn vn_datetime(at: DateTime<Utc>) -> String {
    let offset = FixedOffset::east_opt(7 * 3600).expect("valid offset");
    at.with_timezone(&offset)
        .format("%H:%M %d/%m/%Y")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market_context::build_market_context;

    fn context(h1: &str, h4: &str) -> crate::market_context::MarketContext {
        let mut context = build_market_context(&[], &[], &[], "TEST", None);
        context.h1.bias = h1.to_string();
        context.h4.bias = h4.to_string();
        context
    }

    #[test]
    fn live_swing_accepts_risk_through_one_and_a_half_percent() {
        for risk in [50.0, 60.0, 65.0] {
            assert_eq!(
                live_signal(risk).map(|s| s.risk_points),
                (risk <= 60.0).then_some(risk)
            );
        }
    }

    fn live_signal(risk: f64) -> Option<Signal> {
        let now = Utc::now();
        let last = Candle {
            timestamp: now.timestamp_millis() - Timeframe::M15.duration_millis(),
            open: 3999.0,
            high: 4001.0,
            low: 3998.0,
            close: 4000.0,
            volume: 1.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        };
        let setup = Rsi50Setup {
            id: "test".into(),
            direction: "BUY".into(),
            divergence_tf: "H4".into(),
            divergence_direction: "BULLISH".into(),
            detected_at: now,
            detected_candle: last.timestamp,
            expires_candle: last.timestamp,
            rsi_at_detect: 50.0,
            rsi_pullback_seen: true,
            pullback_at: Some(now),
            zone_kind: None,
            zone_price: None,
            entry: Some(last.close),
            stop_loss: Some(last.close - risk),
            take_profit_1: Some(last.close + 2.0 * risk),
            take_profit_2: Some(last.close + 3.0 * risk),
            risk_reward: Some(3.0),
            trigger_candle: Some(last.timestamp),
            trigger_at: Some(now),
            status: "TRIGGERED".into(),
            outcome: None,
            outcome_at: None,
            r_multiple: None,
            notes: vec![],
        };
        build_live_signal(
            &BotConfig::default(),
            &setup,
            &last,
            "TEST",
            &context("BULLISH", "BULLISH"),
            None,
            now,
        )
    }

    #[test]
    fn live_signal_rounds_tp1_outward_for_minimum_2r() {
        let now = Utc::now();
        let last = Candle {
            timestamp: now.timestamp_millis() - Timeframe::M15.duration_millis(),
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.01,
            volume: 1.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        };
        let setup = Rsi50Setup {
            id: "test-rounding".into(),
            direction: "BUY".into(),
            divergence_tf: "H4".into(),
            divergence_direction: "BULLISH".into(),
            detected_at: now,
            detected_candle: last.timestamp,
            expires_candle: last.timestamp,
            rsi_at_detect: 50.0,
            rsi_pullback_seen: true,
            pullback_at: Some(now),
            zone_kind: None,
            zone_price: None,
            entry: Some(100.01),
            stop_loss: Some(90.00),
            take_profit_1: Some(120.01),
            take_profit_2: Some(130.00),
            risk_reward: Some(3.0),
            trigger_candle: Some(last.timestamp),
            trigger_at: Some(now),
            status: "TRIGGERED".into(),
            outcome: None,
            outcome_at: None,
            r_multiple: None,
            notes: vec![],
        };
        let signal = build_live_signal(
            &BotConfig::default(),
            &setup,
            &last,
            "TEST",
            &context("BULLISH", "BULLISH"),
            None,
            now,
        )
        .expect("TP1 must be rounded outward instead of being rejected as 1.998R");
        assert_eq!(signal.entry_price, 100.01);
        assert_eq!(signal.stop_loss, 90.0);
        assert!(
            signal.take_profit_1 >= 120.03 - 1e-9,
            "tp1={} must be >= 120.03",
            signal.take_profit_1
        );
        let risk = (signal.entry_price - signal.stop_loss).abs();
        assert!((signal.take_profit_1 - signal.entry_price).abs() / risk >= 2.0 - 1e-9);
        assert!(signal.take_profit_2 > signal.take_profit_1 + 0.01);
    }

    #[test]
    fn live_signal_carries_entry_and_sl_reasons() {
        let signal = live_signal(50.0).expect("live signal");
        assert_eq!(signal.ledger(), crate::models::LEDGER_LEGACY);
        assert!(signal.entry_reason.contains("H4 RSI"));
        assert!(signal.entry_reason.contains("pullback"));
        assert!(signal.entry_reason.contains("BULLISH"));
        assert!(signal.sl_reason.contains("SL cấu trúc swing"));
        assert!(signal.sl_reason.contains("risk") || signal.sl_reason.contains("cách entry"));
    }

    #[test]
    fn stopped_runner_is_terminal_and_cannot_be_recovered_again() {
        let mut signal = live_signal(50.0).unwrap();
        signal.status = SignalStatus::Target1Hit;
        signal.tp1_hit_candle_timestamp =
            Some(signal.candle_timestamp + Timeframe::M15.duration_millis());
        signal.outcome_at = Some(signal.created_at + chrono::Duration::minutes(15));
        let mut state = Rsi50ShadowState::default();
        assert!(recover_live_signal(
            &mut state,
            std::slice::from_ref(&signal)
        ));
        assert_eq!(state.live_signal_id.as_ref(), Some(&signal.id));
        assert_eq!(state.live_last_candle, signal.tp1_hit_candle_timestamp);
        let stopped_at = signal.created_at + chrono::Duration::minutes(30);
        assert!(!close_stopped_runner(
            &mut signal,
            &mut state,
            3950.0,
            false,
            stopped_at
        ));
        assert!(close_stopped_runner(
            &mut signal,
            &mut state,
            3950.0,
            true,
            stopped_at
        ));
        assert_eq!(signal.status, SignalStatus::StopLossHit);
        assert_eq!(signal.exit_price, Some(3950.0));
        assert_eq!(signal.outcome_at, Some(stopped_at));
        let note = signal.management_note.as_deref().unwrap_or("");
        assert!(note.contains("original structural SL"));
        assert!(note.contains("no 2R lock"));
        assert!(state.live_signal_id.is_none());
        assert!(state.live_last_candle.is_none());
        assert!(!state.live_tp1_hit);
        assert!(!recover_live_signal(
            &mut state,
            std::slice::from_ref(&signal)
        ));
        assert!(state.live_signal_id.is_none());
        assert!(!close_stopped_runner(
            &mut signal,
            &mut state,
            3950.0,
            true,
            stopped_at
        ));
        let stats = crate::tracker::compute_stats(&[signal]);
        assert_eq!(
            (stats.active, stats.closed, stats.tp1_hits, stats.sl_hits),
            (0, 1, 0, 1)
        );
        assert_eq!(stats.net_r, -1.0);
    }

    #[test]
    fn stopped_runner_gap_through_original_sl_fills_at_open() {
        let mut signal = live_signal(50.0).unwrap();
        signal.status = SignalStatus::Target1Hit;
        let mut state = Rsi50ShadowState::default();
        let stopped_at = signal.created_at + chrono::Duration::minutes(30);
        assert!(close_stopped_runner(
            &mut signal,
            &mut state,
            3920.0,
            true,
            stopped_at
        ));
        assert_eq!(signal.exit_price, Some(3920.0));
        let stats = crate::tracker::compute_stats(&[signal]);
        assert!((stats.net_r + 1.6).abs() < 1e-9, "net_r={}", stats.net_r);
    }

    #[test]
    fn strict_htf_blocks_sell_when_h1_bullish_and_h4_not_bearish() {
        assert!(!swing_htf_allows(
            &context("BULLISH", "NEUTRAL"),
            SignalType::Sell
        ));
        assert!(!swing_htf_allows(
            &context("BULLISH", "MIXED"),
            SignalType::Sell
        ));
    }

    #[test]
    fn strict_htf_allows_sell_when_h1_not_bullish_or_h4_bearish() {
        assert!(swing_htf_allows(
            &context("BEARISH", "NEUTRAL"),
            SignalType::Sell
        ));
        assert!(swing_htf_allows(
            &context("BULLISH", "BEARISH"),
            SignalType::Sell
        ));
    }

    #[test]
    fn strict_htf_mirrors_for_buy() {
        assert!(!swing_htf_allows(
            &context("BEARISH", "NEUTRAL"),
            SignalType::Buy
        ));
        assert!(swing_htf_allows(
            &context("BULLISH", "NEUTRAL"),
            SignalType::Buy
        ));
        assert!(swing_htf_allows(
            &context("BEARISH", "BULLISH"),
            SignalType::Buy
        ));
    }
}
