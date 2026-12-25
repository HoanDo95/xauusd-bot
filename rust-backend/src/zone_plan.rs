//! Zone-advisory reference profile.
//!
//! Plan messages and cards show the same geometry as the live Daily View
//! signal, so a plan never disagrees with the signal it triggers: a fixed
//! stop, TP1 at 2R (the stop then moves to TP1) and TP2 at 3R. It never sizes
//! a position or checks the account risk budget. The dashboard labels mirror
//! these distances in `src/lib/zonePlan.ts`.

use crate::daily_signal::{DAILY_SIGNAL_SL_POINTS, DAILY_SIGNAL_TP1_R, DAILY_SIGNAL_TP2_R};

/// Fixed stop-loss distance in gold price points.
pub const SL_POINTS: f64 = DAILY_SIGNAL_SL_POINTS;
/// First-target distance in gold price points.
pub const TP1_POINTS: f64 = SL_POINTS * DAILY_SIGNAL_TP1_R;
/// Final-target distance in gold price points.
pub const TP2_POINTS: f64 = SL_POINTS * DAILY_SIGNAL_TP2_R;
/// Reward of the final target in R.
pub const TP2_R: f64 = DAILY_SIGNAL_TP2_R;

/// Return `(stop_loss, take_profit_1, take_profit_2)`.
pub fn levels(entry: f64, side: &str) -> (f64, f64, f64) {
    let dir = if side.trim().eq_ignore_ascii_case("BUY") {
        1.0
    } else {
        -1.0
    };
    (
        entry - dir * SL_POINTS,
        entry + dir * TP1_POINTS,
        entry + dir * TP2_POINTS,
    )
}

/// The levels and stop rule exactly as every plan message prints them.
pub fn describe(entry: f64, side: &str) -> String {
    let (stop_loss, take_profit_1, take_profit_2) = levels(entry, side);
    format!(
        "SL {SL_POINTS:.0} giá → {stop_loss:.2} · TP1 {TP1_POINTS:.0} giá → {take_profit_1:.2} ({DAILY_SIGNAL_TP1_R:.0}R, dời SL về TP1) · TP2 {TP2_POINTS:.0} giá → {take_profit_2:.2} ({TP2_R:.0}R)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_match_the_daily_view_signal() {
        assert_eq!(levels(100.0, "BUY"), (85.0, 130.0, 145.0));
        assert_eq!(levels(100.0, "SELL"), (115.0, 70.0, 55.0));
    }

    #[test]
    fn description_states_points_levels_and_the_stop_rule() {
        assert_eq!(
            describe(3610.74, "SELL"),
            "SL 15 giá → 3625.74 · TP1 30 giá → 3580.74 (2R, dời SL về TP1) · TP2 45 giá → 3565.74 (3R)"
        );
    }
}
