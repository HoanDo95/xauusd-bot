//! Shared numeric helpers for live trading modules.

pub(crate) fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round2_matches_cent_rounding() {
        assert_eq!(round2(2.004), 2.0);
        assert_eq!(round2(2.006), 2.01);
        assert_eq!(round2(-1.234), -1.23);
        assert_eq!(round2(-1.236), -1.24);
        assert_eq!(round2(0.0), 0.0);
    }
}
