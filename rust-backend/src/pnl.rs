//! Canonical closed-trade P&L (R-multiple) and single-TP semantics.
//!
//! `Active` and `Target1Hit` are open (Target1Hit is a live runner after TP1).
//! Only terminal statuses have realized R: Target1Closed (TP1), Target2Hit
//! (TP2), StopLossHit (-1R), Cancelled (exit price or 0R when no exit).

use crate::models::{Signal, SignalStatus, SignalType};

/// Tolerance (in price points) for treating TP2 == TP1 as a single-TP signal.
pub(crate) const SINGLE_TP_EPSILON: f64 = 0.011;

pub(crate) fn risk_distance(signal: &Signal) -> f64 {
    let risk = (signal.entry_price - signal.stop_loss).abs();
    if risk.is_finite() && risk > 0.0 {
        risk
    } else {
        0.0
    }
}

pub(crate) fn is_single_tp(signal: &Signal) -> bool {
    (signal.take_profit_2 - signal.take_profit_1).abs() <= SINGLE_TP_EPSILON
}

/// Side-adjusted R for an actual fill price.
pub(crate) fn r_at_exit(signal: &Signal, exit_price: f64, risk: f64) -> f64 {
    match signal.signal_type {
        SignalType::Buy => (exit_price - signal.entry_price) / risk,
        SignalType::Sell => (signal.entry_price - exit_price) / risk,
    }
}

/// Actual fill price for a stop when the candle opens beyond it (gap):
/// gap fills at the open, otherwise intrabar fills at the stop level.
pub(crate) fn stop_fill_price(side: SignalType, candle_open: f64, stop: f64) -> f64 {
    match side {
        SignalType::Buy => candle_open.min(stop),
        SignalType::Sell => candle_open.max(stop),
    }
}

pub(crate) fn closed_r(signal: &Signal) -> Option<f64> {
    let risk = risk_distance(signal);
    if risk <= 0.0 {
        return None;
    }
    let exit_r = signal
        .exit_price
        .filter(|exit| exit.is_finite())
        .map(|exit| r_at_exit(signal, exit, risk));
    match signal.status {
        SignalStatus::Active | SignalStatus::Target1Hit => None,
        // Actual fill wins when recorded (close-back TP1, stop gap, TP target);
        // legacy records without exit_price keep the target-based R.
        SignalStatus::Target1Closed => {
            Some(exit_r.unwrap_or_else(|| (signal.take_profit_1 - signal.entry_price).abs() / risk))
        }
        SignalStatus::Target2Hit => {
            Some(exit_r.unwrap_or_else(|| (signal.take_profit_2 - signal.entry_price).abs() / risk))
        }
        SignalStatus::StopLossHit => Some(exit_r.unwrap_or(-1.0)),
        SignalStatus::Cancelled => Some(exit_r.unwrap_or(0.0)),
    }
}

pub(crate) fn realized_r(signal: &Signal) -> f64 {
    closed_r(signal).unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(side: SignalType, entry: f64, sl: f64, tp1: f64, tp2: f64) -> Signal {
        Signal {
            id: "SIG-PNL".to_string(),
            symbol: "XAU/USD".to_string(),
            signal_type: side,
            timeframe: crate::models::Timeframe::M15,
            entry_price: entry,
            stop_loss: sl,
            take_profit_1: tp1,
            take_profit_2: tp2,
            risk_points: (entry - sl).abs(),
            reward_points_tp1: (tp1 - entry).abs(),
            reward_points_tp2: (tp2 - entry).abs(),
            risk_reward_ratio: 2.0,
            volume_surge_ratio: 1.0,
            recommended_lot_size: 0.01,
            risk_amount_usd: 0.0,
            potential_profit_tp1_usd: 0.0,
            potential_profit_tp2_usd: 0.0,
            price_action_notes: String::new(),
            volume_analysis_notes: String::new(),
            full_rationale: String::new(),
            status: SignalStatus::Active,
            created_at: chrono::Utc::now(),
            telegram_message_id: None,
            dedup_key: String::new(),
            candle_timestamp: 0,
            tp1_hit_candle_timestamp: None,
            is_simulated: false,
            ledger_key: String::new(),
            entry_reason: String::new(),
            sl_reason: String::new(),
            confluence_score: 0,
            outcome_at: None,
            invalidation_price: None,
            exit_price: None,
            entry_type: crate::models::EntryType::Market,
            candle_close_price: entry,
            live_market_price: None,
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

    #[test]
    fn open_states_are_not_closed_or_realized() {
        let mut s = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0);
        assert_eq!(risk_distance(&s), 5.0);
        assert_eq!(realized_r(&s), 0.0);
        assert_eq!(closed_r(&s), None);
        s.status = SignalStatus::Target1Hit;
        assert_eq!(realized_r(&s), 0.0);
        assert_eq!(closed_r(&s), None);
    }

    #[test]
    fn closed_tp1_tp2_sl_have_canonical_r() {
        let mut s = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0);
        s.status = SignalStatus::Target1Closed;
        assert!((realized_r(&s) - 2.0).abs() < 1e-9);
        assert_eq!(closed_r(&s), Some(2.0));
        s.status = SignalStatus::Target2Hit;
        assert!((realized_r(&s) - 3.0).abs() < 1e-9);
        assert_eq!(closed_r(&s), Some(3.0));
        s.status = SignalStatus::StopLossHit;
        assert_eq!(realized_r(&s), -1.0);
        assert_eq!(closed_r(&s), Some(-1.0));
    }

    #[test]
    fn cancelled_uses_exit_price_and_defaults_to_zero() {
        let mut s = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0);
        s.status = SignalStatus::Cancelled;
        assert_eq!(closed_r(&s), Some(0.0));
        s.exit_price = Some(98.0);
        assert!((realized_r(&s) + 0.4).abs() < 1e-9);
        assert!((closed_r(&s).unwrap() + 0.4).abs() < 1e-9);
    }

    #[test]
    fn sell_side_is_mirrored() {
        let mut s = signal(SignalType::Sell, 100.0, 105.0, 90.0, 85.0);
        s.status = SignalStatus::Target1Closed;
        assert!((realized_r(&s) - 2.0).abs() < 1e-9);
        s.status = SignalStatus::Cancelled;
        s.exit_price = Some(102.0);
        assert!((realized_r(&s) + 0.4).abs() < 1e-9);
    }

    #[test]
    fn single_tp_detected_when_tp1_equals_tp2() {
        let s = signal(SignalType::Buy, 100.0, 95.0, 110.0, 110.0);
        assert!(is_single_tp(&s));
        let s2 = signal(SignalType::Buy, 100.0, 95.0, 110.0, 110.01);
        assert!(is_single_tp(&s2));
        let s3 = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0);
        assert!(!is_single_tp(&s3));
    }

    #[test]
    fn target1_closed_uses_actual_exit_price_when_recorded() {
        let mut s = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0);
        s.status = SignalStatus::Target1Closed;
        s.exit_price = Some(108.0);
        assert!((closed_r(&s).unwrap() - 1.6).abs() < 1e-9);

        let mut sell = signal(SignalType::Sell, 100.0, 105.0, 90.0, 85.0);
        sell.status = SignalStatus::Target1Closed;
        sell.exit_price = Some(92.0);
        assert!((closed_r(&sell).unwrap() - 1.6).abs() < 1e-9);
    }

    #[test]
    fn stop_loss_gap_uses_actual_exit_price() {
        let mut buy = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0);
        buy.status = SignalStatus::StopLossHit;
        buy.exit_price = Some(93.0);
        assert!((closed_r(&buy).unwrap() + 1.4).abs() < 1e-9);

        let mut sell = signal(SignalType::Sell, 100.0, 105.0, 90.0, 85.0);
        sell.status = SignalStatus::StopLossHit;
        sell.exit_price = Some(107.0);
        assert!((closed_r(&sell).unwrap() + 1.4).abs() < 1e-9);
    }

    #[test]
    fn stop_fill_uses_gap_open_else_stop() {
        assert_eq!(stop_fill_price(SignalType::Buy, 93.0, 95.0), 93.0);
        assert_eq!(stop_fill_price(SignalType::Buy, 96.0, 95.0), 95.0);
        assert_eq!(stop_fill_price(SignalType::Sell, 107.0, 105.0), 107.0);
        assert_eq!(stop_fill_price(SignalType::Sell, 104.0, 105.0), 105.0);
    }

    #[test]
    fn target2_uses_exit_price_when_recorded() {
        let mut s = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0);
        s.status = SignalStatus::Target2Hit;
        s.exit_price = Some(114.0);
        assert!((closed_r(&s).unwrap() - 2.8).abs() < 1e-9);
    }

    #[test]
    fn invalid_risk_is_never_closed_realized() {
        let mut s = signal(SignalType::Buy, 100.0, 100.0, 110.0, 115.0);
        s.status = SignalStatus::Target2Hit;
        assert_eq!(risk_distance(&s), 0.0);
        assert_eq!(realized_r(&s), 0.0);
        assert_eq!(closed_r(&s), None);
    }
}
