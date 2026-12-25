//! Unified view-only reference profile for plans/signals.
//!
//! The bot is a market-view/alert tool. Zone plans now use the same unified
//! geometry as the live Daily View signal: fixed 15-point stop, TP1 30 points
//! (2R), TP2 45 points (3R). It never sizes a position or checks the account
//! risk budget.

/// Fixed stop-loss distance in gold price points.
pub const SL_POINTS: f64 = 15.0;
/// First-target distance in gold price points (2R).
pub const TP1_POINTS: f64 = 30.0;
/// Runner-target distance in gold price points (3R).
pub const TP2_MIN_POINTS: f64 = 45.0;
/// Kept for backward-compatible callers; unified TP2 is fixed at 45 points.
pub const TP2_MAX_POINTS: f64 = 45.0;

/// Return `(stop_loss, take_profit_1, take_profit_2, tp2_points)`.
///
/// Unified geometry is fixed SL 15 / TP1 2R (30) / TP2 3R (45); the legacy
/// `scenario_tp2` argument is accepted for API compatibility and ignored.
pub fn levels(entry: f64, side: &str, _scenario_tp2: Option<f64>) -> (f64, f64, f64, f64) {
    let is_buy = side.trim().eq_ignore_ascii_case("BUY");
    let tp2_points = TP2_MIN_POINTS;
    if is_buy {
        (
            entry - SL_POINTS,
            entry + TP1_POINTS,
            entry + tp2_points,
            tp2_points,
        )
    } else {
        (
            entry + SL_POINTS,
            entry - TP1_POINTS,
            entry - tp2_points,
            tp2_points,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buy_levels_use_unified_sl15_tp2r3r() {
        assert_eq!(
            levels(100.0, "BUY", Some(130.0)),
            (85.0, 130.0, 145.0, 45.0)
        );
        assert_eq!(
            levels(100.0, "BUY", Some(200.0)),
            (85.0, 130.0, 145.0, 45.0)
        );
        assert_eq!(levels(100.0, "BUY", None), (85.0, 130.0, 145.0, 45.0));
    }

    #[test]
    fn sell_levels_mirror_buy_levels() {
        assert_eq!(levels(100.0, "SELL", Some(70.0)), (115.0, 70.0, 55.0, 45.0));
        assert_eq!(levels(100.0, "SELL", Some(0.0)), (115.0, 70.0, 55.0, 45.0));
        assert_eq!(levels(100.0, "SELL", Some(90.0)), (115.0, 70.0, 55.0, 45.0));
    }
}
