//! Frozen view-only profile guard.
//!
//! Config drift (for example `timeframe=H1` or confirmation disabled) must be
//! visible immediately instead of silently changing live behavior. The guard
//! exposes errors/warnings through `/api/health` and logs them on startup and
//! on every config update. It never mutates the config.

use crate::models::{BotConfig, Timeframe};
use serde::Serialize;

pub const EXPECTED_ACCOUNT_BALANCE: f64 = 10_000.0;
pub const EXPECTED_RISK_PERCENTAGE: f64 = 1.0;
pub const EXPECTED_MAX_DAILY_RISK_PERCENT: f64 = 3.0;
pub const EXPECTED_MAX_DAILY_LOSS_R: f64 = 2.0;
pub const EXPECTED_AI_MIN_CONFIDENCE: f64 = 0.75;
pub const EXPECTED_MAX_SIGNALS_PER_DAY: usize = 3;
pub const EXPECTED_MAX_CONCURRENT_SIGNALS: usize = 2;
pub const EXPECTED_SAME_DIRECTION_COOLDOWN_MINUTES: i64 = 60;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConfigWarning {
    pub code: &'static str,
    /// `error` means the live strategy contract is broken; `warning` means the
    /// frozen forward-test profile changed but the engine can still run.
    pub severity: &'static str,
    pub message: String,
}

impl ConfigWarning {
    fn error(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: "error",
            message: message.into(),
        }
    }

    fn warning(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: "warning",
            message: message.into(),
        }
    }
}

fn changed(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() > 1e-9
}

/// Only timeframe drift blocks a config update. Other findings remain advisory.
pub fn validate_timeframe(timeframe: Timeframe) -> Result<(), ConfigWarning> {
    if timeframe != Timeframe::M15 {
        return Err(ConfigWarning::error(
            "timeframe_not_m15",
            format!("timeframe={timeframe} is invalid for live entry. Use M15."),
        ));
    }
    Ok(())
}

/// Evaluate the frozen profile. Errors are hard contract violations; warnings
/// are intentional-change reminders.
pub fn evaluate(config: &BotConfig) -> Vec<ConfigWarning> {
    let mut warnings = Vec::new();

    if let Err(issue) = validate_timeframe(config.timeframe) {
        warnings.push(issue);
    }
    if !config.trigger_confirmation_enabled {
        warnings.push(ConfigWarning::error(
            "confirmation_disabled",
            "trigger_confirmation_enabled=false; the frozen live profile requires confirmation.",
        ));
    }
    if !config.risk_guardrails_enabled {
        warnings.push(ConfigWarning::error(
            "risk_guardrails_disabled",
            "risk_guardrails_enabled=false; portfolio risk limits are not enforced.",
        ));
    }

    if !config.session_filter_enabled {
        warnings.push(ConfigWarning::warning(
            "session_filter_disabled",
            "session_filter_enabled=false; live split session (08:00-05:00 VN) is disabled.",
        ));
    }
    if !config.action_trigger_alert_enabled {
        warnings.push(ConfigWarning::warning(
            "setup_alerts_disabled",
            "action_trigger_alert_enabled=false; realtime PRE_ALERT/TRIGGERED/INVALIDATED stopped.",
        ));
    }
    if changed(
        config.ai_signal_review_min_confidence,
        EXPECTED_AI_MIN_CONFIDENCE,
    ) {
        warnings.push(ConfigWarning::warning(
            "ai_threshold_changed",
            format!(
                "ai_signal_review_min_confidence={:.2}; frozen profile is {:.2}.",
                config.ai_signal_review_min_confidence, EXPECTED_AI_MIN_CONFIDENCE
            ),
        ));
    }
    if changed(config.account_balance, EXPECTED_ACCOUNT_BALANCE) {
        warnings.push(ConfigWarning::warning(
            "account_balance_changed",
            format!(
                "account_balance={:.2}; frozen profile is {:.2}.",
                config.account_balance, EXPECTED_ACCOUNT_BALANCE
            ),
        ));
    }
    if changed(config.risk_percentage, EXPECTED_RISK_PERCENTAGE) {
        warnings.push(ConfigWarning::warning(
            "risk_percentage_changed",
            format!(
                "risk_percentage={:.2}; frozen profile is {:.2}.",
                config.risk_percentage, EXPECTED_RISK_PERCENTAGE
            ),
        ));
    }
    if changed(
        config.max_daily_risk_percent,
        EXPECTED_MAX_DAILY_RISK_PERCENT,
    ) {
        warnings.push(ConfigWarning::warning(
            "daily_risk_changed",
            format!(
                "max_daily_risk_percent={:.2}; frozen profile is {:.2}.",
                config.max_daily_risk_percent, EXPECTED_MAX_DAILY_RISK_PERCENT
            ),
        ));
    }
    if changed(config.max_daily_loss_r, EXPECTED_MAX_DAILY_LOSS_R) {
        warnings.push(ConfigWarning::warning(
            "daily_loss_changed",
            format!(
                "max_daily_loss_r={:.2}; frozen profile is {:.2}.",
                config.max_daily_loss_r, EXPECTED_MAX_DAILY_LOSS_R
            ),
        ));
    }
    if config.max_concurrent_signals != EXPECTED_MAX_CONCURRENT_SIGNALS {
        warnings.push(ConfigWarning::warning(
            "max_concurrent_changed",
            format!(
                "max_concurrent_signals={}; frozen profile is {}.",
                config.max_concurrent_signals, EXPECTED_MAX_CONCURRENT_SIGNALS
            ),
        ));
    }
    if config.same_direction_cooldown_minutes != EXPECTED_SAME_DIRECTION_COOLDOWN_MINUTES {
        warnings.push(ConfigWarning::warning(
            "cooldown_changed",
            format!(
                "same_direction_cooldown_minutes={}; frozen profile is {}.",
                config.same_direction_cooldown_minutes, EXPECTED_SAME_DIRECTION_COOLDOWN_MINUTES
            ),
        ));
    }

    warnings
}

pub fn has_errors(warnings: &[ConfigWarning]) -> bool {
    warnings.iter().any(|warning| warning.severity == "error")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_has_no_warnings() {
        let warnings = evaluate(&BotConfig::default());
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert!(!has_errors(&warnings));
    }

    #[test]
    fn h1_timeframe_is_an_error() {
        let config = BotConfig {
            timeframe: Timeframe::H1,
            ..BotConfig::default()
        };
        let warnings = evaluate(&config);
        assert!(warnings.iter().any(|w| w.code == "timeframe_not_m15"));
        assert!(has_errors(&warnings));
    }

    #[test]
    fn confirmation_off_is_an_error() {
        let config = BotConfig {
            trigger_confirmation_enabled: false,
            ..BotConfig::default()
        };
        let warnings = evaluate(&config);
        assert!(warnings.iter().any(|w| w.code == "confirmation_disabled"));
        assert!(has_errors(&warnings));
    }

    #[test]
    fn risk_guardrails_off_is_an_error() {
        let config = BotConfig {
            risk_guardrails_enabled: false,
            ..BotConfig::default()
        };
        let warnings = evaluate(&config);
        assert!(warnings
            .iter()
            .any(|w| w.code == "risk_guardrails_disabled"));
        assert!(has_errors(&warnings));
    }

    #[test]
    fn active_profile_drift_is_reported_without_errors() {
        let config = BotConfig {
            session_filter_enabled: false,
            action_trigger_alert_enabled: false,
            ai_signal_review_min_confidence: 0.65,
            account_balance: 5000.0,
            risk_percentage: 0.3,
            max_daily_risk_percent: 1.0,
            max_daily_loss_r: 3.0,
            max_concurrent_signals: 1,
            same_direction_cooldown_minutes: 30,
            ..BotConfig::default()
        };
        let warnings = evaluate(&config);
        let expected = [
            "session_filter_disabled",
            "setup_alerts_disabled",
            "ai_threshold_changed",
            "account_balance_changed",
            "risk_percentage_changed",
            "daily_risk_changed",
            "daily_loss_changed",
            "max_concurrent_changed",
            "cooldown_changed",
        ];
        assert_eq!(warnings.len(), expected.len());
        for code in expected {
            assert!(warnings.iter().any(|w| w.code == code), "missing {code}");
        }
        assert!(!has_errors(&warnings));
    }
}
