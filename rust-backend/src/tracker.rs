use crate::analyzer::GoldMarketAnalyzer;
use crate::math::round2;
use crate::models::{Candle, EntryType, Signal, SignalStatus, SignalType};
use crate::rsi::{rsi_cross_sma, RsiCross};
use chrono::Utc;
use serde::{Deserialize, Serialize};

/// Hiệu suất tích lũy của các tín hiệu THẬT (bỏ qua lệnh simulation).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SignalStats {
    pub total: usize,
    pub live: usize,
    pub simulated: usize,
    pub active: usize,
    pub tp1_hits: usize,
    pub tp2_hits: usize,
    pub sl_hits: usize,
    pub cancelled: usize,
    pub closed: usize,
    /// Tỷ lệ thắng trên các lệnh đã đóng (TP1/TP2 tính là thắng).
    pub win_rate: f64,
    /// R trung bình trên mỗi lệnh đã đóng.
    pub avg_r: f64,
    /// Tổng R tích lũy.
    pub net_r: f64,
    /// Gross win R / Gross loss R. 999.0 nghĩa là chưa có lệnh thua.
    pub profit_factor: f64,
}

/// Pending-order confirmation gate. When enabled, a pending Limit/Breakout
/// must see a directional close (breakout) or rejection/engulfing (limit) plus
/// a volume expansion before it fills.
#[derive(Debug, Clone, Copy)]
pub struct PendingConfirmation {
    pub enabled: bool,
    pub volume_ratio: f64,
}

impl Default for PendingConfirmation {
    fn default() -> Self {
        Self {
            enabled: false,
            volume_ratio: 1.2,
        }
    }
}

/// Huỷ pending Limit/Breakout nếu giá đi xa entry hơn 1.5R trước khi khớp.
/// Đây là lớp bảo vệ chống tín hiệu "stale" khi thị trường đã chạy khỏi trigger.
const MAX_PENDING_DISTANCE_R: f64 = 1.5;

/// Which M15 confirmation actually passed the gate. Recorded in the trigger
/// journal so the report can compare pinbar vs engulfing vs RSI cross vs a
/// breakout directional close.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConfirmationType {
    Pinbar,
    Engulfing,
    RsiCross,
    DirectionalClose,
}

impl ConfirmationType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pinbar => "PINBAR",
            Self::Engulfing => "ENGULFING",
            Self::RsiCross => "RSI_CROSS",
            Self::DirectionalClose => "DIRECTIONAL_CLOSE",
        }
    }
}

/// Xác nhận nến trigger: volume mở rộng + một loại confirmation hợp lệ.
/// Breakout dùng close đúng hướng; Limit dùng pinbar/engulfing hoặc RSI cross.
pub(crate) fn pending_confirmation(
    signal: &Signal,
    candles: &[Candle],
    index: usize,
    volume_ratio: f64,
) -> Option<ConfirmationType> {
    pending_confirmation_detail(signal, candles, index, volume_ratio).0
}

/// Detailed version used by the decision trace: returns a machine-readable
/// sub-reason (`volume`, `directional_close`, `pattern`, `no_candle`) so the
/// funnel can distinguish why confirmation failed.
pub(crate) fn pending_confirmation_detail(
    signal: &Signal,
    candles: &[Candle],
    index: usize,
    volume_ratio: f64,
) -> (Option<ConfirmationType>, String) {
    let Some(candle) = candles.get(index) else {
        return (None, "no_candle".to_string());
    };

    let period = 20;
    let start = index.saturating_sub(period);
    let window = &candles[start..index];
    let average_volume = if window.is_empty() {
        0.0
    } else {
        window.iter().map(|candle| candle.volume).sum::<f64>() / window.len() as f64
    };
    let volume_ok = average_volume > 0.0 && candle.volume >= average_volume * volume_ratio.max(1.0);
    if !volume_ok {
        return (None, "volume".to_string());
    }

    let previous = index
        .checked_sub(1)
        .and_then(|previous| candles.get(previous));
    let confirmation = match signal.entry_type {
        EntryType::Breakout => match signal.signal_type {
            SignalType::Buy if candle.close > signal.entry_price && candle.close > candle.open => {
                Some(ConfirmationType::DirectionalClose)
            }
            SignalType::Sell if candle.close < signal.entry_price && candle.close < candle.open => {
                Some(ConfirmationType::DirectionalClose)
            }
            _ => None,
        },
        EntryType::Limit => {
            let (bullish_pinbar, bearish_pinbar) =
                GoldMarketAnalyzer::check_pinbar_rejection(candle, 2.0);
            let (bullish_engulfing, bearish_engulfing) = previous
                .map(|previous| GoldMarketAnalyzer::check_engulfing(previous, candle))
                .unwrap_or((false, false));
            let cross = rsi_cross_sma(&candles[..=index], 14, 14);
            match signal.signal_type {
                SignalType::Buy => {
                    if bullish_pinbar {
                        Some(ConfirmationType::Pinbar)
                    } else if bullish_engulfing {
                        Some(ConfirmationType::Engulfing)
                    } else if cross == RsiCross::Bullish {
                        Some(ConfirmationType::RsiCross)
                    } else {
                        None
                    }
                }
                SignalType::Sell => {
                    if bearish_pinbar {
                        Some(ConfirmationType::Pinbar)
                    } else if bearish_engulfing {
                        Some(ConfirmationType::Engulfing)
                    } else if cross == RsiCross::Bearish {
                        Some(ConfirmationType::RsiCross)
                    } else {
                        None
                    }
                }
            }
        }
        EntryType::Market => match signal.signal_type {
            SignalType::Buy if candle.close > candle.open => {
                Some(ConfirmationType::DirectionalClose)
            }
            SignalType::Sell if candle.close < candle.open => {
                Some(ConfirmationType::DirectionalClose)
            }
            _ => None,
        },
    };
    match confirmation {
        Some(kind) => (Some(kind), "confirmed".to_string()),
        None => (None, "pattern".to_string()),
    }
}

/// Backward-compatible boolean wrapper used by the tracker.
pub(crate) fn pending_confirmation_ok(
    signal: &Signal,
    candles: &[Candle],
    index: usize,
    volume_ratio: f64,
) -> bool {
    pending_confirmation(signal, candles, index, volume_ratio).is_some()
}

/// Theo dõi các tín hiệu đang mở và cập nhật TP1/TP2/SL từ nến ĐÃ ĐÓNG CỬA.
///
/// Quy tắc an toàn:
/// - Chỉ xét nến có timestamp SAU cây nến sinh tín hiệu (không look-ahead).
/// - Nếu cùng một cây nến vừa quét SL vừa chạm TP1 → tính SL (kịch bản xấu nhất).
/// - Từ nến sau TP1, chạm TP1 thì đóng runner (Target1Closed, khóa 2R), chạm TP2 thì nâng lên Target2Hit.
/// - Target1Hit là runner đang mở, chưa book R vào stats/guardrail cho tới khi đóng.
pub fn evaluate_active_signals(
    signals: &mut [Signal],
    candles: &[Candle],
    confirmation: PendingConfirmation,
) -> Vec<Signal> {
    evaluate_active_signals_with_recovery(signals, candles, confirmation).0
}

/// Return outcome updates and whether a legacy TP1 timestamp needs saving.
/// Backfilling a timestamp alone must never send another TP1 notification.
pub(crate) fn evaluate_active_signals_with_recovery(
    signals: &mut [Signal],
    candles: &[Candle],
    confirmation: PendingConfirmation,
) -> (Vec<Signal>, bool) {
    evaluate_active_signals_with_recovery_matching(signals, candles, confirmation, |_| true)
}

/// Evaluate active signals against the candles of their own price source:
/// EXNESS-sourced signals use only `exness_candles` (never the scanner's
/// fallback/other provider candles); other signals use `primary_candles` only
/// when their recorded source matches `primary_source` (or is empty legacy).
pub(crate) fn evaluate_active_signals_with_sources(
    signals: &mut [Signal],
    primary_candles: &[Candle],
    primary_source: &str,
    exness_candles: Option<&[Candle]>,
    confirmation: PendingConfirmation,
) -> (Vec<Signal>, bool) {
    let exness_source = crate::exness_feed::SOURCE_EXNESS;
    let (mut updates, recovered_tp1) = match exness_candles.filter(|c| !c.is_empty()) {
        Some(candles) => evaluate_active_signals_with_recovery_matching(
            signals,
            candles,
            confirmation,
            |signal| {
                signal
                    .data_source
                    .trim()
                    .eq_ignore_ascii_case(exness_source)
            },
        ),
        None => (Vec::new(), false),
    };
    let primary_source = primary_source.trim();
    let (mut primary_updates, recovered_primary) = evaluate_active_signals_with_recovery_matching(
        signals,
        primary_candles,
        confirmation,
        |signal| {
            let source = signal.data_source.trim();
            !source.eq_ignore_ascii_case(exness_source)
                && (source.is_empty() || source.eq_ignore_ascii_case(primary_source))
        },
    );
    updates.append(&mut primary_updates);
    (updates, recovered_tp1 || recovered_primary)
}

fn evaluate_active_signals_with_recovery_matching<F>(
    signals: &mut [Signal],
    candles: &[Candle],
    confirmation: PendingConfirmation,
    include: F,
) -> (Vec<Signal>, bool)
where
    F: Fn(&Signal) -> bool,
{
    const MAX_FILL_CANDLES: usize = 8;

    if candles.is_empty() {
        return (Vec::new(), false);
    }

    let mut updates = Vec::new();
    let mut recovered_tp1 = false;

    for signal in signals.iter_mut() {
        if !include(signal) {
            continue;
        }
        // RSI50 Swing is managed by its own worker so a runner stop after TP1
        // books TP1 (+2R) instead of turning into a full -1R stop.
        if signal.dedup_key.starts_with("RSI50SWING_") {
            continue;
        }
        if !matches!(
            signal.status,
            SignalStatus::Active | SignalStatus::Target1Hit
        ) {
            continue;
        }

        let cutoff = if signal.candle_timestamp > 0 {
            signal.candle_timestamp
        } else {
            signal.created_at.timestamp_millis()
        };

        let mut status = signal.status;
        let hits_target = |candle: &Candle, price: f64| match signal.signal_type {
            SignalType::Buy => candle.high >= price,
            SignalType::Sell => candle.low <= price,
        };
        let closed_after_outcome = |candle: &Candle| {
            signal.outcome_at.is_some_and(|at| {
                candle
                    .timestamp
                    .saturating_add(candle.timeframe.duration_millis())
                    > at.timestamp_millis()
            })
        };
        if status == SignalStatus::Target1Hit && signal.tp1_hit_candle_timestamp.is_none() {
            // Legacy state: a later TP2 candle must not be mistaken for the original TP1.
            signal.tp1_hit_candle_timestamp = candles
                .iter()
                .find(|candle| {
                    candle.timestamp > cutoff
                        && !closed_after_outcome(candle)
                        && hits_target(candle, signal.take_profit_1)
                })
                .map(|candle| candle.timestamp);
            recovered_tp1 |= signal.tp1_hit_candle_timestamp.is_some();
        }
        let mut changed = false;
        let mut filled = signal.is_entry_filled;
        let runner_stop = signal.take_profit_1;

        let mut waited = 0usize;
        for (index, candle) in candles
            .iter()
            .enumerate()
            .filter(|(_, candle)| candle.timestamp > cutoff)
        {
            if status == SignalStatus::Target1Hit {
                // If TP1 has scrolled out of the buffer, use the recorded outcome time.
                // Without either boundary we cannot safely replay the runner.
                let after_tp1 = match signal.tp1_hit_candle_timestamp {
                    Some(ts) => candle.timestamp > ts,
                    None => closed_after_outcome(candle),
                };
                if !after_tp1 {
                    continue;
                }
            }
            waited += 1;
            // Lệnh Limit/Breakout chưa khớp: chờ giá chạm entry.
            if !filled {
                let filled_now = match signal.entry_type {
                    EntryType::Market => true,
                    EntryType::Limit => match signal.signal_type {
                        SignalType::Buy => candle.low <= signal.entry_price,
                        SignalType::Sell => candle.high >= signal.entry_price,
                    },
                    EntryType::Breakout => match signal.signal_type {
                        SignalType::Buy => candle.high >= signal.entry_price,
                        SignalType::Sell => candle.low <= signal.entry_price,
                    },
                };
                let confirmed = !confirmation.enabled
                    || pending_confirmation_ok(signal, candles, index, confirmation.volume_ratio);

                if filled_now && confirmed {
                    // Pullback Limit: nếu giá xuyên entry quá 0.5R mà nến
                    // không đóng cửa từ chối, huỷ setup thay vì khớp vào đỉnh
                    // overshoot (tránh gồng âm sát SL ngay lập tức).
                    let risk = (signal.entry_price - signal.stop_loss).abs();
                    let (overshoot, rejection_close) = match (signal.entry_type, signal.signal_type)
                    {
                        (EntryType::Limit, SignalType::Sell) => (
                            candle.high - signal.entry_price,
                            candle.close < signal.entry_price,
                        ),
                        (EntryType::Limit, SignalType::Buy) => (
                            signal.entry_price - candle.low,
                            candle.close > signal.entry_price,
                        ),
                        _ => (0.0, true),
                    };
                    if overshoot > risk * 0.5 && !rejection_close {
                        status = SignalStatus::Cancelled;
                        signal.cancel_reason = Some(format!(
                            "Max overshoot: giá vượt entry {:.2} điểm > 0.5R ({:.2}) — huỷ setup, chờ vùng mới.",
                            overshoot,
                            risk * 0.5
                        ));
                        changed = true;
                        break;
                    }

                    filled = true;
                    signal.is_entry_filled = true;
                    changed = true;
                    // Bỏ qua cây nến khớp lệnh để tránh đánh giá TP/SL mơ hồ trong cùng nến.
                    continue;
                }

                // Stale pending: giá đã đi quá xa entry trước khi khớp.
                // Ví dụ SELL 3851.15, risk 10.59: giá lên 3868+ (>1.5R) thì
                // pending không còn là breakdown nữa, huỷ thay vì treo lệnh.
                let risk = (signal.entry_price - signal.stop_loss).abs();
                let adverse = match signal.signal_type {
                    SignalType::Sell => (candle.high - signal.entry_price).max(0.0),
                    SignalType::Buy => (signal.entry_price - candle.low).max(0.0),
                };
                if risk > 0.0 && adverse > risk * MAX_PENDING_DISTANCE_R {
                    status = SignalStatus::Cancelled;
                    signal.cancel_reason = Some(format!(
                        "Giá đã đi xa entry {:.2} điểm (> {:.1}R = {:.2}) trước khi khớp — huỷ pending.",
                        adverse,
                        MAX_PENDING_DISTANCE_R,
                        risk * MAX_PENDING_DISTANCE_R
                    ));
                    changed = true;
                    break;
                }

                if waited >= MAX_FILL_CANDLES {
                    if status == SignalStatus::Active {
                        status = SignalStatus::Cancelled;
                        signal.cancel_reason = Some("Hết 8 nến chờ khớp — huỷ setup.".to_string());
                        changed = true;
                    }
                    break;
                }
                continue;
            }

            let runner = status == SignalStatus::Target1Hit;
            let active_stop = if runner {
                runner_stop
            } else {
                signal.stop_loss
            };
            let hit_sl = match signal.signal_type {
                SignalType::Buy => candle.low <= active_stop,
                SignalType::Sell => candle.high >= active_stop,
            };
            // A stop takes precedence over targets touched in the same candle.
            // Record the actual fill: a gap through the stop fills at the open.
            if hit_sl {
                let fill =
                    crate::pnl::stop_fill_price(signal.signal_type, candle.open, active_stop);
                signal.exit_price = Some(fill);
                status = if runner {
                    SignalStatus::Target1Closed
                } else {
                    SignalStatus::StopLossHit
                };
                changed = true;
                break;
            }
            let first_tp1 = !runner && hits_target(candle, signal.take_profit_1);
            if first_tp1 {
                signal.tp1_hit_candle_timestamp = Some(candle.timestamp);
            }
            if hits_target(candle, signal.take_profit_2) {
                let single = crate::pnl::is_single_tp(signal);
                signal.exit_price = Some(if single {
                    signal.take_profit_1
                } else {
                    signal.take_profit_2
                });
                status = if single {
                    SignalStatus::Target1Closed
                } else {
                    SignalStatus::Target2Hit
                };
                changed = true;
                break;
            }
            if first_tp1 {
                // TP1 is detected on the closed M15 candle. If that close has
                // already fallen back through TP1, the runner stop at TP1 would
                // fill at the close instead of the full 2R target.
                let close_back = match signal.signal_type {
                    SignalType::Buy => candle.close < signal.take_profit_1,
                    SignalType::Sell => candle.close > signal.take_profit_1,
                };
                if close_back {
                    signal.exit_price = Some(candle.close);
                    status = SignalStatus::Target1Closed;
                    changed = true;
                    break;
                }
                status = SignalStatus::Target1Hit;
                changed = true;
                continue;
            }

            // Daily View invalidation: a closed M15 beyond the plan's
            // invalidation level exits early instead of waiting for the fixed
            // zone SL. SL/TP checks above win on the same candle for
            // conservatism; invalidation only runs while the signal is still
            // active (or only the runner remains after TP1).
            if matches!(status, SignalStatus::Active | SignalStatus::Target1Hit) {
                if let Some(invalidation) = signal.invalidation_price {
                    let invalidated = match signal.signal_type {
                        SignalType::Buy => candle.close < invalidation,
                        SignalType::Sell => candle.close > invalidation,
                    };
                    if invalidated {
                        if status == SignalStatus::Target1Hit {
                            status = SignalStatus::Target1Closed;
                            signal.exit_price = Some(candle.close);
                            signal.cancel_reason = Some(format!(
                                "Invalidation: M15 close {:.2} vượt {:.2} — đóng runner sau TP1.",
                                candle.close, invalidation
                            ));
                            signal.management_note = Some(format!(
                                "TP1 đã chạm 2R; runner đóng tại invalidation {:.2}.",
                                invalidation
                            ));
                        } else {
                            status = SignalStatus::Cancelled;
                            signal.exit_price = Some(candle.close);
                            signal.cancel_reason = Some(format!(
                                "Invalidation: M15 close {:.2} vượt {:.2} — thoát sớm, không chờ SL cố định.",
                                candle.close, invalidation
                            ));
                            signal.management_note = Some(
                                "Invalidation exit — bảo toàn vốn khi thesis của plan bị phá."
                                    .to_string(),
                            );
                        }
                        changed = true;
                        break;
                    }
                }
            }
        }

        if changed {
            if status == SignalStatus::Target1Hit && signal.management_note.is_none() {
                signal.management_note = Some(format!(
                    "Đã chạm TP1 2R; dời SL runner về TP1 {:.2}, runner hướng TP2 3R (R chốt theo giá khớp thực).",
                    runner_stop
                ));
            }
            if status == SignalStatus::Target1Closed
                && signal.cancel_reason.is_none()
                && signal.management_note.is_none()
            {
                if crate::pnl::is_single_tp(signal) {
                    signal.management_note = Some(format!(
                        "Đã chạm TP single tại {:.2} — đóng toàn bộ vị thế, không có runner.",
                        signal.take_profit_1
                    ));
                } else {
                    let fill = signal.exit_price.unwrap_or(runner_stop);
                    signal.management_note = Some(format!(
                        "Runner dừng tại TP1 {:.2} — khớp thực {:.2}; R ghi theo giá khớp.",
                        runner_stop, fill
                    ));
                }
            }
            signal.status = status;
            if status != SignalStatus::Active {
                signal.outcome_at = Some(Utc::now());
            }
            updates.push(signal.clone());
        }
    }

    (updates, recovered_tp1)
}

/// Tính hiệu suất từ lịch sử tín hiệu. Chỉ tính lệnh THẬT (`!is_simulated`).
/// One pass: counters + canonical closed R from `pnl::closed_r`.
pub fn compute_stats(signals: &[Signal]) -> SignalStats {
    let mut stats = SignalStats {
        total: signals.len(),
        ..SignalStats::default()
    };
    let mut gross_win = 0.0;
    let mut gross_loss = 0.0;
    let mut net = 0.0;
    let mut r_closed = 0usize;

    for signal in signals {
        if signal.is_simulated {
            stats.simulated += 1;
            continue;
        }
        stats.live += 1;
        match signal.status {
            SignalStatus::Active | SignalStatus::Target1Hit => stats.active += 1,
            SignalStatus::Target1Closed => {
                stats.tp1_hits += 1;
                stats.closed += 1;
            }
            SignalStatus::Target2Hit => {
                stats.tp2_hits += 1;
                stats.closed += 1;
            }
            SignalStatus::StopLossHit => {
                stats.sl_hits += 1;
                stats.closed += 1;
            }
            SignalStatus::Cancelled => {
                stats.cancelled += 1;
                stats.closed += 1;
            }
        }
        if let Some(r) = crate::pnl::closed_r(signal) {
            net += r;
            r_closed += 1;
            if r >= 0.0 {
                gross_win += r;
            } else {
                gross_loss += -r;
            }
        }
    }

    let wins = stats.tp1_hits + stats.tp2_hits;
    stats.win_rate = if stats.closed > 0 {
        round2((wins as f64 / stats.closed as f64) * 100.0)
    } else {
        0.0
    };
    stats.net_r = round2(net);
    stats.avg_r = if r_closed > 0 {
        round2(net / r_closed as f64)
    } else {
        0.0
    };
    stats.profit_factor = if gross_loss > 0.0 {
        round2(gross_win / gross_loss)
    } else if gross_win > 0.0 {
        999.0
    } else {
        0.0
    };

    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{EntryType, Timeframe};
    use chrono::TimeZone;

    fn signal(
        signal_type: SignalType,
        entry: f64,
        stop_loss: f64,
        tp1: f64,
        tp2: f64,
        candle_timestamp: i64,
    ) -> Signal {
        Signal {
            id: "SIG-TEST".to_string(),
            symbol: "XAU/USD".to_string(),
            signal_type,
            timeframe: Timeframe::M15,
            entry_price: entry,
            stop_loss,
            take_profit_1: tp1,
            take_profit_2: tp2,
            risk_points: (entry - stop_loss).abs(),
            reward_points_tp1: (tp1 - entry).abs(),
            reward_points_tp2: (tp2 - entry).abs(),
            risk_reward_ratio: 2.0,
            volume_surge_ratio: 1.8,
            recommended_lot_size: 0.07,
            risk_amount_usd: 100.0,
            potential_profit_tp1_usd: 200.0,
            potential_profit_tp2_usd: 300.0,
            price_action_notes: "test".to_string(),
            volume_analysis_notes: "test".to_string(),
            full_rationale: "test".to_string(),
            status: SignalStatus::Active,
            created_at: Utc
                .timestamp_millis_opt(candle_timestamp)
                .single()
                .unwrap_or_else(Utc::now),
            telegram_message_id: None,
            dedup_key: "XAU/USD_M15_1".to_string(),
            candle_timestamp,
            tp1_hit_candle_timestamp: None,
            is_simulated: false,
            ledger_key: String::new(),
            entry_reason: String::new(),
            sl_reason: String::new(),
            confluence_score: 90,
            outcome_at: None,
            invalidation_price: None,
            exit_price: None,
            entry_type: EntryType::Market,
            candle_close_price: entry,
            live_market_price: None,
            retest_limit_price: None,
            data_source: "BINANCE_PAXG".to_string(),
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

    fn candle(timestamp: i64, open: f64, high: f64, low: f64, close: f64) -> Candle {
        Candle {
            timestamp,
            open,
            high,
            low,
            close,
            volume: 1000.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }
    }

    fn candle_vol(
        timestamp: i64,
        open: f64,
        high: f64,
        low: f64,
        close: f64,
        volume: f64,
    ) -> Candle {
        let mut candle = candle(timestamp, open, high, low, close);
        candle.volume = volume;
        candle
    }

    #[test]
    fn pending_market_requires_directional_close_when_enabled() {
        let signal = signal(SignalType::Sell, 100.0, 110.0, 80.0, 70.0, 1);
        let mut candles: Vec<Candle> = (-20..0)
            .map(|timestamp| candle(timestamp, 100.0, 100.0, 100.0, 100.0))
            .collect();

        candles.push(candle_vol(2, 99.0, 101.0, 98.5, 100.5, 3000.0));
        assert_eq!(
            pending_confirmation(&signal, &candles, candles.len() - 1, 1.2),
            None
        );

        candles.pop();
        candles.push(candle_vol(2, 101.0, 101.5, 99.0, 99.5, 3000.0));
        assert_eq!(
            pending_confirmation(&signal, &candles, candles.len() - 1, 1.2),
            Some(ConfirmationType::DirectionalClose)
        );
    }

    #[test]
    fn pending_sell_breakout_requires_confirmed_close_when_enabled() {
        let mut signals = vec![signal(SignalType::Sell, 100.0, 110.0, 80.0, 70.0, 1)];
        signals[0].entry_type = EntryType::Breakout;
        signals[0].is_entry_filled = false;
        let mut candles: Vec<Candle> = (-20..0)
            .map(|timestamp| candle(timestamp, 100.0, 100.0, 100.0, 100.0))
            .collect();
        candles.push(candle_vol(2, 100.0, 101.0, 99.0, 100.5, 2000.0));

        evaluate_active_signals(
            &mut signals,
            &candles,
            PendingConfirmation {
                enabled: true,
                volume_ratio: 1.2,
            },
        );

        assert!(!signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Active);
    }

    #[test]
    fn pending_sell_breakout_fills_on_confirmed_close_when_enabled() {
        let mut signals = vec![signal(SignalType::Sell, 100.0, 110.0, 80.0, 70.0, 1)];
        signals[0].entry_type = EntryType::Breakout;
        signals[0].is_entry_filled = false;
        let mut candles: Vec<Candle> = (-20..0)
            .map(|timestamp| candle(timestamp, 100.0, 100.0, 100.0, 100.0))
            .collect();
        candles.push(candle_vol(2, 100.0, 101.0, 99.0, 99.5, 2000.0));

        evaluate_active_signals(
            &mut signals,
            &candles,
            PendingConfirmation {
                enabled: true,
                volume_ratio: 1.2,
            },
        );

        assert!(signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Active);
    }

    #[test]
    fn pending_sell_breakout_requires_volume_when_enabled() {
        let mut signals = vec![signal(SignalType::Sell, 100.0, 110.0, 80.0, 70.0, 1)];
        signals[0].entry_type = EntryType::Breakout;
        signals[0].is_entry_filled = false;
        let mut candles: Vec<Candle> = (-20..0)
            .map(|timestamp| candle(timestamp, 100.0, 100.0, 100.0, 100.0))
            .collect();
        candles.push(candle_vol(2, 100.0, 101.0, 99.0, 99.5, 500.0));

        evaluate_active_signals(
            &mut signals,
            &candles,
            PendingConfirmation {
                enabled: true,
                volume_ratio: 1.2,
            },
        );

        assert!(!signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Active);
    }

    #[test]
    fn repeated_ticks_only_apply_runner_levels_after_tp1_for_both_sides() {
        for (trade, first, tp1, tp2, stop) in [
            (
                signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1),
                candle(2, 100.0, 104.0, 99.0, 101.0),
                candle(3, 101.0, 111.0, 100.0, 110.5),
                candle(4, 110.5, 115.0, 110.5, 114.0),
                candle(4, 109.0, 110.0, 101.0, 102.0),
            ),
            (
                signal(SignalType::Sell, 100.0, 105.0, 90.0, 85.0, 1),
                candle(2, 100.0, 101.0, 96.0, 99.0),
                candle(3, 99.0, 100.0, 89.5, 89.8),
                candle(4, 89.0, 89.8, 85.0, 86.0),
                candle(4, 91.0, 99.0, 90.0, 98.0),
            ),
        ] {
            let mut signals = [trade];
            let mut bars = vec![first, tp1];
            let confirmation = PendingConfirmation::default();
            let updates = evaluate_active_signals(&mut signals, &bars, confirmation);
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].status, SignalStatus::Target1Hit);
            assert_eq!(updates[0].tp1_hit_candle_timestamp, Some(3));

            assert!(evaluate_active_signals(&mut signals, &bars, confirmation).is_empty());
            assert_eq!(signals[0].status, SignalStatus::Target1Hit);
            assert_eq!(signals[0].outcome_at, updates[0].outcome_at);
            let live_stats = compute_stats(std::slice::from_ref(&signals[0]));
            assert_eq!(
                (live_stats.active, live_stats.closed, live_stats.tp1_hits),
                (1, 0, 0)
            );
            assert_eq!(live_stats.net_r, 0.0);

            for (next, expected) in [
                (tp2, SignalStatus::Target2Hit),
                (stop, SignalStatus::Target1Closed),
            ] {
                let mut runner = signals.clone();
                bars.push(next);
                let updates = evaluate_active_signals(&mut runner, &bars, confirmation);
                assert_eq!(updates.len(), 1);
                assert_eq!(updates[0].status, expected);
                assert_eq!(runner[0].status, expected);
                bars.pop();
            }
        }
    }

    #[test]
    fn active_invalidation_waits_for_a_later_candle() {
        let mut signals = [signal(SignalType::Buy, 100.0, 95.0, 130.0, 140.0, 1)];
        signals[0].invalidation_price = Some(104.0);
        let bars = [
            candle(2, 104.2, 105.0, 103.8, 104.8),
            candle(3, 104.8, 105.0, 102.0, 103.5),
        ];
        let confirmation = PendingConfirmation::default();
        evaluate_active_signals(&mut signals, &bars[..1], confirmation);
        assert_eq!(signals[0].status, SignalStatus::Active);
        assert!(evaluate_active_signals(&mut signals, &bars[..1], confirmation).is_empty());
        evaluate_active_signals(&mut signals, &bars, confirmation);
        assert_eq!(signals[0].status, SignalStatus::Cancelled);
        assert_eq!(signals[0].exit_price, Some(103.5));
        assert!(signals[0]
            .cancel_reason
            .as_deref()
            .unwrap()
            .contains("Invalidation"));
    }

    #[test]
    fn runner_stop_moves_to_tp1_and_waits_until_touch() {
        for (trade, tp1_bar, hold_bar, stop_bar) in [
            (
                signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1),
                candle(2, 100.0, 111.0, 99.0, 110.5),
                candle(3, 110.5, 112.0, 110.2, 111.0),
                candle(4, 111.0, 111.0, 109.8, 110.2),
            ),
            (
                signal(SignalType::Sell, 100.0, 105.0, 90.0, 85.0, 1),
                candle(2, 100.0, 101.0, 89.0, 89.5),
                candle(3, 89.5, 89.8, 88.5, 89.0),
                candle(4, 89.0, 90.2, 88.8, 90.1),
            ),
        ] {
            let mut signals = [trade];
            let mut bars = vec![tp1_bar];
            let confirmation = PendingConfirmation::default();
            let updates = evaluate_active_signals(&mut signals, &bars, confirmation);
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].status, SignalStatus::Target1Hit);

            bars.push(hold_bar);
            assert!(evaluate_active_signals(&mut signals, &bars, confirmation).is_empty());
            assert_eq!(signals[0].status, SignalStatus::Target1Hit);

            bars.push(stop_bar);
            let updates = evaluate_active_signals(&mut signals, &bars, confirmation);
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].status, SignalStatus::Target1Closed);
            assert!(updates[0]
                .management_note
                .as_deref()
                .unwrap_or("")
                .contains("TP1"));
        }
    }

    #[test]
    fn legacy_runner_recovers_tp1_without_replaying_or_notifying() {
        let mut trade = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1);
        trade.status = SignalStatus::Target1Hit;
        trade.outcome_at = Some(Utc::now());
        let mut json = serde_json::to_value(trade).unwrap();
        json.as_object_mut()
            .unwrap()
            .remove("tp1_hit_candle_timestamp");
        let mut signals: [Signal; 1] = [serde_json::from_value(json).unwrap()];
        let bars = [
            candle(1, 100.0, 112.0, 99.0, 102.0),
            candle(2, 102.0, 104.0, 99.0, 101.0),
            candle(3, 101.0, 110.0, 100.0, 109.0),
            candle(4, 110.5, 116.0, 110.5, 115.0),
        ];
        let confirmation = PendingConfirmation::default();
        let (updates, recovered) =
            evaluate_active_signals_with_recovery(&mut signals, &bars[..3], confirmation);
        assert!(updates.is_empty());
        assert!(recovered);
        assert_eq!(signals[0].status, SignalStatus::Target1Hit);
        assert_eq!(signals[0].tp1_hit_candle_timestamp, Some(3));
        let saved = serde_json::to_string(&signals).unwrap();
        let mut restored: [Signal; 1] = serde_json::from_str(&saved).unwrap();
        let (updates, recovered) =
            evaluate_active_signals_with_recovery(&mut restored, &bars[..3], confirmation);
        assert!(updates.is_empty());
        assert!(!recovered);
        evaluate_active_signals(&mut restored, &bars, confirmation);
        assert_eq!(restored[0].status, SignalStatus::Target2Hit);
    }

    #[test]
    fn legacy_runner_without_tp1_in_buffer_uses_candle_close_time() {
        let step = Timeframe::M15.duration_millis();
        let mut signals = [signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, step)];
        signals[0].status = SignalStatus::Target1Hit;
        let bars = [
            candle(2 * step, 100.0, 105.0, 99.0, 104.0),
            candle(3 * step, 110.5, 115.0, 110.5, 114.0),
        ];
        let confirmation = PendingConfirmation::default();
        assert!(evaluate_active_signals(&mut signals, &bars[..1], confirmation).is_empty());
        signals[0].outcome_at = Utc.timestamp_millis_opt(3 * step).single();
        assert!(evaluate_active_signals(&mut signals, &bars[..1], confirmation).is_empty());
        evaluate_active_signals(&mut signals, &bars, confirmation);
        assert_eq!(signals[0].status, SignalStatus::Target2Hit);
    }

    #[test]
    fn single_tp_target_hit_closes_as_target1_closed() {
        let mut signals = vec![signal(SignalType::Buy, 100.0, 95.0, 110.0, 110.0, 1)];
        let candles = vec![candle(2, 100.0, 111.0, 99.0, 110.5)];
        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());
        assert_eq!(signals[0].status, SignalStatus::Target1Closed);
        let note = signals[0].management_note.as_deref().unwrap_or("");
        assert!(note.contains("single"));
        let stats = compute_stats(&signals);
        assert_eq!((stats.tp1_hits, stats.tp2_hits, stats.closed), (1, 0, 1));
        assert_eq!(stats.net_r, 2.0);
    }

    #[test]
    fn single_tp_same_candle_sl_and_target_is_stop_loss() {
        let mut signals = vec![signal(SignalType::Buy, 100.0, 95.0, 110.0, 110.0, 1)];
        let candles = vec![candle(2, 100.0, 111.0, 94.0, 100.0)];
        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());
        assert_eq!(signals[0].status, SignalStatus::StopLossHit);
    }

    #[test]
    fn legacy_single_tp_target2hit_remains_readable() {
        let mut legacy = signal(SignalType::Buy, 100.0, 95.0, 110.0, 110.0, 1);
        legacy.status = SignalStatus::Target2Hit;
        let stats = compute_stats(&[legacy]);
        assert_eq!((stats.tp2_hits, stats.closed), (1, 1));
        assert_eq!(stats.net_r, 2.0);
    }

    #[test]
    fn direct_tp2_records_tp1_without_a_separate_runner_update() {
        let mut signals = [signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1)];
        let bars = [candle(2, 100.0, 115.0, 99.0, 114.0)];
        let updates = evaluate_active_signals(&mut signals, &bars, PendingConfirmation::default());
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].status, SignalStatus::Target2Hit);
        assert_eq!(updates[0].tp1_hit_candle_timestamp, Some(2));
    }

    #[test]
    fn buy_signal_hits_tp1_then_tp2() {
        let mut signals = vec![signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1)];
        let candles = vec![
            candle(2, 100.0, 111.0, 99.0, 110.5),
            candle(3, 110.5, 116.0, 110.5, 115.5),
        ];

        let updates =
            evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert_eq!(updates.len(), 1);
        assert_eq!(signals[0].status, SignalStatus::Target2Hit);
        assert!(signals[0].outcome_at.is_some());
    }

    #[test]
    fn buy_tp1_then_runner_stop_at_tp1_closes_as_target1_closed() {
        let mut signals = vec![signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1)];
        let candles = vec![
            candle(2, 100.0, 111.0, 99.0, 110.5),
            candle(3, 110.5, 111.0, 104.0, 105.0),
        ];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert_eq!(signals[0].status, SignalStatus::Target1Closed);
        assert!(signals[0].outcome_at.is_some());
        assert_eq!(signals[0].exit_price, Some(110.0));
        let note = signals[0].management_note.as_deref().unwrap_or("");
        assert!(note.contains("TP1"));
        assert!(!note.contains("BE+1"));
    }

    #[test]
    fn tp1_close_back_books_actual_close_fill_for_both_sides() {
        for (trade, tp1_bar) in [
            (
                signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1),
                candle(2, 100.0, 111.0, 99.0, 108.0),
            ),
            (
                signal(SignalType::Sell, 100.0, 105.0, 90.0, 85.0, 1),
                candle(2, 100.0, 101.0, 89.0, 92.0),
            ),
        ] {
            let mut signals = [trade];
            let expected_exit = tp1_bar.close;
            evaluate_active_signals(&mut signals, &[tp1_bar], PendingConfirmation::default());
            assert_eq!(signals[0].status, SignalStatus::Target1Closed);
            assert_eq!(signals[0].exit_price, Some(expected_exit));
            let stats = compute_stats(&signals);
            assert_eq!(stats.closed, 1);
            assert!((stats.net_r - 1.6).abs() < 1e-9, "net_r={}", stats.net_r);
        }
    }

    #[test]
    fn runner_gap_through_tp1_stop_fills_at_open_for_both_sides() {
        for (trade, bars) in [
            (
                signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1),
                vec![
                    candle(2, 100.0, 111.0, 99.0, 110.5),
                    candle(3, 108.5, 109.0, 107.0, 108.0),
                ],
            ),
            (
                signal(SignalType::Sell, 100.0, 105.0, 90.0, 85.0, 1),
                vec![
                    candle(2, 100.0, 101.0, 89.0, 89.5),
                    candle(3, 91.5, 93.0, 91.0, 92.0),
                ],
            ),
        ] {
            let mut signals = [trade];
            let expected_exit = bars[1].open;
            evaluate_active_signals(&mut signals, &bars, PendingConfirmation::default());
            assert_eq!(signals[0].status, SignalStatus::Target1Closed);
            assert_eq!(signals[0].exit_price, Some(expected_exit));
            let stats = compute_stats(&signals);
            assert!((stats.net_r - 1.7).abs() < 1e-9, "net_r={}", stats.net_r);
        }
    }

    #[test]
    fn initial_stop_gap_books_actual_open_fill_for_both_sides() {
        for (trade, gap_bar, expected_r) in [
            (
                signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1),
                candle(2, 93.0, 94.0, 92.0, 93.5),
                -1.4,
            ),
            (
                signal(SignalType::Sell, 100.0, 105.0, 90.0, 85.0, 1),
                candle(2, 107.0, 108.0, 106.0, 107.5),
                -1.4,
            ),
        ] {
            let mut signals = [trade];
            let expected_exit = gap_bar.open;
            evaluate_active_signals(&mut signals, &[gap_bar], PendingConfirmation::default());
            assert_eq!(signals[0].status, SignalStatus::StopLossHit);
            assert_eq!(signals[0].exit_price, Some(expected_exit));
            let stats = compute_stats(&signals);
            assert!(
                (stats.net_r - expected_r).abs() < 1e-9,
                "net_r={}",
                stats.net_r
            );
        }
    }

    #[test]
    fn buy_signal_hits_sl() {
        let mut signals = vec![signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1)];
        let candles = vec![candle(2, 100.0, 101.0, 94.0, 95.5)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert_eq!(signals[0].status, SignalStatus::StopLossHit);
    }

    #[test]
    fn same_candle_hitting_sl_and_tp1_is_conservative_sl() {
        let mut signals = vec![signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1)];
        let candles = vec![candle(2, 100.0, 111.0, 94.0, 100.0)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert_eq!(signals[0].status, SignalStatus::StopLossHit);
    }

    #[test]
    fn sell_signal_hits_tp1() {
        let mut signals = vec![signal(SignalType::Sell, 100.0, 105.0, 90.0, 85.0, 1)];
        let candles = vec![candle(2, 100.0, 101.0, 89.0, 89.5)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert_eq!(signals[0].status, SignalStatus::Target1Hit);
    }

    #[test]
    fn does_not_use_candles_before_or_at_signal_candle() {
        let mut signals = vec![signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 10)];
        let candles = vec![candle(10, 100.0, 111.0, 94.0, 100.0)];

        let updates =
            evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert_eq!(updates.len(), 0);
        assert_eq!(signals[0].status, SignalStatus::Active);
    }

    #[test]
    fn limit_buy_waits_for_fill_before_tp1() {
        let mut signals = vec![signal(SignalType::Buy, 99.0, 95.0, 109.0, 114.0, 1)];
        signals[0].entry_type = EntryType::Limit;
        signals[0].is_entry_filled = false;

        let candles = vec![
            candle(2, 100.0, 101.0, 100.0, 101.0), // chưa chạm entry 99
            candle(3, 100.0, 102.0, 98.0, 101.0),  // khớp limit tại 99
            candle(4, 101.0, 110.0, 100.0, 109.0), // TP1
        ];

        let updates =
            evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert!(signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Target1Hit);
        assert_eq!(updates.len(), 1); // one final status update (fill + TP1 in same pass)
    }

    #[test]
    fn limit_sell_cancels_on_max_overshoot_without_rejection_close() {
        let mut signals = vec![signal(SignalType::Sell, 100.0, 110.0, 80.0, 70.0, 1)];
        signals[0].entry_type = EntryType::Limit;
        signals[0].is_entry_filled = false;

        // High 106 = overshoot 6 > 0.5R (5); close 105 is not a rejection close.
        let candles = vec![candle(2, 100.0, 106.0, 99.0, 105.0)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert!(!signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Cancelled);
        assert!(signals[0]
            .cancel_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("Max overshoot")));
    }

    #[test]
    fn limit_sell_fills_when_candle_closes_back_below_entry() {
        let mut signals = vec![signal(SignalType::Sell, 100.0, 110.0, 80.0, 70.0, 1)];
        signals[0].entry_type = EntryType::Limit;
        signals[0].is_entry_filled = false;

        // High 106 overshoots, but close 99 rejects back below entry -> fill.
        let candles = vec![candle(2, 100.0, 106.0, 99.0, 99.0)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert!(signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Active);
    }

    #[test]
    fn limit_buy_cancels_on_max_overshoot_without_rejection_close() {
        let mut signals = vec![signal(SignalType::Buy, 100.0, 90.0, 120.0, 130.0, 1)];
        signals[0].entry_type = EntryType::Limit;
        signals[0].is_entry_filled = false;

        // Low 94 = overshoot 6 > 0.5R (5); close 95 is not a rejection close.
        let candles = vec![candle(2, 100.0, 101.0, 94.0, 95.0)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert!(!signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Cancelled);
        assert!(signals[0]
            .cancel_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("Max overshoot")));
    }

    #[test]
    fn limit_buy_cancels_after_eight_unfilled_candles() {
        let mut signals = vec![signal(SignalType::Buy, 99.0, 95.0, 109.0, 114.0, 1)];
        signals[0].entry_type = EntryType::Limit;
        signals[0].is_entry_filled = false;

        let candles: Vec<Candle> = (2..=10)
            .map(|timestamp| candle(timestamp, 100.0, 101.0, 100.0, 100.5))
            .collect();

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert!(!signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Cancelled);
    }

    #[test]
    fn pending_sell_cancels_when_price_moves_more_than_1_5r_away() {
        let mut signals = vec![signal(SignalType::Sell, 100.0, 110.0, 80.0, 70.0, 1)];
        signals[0].entry_type = EntryType::Breakout;
        signals[0].is_entry_filled = false;

        // risk 10; 1.5R = 15. High 116 = adverse 16; low 100.5 > entry -> no fill.
        let candles = vec![candle(2, 101.0, 116.0, 100.5, 115.0)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert!(!signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Cancelled);
        assert!(signals[0]
            .cancel_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("đi xa entry")));
    }

    #[test]
    fn pending_sell_stays_active_when_price_is_within_1_5r() {
        let mut signals = vec![signal(SignalType::Sell, 100.0, 110.0, 80.0, 70.0, 1)];
        signals[0].entry_type = EntryType::Breakout;
        signals[0].is_entry_filled = false;

        // risk 10; 1.5R = 15. High 114 = adverse 14; low 100.5 > entry -> no fill.
        let candles = vec![candle(2, 101.0, 114.0, 100.5, 113.0)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert!(!signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Active);
    }

    #[test]
    fn pending_sell_fill_takes_precedence_over_stale_cancel() {
        let mut signals = vec![signal(SignalType::Sell, 100.0, 110.0, 80.0, 70.0, 1)];
        signals[0].entry_type = EntryType::Breakout;
        signals[0].is_entry_filled = false;

        // Low 99.5 <= entry -> fill; the high is far away but fill happens first.
        let candles = vec![candle(2, 100.0, 116.0, 99.5, 105.0)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert!(signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Active);
    }

    #[test]
    fn pending_buy_cancels_when_price_moves_more_than_1_5r_away() {
        let mut signals = vec![signal(SignalType::Buy, 100.0, 90.0, 120.0, 130.0, 1)];
        signals[0].entry_type = EntryType::Breakout;
        signals[0].is_entry_filled = false;

        // risk 10; 1.5R = 15. Low 84 = adverse 16; high 99.5 < entry -> no fill.
        let candles = vec![candle(2, 99.0, 99.5, 84.0, 85.0)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert!(!signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Cancelled);
        assert!(signals[0]
            .cancel_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("đi xa entry")));
    }

    #[test]
    fn breakout_buy_fills_on_high_break() {
        let mut signals = vec![signal(SignalType::Buy, 101.0, 95.0, 111.0, 116.0, 1)];
        signals[0].entry_type = EntryType::Breakout;
        signals[0].is_entry_filled = false;

        let candles = vec![
            candle(2, 100.0, 100.5, 99.5, 100.0),  // chưa break 101
            candle(3, 100.0, 102.0, 99.8, 101.5),  // break 101
            candle(4, 101.5, 112.0, 101.0, 111.5), // TP1
        ];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert!(signals[0].is_entry_filled);
        assert_eq!(signals[0].status, SignalStatus::Target1Hit);
    }

    #[test]
    fn open_tp1_runner_is_not_closed_or_booked() {
        let mut runner = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1);
        runner.status = SignalStatus::Target1Hit;

        let stats = compute_stats(&[runner]);

        assert_eq!(stats.active, 1);
        assert_eq!(stats.closed, 0);
        assert_eq!(stats.tp1_hits, 0);
        assert_eq!(stats.net_r, 0.0);
        assert_eq!(stats.avg_r, 0.0);
        assert_eq!(stats.profit_factor, 0.0);
    }

    #[test]
    fn stats_ignore_simulated_and_compute_r() {
        let mut tp1 = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 1);
        tp1.status = SignalStatus::Target1Closed;

        let mut sl = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 2);
        sl.status = SignalStatus::StopLossHit;

        let mut sim = signal(SignalType::Buy, 100.0, 95.0, 110.0, 115.0, 3);
        sim.status = SignalStatus::Target2Hit;
        sim.is_simulated = true;

        let stats = compute_stats(&[tp1, sl, sim]);

        assert_eq!(stats.total, 3);
        assert_eq!(stats.live, 2);
        assert_eq!(stats.simulated, 1);
        assert_eq!(stats.closed, 2);
        assert_eq!(stats.win_rate, 50.0);
        assert_eq!(stats.avg_r, 0.5);
        assert_eq!(stats.net_r, 1.0);
        assert_eq!(stats.profit_factor, 2.0);
    }

    #[test]
    fn daily_invalidation_cancels_before_fixed_sl() {
        let mut signals = vec![signal(SignalType::Buy, 100.0, 80.0, 120.0, 140.0, 1)];
        signals[0].invalidation_price = Some(95.0);

        // Close 94 breaks invalidation 95, but low 90 is still above SL 80.
        let candles = vec![candle(2, 100.0, 101.0, 90.0, 94.0)];

        let updates =
            evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert_eq!(signals[0].status, SignalStatus::Cancelled);
        assert_eq!(signals[0].exit_price, Some(94.0));
        assert!(signals[0]
            .cancel_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("Invalidation:")));
        assert_eq!(updates.len(), 1);
    }

    #[test]
    fn daily_invalidation_keeps_signal_active_when_close_stays_valid() {
        let mut signals = vec![signal(SignalType::Sell, 100.0, 120.0, 80.0, 60.0, 1)];
        signals[0].invalidation_price = Some(105.0);

        let candles = vec![candle(2, 100.0, 104.0, 99.0, 103.0)];

        evaluate_active_signals(&mut signals, &candles, PendingConfirmation::default());

        assert_eq!(signals[0].status, SignalStatus::Active);
        assert_eq!(signals[0].exit_price, None);
    }

    #[test]
    fn invalidation_exit_contributes_negative_r_to_stats() {
        let mut signal = signal(SignalType::Buy, 100.0, 80.0, 120.0, 140.0, 1);
        signal.status = SignalStatus::Cancelled;
        signal.exit_price = Some(94.0);

        let stats = compute_stats(&[signal]);

        assert_eq!(stats.closed, 1);
        assert_eq!(stats.net_r, -0.3);
        assert_eq!(stats.avg_r, -0.3);
    }

    #[test]
    fn price_source_tracker_never_uses_primary_fallback_candles_for_exness_signal() {
        let mut exness = signal(SignalType::Buy, 100.0, 90.0, 110.0, 120.0, 1);
        exness.data_source = crate::exness_feed::SOURCE_EXNESS.to_string();
        let mut primary = signal(SignalType::Buy, 100.0, 90.0, 110.0, 120.0, 1);
        primary.data_source = "BINANCE_PAXG".to_string();

        // Primary candles would hit SL; Exness candles stay safe.
        let primary_candles = vec![candle(2, 100.0, 105.0, 80.0, 99.0)];
        let exness_candles = vec![candle(2, 100.0, 105.0, 95.0, 101.0)];
        let mut signals = vec![exness, primary];
        let (updates, _) = evaluate_active_signals_with_sources(
            &mut signals,
            &primary_candles,
            "BINANCE_PAXG",
            Some(&exness_candles),
            PendingConfirmation::default(),
        );
        assert_eq!(
            signals[0].status,
            SignalStatus::Active,
            "EXNESS signal must not be stopped by fallback-primary candles"
        );
        assert_eq!(
            signals[1].status,
            SignalStatus::StopLossHit,
            "non-EXNESS signal still uses its matching primary candles"
        );
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].id, signals[1].id);
    }

    #[test]
    fn exness_signal_stays_untouched_when_exness_candles_unavailable() {
        let mut exness = signal(SignalType::Buy, 100.0, 90.0, 110.0, 120.0, 1);
        exness.data_source = crate::exness_feed::SOURCE_EXNESS.to_string();
        let primary_candles = vec![candle(2, 100.0, 105.0, 80.0, 99.0)];
        let mut signals = vec![exness];
        let (updates, recovered) = evaluate_active_signals_with_sources(
            &mut signals,
            &primary_candles,
            "TWELVEDATA",
            None,
            PendingConfirmation::default(),
        );
        assert_eq!(signals[0].status, SignalStatus::Active);
        assert!(updates.is_empty());
        assert!(!recovered);
    }

    #[test]
    fn exness_signal_updates_from_exness_candles_and_legacy_uses_primary() {
        let mut exness = signal(SignalType::Buy, 100.0, 90.0, 110.0, 120.0, 1);
        exness.data_source = crate::exness_feed::SOURCE_EXNESS.to_string();
        let mut legacy = signal(SignalType::Buy, 100.0, 90.0, 110.0, 120.0, 1);
        legacy.data_source = String::new();
        let primary_candles = vec![candle(2, 100.0, 105.0, 80.0, 99.0)];
        let exness_candles = vec![candle(2, 100.0, 121.0, 99.0, 120.0)];
        let mut signals = vec![exness, legacy];
        let (updates, _) = evaluate_active_signals_with_sources(
            &mut signals,
            &primary_candles,
            "TWELVEDATA",
            Some(&exness_candles),
            PendingConfirmation::default(),
        );
        assert_eq!(signals[0].status, SignalStatus::Target2Hit);
        assert_eq!(signals[1].status, SignalStatus::StopLossHit);
        assert_eq!(updates.len(), 2);
    }
}
