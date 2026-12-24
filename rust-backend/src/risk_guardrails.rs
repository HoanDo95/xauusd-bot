//! Portfolio-level risk guardrails for live trade signals.
//!
//! These checks are deterministic and independent of the AI. They run at the
//! final signal gate, after the per-trade hard risk checks, so a stream of
//! otherwise-valid signals cannot stack unbounded exposure.

use crate::models::{BotConfig, Signal, SignalStatus, SignalType, LEDGER_LEGACY};
use crate::storage::PersistentStore;
use chrono::{DateTime, Duration, Utc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskGuardrailDecision {
    pub allowed: bool,
    pub reason: Option<String>,
}

impl RiskGuardrailDecision {
    fn allow() -> Self {
        Self {
            allowed: true,
            reason: None,
        }
    }

    fn block(reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            reason: Some(reason.into()),
        }
    }
}

fn is_same_trading_day(left: DateTime<Utc>, right: DateTime<Utc>) -> bool {
    PersistentStore::trading_day_key(left) == PersistentStore::trading_day_key(right)
}

/// Risk budget per live signal when the view-only signal payload carries
/// `risk_amount_usd = 0` (no lot/risk in the signal itself). Guardrails still
/// need a $ risk amount to enforce `max_daily_risk_percent`.
fn configured_risk_usd(config: &BotConfig) -> f64 {
    let risk = config.account_balance * config.risk_percentage / 100.0;
    if risk.is_finite() && risk > 0.0 {
        risk
    } else {
        0.0
    }
}

fn effective_signal_risk_usd(config: &BotConfig, signal: &Signal) -> f64 {
    if signal.risk_amount_usd.is_finite() && signal.risk_amount_usd > 0.0 {
        signal.risk_amount_usd
    } else {
        configured_risk_usd(config)
    }
}

/// True when any non-simulated live signal in the opposite direction is still
/// open (Active or runner after TP1) inside the same ledger. Each FTMO ledger
/// and the legacy shared ledger are isolated so they never block each other.
pub fn opposite_live_signal_exists_in_ledger(
    signals: &[Signal],
    side: SignalType,
    ledger: &str,
) -> bool {
    signals.iter().any(|signal| {
        !signal.is_simulated
            && signal.ledger() == ledger
            && matches!(
                signal.status,
                SignalStatus::Active | SignalStatus::Target1Hit
            )
            && signal.signal_type != side
    })
}

/// Backward-compatible legacy-ledger direction lock used by Daily View / RSI50
/// Swing / legacy scanner.
pub fn opposite_live_signal_exists(signals: &[Signal], side: SignalType) -> bool {
    opposite_live_signal_exists_in_ledger(signals, side, LEDGER_LEGACY)
}

pub(crate) use crate::pnl::realized_r;

fn is_live_exposure(signal: &Signal) -> bool {
    !signal.is_simulated
        && matches!(
            signal.status,
            SignalStatus::Active
                | SignalStatus::Target1Hit
                | SignalStatus::Target1Closed
                | SignalStatus::Target2Hit
                | SignalStatus::StopLossHit
        )
}

fn is_open(signal: &Signal) -> bool {
    !signal.is_simulated
        && matches!(
            signal.status,
            SignalStatus::Active | SignalStatus::Target1Hit
        )
}

/// Evaluate portfolio guardrails for a candidate signal.
///
/// `candidate_side` and `candidate_risk_usd` are optional so the same helper
/// can be used for a pre-check before the signal is built. A `None` candidate
/// risk only checks the existing portfolio state.
/// Evaluate portfolio guardrails for a candidate signal inside one ledger.
///
/// Every count (concurrent, daily risk, daily realized loss, same-direction
/// cooldown) only considers signals whose effective ledger (`Signal::ledger`)
/// equals `ledger`.
pub fn evaluate_risk_guardrails_for_ledger(
    config: &BotConfig,
    signals: &[Signal],
    now: DateTime<Utc>,
    candidate_side: Option<SignalType>,
    candidate_risk_usd: Option<f64>,
    ledger: &str,
) -> RiskGuardrailDecision {
    if !config.risk_guardrails_enabled {
        return RiskGuardrailDecision::allow();
    }

    // One scoped pass: concurrent open count, live exposure risk today,
    // realized R today (closed statuses only), and latest same-direction time.
    let mut open_count = 0usize;
    let mut risk_used_today = 0.0;
    let mut realized_r_today = 0.0;
    let mut latest_same_direction: Option<DateTime<Utc>> = None;
    for signal in signals.iter().filter(|s| s.ledger() == ledger) {
        if is_open(signal) {
            open_count += 1;
        }
        if is_live_exposure(signal) && is_same_trading_day(signal.created_at, now) {
            risk_used_today += effective_signal_risk_usd(config, signal);
        }
        if !signal.is_simulated
            && matches!(
                signal.status,
                SignalStatus::Target1Closed
                    | SignalStatus::Target2Hit
                    | SignalStatus::StopLossHit
                    | SignalStatus::Cancelled
            )
        {
            let closed_at = signal.outcome_at.unwrap_or(signal.created_at);
            if is_same_trading_day(closed_at, now) {
                realized_r_today += realized_r(signal);
            }
        }
        if let Some(side) = candidate_side {
            if !signal.is_simulated
                && signal.signal_type == side
                && (signal.status != SignalStatus::Cancelled || signal.exit_price.is_some())
                && is_same_trading_day(signal.created_at, now)
            {
                latest_same_direction = Some(
                    latest_same_direction.map_or(signal.created_at, |v| v.max(signal.created_at)),
                );
            }
        }
    }

    if config.max_concurrent_signals > 0 && open_count >= config.max_concurrent_signals {
        return RiskGuardrailDecision::block(format!(
            "Risk guardrail: đã có {} tín hiệu đang mở (tối đa {}).",
            open_count, config.max_concurrent_signals
        ));
    }

    if config.max_daily_loss_r > 0.0 && realized_r_today <= -config.max_daily_loss_r {
        return RiskGuardrailDecision::block(format!(
            "Risk guardrail: lỗ realised hôm nay {:.2}R đã chạm giới hạn -{:.2}R.",
            realized_r_today, config.max_daily_loss_r
        ));
    }

    let candidate_risk = candidate_risk_usd
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or_else(|| configured_risk_usd(config));
    let risk_limit = config.account_balance * config.max_daily_risk_percent / 100.0;
    if config.max_daily_risk_percent > 0.0
        && risk_limit > 0.0
        && risk_used_today + candidate_risk > risk_limit + 1e-9
    {
        return RiskGuardrailDecision::block(format!(
            "Risk guardrail: risk hôm nay ${:.2} + candidate ${:.2} vượt giới hạn ${:.2} ({:.1}% tài khoản).",
            risk_used_today, candidate_risk, risk_limit, config.max_daily_risk_percent
        ));
    }

    if config.same_direction_cooldown_minutes > 0 {
        if let (Some(side), Some(latest)) = (candidate_side, latest_same_direction) {
            let elapsed = now - latest;
            if elapsed < Duration::minutes(config.same_direction_cooldown_minutes) {
                return RiskGuardrailDecision::block(format!(
                    "Risk guardrail: tín hiệu {} gần nhất mới {:.0} phút trước (cooldown {} phút).",
                    side.as_str(),
                    elapsed.num_seconds() as f64 / 60.0,
                    config.same_direction_cooldown_minutes
                ));
            }
        }
    }

    RiskGuardrailDecision::allow()
}

/// Backward-compatible wrapper: legacy streams share the LEGACY ledger.
pub fn evaluate_risk_guardrails(
    config: &BotConfig,
    signals: &[Signal],
    now: DateTime<Utc>,
    candidate_side: Option<SignalType>,
    candidate_risk_usd: Option<f64>,
) -> RiskGuardrailDecision {
    evaluate_risk_guardrails_for_ledger(
        config,
        signals,
        now,
        candidate_side,
        candidate_risk_usd,
        LEDGER_LEGACY,
    )
}

/// Fixed FTMO overlay limits from the approved backtest (each ledger own book):
/// max 1 concurrent, 3 fills/day, daily realized loss -2R, daily risk 3%,
/// same-direction cooldown 60m, reset at 00:00 Europe/Prague.
pub fn ftmo_ledger_config(base: &BotConfig) -> BotConfig {
    let mut cfg = base.clone();
    cfg.daily_quota_enabled = true;
    cfg.max_signals_per_day = 3;
    cfg.max_concurrent_signals = 1;
    cfg.max_daily_loss_r = 2.0;
    cfg.max_daily_risk_percent = 3.0;
    cfg.same_direction_cooldown_minutes = 60;
    cfg.risk_guardrails_enabled = true;
    cfg
}

/// Ledger-scoped FTMO gate for new live streams (Swing FTMO variants and
/// Top-Down V2.2). Legacy streams never read or write these ledgers.
pub fn ftmo_ledger_block_reason(
    base: &BotConfig,
    signals: &[Signal],
    ledger: &str,
    side: SignalType,
    risk_usd: f64,
    is_filled: bool,
    now: DateTime<Utc>,
) -> Option<String> {
    let cfg = ftmo_ledger_config(base);
    if cfg.daily_quota_enabled && is_filled {
        let fills_today = PersistentStore::count_live_fills_today_in_ledger(signals, now, ledger);
        if fills_today >= cfg.max_signals_per_day {
            return Some(format!(
                "FTMO quota: đã đủ {}/{} fill hôm nay cho sổ {}.",
                fills_today, cfg.max_signals_per_day, ledger
            ));
        }
    }
    let decision =
        evaluate_risk_guardrails_for_ledger(&cfg, signals, now, Some(side), Some(risk_usd), ledger);
    if decision.allowed {
        None
    } else {
        decision.reason
    }
}

/// Backtest 2025: COUNTER-macro PRIMARY trades averaged -0.50R. Block them
/// deterministically unless the operator explicitly disables the filter.
pub fn counter_macro_block_reason(config: &BotConfig, signal: &Signal) -> Option<String> {
    if config.counter_macro_filter_enabled
        && signal
            .macro_flow_alignment
            .as_deref()
            .is_some_and(|alignment| alignment.eq_ignore_ascii_case("COUNTER"))
    {
        Some("COUNTER macro — backtest 2025 negative; bỏ qua entry.".to_string())
    } else {
        None
    }
}

/// Backtest 2025: BUY entries with RSI H1 < 30 averaged -0.32R, mostly
/// bullish_bounce catching a falling knife. Block BUY in deep H1 oversold.
pub fn buy_rsi_h1_block_reason(
    config: &BotConfig,
    signal: &Signal,
    rsi_h1: Option<f64>,
) -> Option<String> {
    if signal.signal_type != SignalType::Buy || config.min_rsi_h1_for_buy <= 0.0 {
        return None;
    }
    let value = rsi_h1.filter(|value| value.is_finite())?;
    if value < config.min_rsi_h1_for_buy {
        Some(format!(
            "BUY RSI H1 {:.2} < {:.2} — không mua đuổi vùng quá bán.",
            value, config.min_rsi_h1_for_buy
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::EntryType;
    use chrono::TimeZone;

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0)
            .single()
            .expect("valid datetime")
    }

    fn signal(
        status: SignalStatus,
        side: SignalType,
        created_at: DateTime<Utc>,
        risk_usd: f64,
        simulated: bool,
    ) -> Signal {
        let (entry, stop_loss, take_profit_1, take_profit_2) = match side {
            SignalType::Buy => (4000.0, 3990.0, 4020.0, 4030.0),
            SignalType::Sell => (4000.0, 4010.0, 3980.0, 3970.0),
        };
        Signal {
            id: "SIG-GUARD".to_string(),
            symbol: "XAU/USD".to_string(),
            signal_type: side,
            timeframe: crate::models::Timeframe::M15,
            entry_price: entry,
            stop_loss,
            take_profit_1,
            take_profit_2,
            risk_points: 10.0,
            reward_points_tp1: 20.0,
            reward_points_tp2: 30.0,
            risk_reward_ratio: 2.0,
            volume_surge_ratio: 1.0,
            recommended_lot_size: 0.01,
            risk_amount_usd: risk_usd,
            potential_profit_tp1_usd: risk_usd * 2.0,
            potential_profit_tp2_usd: risk_usd * 3.0,
            price_action_notes: String::new(),
            volume_analysis_notes: String::new(),
            full_rationale: String::new(),
            status,
            created_at,
            telegram_message_id: None,
            dedup_key: format!("GUARD-{}-{}", side.as_str(), created_at.timestamp_millis()),
            candle_timestamp: created_at.timestamp_millis(),
            tp1_hit_candle_timestamp: None,
            is_simulated: simulated,
            ledger_key: String::new(),
            entry_reason: String::new(),
            sl_reason: String::new(),
            confluence_score: 80,
            outcome_at: None,
            invalidation_price: None,
            exit_price: None,
            entry_type: EntryType::Market,
            candle_close_price: entry,
            live_market_price: Some(entry),
            retest_limit_price: None,
            data_source: "TEST".to_string(),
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
            macro_flow_note: None,
            cancel_reason: None,
            management_note: None,
        }
    }

    fn config() -> BotConfig {
        BotConfig {
            account_balance: 10_000.0,
            risk_percentage: 1.0,
            risk_guardrails_enabled: true,
            max_concurrent_signals: 2,
            max_daily_risk_percent: 3.0,
            max_daily_loss_r: 2.0,
            same_direction_cooldown_minutes: 60,
            ..BotConfig::default()
        }
    }

    #[test]
    fn allows_when_no_signals() {
        let decision = evaluate_risk_guardrails(
            &config(),
            &[],
            at(2026, 11, 16, 10, 0),
            Some(SignalType::Buy),
            Some(10.0),
        );
        assert!(decision.allowed);
    }

    #[test]
    fn closed_swing_runner_books_tp1_without_open_exposure() {
        let now = at(2026, 11, 9, 12, 0);
        let runner = signal(
            SignalStatus::Target1Closed,
            SignalType::Buy,
            now,
            0.0,
            false,
        );
        assert_eq!(realized_r(&runner), 2.0);
        assert!(!is_open(&runner));
    }

    #[test]
    fn open_tp1_runner_does_not_book_r_until_closed() {
        let now = at(2026, 12, 24, 10, 0);
        let mut runner = signal(SignalStatus::Target1Hit, SignalType::Buy, now, 0.0, false);
        runner.outcome_at = Some(now);
        assert_eq!(realized_r(&runner), 0.0);
        runner.status = SignalStatus::Target1Closed;
        assert_eq!(realized_r(&runner), 2.0);
    }

    #[test]
    fn open_tp1_runner_does_not_offset_daily_loss_limit() {
        let now = at(2026, 12, 24, 10, 0);
        let mut first = signal(SignalStatus::StopLossHit, SignalType::Buy, now, 0.0, false);
        first.outcome_at = Some(now);
        let mut second = signal(SignalStatus::StopLossHit, SignalType::Sell, now, 0.0, false);
        second.outcome_at = Some(now);
        let mut runner = signal(SignalStatus::Target1Hit, SignalType::Buy, now, 0.0, false);
        runner.outcome_at = Some(now);
        let mut cfg = config();
        cfg.max_concurrent_signals = 5;
        cfg.max_daily_risk_percent = 0.0;
        cfg.same_direction_cooldown_minutes = 0;
        let decision = evaluate_risk_guardrails(
            &cfg,
            &[first, second, runner],
            now,
            Some(SignalType::Buy),
            None,
        );
        assert!(
            !decision.allowed,
            "2 SL must block even with an open TP1 runner"
        );
        assert!(decision.reason.unwrap().contains("lỗ realised"));
    }

    #[test]
    fn target1_closed_risk_stays_in_daily_risk_budget() {
        let now = at(2026, 12, 25, 10, 0);
        let mut cfg = config();
        cfg.account_balance = 10_000.0;
        cfg.risk_percentage = 1.5;
        cfg.max_daily_risk_percent = 3.0;
        cfg.max_daily_loss_r = 0.0;
        cfg.max_concurrent_signals = 5;
        cfg.same_direction_cooldown_minutes = 0;
        let mut first = signal(
            SignalStatus::Target1Closed,
            SignalType::Buy,
            now,
            0.0,
            false,
        );
        first.outcome_at = Some(now);
        let mut second = first.clone();
        second.id = "SIG-GUARD-2".to_string();
        let decision =
            evaluate_risk_guardrails(&cfg, &[first, second], now, Some(SignalType::Buy), None);
        assert!(
            !decision.allowed,
            "two closed TP trades at 1.5% risk must consume 3% daily risk"
        );
        assert!(decision.reason.unwrap().contains("risk hôm nay"));
    }

    #[test]
    fn blocks_when_max_concurrent_reached() {
        let now = at(2026, 11, 16, 10, 0);
        let signals = vec![
            signal(SignalStatus::Active, SignalType::Buy, now, 10.0, false),
            signal(SignalStatus::Target1Hit, SignalType::Sell, now, 10.0, false),
        ];
        let decision =
            evaluate_risk_guardrails(&config(), &signals, now, Some(SignalType::Buy), Some(10.0));
        assert!(!decision.allowed);
        assert!(decision.reason.unwrap().contains("đang mở"));
    }

    #[test]
    fn blocks_when_daily_risk_exceeded() {
        let now = at(2026, 11, 16, 10, 0);
        let signals = vec![
            signal(SignalStatus::Target2Hit, SignalType::Buy, now, 150.0, false),
            signal(
                SignalStatus::Target2Hit,
                SignalType::Sell,
                now,
                160.0,
                false,
            ),
        ];
        let decision =
            evaluate_risk_guardrails(&config(), &signals, now, Some(SignalType::Buy), Some(10.0));
        assert!(!decision.allowed);
        assert!(decision.reason.unwrap().contains("risk hôm nay"));
    }

    #[test]
    fn blocks_when_daily_loss_r_exceeded() {
        let now = at(2026, 11, 16, 10, 0);
        let mut first = signal(SignalStatus::StopLossHit, SignalType::Buy, now, 10.0, false);
        first.outcome_at = Some(now);
        let mut second = signal(
            SignalStatus::StopLossHit,
            SignalType::Sell,
            now,
            10.0,
            false,
        );
        second.outcome_at = Some(now);
        let decision = evaluate_risk_guardrails(
            &config(),
            &[first, second],
            now,
            Some(SignalType::Buy),
            Some(10.0),
        );
        assert!(!decision.allowed);
        assert!(decision.reason.unwrap().contains("lỗ realised"));
    }

    #[test]
    fn blocks_same_direction_cooldown() {
        let now = at(2026, 11, 16, 10, 0);
        let last = signal(
            SignalStatus::Active,
            SignalType::Sell,
            now - Duration::minutes(10),
            10.0,
            false,
        );
        let decision =
            evaluate_risk_guardrails(&config(), &[last], now, Some(SignalType::Sell), Some(10.0));
        assert!(!decision.allowed);
        assert!(decision.reason.unwrap().contains("cooldown"));
    }

    #[test]
    fn allows_opposite_direction_during_cooldown() {
        let now = at(2026, 11, 16, 10, 0);
        let last = signal(
            SignalStatus::Active,
            SignalType::Sell,
            now - Duration::minutes(10),
            10.0,
            false,
        );
        let decision =
            evaluate_risk_guardrails(&config(), &[last], now, Some(SignalType::Buy), Some(10.0));
        assert!(decision.allowed);
    }

    #[test]
    fn ignores_simulated_signals() {
        let now = at(2026, 11, 16, 10, 0);
        let signals = vec![
            signal(SignalStatus::Active, SignalType::Buy, now, 10.0, true),
            signal(SignalStatus::Active, SignalType::Buy, now, 10.0, true),
        ];
        let decision =
            evaluate_risk_guardrails(&config(), &signals, now, Some(SignalType::Buy), Some(10.0));
        assert!(decision.allowed);
    }

    #[test]
    fn blocks_counter_macro_when_enabled() {
        let now = at(2026, 11, 16, 10, 0);
        let mut candidate = signal(SignalStatus::Active, SignalType::Sell, now, 10.0, false);
        candidate.macro_flow_alignment = Some("COUNTER".to_string());
        assert!(counter_macro_block_reason(&config(), &candidate).is_some());

        let mut disabled = config();
        disabled.counter_macro_filter_enabled = false;
        assert!(counter_macro_block_reason(&disabled, &candidate).is_none());
    }

    #[test]
    fn blocks_buy_when_rsi_h1_is_deep_oversold() {
        let now = at(2026, 11, 16, 10, 0);
        let buy = signal(SignalStatus::Active, SignalType::Buy, now, 10.0, false);
        assert!(buy_rsi_h1_block_reason(&config(), &buy, Some(25.0)).is_some());
        assert!(buy_rsi_h1_block_reason(&config(), &buy, Some(35.0)).is_none());

        let sell = signal(SignalStatus::Active, SignalType::Sell, now, 10.0, false);
        assert!(buy_rsi_h1_block_reason(&config(), &sell, Some(25.0)).is_none());

        let mut disabled = config();
        disabled.min_rsi_h1_for_buy = 0.0;
        assert!(buy_rsi_h1_block_reason(&disabled, &buy, Some(25.0)).is_none());
    }

    #[test]
    fn disabled_guardrails_allow_everything() {
        let now = at(2026, 11, 16, 10, 0);
        let signals = vec![signal(
            SignalStatus::Active,
            SignalType::Buy,
            now,
            999.0,
            false,
        )];
        let mut config = config();
        config.risk_guardrails_enabled = false;
        let decision =
            evaluate_risk_guardrails(&config, &signals, now, Some(SignalType::Buy), Some(999.0));
        assert!(decision.allowed);
    }

    #[test]
    fn invalidation_cancel_uses_exit_price_for_realized_r() {
        let now = at(2026, 11, 16, 10, 0);
        let mut signal = signal(SignalStatus::Cancelled, SignalType::Buy, now, 10.0, false);
        signal.exit_price = Some(3994.0);
        assert!((realized_r(&signal) - (-0.6)).abs() < 1e-9);

        let mut sell = signal.clone();
        sell.signal_type = SignalType::Sell;
        sell.exit_price = Some(4006.0);
        assert!((realized_r(&sell) - (-0.6)).abs() < 1e-9);
    }

    #[test]
    fn incident_2026_12_09_blocks_same_direction_45m_after_rsi50() {
        let previous = at(2026, 12, 9, 1, 15);
        let candidate_at = at(2026, 12, 9, 2, 0);
        let mut previous_sell = signal(
            SignalStatus::StopLossHit,
            SignalType::Sell,
            previous,
            0.0,
            false,
        );
        previous_sell.outcome_at = Some(at(2026, 12, 9, 1, 45));
        let decision = evaluate_risk_guardrails(
            &config(),
            &[previous_sell],
            candidate_at,
            Some(SignalType::Sell),
            None,
        );
        assert!(!decision.allowed);
        assert!(decision.reason.unwrap().contains("cooldown"));
    }

    #[test]
    fn incident_2026_12_09_blocks_after_three_daily_losses() {
        let day = at(2026, 12, 9, 1, 15);
        let mut first = signal(SignalStatus::StopLossHit, SignalType::Sell, day, 0.0, false);
        first.outcome_at = Some(at(2026, 12, 9, 1, 45));
        let mut second = signal(
            SignalStatus::StopLossHit,
            SignalType::Sell,
            at(2026, 12, 9, 2, 0),
            0.0,
            false,
        );
        second.outcome_at = Some(at(2026, 12, 9, 2, 30));
        let mut third = signal(
            SignalStatus::StopLossHit,
            SignalType::Sell,
            at(2026, 12, 9, 12, 15),
            0.0,
            false,
        );
        third.outcome_at = Some(at(2026, 12, 9, 14, 45));
        let decision = evaluate_risk_guardrails(
            &config(),
            &[first, second, third],
            at(2026, 12, 9, 15, 15),
            Some(SignalType::Buy),
            None,
        );
        assert!(!decision.allowed);
        assert!(decision.reason.unwrap().contains("realised"));
    }

    #[test]
    fn incident_2026_12_10_blocks_counter_macro_alternate() {
        let mut candidate = signal(
            SignalStatus::Active,
            SignalType::Sell,
            at(2026, 12, 10, 1, 45),
            0.0,
            false,
        );
        candidate.macro_flow_alignment = Some("COUNTER".to_string());
        assert!(counter_macro_block_reason(&config(), &candidate).is_some());
    }

    #[test]
    fn invalidation_cancel_still_triggers_same_direction_cooldown() {
        let now = at(2026, 12, 9, 9, 30);
        let mut invalidated = signal(
            SignalStatus::Cancelled,
            SignalType::Sell,
            at(2026, 12, 9, 9, 0),
            0.0,
            false,
        );
        invalidated.exit_price = Some(3700.0);
        let blocked = evaluate_risk_guardrails(
            &config(),
            &[invalidated.clone()],
            now,
            Some(SignalType::Sell),
            None,
        );
        assert!(!blocked.allowed);
        assert!(blocked.reason.unwrap().contains("cooldown"));

        invalidated.exit_price = None;
        let allowed =
            evaluate_risk_guardrails(&config(), &[invalidated], now, Some(SignalType::Sell), None);
        assert!(allowed.allowed);
    }

    #[test]
    fn view_only_signals_use_configured_risk_budget() {
        let mut cfg = config();
        cfg.risk_percentage = 0.8; // $80 per signal
        cfg.max_daily_risk_percent = 3.0; // $300 daily budget
        cfg.max_concurrent_signals = 5;
        cfg.same_direction_cooldown_minutes = 0;
        let now = at(2026, 12, 18, 8, 0);

        let one = vec![signal(
            SignalStatus::Active,
            SignalType::Buy,
            now,
            0.0,
            false,
        )];
        let allowed = evaluate_risk_guardrails(&cfg, &one, now, Some(SignalType::Buy), None);
        assert!(allowed.allowed, "one $80 signal + $80 candidate <= $300");

        let three = vec![
            signal(SignalStatus::Active, SignalType::Buy, now, 0.0, false),
            signal(SignalStatus::Active, SignalType::Buy, now, 0.0, false),
            signal(SignalStatus::Active, SignalType::Buy, now, 0.0, false),
        ];
        let blocked = evaluate_risk_guardrails(&cfg, &three, now, Some(SignalType::Buy), None);
        assert!(!blocked.allowed);
        assert!(blocked.reason.unwrap().contains("risk hôm nay"));
    }

    #[test]
    fn daily_loss_resets_at_prague_midnight() {
        let mut cfg = config();
        cfg.max_daily_loss_r = 2.0;
        cfg.max_concurrent_signals = 5;
        cfg.same_direction_cooldown_minutes = 0;

        let mut prev1 = signal(
            SignalStatus::StopLossHit,
            SignalType::Buy,
            at(2026, 12, 18, 22, 0),
            0.0,
            false,
        );
        prev1.outcome_at = Some(at(2026, 12, 18, 22, 30)); // 23:30 CET 18/12
        let mut prev2 = signal(
            SignalStatus::StopLossHit,
            SignalType::Sell,
            at(2026, 12, 18, 22, 0),
            0.0,
            false,
        );
        prev2.outcome_at = Some(at(2026, 12, 18, 22, 45)); // 23:45 CET 18/12

        // 23:30 UTC 18/12 = 00:30 CET 19/12 -> new FTMO day, prior losses do not block.
        let new_day = evaluate_risk_guardrails(
            &cfg,
            &[prev1.clone(), prev2.clone()],
            at(2026, 12, 18, 23, 30),
            Some(SignalType::Buy),
            Some(10.0),
        );
        assert!(
            new_day.allowed,
            "losses before Prague midnight must not count: {:?}",
            new_day.reason
        );

        // Losses after Prague midnight count in the new FTMO day.
        let mut cur1 = signal(
            SignalStatus::StopLossHit,
            SignalType::Buy,
            at(2026, 12, 18, 23, 30),
            0.0,
            false,
        );
        cur1.outcome_at = Some(at(2026, 12, 18, 23, 30));
        let mut cur2 = signal(
            SignalStatus::StopLossHit,
            SignalType::Sell,
            at(2026, 12, 18, 23, 30),
            0.0,
            false,
        );
        cur2.outcome_at = Some(at(2026, 12, 18, 23, 45));
        let same_day = evaluate_risk_guardrails(
            &cfg,
            &[cur1, cur2],
            at(2026, 12, 19, 1, 0),
            Some(SignalType::Buy),
            Some(10.0),
        );
        assert!(!same_day.allowed);
        assert!(same_day.reason.unwrap().contains("realised"));

        // Summer CEST (UTC+2): 22:00 UTC 15/07 is 00:00 CEST 16/07.
        let mut summer = signal(
            SignalStatus::StopLossHit,
            SignalType::Buy,
            at(2026, 7, 15, 21, 30),
            0.0,
            false,
        );
        summer.outcome_at = Some(at(2026, 7, 15, 21, 30));
        let summer_new_day = evaluate_risk_guardrails(
            &cfg,
            &[summer.clone(), summer],
            at(2026, 7, 15, 22, 30),
            Some(SignalType::Buy),
            Some(10.0),
        );
        assert!(
            summer_new_day.allowed,
            "CEST midnight must also reset daily loss"
        );
    }

    #[test]
    fn opposite_live_signal_detection() {
        let now = at(2026, 12, 18, 10, 0);
        let simulated = signal(SignalStatus::Active, SignalType::Sell, now, 0.0, true);
        let closed = signal(SignalStatus::StopLossHit, SignalType::Sell, now, 0.0, false);
        assert!(!opposite_live_signal_exists(
            &[simulated, closed],
            SignalType::Buy
        ));
        let same = signal(SignalStatus::Active, SignalType::Buy, now, 0.0, false);
        assert!(!opposite_live_signal_exists(&[same], SignalType::Buy));
        let opposite = signal(SignalStatus::Active, SignalType::Sell, now, 0.0, false);
        assert!(opposite_live_signal_exists(&[opposite], SignalType::Buy));
        let runner = signal(SignalStatus::Target1Hit, SignalType::Sell, now, 0.0, false);
        assert!(opposite_live_signal_exists(&[runner], SignalType::Buy));
    }

    #[test]
    fn ledger_guardrails_isolate_new_ftmo_books_from_legacy() {
        let now = at(2026, 12, 22, 10, 0);
        let mut legacy = signal(SignalStatus::Active, SignalType::Sell, now, 0.0, false);
        legacy.risk_amount_usd = 80.0;
        let mut filter = signal(SignalStatus::Active, SignalType::Buy, now, 75.0, false);
        filter.ledger_key = crate::models::LEDGER_SWING_FTMO_FILTER.to_string();
        filter.risk_amount_usd = 75.0;

        let cfg = ftmo_ledger_config(&config());
        let blocked_same = evaluate_risk_guardrails_for_ledger(
            &cfg,
            &[legacy.clone(), filter.clone()],
            now,
            Some(SignalType::Buy),
            Some(75.0),
            crate::models::LEDGER_SWING_FTMO_FILTER,
        );
        assert!(!blocked_same.allowed, "same ledger open filter must block");
        assert!(blocked_same.reason.unwrap().contains("đang mở"));

        let allowed_fixed = evaluate_risk_guardrails_for_ledger(
            &cfg,
            &[legacy.clone(), filter.clone()],
            now,
            Some(SignalType::Buy),
            Some(75.0),
            crate::models::LEDGER_SWING_FTMO_FIXED,
        );
        assert!(
            allowed_fixed.allowed,
            "fixed ledger must be independent of legacy/filter: {:?}",
            allowed_fixed.reason
        );

        let legacy_opposite = opposite_live_signal_exists_in_ledger(
            &[filter.clone(), legacy.clone()],
            SignalType::Buy,
            crate::models::LEDGER_LEGACY,
        );
        assert!(legacy_opposite, "legacy SELL must still lock legacy BUY");
        let filter_opposite = opposite_live_signal_exists_in_ledger(
            &[legacy.clone(), filter.clone()],
            SignalType::Buy,
            crate::models::LEDGER_SWING_FTMO_FILTER,
        );
        assert!(!filter_opposite, "legacy SELL must not lock FTMO ledger");
    }

    #[test]
    fn ftmo_ledger_quota_and_cooldown_are_scoped_per_book() {
        let now = at(2026, 12, 22, 10, 0);
        let mut fills = Vec::new();
        for i in 0..3 {
            let mut rec = signal(
                SignalStatus::Target2Hit,
                SignalType::Buy,
                now - Duration::hours(3) + Duration::minutes(i * 5),
                75.0,
                false,
            );
            rec.ledger_key = crate::models::LEDGER_SWING_FTMO_FILTER.to_string();
            rec.risk_amount_usd = 75.0;
            rec.is_entry_filled = true;
            rec.outcome_at = Some(now - Duration::hours(2) + Duration::minutes(i * 5));
            fills.push(rec);
        }
        let base = config();
        let blocked = ftmo_ledger_block_reason(
            &base,
            &fills,
            crate::models::LEDGER_SWING_FTMO_FILTER,
            SignalType::Buy,
            75.0,
            true,
            now,
        );
        assert!(blocked.unwrap().contains("quota"));

        let other_ok = ftmo_ledger_block_reason(
            &base,
            &fills,
            crate::models::LEDGER_SWING_FTMO_FIXED,
            SignalType::Buy,
            75.0,
            true,
            now,
        );
        assert!(
            other_ok.is_none(),
            "other variant ledger must stay open: {other_ok:?}"
        );

        let cfg = ftmo_ledger_config(&base);
        assert_eq!(cfg.max_signals_per_day, 3);
        assert_eq!(cfg.max_concurrent_signals, 1);
        assert_eq!(cfg.max_daily_loss_r, 2.0);
        assert_eq!(cfg.max_daily_risk_percent, 3.0);
        assert_eq!(cfg.same_direction_cooldown_minutes, 60);
        assert!(cfg.daily_quota_enabled && cfg.risk_guardrails_enabled);
    }
}
