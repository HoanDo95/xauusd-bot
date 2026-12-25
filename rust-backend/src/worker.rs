use crate::action_alerts::candle_is_closed_and_fresh;
use crate::ai_decision::{
    ai_decision_enabled, decision_blocks_or_approves, relaxed_candidate_config,
    review_market_decision, AiDecision,
};
use crate::analyzer::GoldMarketAnalyzer;
use crate::api::{attach_macro_flow_alignment, dispatch_signal_outcomes, persist_state, AppState};
use crate::decision_gates::confirmed_signal_with_gates;
use crate::decision_trace::{
    config_hash, decision_id, h4_atr_percentile, snapshot_hash, wick_body_ratio, zone_quality,
    STRATEGY_VERSION,
};
use crate::macro_flow::MacroFlowSnapshot;
use crate::market_context::{
    build_market_context, htf_allows_signal, shift_candles_prices, MarketContext,
};
use crate::market_feed::{
    volume_source_has_buy_sell_delta, MarketDataFeed, MarketFeedSnapshot,
    SOURCE_TWELVEDATA_YAHOO_VOLUME,
};
use crate::market_view::{score_market, score_scenario, MarketScore};
use crate::models::{BotConfig, Candle, Signal, Timeframe};
use crate::news_filter::EconomicEvent;
use crate::risk_guardrails::{
    buy_rsi_h1_block_reason, counter_macro_block_reason, evaluate_risk_guardrails,
    opposite_live_signal_exists,
};
use crate::rsi::{divergence_label, rsi_allows_signal, rsi_series, rsi_snapshot};
use crate::scenario_signal::best_confirmed_scenario;
use crate::scenarios::WATCH_SETUP_MAX_BARS;
use crate::scenarios::{
    anti_chase_blocks_breakout, build_scenarios, Scenario, ScenarioResponse, WatchedSetup,
};
use crate::scheduler::DailyScheduler;
use crate::session_alerts::evaluate_and_dispatch;
use crate::signal_review::{review_blocks_signal, review_signal};
use crate::signal_validation::validate_signal_levels;
use crate::storage::PersistentStore;
use crate::tracker::{evaluate_active_signals_with_sources, PendingConfirmation};
use crate::trigger_journal::{record, regime_label, TriggerEvent, TriggerJournal};
use crate::volume_delta::{compute_delta, delta_allows_signal};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::time::Instant;
use tracing::{info, warn};

/// Cache spot XAU/USD 300s (~288 calls/day), an toàn cho TwelveData free tier.
const SPOT_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

async fn resolve_spot_price(
    market_feed: &MarketDataFeed,
    cache: &mut Option<(f64, Instant)>,
) -> Option<f64> {
    if let Some((price, fetched_at)) = *cache {
        if fetched_at.elapsed() < SPOT_CACHE_TTL {
            return Some(price);
        }
    }

    let price = market_feed.fetch_spot_xau_usd().await?;
    *cache = Some((price, Instant::now()));
    Some(price)
}

/// PAXG basis = spot XAU/USD − (live PAXG − broker offset thủ công).
///
/// Chỉ chấp nhận basis hữu hạn và nằm trong biên hợp lý để một lần spot lỗi
/// (giá 0/NaN/outlier) không thể kéo toàn bộ nến PAXG lệch hàng trăm USD.
fn compute_spot_basis(
    snapshot: &MarketFeedSnapshot,
    spot_price: f64,
    broker_price_offset: f64,
) -> Option<f64> {
    let raw_live = snapshot
        .live_price
        .or_else(|| snapshot.candles.last().map(|candle| candle.close))?;

    if !spot_price.is_finite()
        || spot_price <= 0.0
        || !(500.0..=10_000.0).contains(&spot_price)
        || !raw_live.is_finite()
    {
        return None;
    }

    let basis = spot_price - (raw_live - broker_price_offset);
    if !basis.is_finite() || basis.abs() > (spot_price * 0.02).max(50.0) {
        return None;
    }

    Some(basis.clamp(-100.0, 100.0))
}

/// Căn snapshot Binance PAXG về spot XAU/USD. Trả (spot, basis) nếu áp dụng thành công.
pub async fn apply_spot_basis(
    snapshot: &mut MarketFeedSnapshot,
    config: &BotConfig,
    market_feed: &MarketDataFeed,
    cache: &mut Option<(f64, Instant)>,
) -> Option<(f64, f64)> {
    if !config.use_auto_spot_basis || snapshot.source != "BINANCE_PAXG" {
        return None;
    }

    let spot_price = resolve_spot_price(market_feed, cache).await?;
    let basis = compute_spot_basis(snapshot, spot_price, config.broker_price_offset)?;
    MarketDataFeed::shift_snapshot_prices(snapshot, basis);
    info!("🌐 Spot basis: spot={:.2}, basis={:+.2}", spot_price, basis);
    Some((spot_price, basis))
}

/// Chuẩn hóa `data_source` từ cấu hình cũ: chỉ map giá trị rỗng/không hợp lệ
/// về BINANCE_PAXG; giữ nguyên TWELVEDATA do user chọn (Phase C1).
pub fn normalize_data_source(config: &mut BotConfig) {
    config.data_source = match config.data_source.trim().to_uppercase().as_str() {
        "TWELVEDATA" => "TWELVEDATA",
        "OANDA" => "OANDA",
        "EXNESS" => "EXNESS",
        _ => "BINANCE_PAXG",
    }
    .to_string();
}

/// Nhãn nguồn giá cho panel "view toàn cảnh" khi HTF lấy từ Binance PAXG.
fn htf_price_source(spot_basis: Option<f64>) -> String {
    if spot_basis.is_some() {
        "BINANCE_PAXG+TWELVEDATA_SPOT".to_string()
    } else {
        "BINANCE_PAXG".to_string()
    }
}

/// Nhãn nguồn giá HTF khi dùng TwelveData; ưu tiên nhãn Yahoo nếu có.
fn twelve_htf_price_source(sources: &[&str]) -> &'static str {
    if sources
        .iter()
        .any(|source| source.contains("+YAHOO_FUTURES_VOLUME"))
    {
        SOURCE_TWELVEDATA_YAHOO_VOLUME
    } else if sources.iter().any(|source| source.contains("+PAXG_VOLUME")) {
        "TWELVEDATA_XAUUSD+PAXG_VOLUME"
    } else {
        "TWELVEDATA_XAUUSD"
    }
}

/// Lượng dịch giá cho HTF: ưu tiên spot basis (đã bao gồm broker offset khi
/// auto-basis bật), nếu không có thì dùng broker offset thủ công để H4/D1/H1
/// thẳng hàng với nến M15. Caller chỉ áp dụng khi giá trị hữu hạn và khác 0.
pub fn htf_shift_amount(spot_basis: Option<f64>, broker_price_offset: f64) -> f64 {
    spot_basis.unwrap_or(broker_price_offset)
}

/// Dịch giá HTF theo nguồn: các nguồn đã là giá broker/spot (TwelveData, OANDA,
/// Exness) chỉ cộng broker offset thủ công; Binance PAXG dùng spot basis.
fn htf_shift_for(source_label: &str, spot_basis: Option<f64>, broker_price_offset: f64) -> f64 {
    if source_label.starts_with("TWELVEDATA")
        || source_label.starts_with("OANDA")
        || source_label.starts_with("EXNESS")
    {
        broker_price_offset
    } else {
        htf_shift_amount(spot_basis, broker_price_offset)
    }
}

/// Fetch H4/D1/H1 đã đóng cửa và dựng MarketContext. Trả None nếu thiếu H4/D1.
/// Kèm theo nến H4/D1 (đã căn basis) để dashboard vẽ "view toàn cảnh".
pub async fn fetch_market_context(
    market_feed: &MarketDataFeed,
    data_source: &str,
    spot_basis: Option<f64>,
    broker_price_offset: f64,
) -> Option<(MarketContext, Vec<Candle>, Vec<Candle>)> {
    let ((mut h4, h4_source), (mut d1, d1_source), (mut h1, h1_source)) = tokio::join!(
        market_feed.fetch_htf_candles_with_source(Timeframe::H4, 300, data_source),
        market_feed.fetch_daily_htf_candles_with_source(300, data_source),
        market_feed.fetch_htf_candles_with_source(Timeframe::H1, 300, data_source),
    );

    // TwelveData/OANDA/Exness đã là giá broker/spot nên chỉ cộng broker offset
    // thủ công; Binance vẫn dùng spot basis (nếu có) như trước.
    for (candles, source_label) in [
        (&mut h4, h4_source.as_str()),
        (&mut d1, d1_source.as_str()),
        (&mut h1, h1_source.as_str()),
    ] {
        let shift = htf_shift_for(source_label, spot_basis, broker_price_offset);
        if shift.is_finite() && shift != 0.0 {
            shift_candles_prices(candles, shift);
        }
    }

    if h4.is_empty() || d1.is_empty() {
        warn!(
            "⚠️ [HTF Context] Thiếu nến H4 ({}) hoặc D1 ({}), giữ bối cảnh cũ.",
            h4.len(),
            d1.len()
        );
        return None;
    }
    if h1.is_empty() {
        warn!("⚠️ [HTF Context] Không có nến H1, panel H1 sẽ trống.");
    }

    let twelve_context = h4_source.starts_with("TWELVEDATA");
    let oanda_context = h4_source.starts_with("OANDA");
    let exness_context = h4_source.starts_with("EXNESS");
    let price_source = if oanda_context || exness_context {
        h4_source.clone()
    } else if twelve_context {
        twelve_htf_price_source(&[&h4_source, &d1_source, &h1_source]).to_string()
    } else {
        htf_price_source(spot_basis)
    };
    let context_spot_basis = if twelve_context || oanda_context || exness_context {
        None
    } else {
        spot_basis
    };

    Some((
        build_market_context(&d1, &h4, &h1, &price_source, context_spot_basis),
        h4,
        d1,
    ))
}

/// Hard risk validation for an AI-approved candidate. The AI only chooses the
/// direction; SL/TP ordering, R:R and the risk budget remain deterministic.
fn validate_ai_hard_risk(signal: &Signal, config: &BotConfig) -> Result<(), String> {
    validate_signal_levels(
        signal.signal_type,
        signal.entry_price,
        signal.stop_loss,
        signal.take_profit_1,
        signal.take_profit_2,
        config.min_risk_reward,
    )?;

    // View-only: account balance, lot and risk budget are intentionally not
    // part of the signal gate. The user owns position sizing.
    Ok(())
}

/// A confirmed scenario candidate plus the setup id used by the trigger journal.
struct ConfirmedCandidate {
    signal: Signal,
    scenarios: ScenarioResponse,
    setup_id: String,
}

async fn clear_active_watch_setup(state: &AppState) {
    let had_setup = state.active_watch_setup.write().await.take().is_some();
    if had_setup {
        if let Err(err) = persist_state(state).await {
            warn!(
                "⚠️ [Setup Watching] Không lưu được trạng thái clear setup: {}",
                err
            );
        }
    }
}

fn single_scenario_response(
    scenario: &Scenario,
    last_candle: &Candle,
    source: &str,
    volume_source: &str,
    now: DateTime<Utc>,
) -> ScenarioResponse {
    ScenarioResponse {
        status: "active_watch".to_string(),
        generated_at: now.to_rfc3339(),
        price: Some(last_candle.close),
        source: source.to_string(),
        volume_source: volume_source.to_string(),
        market: None,
        scenarios: vec![scenario.clone()],
        warnings: vec![],
    }
}

#[allow(clippy::too_many_arguments)]
fn record_trigger_event(
    state: &AppState,
    config: &BotConfig,
    candles: &[Candle],
    setup_id: &str,
    scenario: &Scenario,
    signal: Option<&Signal>,
    confirmation_reason: &str,
    confirmation_type: Option<&str>,
    gate_detail: Option<&str>,
    rsi_value: Option<f64>,
    score: Option<&MarketScore>,
    last_candle: &Candle,
    now: DateTime<Utc>,
    source: &str,
    context: Option<&MarketContext>,
    macro_flow: Option<&MacroFlowSnapshot>,
    news_events: &[EconomicEvent],
) {
    if !config.trigger_journal_enabled {
        return;
    }
    if state.trigger_journal.has_triggered(setup_id) {
        return;
    }
    let mut event = TriggerEvent::new("triggered");
    event.setup_id = Some(setup_id.to_string());
    event.signal_id = signal.map(|signal| signal.id.clone());
    event.created_at = Some(now);
    event.candle_timestamp = Some(last_candle.timestamp);
    event.scenario_id = Some(scenario.id.clone());
    event.scenario_name = Some(scenario.name.clone());
    event.direction = Some(scenario.trigger_direction.clone());
    event.bias = Some(scenario.bias.clone());
    event.trigger = scenario.trigger_price;
    event.entry = scenario.entry;
    event.stop_loss = scenario.stop_loss;
    event.take_profit_1 = scenario.take_profit_1;
    event.take_profit_2 = scenario.take_profit_2;
    event.risk_points = scenario
        .entry
        .zip(scenario.stop_loss)
        .map(|(entry, stop)| (entry - stop).abs());
    event.confidence = Some(scenario.confidence);
    event.valid = Some(scenario.valid);
    event.macro_alignment = Some(scenario.macro_alignment.clone());
    event.session = Some(
        if PersistentStore::is_within_split_session(now, config.session_filter_enabled) {
            "IN"
        } else {
            "OUT"
        }
        .to_string(),
    );
    event.regime =
        context.map(|context| regime_label(&context.d1.bias, &context.h4.bias, &context.h1.bias));
    event.h4_atr = context.map(|context| context.h4.atr14);
    event.source = Some(source.to_string());
    event.close = Some(last_candle.close);
    event.fill_price = signal.map(|signal| signal.entry_price).or(scenario.entry);
    event.fill_slippage = event
        .fill_price
        .map(|fill| (fill - last_candle.close).abs());
    event.confirmation_pass = Some(signal.is_some());
    event.confirmation_reason = Some(confirmation_reason.to_string());
    event.confirmation_type = confirmation_type.map(str::to_string);
    event.gate_subreason = Some(gate_detail.unwrap_or(confirmation_reason).to_string());
    if let Some(score) = score {
        event.score_total = Some(score.total);
        event.score_structure = Some(score.structure);
        event.score_trigger = Some(score.trigger);
        event.score_macro = Some(score.macro_score);
    }

    // Decision identity/versioning + gate telemetry.
    let cfg_hash = config_hash(config);
    let snap_hash = snapshot_hash(&cfg_hash, candles, context, macro_flow, news_events);
    event.decision_id = Some(decision_id(now, &snap_hash));
    event.strategy_version = Some(STRATEGY_VERSION.to_string());
    event.config_hash = Some(cfg_hash);
    event.snapshot_hash = Some(snap_hash);
    let gate = match confirmation_reason {
        "rsi_extreme" => "rsi_extreme",
        "invalid_levels" => "levels",
        "confirmation_failed" => "confirmation",
        _ => "confirmation",
    };
    event.gate = Some(gate.to_string());
    event.entry_type = Some(
        signal
            .map(|signal| signal.entry_type.as_str().to_string())
            .unwrap_or_else(|| "NONE".to_string()),
    );
    event.rsi_h1 = context
        .and_then(|context| context.rsi_h1.as_ref())
        .and_then(|rsi| rsi.value);
    event.rsi_m15 = rsi_value;
    let risk = scenario
        .entry
        .zip(scenario.stop_loss)
        .map(|(entry, stop)| (entry - stop).abs());
    let h4_atr = context
        .map(|context| context.h4.atr14)
        .filter(|value| value.is_finite() && *value > 0.0);
    event.sl_distance_atr = risk.zip(h4_atr).map(|(risk, atr)| risk / atr);
    event.atr_percentile = h4_atr_percentile(candles);
    event.wick_body_ratio = wick_body_ratio(last_candle);
    if let (Some(level), Some(atr)) = (scenario.entry.or(scenario.trigger_price), h4_atr) {
        if let Some((touches, width_atr)) = zone_quality(candles, level, atr) {
            event.zone_touch_count = Some(touches);
            event.zone_width_atr = Some(width_atr);
        }
    }
    let close_time = last_candle
        .timestamp
        .saturating_add(last_candle.timeframe.duration_millis());
    event.trigger_to_gate_ms = Some((now.timestamp_millis() - close_time).max(0));
    let entry = signal
        .map(|signal| signal.entry_price)
        .or(scenario.entry)
        .or(scenario.trigger_price);
    event.drift_at_gate = entry.map(|entry| {
        let reference = signal
            .and_then(|signal| signal.live_market_price)
            .unwrap_or(last_candle.close);
        (reference - entry).abs()
    });
    event.score = score.map(|score| score.total);
    let ema50 = GoldMarketAnalyzer::calculate_ema(candles, 50);
    let atr = context
        .map(|context| context.h4.atr14)
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(1.0);
    event.distance_ema_atr =
        Some((((last_candle.close - ema50).abs() / atr) * 100.0).round() / 100.0);
    record(
        &state.trigger_journal,
        config.trigger_journal_enabled,
        &event,
    );
}

fn record_setup_closed_event(
    state: &AppState,
    config: &BotConfig,
    setup: &WatchedSetup,
    last_candle: &Candle,
    now: DateTime<Utc>,
    reason: &str,
) {
    let mut event = TriggerEvent::new("setup_closed");
    event.setup_id = Some(setup.effective_setup_id());
    event.scenario_id = Some(setup.scenario.id.clone());
    event.created_at = Some(now);
    event.candle_timestamp = Some(last_candle.timestamp);
    event.reason = Some(reason.to_string());
    event.source = Some("watching_setup".to_string());
    record(
        &state.trigger_journal,
        config.trigger_journal_enabled,
        &event,
    );
}

/// Only a deterministic VETO_ONLY candidate may proceed without a review.
fn missing_ai_review_blocks(config: &BotConfig) -> bool {
    !config.ai_review_mode.eq_ignore_ascii_case("VETO_ONLY") || !config.ai_signal_review_fail_open
}

fn evaluate_and_record_ai_decision(
    journal: &TriggerJournal,
    config: &BotConfig,
    setup_id: Option<&str>,
    signal: &Signal,
    decision: Option<&AiDecision>,
) -> (bool, String) {
    let (blocked, reason) = match decision {
        Some(decision) => {
            decision_blocks_or_approves(signal, decision, config.ai_signal_review_min_confidence)
        }
        None => (
            missing_ai_review_blocks(config),
            "ai_unavailable".to_string(),
        ),
    };
    // Unavailable decisions also need an audit trail for legacy candidates
    // that have a signal ID but no watched setup.
    if setup_id.is_some() || decision.is_none() {
        let mut event = TriggerEvent::new("ai_review");
        event.setup_id = setup_id.map(str::to_owned);
        event.signal_id = Some(signal.id.clone());
        event.created_at = Some(Utc::now());
        event.ai_action = Some(decision.map_or("UNAVAILABLE", |d| &d.action).to_string());
        event.ai_confidence = decision.map(|d| d.confidence_score);
        event.ai_model = Some(decision.map_or("unavailable", |d| &d.model).to_string());
        event.ai_blocked = Some(blocked);
        event.ai_reason = Some(reason.clone());
        record(journal, config.trigger_journal_enabled, &event);
    }
    (blocked, reason)
}

/// Build a **confirmed** signal from a valid scenario when the last closed M15
/// candle has already triggered it. This is the only path that may send a full
/// Entry/SL/TP/Lot alert; the pre-trigger early-entry full signal is removed.
async fn build_confirmed_scenario_signal(
    state: &AppState,
    candles: &[Candle],
    config: &BotConfig,
    live_price: Option<f64>,
) -> Option<ConfirmedCandidate> {
    let last_candle = candles.last()?;
    let now = Utc::now();

    // Only a freshly closed M15 candle may produce a full signal. Without this
    // guard a delayed feed could emit a "confirmed" alert on a candle that
    // closed many minutes ago, which is exactly the late-chase behaviour the
    // two-level pipeline is meant to prevent.
    if !candle_is_closed_and_fresh(
        last_candle,
        now.timestamp_millis(),
        config.max_candle_age_secs,
    ) {
        return None;
    }

    let rsi = rsi_snapshot(
        candles,
        config.rsi_period,
        config.rsi_overbought,
        config.rsi_oversold,
        config.rsi_divergence_lookback,
        config.rsi_pivot_k,
    );
    let rsi_value = rsi.value;
    let mut context = state.market_context.read().await.clone();
    if let Some(context) = context.as_mut() {
        context.rsi_m15 = Some(rsi);
    }
    let macro_flow = state.macro_flow.read().await.clone();
    let news_events = state.news_filter.read().await.calendar_events.clone();
    let active_data_source = state.active_data_source.read().await.clone();
    let active_volume_source = state.active_volume_source.read().await.clone();

    // If a SETUP WATCHING alert is active, its frozen levels own the next
    // confirmed signal. Do not rebuild a different scenario while it is valid.
    let active_setup = state.active_watch_setup.read().await.clone();
    if let Some(setup) = active_setup {
        if setup.is_triggered(last_candle) {
            let evaluation = confirmed_signal_with_gates(
                &setup.scenario,
                config,
                candles,
                live_price,
                rsi_value,
                now,
            );
            let (signal, reason, confirmation_type) = (
                evaluation.signal,
                evaluation.reason,
                evaluation.confirmation_type,
            );
            let setup_id = setup.effective_setup_id();
            let volume_ratio = crate::market_strategist::volume_surge_ratio(candles, 20);
            let score = score_scenario(&setup.scenario, context.as_ref(), volume_ratio);
            record_trigger_event(
                state,
                config,
                candles,
                &setup_id,
                &setup.scenario,
                signal.as_ref(),
                &reason,
                confirmation_type.map(|kind| kind.as_str()),
                evaluation.detail.as_deref(),
                rsi_value,
                Some(&score),
                last_candle,
                now,
                "watching_setup",
                context.as_ref(),
                macro_flow.as_ref(),
                &news_events,
            );
            record_setup_closed_event(state, config, &setup, last_candle, now, "triggered");
            clear_active_watch_setup(state).await;
            let scenarios = single_scenario_response(
                &setup.scenario,
                last_candle,
                &active_data_source,
                &active_volume_source,
                now,
            );
            return signal.map(|signal| ConfirmedCandidate {
                signal,
                scenarios,
                setup_id,
            });
        }
        if setup.is_expired(now, WATCH_SETUP_MAX_BARS) || setup.is_invalidated(last_candle, None) {
            let reason = if setup.is_expired(now, WATCH_SETUP_MAX_BARS) {
                "expired"
            } else {
                "invalidated"
            };
            record_setup_closed_event(state, config, &setup, last_candle, now, reason);
            clear_active_watch_setup(state).await;
        } else {
            return None;
        }
    }

    // Build the setup from the candles *before* the confirming candle. Using
    // the confirming candle would move the trigger to the next support and the
    // breakout we just saw would never match its own scenario.
    let setup_candles = &candles[..candles.len().saturating_sub(1)];
    let setup_price = setup_candles.last().map(|candle| candle.close);
    let scenarios = build_scenarios(
        setup_candles,
        config,
        setup_price,
        context.as_ref(),
        macro_flow.as_ref(),
        &active_data_source,
        &active_volume_source,
        now.timestamp_millis(),
    );
    let scenario = best_confirmed_scenario(&scenarios, last_candle)?;
    let setup_id = format!("SETUP-{}-{}", last_candle.timestamp, scenario.id);
    let evaluation =
        confirmed_signal_with_gates(scenario, config, candles, live_price, rsi_value, now);
    let (signal, reason, confirmation_type) = (
        evaluation.signal,
        evaluation.reason,
        evaluation.confirmation_type,
    );
    let volume_ratio = crate::market_strategist::volume_surge_ratio(candles, 20);
    let score = score_market(&scenarios, context.as_ref(), volume_ratio);
    record_trigger_event(
        state,
        config,
        candles,
        &setup_id,
        scenario,
        signal.as_ref(),
        &reason,
        confirmation_type.map(|kind| kind.as_str()),
        evaluation.detail.as_deref(),
        rsi_value,
        score.as_ref(),
        last_candle,
        now,
        "scanner_confirmed",
        context.as_ref(),
        macro_flow.as_ref(),
        &news_events,
    );
    signal.map(|signal| ConfirmedCandidate {
        signal,
        scenarios,
        setup_id,
    })
}

async fn record_scanner_gate(
    state: &AppState,
    config: &BotConfig,
    gate: &str,
    reason: &str,
    recorded: &mut HashSet<(i64, String)>,
    last_candle: &mut Option<i64>,
) {
    if !config.trigger_journal_enabled {
        return;
    }
    let candles = state.candles.read().await.clone();
    let Some(last) = candles.last() else {
        return;
    };
    if *last_candle != Some(last.timestamp) {
        *last_candle = Some(last.timestamp);
        recorded.clear();
    }
    if !recorded.insert((last.timestamp, gate.to_string())) {
        return;
    }
    let cfg_hash = config_hash(config);
    let snap_hash = snapshot_hash(&cfg_hash, &candles, None, None, &[]);
    let now = Utc::now();
    let mut event = TriggerEvent::new("decision_trace");
    event.created_at = Some(now);
    event.candle_timestamp = Some(last.timestamp);
    event.decision_id = Some(decision_id(now, &snap_hash));
    event.strategy_version = Some(STRATEGY_VERSION.to_string());
    event.config_hash = Some(cfg_hash);
    event.snapshot_hash = Some(snap_hash);
    event.gate = Some(gate.to_string());
    event.gate_subreason = Some(reason.to_string());
    event.valid = Some(false);
    event.source = Some("scanner_gate".to_string());
    event.reason = Some("blocked".to_string());
    record(
        &state.trigger_journal,
        config.trigger_journal_enabled,
        &event,
    );
}

#[derive(Debug, PartialEq, Eq)]
enum ScannerRoute {
    Source,
    SwingLive,
    SwingShadow,
}

fn scanner_route(
    source: &str,
    config: &BotConfig,
    signals: &[Signal],
    candle_timestamp: i64,
    signal_type: crate::models::SignalType,
    candles: &[Candle],
) -> Option<ScannerRoute> {
    if source == "SCANNER_SCENARIO" {
        return config
            .scenario_auto_signal_enabled
            .then_some(ScannerRoute::Source);
    }
    if config.legacy_scanner_signal_enabled {
        return Some(ScannerRoute::Source);
    }
    if source != "LEGACY_SCANNER" {
        return None;
    }
    // Live already takes precedence at emission. Shadow filters apply only
    // when the candidate would actually be journaled as a simulation.
    if config.legacy_swing_live_enabled && config.legacy_swing_shadow_deterministic {
        return Some(ScannerRoute::SwingLive);
    }
    if !config.legacy_swing_shadow_enabled {
        info!(
            "📝 [Scanner] {} {} — reference only (live signal tắt).",
            source, signal_type
        );
        return None;
    }
    if PersistentStore::has_swing_shadow_for_candle(signals, candle_timestamp) {
        return None;
    }
    if config.legacy_swing_shadow_rsi_regime_50
        && !legacy_swing_rsi_regime_allows(signal_type, candles, config.rsi_period)
    {
        info!(
            "📝 [Swing Shadow] Bỏ qua {} — RSI regime 50 không thuận.",
            signal_type
        );
        return None;
    }
    Some(ScannerRoute::SwingShadow)
}

fn live_scanner_events_with_delivery(
    signal: &Signal,
    source: &str,
    telegram_status: &'static str,
    telegram_detail: String,
) -> [(&'static str, &'static str, String); 3] {
    [
        (
            "SETUP",
            "done",
            format!(
                "Legacy scanner setup · {} · source {}",
                signal.signal_type, source
            ),
        ),
        (
            "SIGNAL",
            "done",
            format!(
                "E {:.2} · SL {:.2} · TP1 {:.2} · TP2 {:.2}",
                signal.entry_price, signal.stop_loss, signal.take_profit_1, signal.take_profit_2
            ),
        ),
        ("TELEGRAM", telegram_status, telegram_detail),
    ]
}

#[cfg(test)]
fn live_scanner_events(signal: &Signal, source: &str) -> [(&'static str, &'static str, String); 3] {
    let (telegram_status, telegram_detail) =
        crate::telegram::telegram_workflow_event(signal.telegram_message_id);
    live_scanner_events_with_delivery(signal, source, telegram_status, telegram_detail)
}

fn record_live_scanner_events_with_delivery(
    signal: &Signal,
    source: &str,
    telegram_status: &'static str,
    telegram_detail: String,
) {
    for (stage, status, detail) in
        live_scanner_events_with_delivery(signal, source, telegram_status, telegram_detail)
    {
        crate::workflow_events::record(&signal.id, stage, status, detail);
    }
}

fn swing_live_delivery_gate(dashboard_mode: bool, chat_count: usize) -> bool {
    crate::telegram::should_attempt_delivery(dashboard_mode, true, chat_count)
}

/// Background Scanner 24/7 — quét mỗi 15 giây để bám sát nến M15 vừa đóng.
///
/// `initial_spot_cache` giữ lại kết quả spot/basis vừa fetch lúc bootstrap để
/// tick đầu tiên không gọi thêm TwelveData ngoài cửa sổ cache 300s.
pub fn spawn_scanner(state: AppState, initial_spot_cache: Option<(f64, Instant)>) {
    tokio::spawn(async move {
        let profile = std::env::var("BOT_PROFILE").unwrap_or_else(|_| "swing".to_string());
        info!(
            "⏱️ Scanner 24/7 đã khởi chạy (profile={}, chu kỳ 15 giây)...",
            profile
        );
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
        let mut cached_spot = initial_spot_cache;
        let mut recorded_gates: HashSet<(i64, String)> = HashSet::new();
        let mut gate_candle: Option<i64> = None;

        loop {
            interval.tick().await;
            *state.last_scan_at.write().await = Some(Utc::now());

            // 6.1 Luôn refresh nến thật đã đóng cửa (kể cả khi bot tạm dừng).
            let config = state.config.read().await.clone();
            state
                .market_feed
                .set_yahoo_futures_volume_enabled(config.yahoo_futures_volume_enabled);
            let mut snapshot = state
                .market_feed
                .fetch_market_snapshot(
                    config.timeframe,
                    300,
                    &config.data_source,
                    config.broker_price_offset,
                )
                .await;
            *state.active_volume_source.write().await = snapshot.volume_source.clone();

            // 6.1b Căn PAXG về spot XAU/USD trước khi tracker/analyzer nhìn thấy giá.
            let applied_spot =
                apply_spot_basis(&mut snapshot, &config, &state.market_feed, &mut cached_spot)
                    .await;
            let (scan_spot_price, scan_spot_basis) = match applied_spot {
                Some((spot, basis)) => {
                    *state.spot_basis_at.write().await = Some(Utc::now());
                    (Some(spot), Some(basis))
                }
                None => {
                    // Spot lỗi nhưng vẫn có PAXG thật: dùng lại basis tốt gần nhất
                    // (tối đa 15 phút) thay vì phân tích giá PAXG thô.
                    if config.use_auto_spot_basis && snapshot.source == "BINANCE_PAXG" {
                        let existing_basis = *state.spot_basis.read().await;
                        let basis_at = *state.spot_basis_at.read().await;
                        let basis_age_secs = basis_at.map(|at| (Utc::now() - at).num_seconds());
                        let basis_is_fresh = basis_age_secs.map(|age| age <= 900).unwrap_or(false);
                        match existing_basis.filter(|basis| basis.is_finite() && basis_is_fresh) {
                            Some(basis) => {
                                MarketDataFeed::shift_snapshot_prices(&mut snapshot, basis);
                                let existing_spot = *state.spot_price.read().await;
                                warn!(
                                    "⚠️ [Scanner] Không lấy được spot mới — dùng lại basis {:+} (tuổi {}s).",
                                    basis,
                                    basis_age_secs.unwrap_or(0)
                                );
                                (existing_spot, Some(basis))
                            }
                            None => {
                                *state.active_data_source.write().await =
                                    "SPOT_BASIS_UNAVAILABLE".to_string();
                                warn!(
                                    "⚠️ [Scanner] Không có spot basis hợp lệ (<15 phút) — bỏ qua tracker & phân tích, không dùng PAXG thô."
                                );
                                continue;
                            }
                        }
                    } else {
                        (None, None)
                    }
                }
            };
            *state.spot_price.write().await = scan_spot_price;
            *state.spot_basis.write().await = scan_spot_basis;

            // Không bao giờ phân tích/tracker trên nến giả fallback.
            if snapshot.source == "FALLBACK_SEED" {
                *state.active_data_source.write().await = "FALLBACK_SEED".to_string();
                warn!(
                    "⚠️ [Scanner] Cả Binance và TwelveData đều lỗi — giữ nguyên nến cũ, bỏ qua tracker & phân tích."
                );
                continue;
            }

            let fresh_candles = snapshot.candles;
            if !fresh_candles.is_empty() {
                // Cập nhật TP1/TP2/SL cho các tín hiệu đang mở trước khi ghi đè nến.
                // EXNESS signals use ONLY raw fresh Exness candles (same feed
                // the live workers read), never fallback/other-provider candles.
                let exness_track_owned =
                    state
                        .market_feed
                        .fresh_exness_candles("M15", Timeframe::M15, 300);
                let (updates, recovered_tp1) = {
                    let mut signals = state.signals.write().await;
                    evaluate_active_signals_with_sources(
                        &mut signals,
                        &fresh_candles,
                        &snapshot.source,
                        exness_track_owned.as_deref(),
                        PendingConfirmation {
                            enabled: config.trigger_confirmation_enabled,
                            volume_ratio: config.quantum_volume_confirm_ratio,
                        },
                    )
                };
                *state.candles.write().await = fresh_candles;
                *state.live_price.write().await = snapshot.live_price;
                *state.live_spread.write().await = if snapshot.source.eq_ignore_ascii_case("EXNESS")
                {
                    state.market_feed.exness_spread()
                } else {
                    None
                };
                *state.active_data_source.write().await = snapshot.source.clone();
                if !updates.is_empty() {
                    info!("📈 Đã cập nhật {} tín hiệu theo TP/SL", updates.len());
                    dispatch_signal_outcomes(&state, &config, &updates).await;
                }
                if recovered_tp1 || !updates.is_empty() {
                    if let Err(err) = persist_state(&state).await {
                        warn!("⚠️ Không lưu được kết quả TP/SL: {}", err);
                    }
                }
            }

            // 6.2 Bot đang hoạt động?
            if !config.is_active {
                record_scanner_gate(
                    &state,
                    &config,
                    "inactive",
                    "bot_inactive",
                    &mut recorded_gates,
                    &mut gate_candle,
                )
                .await;
                continue;
            }

            // 6.2b Hard weekend gate: no trade signals or entry alerts on
            // Saturday/Sunday, even when the session filter is disabled.
            if PersistentStore::is_market_closed_weekend(Utc::now()) {
                record_scanner_gate(
                    &state,
                    &config,
                    "weekend",
                    "market_closed_weekend",
                    &mut recorded_gates,
                    &mut gate_candle,
                )
                .await;
                continue;
            }

            let now = Utc::now();
            let signals_snapshot = state.signals.read().await.clone();

            // 6.3 Daily quota là tùy chọn. Mặc định TẮT: phát mọi setup đủ điều kiện.
            if config.daily_quota_enabled
                && PersistentStore::has_reached_daily_quota_in_ledger(
                    &signals_snapshot,
                    config.max_signals_per_day,
                    now,
                    crate::models::LEDGER_LEGACY,
                )
            {
                record_scanner_gate(
                    &state,
                    &config,
                    "quota",
                    "daily_quota_reached",
                    &mut recorded_gates,
                    &mut gate_candle,
                )
                .await;
                continue;
            }

            // 6.4 Chỉ quét trong split session 08:00-05:00 VN (off 05:00-08:00).
            if !PersistentStore::is_within_split_session(now, config.session_filter_enabled) {
                record_scanner_gate(
                    &state,
                    &config,
                    "session",
                    "outside_session",
                    &mut recorded_gates,
                    &mut gate_candle,
                )
                .await;
                continue;
            }

            // 6.5 News Kill Switch: không vào lệnh quanh tin High Impact USD.
            let is_market_safe = state
                .news_filter
                .read()
                .await
                .check_kill_switch(now, &config);
            if !is_market_safe {
                record_scanner_gate(
                    &state,
                    &config,
                    "news",
                    "high_impact_window",
                    &mut recorded_gates,
                    &mut gate_candle,
                )
                .await;
                continue;
            }

            // 6.6 Dedup: cùng một cây nến chỉ được đánh giá/phát tín hiệu tối đa 1 lần.
            let candles = state.candles.read().await.clone();
            let latest_timestamp = match candles.last() {
                Some(candle) => candle.timestamp,
                None => continue,
            };
            if PersistentStore::is_duplicate_candle_timestamp(&signals_snapshot, latest_timestamp) {
                record_scanner_gate(
                    &state,
                    &config,
                    "duplicate_candle",
                    "already_evaluated",
                    &mut recorded_gates,
                    &mut gate_candle,
                )
                .await;
                continue;
            }

            // 6.7 Phân tích và phát tín hiệu nếu đủ 5 tầng lọc.
            // Ở DECISION mode, soft filters (volume/macro bias) được nới lỏng để
            // AI có thể review candidate; hard risk vẫn do code kiểm tra.
            let live_price = *state.live_price.read().await;
            let active_volume_source = state.active_volume_source.read().await.clone();
            // Deterministic swing shadow intentionally bypasses AI DECISION:
            // it must match the htf_h4_d1 / htf_h4_d1_rsi_regime_50 backtests.
            let deterministic_swing_shadow_enabled = (config.legacy_swing_shadow_enabled
                || config.legacy_swing_live_enabled)
                && !config.legacy_scanner_signal_enabled
                && config.legacy_swing_shadow_deterministic;
            let decision_mode = ai_decision_enabled(&config) && !deterministic_swing_shadow_enabled;
            let candidate_config = if decision_mode {
                relaxed_candidate_config(&config)
            } else {
                config.clone()
            };

            // Hard NO_TRADE gate: abnormal spread proxy. RSI/EMA never reach
            // this branch; they only affect scoring/confirmation.
            if let Some(last_candle) = candles.last() {
                if let Some(spread) = crate::api::spread_proxy_atr(&state, last_candle).await {
                    if spread > config.max_spread_proxy_atr {
                        warn!(
                            "🛑 [NO_TRADE] Spread proxy {:.2}×H4 ATR > {:.2} — bỏ qua sniper.",
                            spread, config.max_spread_proxy_atr
                        );
                        record_scanner_gate(
                            &state,
                            &config,
                            "spread",
                            "spread_proxy_too_high",
                            &mut recorded_gates,
                            &mut gate_candle,
                        )
                        .await;
                        continue;
                    }
                }
            }
            // A persisted SETUP WATCHING owns the next signal until it triggers
            // or invalidates. Skip the pinbar analyzer so a different candidate
            // cannot fire while the user is watching a frozen setup.
            let setup_owns_signal = {
                let active = state.active_watch_setup.read().await;
                active.as_ref().is_some_and(|setup| {
                    candles.last().is_some_and(|candle| {
                        !setup.is_expired(now, WATCH_SETUP_MAX_BARS)
                            && !setup.is_invalidated(candle, None)
                    })
                })
            };
            let mut candidate = if setup_owns_signal {
                None
            } else {
                GoldMarketAnalyzer::analyze_market_with_live_price(
                    &candles,
                    &candidate_config,
                    live_price,
                    Utc::now().timestamp_millis(),
                )
            };
            let mut confirmed_candidate: Option<ConfirmedCandidate> = None;
            let mut candidate_source = "LEGACY_SCANNER";
            if candidate.is_none() && decision_mode && config.scenario_auto_signal_enabled {
                if let Some(confirmed) =
                    build_confirmed_scenario_signal(&state, &candles, &config, live_price).await
                {
                    candidate = Some(confirmed.signal.clone());
                    candidate_source = "SCANNER_SCENARIO";
                    confirmed_candidate = Some(confirmed);
                }
            }

            if let Some(mut signal) = candidate {
                if PersistentStore::is_duplicate_candle(&signals_snapshot, &signal.dedup_key) {
                    continue;
                }
                let Some(route) = scanner_route(
                    candidate_source,
                    &config,
                    &signals_snapshot,
                    latest_timestamp,
                    signal.signal_type,
                    &candles,
                ) else {
                    continue;
                };
                let swing_live = route == ScannerRoute::SwingLive;
                let swing_shadow_allowed = route == ScannerRoute::SwingShadow;

                // 6.7a RSI M15 (advisory/context) — luôn gắn vào tín hiệu.
                let rsi = rsi_snapshot(
                    &candles,
                    config.rsi_period,
                    config.rsi_overbought,
                    config.rsi_oversold,
                    config.rsi_divergence_lookback,
                    config.rsi_pivot_k,
                );
                signal.rsi_value = rsi.value;
                signal.rsi_state = Some(rsi.state.clone());
                signal.rsi_divergence = Some(divergence_label(rsi.divergence));

                if decision_mode {
                    // 6.7b AI Decision Mode: build the full brief and let the AI
                    // choose BUY/SELL/STANDBY. No AI response = fail-closed.
                    let mut context = state.market_context.read().await.clone();
                    if let Some(context) = context.as_mut() {
                        context.rsi_m15 = Some(rsi.clone());
                    }
                    let events = state.news_filter.read().await.calendar_events.clone();
                    let macro_flow = state.macro_flow.read().await.clone();
                    let active_data_source = state.active_data_source.read().await.clone();
                    let delta = compute_delta(&candles, config.volume_delta_lookback);
                    let confirmed_setup_id = confirmed_candidate
                        .as_ref()
                        .map(|confirmed| confirmed.setup_id.clone());
                    let scenarios = if let Some(confirmed) = confirmed_candidate.take() {
                        confirmed.scenarios
                    } else {
                        build_scenarios(
                            &candles,
                            &config,
                            live_price,
                            context.as_ref(),
                            macro_flow.as_ref(),
                            &active_data_source,
                            &active_volume_source,
                            Utc::now().timestamp_millis(),
                        )
                    };

                    // Macro/flow alignment is advisory context for the AI and UI.
                    attach_macro_flow_alignment(&mut signal, macro_flow.as_ref());

                    let delta_for_ai = if volume_source_has_buy_sell_delta(&active_volume_source) {
                        Some(&delta)
                    } else {
                        None
                    };
                    let decision = review_market_decision(
                        Some(&signal),
                        context.as_ref(),
                        macro_flow.as_ref(),
                        Some(&scenarios),
                        Some(&rsi),
                        delta_for_ai,
                        &events,
                        &config,
                    )
                    .await;

                    let (blocked, reason) = evaluate_and_record_ai_decision(
                        &state.trigger_journal,
                        &config,
                        confirmed_setup_id.as_deref(),
                        &signal,
                        decision.as_ref(),
                    );
                    let Some(decision) = decision.as_ref() else {
                        warn!(
                            "🛑 [AI Decision] Không có quyết định cho {} {} — fail-closed, bỏ qua tín hiệu.",
                            signal.signal_type, signal.symbol
                        );
                        continue;
                    };
                    *state.last_ai_decision.write().await = Some(decision.clone());

                    signal.ai_verdict = Some(decision.action.clone());
                    signal.ai_confidence = Some(decision.confidence_score);
                    signal.ai_reason = Some(decision.reason.clone());
                    if decision.macro_flow_alignment.is_some() {
                        signal.macro_flow_alignment = decision.macro_flow_alignment.clone();
                    }
                    if decision.macro_flow_note.is_some() {
                        signal.macro_flow_note = decision.macro_flow_note.clone();
                    }
                    if volume_source_has_buy_sell_delta(&active_volume_source) {
                        signal.delta_ratio = Some(delta.delta_ratio);
                        signal.cvd = Some(delta.cvd);
                        signal.delta = Some(delta.delta);
                    }

                    if blocked {
                        warn!(
                            "🧠 [AI Decision] Bỏ qua {} {}: {}",
                            signal.signal_type, signal.symbol, reason
                        );
                        continue;
                    }
                    info!(
                        "✅ [AI Decision] Cho qua {} {} — {}",
                        signal.signal_type, signal.symbol, reason
                    );

                    // Deterministic anti-chase gate: after an exhausted daily
                    // move, do not chase a breakout even if the AI approved it.
                    let daily_change_pct = context.as_ref().and_then(|context| {
                        let prev_close = context.d1.prev_close;
                        (prev_close.is_finite() && prev_close > 0.0).then(|| {
                            let current = live_price.unwrap_or(context.d1.close);
                            (current - prev_close) / prev_close * 100.0
                        })
                    });
                    let rsi_h1 = context
                        .as_ref()
                        .and_then(|context| context.rsi_h1.as_ref())
                        .and_then(|snapshot| snapshot.value);
                    if let Some(reason) = anti_chase_blocks_breakout(
                        signal.signal_type,
                        signal.entry_type,
                        daily_change_pct,
                        rsi_h1,
                        rsi.divergence,
                        &config,
                    ) {
                        warn!(
                            "🛑 [Anti-chase] Bỏ qua {} {}: {}",
                            signal.signal_type, signal.symbol, reason
                        );
                        continue;
                    }

                    // AI has weighed HTF/volume/RSI/macro as context. Skip the
                    // soft filters but keep every hard risk rule.
                    if let Err(reason) = validate_ai_hard_risk(&signal, &config) {
                        warn!(
                            "🛑 [AI Decision] Hard risk từ chối {} {}: {}",
                            signal.signal_type, signal.symbol, reason
                        );
                        continue;
                    }
                } else {
                    // 6.7b Bộ lọc H4/D1 tùy chọn (mặc định OFF).
                    if config.htf_h4_filter_enabled || config.htf_d1_filter_enabled {
                        let context = state.market_context.read().await;
                        if let Some(context) = context.as_ref() {
                            let (allowed, reason) = htf_allows_signal(
                                signal.signal_type.as_str(),
                                context,
                                config.htf_h4_filter_enabled,
                                config.htf_d1_filter_enabled,
                            );
                            if !allowed {
                                warn!(
                                    "🛑 [HTF Filter] Bỏ qua {} {}: {}",
                                    signal.signal_type, signal.symbol, reason
                                );
                                continue;
                            }
                        }
                    }

                    // 6.7c Volume Delta/CVD tùy chọn (mặc định OFF).
                    // Chỉ áp dụng cho tín hiệu thật; simulation bỏ qua hoàn toàn.
                    if config.volume_delta_filter_enabled && !signal.is_simulated {
                        if !volume_source_has_buy_sell_delta(&active_volume_source) {
                            warn!(
                                "⚠️ [Volume Delta] Nguồn {} không có buy/sell delta — bỏ qua filter.",
                                active_volume_source
                            );
                        } else {
                            let (allowed, reason, snapshot) =
                                delta_allows_signal(signal.signal_type.as_str(), &candles, &config);
                            if !allowed {
                                warn!(
                                    "🛑 [Volume Delta] Bỏ qua {} {}: {}",
                                    signal.signal_type, signal.symbol, reason
                                );
                                continue;
                            }
                            signal.delta_ratio = Some(snapshot.delta_ratio);
                            signal.cvd = Some(snapshot.cvd);
                            signal.delta = Some(snapshot.delta);
                            info!("📊 [Volume Delta] {} — {}", signal.id, reason);
                        }
                    }

                    // 6.7d RSI filter tùy chọn (mặc định OFF).
                    // Chỉ áp dụng cho tín hiệu thật; simulation bỏ qua hoàn toàn.
                    if config.rsi_filter_enabled && !signal.is_simulated {
                        let (allowed, reason) =
                            rsi_allows_signal(signal.signal_type.as_str(), &rsi, &config);
                        if !allowed {
                            warn!(
                                "🛑 [RSI Filter] Bỏ qua {} {}: {}",
                                signal.signal_type, signal.symbol, reason
                            );
                            continue;
                        }
                        info!("📐 [RSI Filter] {} — {}", signal.id, reason);
                    }

                    // 6.7e Macro & Flow alignment (advisory) — luôn gắn, kể cả khi
                    // AI review tắt. Không bao giờ chặn tín hiệu.
                    let macro_flow = state.macro_flow.read().await.clone();
                    attach_macro_flow_alignment(&mut signal, macro_flow.as_ref());

                    // 6.7f AI Chief Risk Officer VETO_ONLY (hành vi cũ).
                    // AI chỉ được veto/standby; không bao giờ sửa SL/TP live.
                    if config.ai_signal_review_enabled
                        && !((swing_shadow_allowed || swing_live)
                            && config.legacy_swing_shadow_deterministic)
                    {
                        let mut context = state.market_context.read().await.clone();
                        if let Some(context) = context.as_mut() {
                            context.rsi_m15 = Some(rsi.clone());
                        }
                        let events = state.news_filter.read().await.calendar_events.clone();

                        match review_signal(
                            &signal,
                            context.as_ref(),
                            macro_flow.as_ref(),
                            &config,
                            &events,
                        )
                        .await
                        {
                            Some(review) => {
                                signal.ai_verdict = Some(review.action.clone());
                                signal.ai_confidence = Some(review.confidence_score);
                                signal.ai_reason = Some(review.reason.clone());
                                if review.macro_flow_alignment.is_some() {
                                    signal.macro_flow_alignment =
                                        review.macro_flow_alignment.clone();
                                }
                                if review.macro_flow_note.is_some() {
                                    signal.macro_flow_note = review.macro_flow_note.clone();
                                }

                                let (blocked, reason) = review_blocks_signal(
                                    &signal,
                                    &review,
                                    config.ai_signal_review_min_confidence,
                                );
                                if blocked {
                                    warn!(
                                        "🤖 [AI Risk Officer] Bỏ qua {} {}: {}",
                                        signal.signal_type, signal.symbol, reason
                                    );
                                    continue;
                                }
                                info!(
                                    "✅ [AI Risk Officer] Cho qua {} {} — {}",
                                    signal.signal_type, signal.symbol, reason
                                );
                            }
                            None => {
                                if !missing_ai_review_blocks(&config) {
                                    warn!(
                                        "⚠️ [AI Risk Officer] Không có review cho {} {} — fail-open, cho tín hiệu qua.",
                                        signal.signal_type, signal.symbol
                                    );
                                } else {
                                    warn!(
                                        "🛑 [AI Risk Officer] Không có review cho {} {} — fail-closed, bỏ qua tín hiệu.",
                                        signal.signal_type, signal.symbol
                                    );
                                    continue;
                                }
                            }
                        }
                    }
                }

                // 6.7f Cổng cuối: dedup/quota phải được kiểm tra nguyên tử với
                // bước gửi Telegram + lưu tín hiệu. Giữ khóa tới hết vòng lặp.
                let _gate = state.signal_gate.lock().await;
                let signals_now = state.signals.read().await.clone();
                if PersistentStore::is_duplicate_candle(&signals_now, &signal.dedup_key) {
                    warn!(
                        "🛑 [Scanner] Dedup sau phân tích — bỏ qua {} {}",
                        signal.signal_type, signal.symbol
                    );
                    continue;
                }
                if config.daily_quota_enabled
                    && PersistentStore::has_reached_daily_quota_in_ledger(
                        &signals_now,
                        config.max_signals_per_day,
                        Utc::now(),
                        crate::models::LEDGER_LEGACY,
                    )
                {
                    warn!(
                        "🛑 [Scanner] Quota ngày đã đạt sau phân tích — bỏ qua {} {}",
                        signal.signal_type, signal.symbol
                    );
                    continue;
                }

                if let Some(reason) = counter_macro_block_reason(&config, &signal) {
                    warn!(
                        "🛑 [Macro Filter] Bỏ qua {} {}: {}",
                        signal.signal_type, signal.symbol, reason
                    );
                    continue;
                }
                let rsi_h1 = state
                    .market_context
                    .read()
                    .await
                    .as_ref()
                    .and_then(|context| context.rsi_h1.as_ref())
                    .and_then(|snapshot| snapshot.value);
                if let Some(reason) = buy_rsi_h1_block_reason(&config, &signal, rsi_h1) {
                    warn!(
                        "🛑 [RSI H1 Guard] Bỏ qua {} {}: {}",
                        signal.signal_type, signal.symbol, reason
                    );
                    continue;
                }

                let guardrail = evaluate_risk_guardrails(
                    &config,
                    &signals_now,
                    Utc::now(),
                    Some(signal.signal_type),
                    Some(signal.risk_amount_usd),
                );
                if !guardrail.allowed {
                    warn!(
                        "🛑 [Risk Guardrail] Bỏ qua {} {}: {}",
                        signal.signal_type,
                        signal.symbol,
                        guardrail.reason.unwrap_or_else(|| "blocked".to_string())
                    );
                    continue;
                }

                info!(
                    "🚨 [Sniper Scanner] Tín hiệu {} {} | Entry={} | SL={} | Confluence={}/100",
                    signal.signal_type,
                    signal.symbol,
                    signal.entry_price,
                    signal.stop_loss,
                    signal.confluence_score
                );

                if swing_live {
                    // Shared direction lock with every other live stream.
                    let opposite_live = {
                        let signals = state.signals.read().await;
                        opposite_live_signal_exists(&signals, signal.signal_type)
                    };
                    if opposite_live {
                        warn!(
                            "🛑 [Swing Live] Bỏ qua {} {} — có live signal ngược chiều đang active.",
                            signal.signal_type, signal.symbol
                        );
                        continue;
                    }
                    signal.id = format!("SIG-SWINGLIVE-{}", signal.id.trim_start_matches("SIG-"));
                    signal.dedup_key = format!("SWINGLIVE_{}", signal.dedup_key);
                    signal.is_simulated = false;
                    signal.telegram_message_id = None;
                    signal.price_action_notes =
                        format!("[SWING LIVE] {}", signal.price_action_notes);
                    signal.management_note = Some(
                        "GOLD SIGNAL — SWING VIEW: structural SL/TP, view-only; no lot/risk/auto-trade."
                            .to_string(),
                    );
                    let chat_ids = crate::telegram::parse_chat_ids(&config.telegram_alert_chat_ids);
                    let telegram = state.telegram.read().await.clone();
                    let delivery =
                        if swing_live_delivery_gate(telegram.has_dashboard(), chat_ids.len()) {
                            let result = telegram
                                .send_swing_view_signal_alert(&signal, &chat_ids)
                                .await;
                            crate::telegram::telegram_delivery_from_result(result)
                        } else {
                            warn!(
                                "⚠️ [Swing Live] telegram_alert_chat_ids rỗng — chỉ lên dashboard."
                            );
                            (None, "skipped", "no Telegram chat configured".to_string())
                        };
                    if delivery.1 == "failed" {
                        warn!("⚠️ [Swing Live] {}", delivery.2);
                    }
                    signal.telegram_message_id = delivery.0;
                    record_live_scanner_events_with_delivery(
                        &signal,
                        "SWINGLIVE",
                        delivery.1,
                        delivery.2,
                    );
                    state.signals.write().await.insert(0, signal);
                    if let Err(err) = persist_state(&state).await {
                        warn!("⚠️ [Swing Live] Không lưu được signal: {}", err);
                    }
                    info!("⚡ [Swing Live] Đã ghi live signal GOLD SIGNAL — SWING VIEW.");
                    continue;
                }

                if swing_shadow_allowed {
                    signal.id = format!("SIG-SWING-{}", signal.id.trim_start_matches("SIG-"));
                    signal.dedup_key = format!("SWING_{}", signal.dedup_key);
                    signal.is_simulated = true;
                    signal.telegram_message_id = None;
                    signal.price_action_notes =
                        format!("[SWING SHADOW] {}", signal.price_action_notes);
                    signal.management_note = Some(
                        "Swing shadow: structural SL/TP; journal-only, no Telegram/lot/risk."
                            .to_string(),
                    );
                    let duplicate = {
                        let signals = state.signals.read().await;
                        signals
                            .iter()
                            .any(|existing| existing.dedup_key == signal.dedup_key)
                    };
                    if !duplicate {
                        crate::workflow_events::record(
                            &signal.id,
                            "SETUP",
                            "done",
                            format!(
                                "Legacy strict scanner setup · {} · zone/S-R rejection",
                                signal.signal_type
                            ),
                        );
                        crate::workflow_events::record(
                            &signal.id,
                            "SIGNAL",
                            "simulated",
                            format!(
                                "Swing shadow E {:.2} · SL {:.2} · TP1 {:.2} · TP2 {:.2}",
                                signal.entry_price,
                                signal.stop_loss,
                                signal.take_profit_1,
                                signal.take_profit_2
                            ),
                        );
                        crate::workflow_events::record(
                            &signal.id,
                            "TELEGRAM",
                            "skipped",
                            "Swing shadow — journal-only, no Telegram",
                        );
                        state.signals.write().await.insert(0, signal);
                        if let Err(err) = persist_state(&state).await {
                            warn!("⚠️ Không lưu được swing shadow signal: {}", err);
                        }
                        info!("🧪 [Swing Shadow] Ghi simulated signal (structural SL/TP).");
                    }
                    continue;
                }

                let telegram = state.telegram.read().await.clone();
                let result = telegram.send_signal_alert(&signal).await;
                let delivery = crate::telegram::telegram_delivery_from_single(result);
                if delivery.1 == "failed" {
                    warn!("⚠️ [Scanner] {}", delivery.2);
                }
                signal.telegram_message_id = delivery.0;

                signal.is_simulated = false;
                record_live_scanner_events_with_delivery(
                    &signal,
                    candidate_source,
                    delivery.1,
                    delivery.2,
                );
                state.signals.write().await.insert(0, signal);

                if let Err(err) = persist_state(&state).await {
                    warn!("⚠️ Không lưu được trạng thái sau tín hiệu: {}", err);
                }
            }
        }
    });
}

/// HTF Context Worker — refresh D1/H4/H1 mỗi 15 phút (read-only, không vào lệnh).
pub fn spawn_htf_context(state: AppState) {
    tokio::spawn(async move {
        info!("🧭 [HTF Context] Worker làm mới D1/H4/H1 mỗi 15 phút...");
        // Fetch immediately after bootstrap instead of leaving H4/D1 context
        // empty for the first 15 minutes of a restart.
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        loop {
            let config = state.config.read().await.clone();
            state
                .market_feed
                .set_yahoo_futures_volume_enabled(config.yahoo_futures_volume_enabled);
            let spot_basis = *state.spot_basis.read().await;
            let refreshed = if let Some((context, h4, d1)) = fetch_market_context(
                &state.market_feed,
                &config.data_source,
                spot_basis,
                config.broker_price_offset,
            )
            .await
            {
                *state.market_context.write().await = Some(context);
                *state.htf_h4_candles.write().await = h4;
                *state.htf_d1_candles.write().await = d1;
                info!("✅ [HTF Context] Đã cập nhật bối cảnh D1/H4/H1.");
                true
            } else {
                warn!("⚠️ [HTF Context] Chưa lấy được D1/H4/H1 — thử lại sau 60s.");
                false
            };
            let delay = if refreshed { 15 * 60 } else { 60 };
            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
        }
    });
}

/// Daily Cron 08:00 AM — đồng bộ ForexFactory + báo cáo EMA.
const DAILY_PLAN_WAIT_SECS: u64 = 20 * 60;
const DAILY_PLAN_POLL_SECS: u64 = 15;

pub(crate) fn daily_plan_sent_key(now: DateTime<Utc>) -> String {
    let vn = now + chrono::Duration::hours(7);
    format!("{}:0800", vn.format("%Y-%m-%d"))
}

fn prune_daily_plan_sent(sent: &mut HashMap<String, DateTime<Utc>>, now: DateTime<Utc>) {
    sent.retain(|_, at| now.signed_duration_since(*at) <= chrono::Duration::days(7));
}

pub fn spawn_daily_scheduler(state: AppState, scheduler: DailyScheduler) {
    tokio::spawn(async move {
        info!("⏰ [Daily Scheduler] Khởi động Cron Job 08:00 AM mỗi ngày...");
        loop {
            let sleep_seconds = DailyScheduler::seconds_until_next_eight_am();
            info!(
                "⏳ [Daily Scheduler] Lần chạy tiếp theo sau {} giây.",
                sleep_seconds
            );
            tokio::time::sleep(std::time::Duration::from_secs(sleep_seconds)).await;

            let now = Utc::now();
            let weekend = PersistentStore::is_market_closed_weekend(now);
            let events = if weekend {
                scheduler.fetch_next_week_economic_events().await
            } else {
                scheduler.fetch_daily_economic_events().await
            };
            {
                let mut nf = state.news_filter.write().await;
                nf.update_events(events.clone());
            }

            let d1_candles = state.htf_d1_candles.read().await.clone();
            let report_candles = if d1_candles.len() >= 200 {
                d1_candles
            } else {
                state.candles.read().await.clone()
            };
            let live_price = *state.live_price.read().await;
            let macro_flow = state.macro_flow.read().await.clone();
            let market_context = state.market_context.read().await.clone();
            let mut report = scheduler
                .fetch_daily_macro_bias_from_context(
                    &report_candles,
                    live_price,
                    macro_flow.as_ref(),
                    market_context.as_ref(),
                )
                .await;
            let calendar = state.news_filter.read().await.calendar_events.clone();
            report.high_impact_events_today =
                DailyScheduler::upcoming_high_impact_labels(&calendar, Utc::now(), 6);

            // Bias của báo cáo chỉ mang tính tham khảo. KHÔNG ghi đè config.macro_bias:
            // giữ nguyên BULLISH/BEARISH/NEUTRAL do user chọn, và giữ AUTO để EMA50/200
            // tiếp tục được đánh giá động ở mỗi tín hiệu.
            info!(
                "🤖 [Daily Scheduler] Nguồn báo cáo: {} | bias tư vấn: {} (config.macro_bias giữ nguyên).",
                scheduler.report_source(),
                report.macro_bias.as_str()
            );
            {
                let mut rep = state.daily_report.write().await;
                *rep = Some(report.clone());
            }
            if let Err(err) = persist_state(&state).await {
                warn!("⚠️ Không lưu được Daily Macro report: {}", err);
            }

            // 08:00: weekday = daily plan; weekend = news + weekly assessment.
            // Both are read-only/advisory, no quota, no signal insertion.
            let config = state.config.read().await.clone();
            let mut scenarios = crate::api::current_scenarios(&state).await;
            let plan_is_ready = |scenarios: &crate::scenarios::ScenarioResponse| {
                let slot = crate::daily_plan::current_slot_with_lead(
                    Utc::now(),
                    config.session_alert_lead_minutes,
                );
                crate::daily_plan::morning_plan_ready(scenarios, &slot)
            };
            if !weekend && config.daily_plan_enabled {
                let deadline = tokio::time::Instant::now()
                    + std::time::Duration::from_secs(DAILY_PLAN_WAIT_SECS);
                while !plan_is_ready(&scenarios) && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_secs(DAILY_PLAN_POLL_SECS)).await;
                    scenarios = crate::api::current_scenarios(&state).await;
                }
                if !plan_is_ready(&scenarios) {
                    warn!("⚠️ [Daily Scheduler] Daily plan not ready after wait — skip send.");
                }
            }
            let live_view = crate::api::current_live_view(&state).await;
            let telegram = state.telegram.read().await.clone();
            if weekend {
                if config.weekend_brief_enabled {
                    match telegram
                        .send_weekend_brief(&live_view, &scenarios, &events, &report)
                        .await
                    {
                        Ok(message_id) => info!(
                            "🌙 [Weekend Brief 08:00] Đã gửi tin tức + đánh giá tuần tới (message_id={}).",
                            message_id
                        ),
                        Err(err) => warn!("⚠️ Không gửi được weekend brief: {}", err),
                    }
                } else {
                    info!("🌙 [Weekend Brief 08:00] Weekend brief đang tắt.");
                }
            } else if config.daily_plan_enabled {
                if !plan_is_ready(&scenarios) {
                    info!("📅 [Daily Scheduler 08:00 AM] Daily plan chưa sẵn sàng — bỏ qua gửi bản rỗng.");
                } else {
                    let sent_key = daily_plan_sent_key(Utc::now());
                    let already_sent = state.daily_plan_sent.read().await.contains_key(&sent_key);
                    if already_sent {
                        info!(
                            "📅 [Daily Scheduler 08:00 AM] Daily plan key {} đã gửi trước đó — bỏ qua.",
                            sent_key
                        );
                    } else {
                        match telegram
                            .send_daily_plan(&live_view, &scenarios, &events, &report)
                            .await
                        {
                            Ok(message_id) => {
                                info!(
                                    "📅 [Daily Scheduler 08:00 AM] Đã gửi kế hoạch ngày tới Telegram (message_id={}).",
                                    message_id
                                );
                                {
                                    let now = Utc::now();
                                    let mut sent = state.daily_plan_sent.write().await;
                                    sent.insert(sent_key, now);
                                    prune_daily_plan_sent(&mut sent, now);
                                }
                                if let Err(err) = persist_state(&state).await {
                                    warn!("⚠️ Không lưu được daily_plan_sent: {}", err);
                                }
                            }
                            Err(err) => warn!("⚠️ Không gửi được daily plan Telegram: {}", err),
                        }
                    }
                }
            } else {
                info!("📅 [Daily Scheduler 08:00 AM] Daily plan Telegram đang tắt.");
            }
            info!("✅ [Daily Scheduler 08:00 AM] Đã cập nhật lịch tin & xu hướng EMA.");
        }
    });
}

/// Session Briefing Worker — briefing thông tin sau mỗi Daily View (Sáng/Âu/Mỹ), mỗi 30 giây.
pub fn spawn_session_alerts(state: AppState) {
    tokio::spawn(async move {
        info!(
            "🌍 [Session Alerts] Worker briefing theo Daily View đã khởi chạy (chu kỳ 30 giây)..."
        );
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));

        loop {
            interval.tick().await;
            let sent = evaluate_and_dispatch(&state).await;
            if sent > 0 {
                info!(
                    "✅ [Session Alerts] Đã gửi {} briefing theo Daily View.",
                    sent
                );
            }
        }
    });
}

pub(crate) fn legacy_swing_rsi_regime_allows(
    signal_type: crate::models::SignalType,
    candles: &[crate::models::Candle],
    period: usize,
) -> bool {
    let series = rsi_series(candles, period);
    let Some(index) = candles.len().checked_sub(1) else {
        return false;
    };
    rsi_regime_series_allows(
        matches!(signal_type, crate::models::SignalType::Buy),
        &series,
        index,
        3,
        50.0,
    )
}

fn rsi_regime_series_allows(
    is_buy: bool,
    rsi: &[Option<f64>],
    index: usize,
    lookback: usize,
    threshold: f64,
) -> bool {
    let Some(current) = rsi.get(index).and_then(|value| *value) else {
        return false;
    };
    let Some(prior) = index
        .checked_sub(lookback)
        .and_then(|prior_index| rsi.get(prior_index).and_then(|value| *value))
    else {
        return false;
    };
    if is_buy {
        current > threshold && current > prior
    } else {
        current < threshold && current < prior
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Candle, SignalType, Timeframe};
    use crate::storage::tests::sample_signal;

    #[test]
    fn missing_decision_always_blocks_but_veto_only_respects_fail_open() {
        for fail_open in [true, false] {
            let mut config = BotConfig {
                ai_signal_review_enabled: true,
                ai_review_mode: "DECISION".to_string(),
                ai_signal_review_fail_open: fail_open,
                ..BotConfig::default()
            };
            assert!(missing_ai_review_blocks(&config));
            config.ai_review_mode = "VETO_ONLY".to_string();
            assert_eq!(missing_ai_review_blocks(&config), !fail_open);
        }
    }

    #[test]
    fn missing_decision_records_blocked_event_with_or_without_a_setup() {
        let journal = TriggerJournal::new(std::env::temp_dir().join(format!(
            "missing_decision_{}_{}.jsonl",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        )));
        let signal = sample_signal("candidate", Utc::now(), false, "XAUUSD_M15_1");
        let config = BotConfig {
            ai_signal_review_enabled: true,
            ai_review_mode: "DECISION".to_string(),
            ai_signal_review_fail_open: true,
            trigger_journal_enabled: true,
            ..BotConfig::default()
        };
        for setup_id in [None, Some("setup")] {
            let (blocked, reason) =
                evaluate_and_record_ai_decision(&journal, &config, setup_id, &signal, None);
            assert!(blocked);
            assert_eq!(reason, "ai_unavailable");
        }
        let events = journal.load(None);
        std::fs::remove_file(journal.path()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].setup_id, None);
        assert_eq!(events[1].setup_id.as_deref(), Some("setup"));
        for event in events {
            assert_eq!(event.event, "ai_review");
            assert_eq!(event.signal_id.as_deref(), Some("candidate"));
            assert_eq!(event.ai_action.as_deref(), Some("UNAVAILABLE"));
            assert_eq!(event.ai_confidence, None);
            assert_eq!(event.ai_blocked, Some(true));
            assert_eq!(event.ai_reason.as_deref(), Some("ai_unavailable"));
        }
    }

    #[test]
    fn shadow_dedup_and_rsi_gate_never_suppress_swing_live() {
        let shadow = sample_signal("shadow", Utc::now(), true, "SWING_1");
        let route = |config: &BotConfig, signals: &[Signal]| {
            scanner_route(
                "LEGACY_SCANNER",
                config,
                signals,
                shadow.candle_timestamp,
                SignalType::Buy,
                &[],
            )
        };
        for live in [true, false] {
            let mut config = BotConfig {
                legacy_scanner_signal_enabled: false,
                legacy_swing_shadow_enabled: true,
                legacy_swing_shadow_deterministic: true,
                legacy_swing_live_enabled: live,
                legacy_swing_shadow_rsi_regime_50: false,
                ..BotConfig::default()
            };
            let expected = live.then_some(ScannerRoute::SwingLive);
            assert_eq!(route(&config, std::slice::from_ref(&shadow)), expected);
            assert_eq!(
                route(&config, &[]),
                Some(if live {
                    ScannerRoute::SwingLive
                } else {
                    ScannerRoute::SwingShadow
                })
            );

            // Insufficient history fails the shadow RSI regime check.
            config.legacy_swing_shadow_rsi_regime_50 = true;
            assert_eq!(route(&config, &[]), expected);
            config.legacy_swing_shadow_enabled = false;
            assert_eq!(route(&config, &[]), expected);
        }
    }

    #[test]
    fn scanner_respects_enabled_sources_and_requires_deterministic_swing_live() {
        let mut config = BotConfig {
            legacy_scanner_signal_enabled: false,
            legacy_swing_shadow_enabled: false,
            legacy_swing_live_enabled: true,
            legacy_swing_shadow_deterministic: false,
            scenario_auto_signal_enabled: false,
            ..BotConfig::default()
        };
        let route = |source, config: &BotConfig| {
            scanner_route(source, config, &[], 1, SignalType::Buy, &[])
        };
        assert_eq!(route("LEGACY_SCANNER", &config), None);
        config.legacy_swing_shadow_deterministic = true;
        assert_eq!(route("SCANNER_SCENARIO", &config), None);
        config.scenario_auto_signal_enabled = true;
        config.legacy_scanner_signal_enabled = true;
        assert_eq!(
            route("SCANNER_SCENARIO", &config),
            Some(ScannerRoute::Source)
        );
        assert_eq!(route("LEGACY_SCANNER", &config), Some(ScannerRoute::Source));
    }

    #[test]
    fn swing_live_records_setup_signal_and_actual_telegram_status() {
        let mut signal = sample_signal("live", Utc::now(), false, "SWINGLIVE_1");
        for (id, status) in [(None, "skipped"), (Some(0), "skipped"), (Some(42), "done")] {
            signal.telegram_message_id = id;
            let events = live_scanner_events(&signal, "SWINGLIVE");
            assert!(events[0].2.contains("SWINGLIVE"));
            assert_eq!(
                events.map(|(stage, status, _)| (stage, status)),
                [("SETUP", "done"), ("SIGNAL", "done"), ("TELEGRAM", status),]
            );
        }
    }

    #[test]
    fn swing_live_delivery_gate_allows_dashboard_without_chat_ids() {
        assert!(swing_live_delivery_gate(true, 0));
        assert!(swing_live_delivery_gate(false, 1));
        assert!(!swing_live_delivery_gate(false, 0));
    }

    #[test]
    fn live_scanner_events_with_explicit_failed_delivery_reports_failed() {
        let mut signal = sample_signal("live-fail", Utc::now(), false, "SWINGLIVE_FAIL");
        signal.telegram_message_id = None;
        let events = live_scanner_events_with_delivery(
            &signal,
            "SWINGLIVE",
            "failed",
            "Telegram delivery failed: disk full".to_string(),
        );
        assert_eq!(events[2].0, "TELEGRAM");
        assert_eq!(events[2].1, "failed");
        assert!(events[2].2.contains("disk full"));
    }

    #[test]
    fn daily_plan_scheduler_key_uses_vn_date() {
        let utc_evening = DateTime::parse_from_rfc3339("2026-12-22T17:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(daily_plan_sent_key(utc_evening), "2026-12-23:0800");
        let morning = DateTime::parse_from_rfc3339("2026-12-23T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(daily_plan_sent_key(morning), "2026-12-23:0800");
    }

    fn snapshot(live_price: Option<f64>, last_close: f64) -> MarketFeedSnapshot {
        MarketFeedSnapshot {
            candles: vec![Candle {
                timestamp: 1,
                open: last_close,
                high: last_close,
                low: last_close,
                close: last_close,
                volume: 100.0,
                taker_buy_volume: 0.0,
                timeframe: Timeframe::M15,
            }],
            source: "BINANCE_PAXG".to_string(),
            live_price,
            volume_source: "BINANCE_PAXG".to_string(),
        }
    }

    #[test]
    fn spot_basis_uses_live_price_and_removes_manual_offset() {
        let snapshot = snapshot(Some(4106.10), 4100.0);
        let basis = compute_spot_basis(&snapshot, 4111.17, 2.0).expect("finite basis");
        assert!((basis - 7.07).abs() < 1e-9);
    }

    #[test]
    fn spot_basis_falls_back_to_last_close_and_clamps() {
        // spot 9000, PAXG 8850 -> basis 150 (2% = 180) hợp lệ, clamp về +100.
        let snapshot = snapshot(None, 8850.0);
        let basis = compute_spot_basis(&snapshot, 9000.0, 0.0).expect("finite basis");
        assert_eq!(basis, 100.0);

        assert_eq!(compute_spot_basis(&snapshot, 0.0, 0.0), None);
        assert_eq!(compute_spot_basis(&snapshot, f64::NAN, 0.0), None);
    }

    #[test]
    fn spot_basis_accepts_plausible_difference() {
        let snapshot = snapshot(Some(4095.0), 4095.0);
        let basis = compute_spot_basis(&snapshot, 4100.0, 0.0).expect("plausible basis");
        assert!((basis - 5.0).abs() < 1e-9);
    }

    #[test]
    fn spot_basis_rejects_implausible_difference() {
        let snapshot = snapshot(Some(4000.0), 4000.0);
        // 500 > max(4500*2%=90, 50) -> outlier.
        assert_eq!(compute_spot_basis(&snapshot, 4500.0, 0.0), None);
        // 100 > max(4100*2%=82, 50) -> outlier.
        assert_eq!(compute_spot_basis(&snapshot, 4100.0, 0.0), None);
    }

    #[test]
    fn spot_basis_rejects_bad_spot_price() {
        let snapshot = snapshot(Some(4000.0), 4000.0);
        for bad in [
            0.0,
            -1.0,
            499.99,
            10_000.01,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert_eq!(
                compute_spot_basis(&snapshot, bad, 0.0),
                None,
                "spot {bad} must be rejected"
            );
        }
    }

    #[test]
    fn htf_shift_uses_spot_basis_else_broker_offset() {
        assert!((htf_shift_amount(Some(5.07), 2.0) - 5.07).abs() < 1e-9);
        assert!((htf_shift_amount(None, 2.0) - 2.0).abs() < 1e-9);
        assert_eq!(htf_shift_amount(None, 0.0), 0.0);
        assert!(htf_shift_amount(None, f64::NAN).is_nan());
        assert!(htf_shift_amount(Some(f64::INFINITY), 2.0).is_infinite());
    }

    #[test]
    fn htf_shift_for_treats_exness_as_broker_prices() {
        assert_eq!(htf_shift_for("EXNESS", Some(13.51), 0.0), 0.0);
        assert_eq!(htf_shift_for("EXNESS", Some(13.51), 2.0), 2.0);
        assert_eq!(htf_shift_for("TWELVEDATA_XAUUSD", Some(13.51), 2.0), 2.0);
        assert_eq!(htf_shift_for("OANDA_XAUUSD", Some(13.51), 0.0), 0.0);
        assert_eq!(htf_shift_for("BINANCE_PAXG", Some(13.51), 0.0), 13.51);
        assert_eq!(htf_shift_for("BINANCE_PAXG", None, 2.0), 2.0);
    }

    #[test]
    fn htf_price_source_labels_cover_binance_and_twelvedata_modes() {
        assert_eq!(htf_price_source(None), "BINANCE_PAXG");
        assert_eq!(htf_price_source(Some(5.07)), "BINANCE_PAXG+TWELVEDATA_SPOT");
        assert_eq!(
            twelve_htf_price_source(&["TWELVEDATA_XAUUSD+YAHOO_FUTURES_VOLUME"]),
            "TWELVEDATA_XAUUSD+YAHOO_FUTURES_VOLUME"
        );
        assert_eq!(
            twelve_htf_price_source(&["TWELVEDATA_XAUUSD+PAXG_VOLUME"]),
            "TWELVEDATA_XAUUSD+PAXG_VOLUME"
        );
        assert_eq!(
            twelve_htf_price_source(&["TWELVEDATA_XAUUSD"]),
            "TWELVEDATA_XAUUSD"
        );
    }

    #[test]
    fn data_source_normalization_preserves_twelvedata() {
        let mut twelve = BotConfig {
            data_source: "  twelvedata ".to_string(),
            ..BotConfig::default()
        };
        normalize_data_source(&mut twelve);
        assert_eq!(twelve.data_source, "TWELVEDATA");

        let mut already_binance = BotConfig::default();
        normalize_data_source(&mut already_binance);
        assert_eq!(already_binance.data_source, "BINANCE_PAXG");

        let mut oanda = BotConfig {
            data_source: " oanda ".to_string(),
            ..BotConfig::default()
        };
        normalize_data_source(&mut oanda);
        assert_eq!(oanda.data_source, "OANDA");

        let mut unknown = BotConfig {
            data_source: "garbage".to_string(),
            ..BotConfig::default()
        };
        normalize_data_source(&mut unknown);
        assert_eq!(unknown.data_source, "BINANCE_PAXG");

        let mut empty = BotConfig {
            data_source: String::new(),
            ..BotConfig::default()
        };
        normalize_data_source(&mut empty);
        assert_eq!(empty.data_source, "BINANCE_PAXG");
    }

    #[test]
    fn rsi_regime_50_requires_direction_and_slope() {
        let mut rsi = vec![None; 6];
        rsi[2] = Some(50.0);
        rsi[5] = Some(55.0);
        assert!(rsi_regime_series_allows(true, &rsi, 5, 3, 50.0));
        assert!(!rsi_regime_series_allows(false, &rsi, 5, 3, 50.0));

        rsi[2] = Some(60.0);
        rsi[5] = Some(45.0);
        assert!(rsi_regime_series_allows(false, &rsi, 5, 3, 50.0));
        assert!(!rsi_regime_series_allows(true, &rsi, 5, 3, 50.0));

        rsi[2] = Some(50.0);
        rsi[5] = Some(50.0);
        assert!(!rsi_regime_series_allows(true, &rsi, 5, 3, 50.0));
    }
}
