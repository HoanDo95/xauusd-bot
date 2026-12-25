//! Standalone RSI divergence alerts for M15/H1/H4.
//!
//! This module is intentionally independent from the trade-signal pipeline:
//! it never consumes the daily Sniper quota, never inserts into `signals`, and
//! never touches entry/SL/TP logic. Advisory alerts stay in memory for the
//! dashboard. Only their cooldown timestamps are persisted across restarts.

use crate::api::AppState;
use crate::models::Timeframe;
use crate::rsi::{
    divergence_bias_label, divergence_kind_label, divergence_label, rsi_snapshot, DivergenceDetail,
    RsiDivergence,
};
use crate::storage::{write_atomic_durable, PersistentStore};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tracing::{info, warn};

/// Maximum number of in-memory divergence alerts kept for the dashboard.
pub const MAX_DIVERGENCE_ALERTS: usize = 50;
/// Worker polling cadence.
const DIVERGENCE_INTERVAL_SECS: u64 = 60;
pub const LAST_SENT_PATH: &str = "data/divergence_last_sent.json";

type LastSent = HashMap<String, DateTime<Utc>>;

pub fn load_last_sent(path: &Path, now: DateTime<Utc>) -> LastSent {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return LastSent::new(),
        Err(err) => {
            warn!("[Divergence] Cannot read {}: {err}", path.display());
            return LastSent::new();
        }
    };
    match serde_json::from_slice::<LastSent>(&bytes) {
        Ok(mut sent) => {
            let cutoff = now - chrono::Duration::days(7);
            sent.retain(|_, at| *at >= cutoff);
            sent
        }
        Err(err) => {
            warn!("[Divergence] Invalid {}: {err}", path.display());
            LastSent::new()
        }
    }
}

fn save_last_sent(path: &Path, sent: &LastSent) -> std::io::Result<()> {
    write_atomic_durable(path, &serde_json::to_vec(sent)?)
}

// Serialize snapshots in send order without waiting for disk I/O in the alert loop.
fn spawn_cooldown_writer() -> tokio::sync::mpsc::UnboundedSender<LastSent> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(sent) = rx.recv().await {
            match tokio::task::spawn_blocking(move || {
                save_last_sent(Path::new(LAST_SENT_PATH), &sent)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => warn!("[Divergence] Cannot save {LAST_SENT_PATH}: {err}"),
                Err(err) => warn!("[Divergence] Cooldown writer failed: {err}"),
            }
        }
    });
    tx
}

/// One RSI/price divergence alert. Advisory only — no entry, SL or TP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DivergenceAlert {
    pub id: String,
    pub symbol: String,
    /// "M15" | "H1" | "H4"
    pub timeframe: String,
    /// Regular bias: "Bullish" | "Bearish" (kept for color and compatibility).
    pub direction: String,
    /// "Regular" | "Hidden"
    #[serde(default)]
    pub kind: String,
    /// "Bullish" | "Bearish" | "HiddenBullish" | "HiddenBearish"
    #[serde(default)]
    pub variant: String,
    pub price: f64,
    pub rsi: f64,
    pub candle_timestamp: i64,
    pub detected_at: DateTime<Utc>,
    /// Short Vietnamese explanation (kept for older clients).
    pub note: String,
    /// Plain-language meaning of this divergence type.
    #[serde(default)]
    pub meaning: String,
    /// D1/H4/H1 bias + same/opposite timeframe context.
    #[serde(default)]
    pub mtf_context: String,
    /// "Canh BUY" / "Canh SELL" / "Chờ xác nhận" etc.
    #[serde(default)]
    pub action_bias: String,
    /// What still needs to happen; never an entry instruction.
    #[serde(default)]
    pub confirmation: String,
    #[serde(default)]
    pub price_first: Option<f64>,
    #[serde(default)]
    pub price_second: Option<f64>,
    #[serde(default)]
    pub rsi_first: Option<f64>,
    #[serde(default)]
    pub rsi_second: Option<f64>,
    /// "high" | "low" — which pivot leg produced the divergence.
    #[serde(default)]
    pub leg: String,
}

/// Bias context for the alert. `other` carries the directions already detected
/// on the other timeframes in the same evaluation.
#[derive(Debug, Clone)]
pub struct MtfContext {
    pub d1_bias: String,
    pub h4_bias: String,
    pub h1_bias: String,
    pub other: Vec<(String, RsiDivergence)>,
}

impl Default for MtfContext {
    fn default() -> Self {
        Self {
            d1_bias: "UNKNOWN".to_string(),
            h4_bias: "UNKNOWN".to_string(),
            h1_bias: "UNKNOWN".to_string(),
            other: Vec::new(),
        }
    }
}

/// Short Vietnamese explanation for a divergence direction.
pub fn divergence_note(direction: &str) -> &'static str {
    match direction.trim().to_uppercase().as_str() {
        "BEARISH" => "Giá tạo đỉnh cao hơn nhưng RSI tạo đỉnh thấp hơn — cảnh báo đảo chiều giảm.",
        "BULLISH" => "Giá tạo đáy thấp hơn nhưng RSI tạo đáy cao hơn — cảnh báo đảo chiều tăng.",
        "HIDDENBEARISH" | "HIDDEN_BEARISH" => {
            "Giá tạo đỉnh thấp hơn nhưng RSI tạo đỉnh cao hơn — cảnh báo tiếp diễn giảm."
        }
        "HIDDENBULLISH" | "HIDDEN_BULLISH" => {
            "Giá tạo đáy cao hơn nhưng RSI tạo đáy thấp hơn — cảnh báo tiếp diễn tăng."
        }
        _ => "Phân kỳ RSI so với giá — chỉ là cảnh báo động lượng.",
    }
}

/// Decide whether a new alert may be sent for one timeframe + direction.
///
/// `last_sent` is keyed by `"{timeframe}:{direction}"`. Cooldowns below 5
/// minutes are treated as 5 minutes to avoid Telegram spam.
pub fn should_alert(
    enabled: bool,
    timeframe_enabled: bool,
    last_sent: Option<DateTime<Utc>>,
    cooldown_minutes: i64,
    now: DateTime<Utc>,
) -> bool {
    if !enabled || !timeframe_enabled {
        return false;
    }

    match last_sent {
        None => true,
        Some(last_sent) => (now - last_sent).num_minutes() >= cooldown_minutes.max(5),
    }
}

fn build_mtf_context(
    timeframe: &str,
    direction: RsiDivergence,
    mtf: &MtfContext,
) -> (String, String) {
    let bias = divergence_bias_label(direction);
    let hidden = matches!(
        direction,
        RsiDivergence::HiddenBullish | RsiDivergence::HiddenBearish
    );
    let d1 = mtf.d1_bias.to_uppercase();
    let h4 = mtf.h4_bias.to_uppercase();
    let h1 = mtf.h1_bias.to_uppercase();
    let role = match timeframe {
        "H4" => "H4 định hướng",
        "H1" => "H1 cầu nối",
        "M15" => "M15 kích hoạt",
        _ => "khung phụ",
    };

    let same: Vec<String> = mtf
        .other
        .iter()
        .filter(|(tf, other)| {
            tf != timeframe
                && *other != RsiDivergence::None
                && divergence_bias_label(*other) == bias
        })
        .map(|(tf, other)| format!("{tf} {} (cùng hướng)", divergence_bias_label(*other)))
        .collect();
    let opposite: Vec<String> = mtf
        .other
        .iter()
        .filter(|(tf, other)| {
            tf != timeframe
                && *other != RsiDivergence::None
                && divergence_bias_label(*other) != bias
        })
        .map(|(tf, other)| format!("{tf} {} (xung đột)", divergence_bias_label(*other)))
        .collect();

    let divergence_line = if same.is_empty() && opposite.is_empty() {
        "không có".to_string()
    } else {
        same.into_iter()
            .chain(opposite)
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let context = format!(
        "Vai trò: {role} · Bias: D1 {d1} · H4 {h4} · H1 {h1}\nDivergence cùng lúc: {divergence_line}"
    );

    let action = match (hidden, bias.as_str()) {
        (false, "Bearish") if h4 == "BEARISH" => "Canh SELL thuận H4; chờ M15 CHoCH.",
        (false, "Bearish") if h4 == "BULLISH" => {
            "Canh SELL đảo chiều; cần xác nhận mạnh vì ngược H4."
        }
        (false, "Bearish") => "H4 chưa xác nhận giảm — chờ H4 trend; chưa phải SELL.",
        (false, "Bullish") if h4 == "BULLISH" => "Canh BUY thuận H4; chờ M15 CHoCH.",
        (false, "Bullish") if h4 == "BEARISH" => {
            "Canh BUY đảo chiều; cần xác nhận mạnh vì ngược H4."
        }
        (false, "Bullish") => "H4 chưa xác nhận tăng — chờ H4 trend; chưa phải BUY.",
        (true, "Bearish") if h4 == "BEARISH" => {
            "Canh SELL thuận trend giảm; hidden bearish tiếp diễn."
        }
        (true, "Bullish") if h4 == "BULLISH" => {
            "Canh BUY thuận trend tăng; hidden bullish tiếp diễn."
        }
        (true, "Bearish") if h4 == "BULLISH" => {
            "Chờ xác nhận — hidden bearish ngược H4 tăng, chỉ là cảnh báo điều chỉnh."
        }
        (true, "Bearish") => "Chờ H4 trend xác nhận — hidden bearish cần trend giảm.",
        (true, "Bullish") if h4 == "BEARISH" => {
            "Chờ xác nhận — hidden bullish ngược H4 giảm, chỉ là cảnh báo hồi."
        }
        (true, "Bullish") => "Chờ H4 trend xác nhận — hidden bullish cần trend tăng.",
        _ => "Chờ H4 trend xác nhận.",
    };
    (context, action.to_string())
}

#[allow(clippy::too_many_arguments)]
fn build_alert_inner(
    symbol: &str,
    timeframe: &str,
    direction: RsiDivergence,
    detail: Option<&DivergenceDetail>,
    price: f64,
    rsi: f64,
    candle_timestamp: i64,
    mtf: &MtfContext,
    now: DateTime<Utc>,
) -> Option<DivergenceAlert> {
    if direction == RsiDivergence::None {
        return None;
    }
    if !price.is_finite() || price <= 0.0 {
        return None;
    }
    if !rsi.is_finite() || rsi < 0.0 || rsi > 100.0 {
        return None;
    }

    let variant = divergence_label(direction);
    let kind = divergence_kind_label(direction);
    let bias = divergence_bias_label(direction);
    let timeframe = timeframe.trim().to_uppercase();
    let meaning = divergence_note(&variant).to_string();
    let (mtf_context, action_bias) = build_mtf_context(&timeframe, direction, mtf);
    let id = format!(
        "DIV-{}-{}-{}-{}",
        timeframe,
        variant,
        candle_timestamp,
        now.timestamp_millis()
    );

    Some(DivergenceAlert {
        id,
        symbol: symbol.to_string(),
        timeframe,
        direction: bias,
        kind,
        variant,
        price,
        rsi,
        candle_timestamp,
        detected_at: now,
        note: meaning.clone(),
        meaning,
        mtf_context,
        action_bias,
        confirmation: "Chờ M15 CHoCH + FVG/EMA retest.".to_string(),
        price_first: detail.map(|detail| detail.price_first),
        price_second: detail.map(|detail| detail.price_second),
        rsi_first: detail.map(|detail| detail.rsi_first),
        rsi_second: detail.map(|detail| detail.rsi_second),
        leg: detail.map(|detail| detail.leg.clone()).unwrap_or_default(),
    })
}

/// Build an alert from a detected divergence without pivot detail.
pub fn build_alert(
    symbol: &str,
    timeframe: &str,
    direction: RsiDivergence,
    price: f64,
    rsi: f64,
    candle_timestamp: i64,
    now: DateTime<Utc>,
) -> Option<DivergenceAlert> {
    build_alert_inner(
        symbol,
        timeframe,
        direction,
        None,
        price,
        rsi,
        candle_timestamp,
        &MtfContext::default(),
        now,
    )
}

/// Build an alert from the pivot-level detector output plus MTF context.
#[allow(clippy::too_many_arguments)]
pub fn build_alert_from_detail(
    symbol: &str,
    timeframe: &str,
    detail: &DivergenceDetail,
    price: f64,
    rsi: f64,
    candle_timestamp: i64,
    mtf: &MtfContext,
    now: DateTime<Utc>,
) -> Option<DivergenceAlert> {
    build_alert_inner(
        symbol,
        timeframe,
        detail.kind,
        Some(detail),
        price,
        rsi,
        candle_timestamp,
        mtf,
        now,
    )
}

/// HTF context is refreshed every 15 minutes; allow one extra refresh window
/// on top of the bar duration before treating it as stale.
fn context_candle_is_fresh(
    candle_timestamp: i64,
    timeframe: Timeframe,
    now: DateTime<Utc>,
) -> bool {
    if candle_timestamp <= 0 {
        return false;
    }
    let close_at = candle_timestamp + timeframe.duration_millis();
    let age_ms = now.timestamp_millis() - close_at;
    age_ms >= 0 && age_ms <= timeframe.duration_millis() + 15 * 60 * 1000
}

/// Spawn the standalone divergence alert worker (60-second cadence).
///
/// M15 is computed from `state.candles` with fixed 14/70/30/40/2 parameters.
/// H1/H4 reuse the RSI snapshots already attached to `state.market_context`.
pub fn spawn_divergence_worker(state: AppState) {
    tokio::spawn(async move {
        let cooldown_writer = spawn_cooldown_writer();
        info!(
            "📐 [Divergence Alerts] Worker cảnh báo phân kỳ RSI M15/H1/H4 đã khởi chạy (chu kỳ {} giây)...",
            DIVERGENCE_INTERVAL_SECS
        );
        let mut interval = tokio::time::interval(Duration::from_secs(DIVERGENCE_INTERVAL_SECS));

        loop {
            interval.tick().await;
            let config = state.config.read().await.clone();
            if !config.divergence_alert_enabled {
                continue;
            }
            let now = Utc::now();
            if PersistentStore::is_market_closed_weekend(now) {
                continue;
            }

            // Never alert on synthetic/stale fallback candles.
            let active_data_source = state.active_data_source.read().await.clone();
            if active_data_source.eq_ignore_ascii_case("FALLBACK_SEED")
                || active_data_source.eq_ignore_ascii_case("SPOT_BASIS_UNAVAILABLE")
            {
                continue;
            }

            // (timeframe, divergence detail, price, rsi, candle_timestamp)
            let mut candidates: Vec<(String, DivergenceDetail, f64, f64, i64)> = Vec::new();

            {
                let candles = state.candles.read().await;
                if let Some(last) = candles.last() {
                    let close_at = last.timestamp + last.timeframe.duration_millis();
                    let age_ms = now.timestamp_millis() - close_at;
                    let fresh = crate::daily_plan::candles_include_last_closed_m15(&candles, now)
                        && age_ms >= 0
                        && age_ms <= config.max_candle_age_secs.max(1) * 1000;
                    if fresh {
                        let snapshot = rsi_snapshot(&candles, 14, 70.0, 30.0, 40, 2);
                        if let Some(detail) = snapshot.divergence_detail {
                            candidates.push((
                                "M15".to_string(),
                                detail,
                                last.close,
                                snapshot.value.unwrap_or(0.0),
                                last.timestamp,
                            ));
                        }
                    }
                }
            }

            {
                let context = state.market_context.read().await;
                if let Some(context) = context.as_ref() {
                    if let Some(snapshot) = context.rsi_h1.as_ref() {
                        if let Some(detail) = snapshot.divergence_detail.as_ref().filter(|_| {
                            context_candle_is_fresh(
                                context.h1.last_candle_timestamp,
                                Timeframe::H1,
                                now,
                            )
                        }) {
                            candidates.push((
                                "H1".to_string(),
                                detail.clone(),
                                context.h1.close,
                                snapshot.value.unwrap_or(0.0),
                                context.h1.last_candle_timestamp,
                            ));
                        }
                    }
                    if let Some(snapshot) = context.rsi_h4.as_ref() {
                        if let Some(detail) = snapshot.divergence_detail.as_ref().filter(|_| {
                            context_candle_is_fresh(
                                context.h4.last_candle_timestamp,
                                Timeframe::H4,
                                now,
                            )
                        }) {
                            candidates.push((
                                "H4".to_string(),
                                detail.clone(),
                                context.h4.close,
                                snapshot.value.unwrap_or(0.0),
                                context.h4.last_candle_timestamp,
                            ));
                        }
                    }
                }
            }

            let (d1_bias, h4_bias, h1_bias) = {
                let context = state.market_context.read().await;
                context
                    .as_ref()
                    .map(|context| {
                        (
                            context.d1.bias.clone(),
                            context.h4.bias.clone(),
                            context.h1.bias.clone(),
                        )
                    })
                    .unwrap_or_else(|| {
                        (
                            "UNKNOWN".to_string(),
                            "UNKNOWN".to_string(),
                            "UNKNOWN".to_string(),
                        )
                    })
            };
            let directions: Vec<(String, RsiDivergence)> = candidates
                .iter()
                .map(|(timeframe, detail, _, _, _)| (timeframe.clone(), detail.kind))
                .collect();
            let mtf = MtfContext {
                d1_bias,
                h4_bias,
                h1_bias,
                other: directions,
            };

            for (timeframe, detail, price, rsi, candle_timestamp) in candidates {
                if detail.kind == RsiDivergence::None {
                    continue;
                }

                let timeframe_enabled = match timeframe.as_str() {
                    "M15" => config.divergence_alert_m15,
                    "H1" => config.divergence_alert_h1,
                    "H4" => config.divergence_alert_h4,
                    _ => false,
                };
                let key = format!("{}:{}", timeframe, divergence_label(detail.kind));
                let last_sent = state.divergence_last_sent.read().await.get(&key).copied();

                if !should_alert(
                    config.divergence_alert_enabled,
                    timeframe_enabled,
                    last_sent,
                    config.divergence_alert_cooldown_minutes,
                    now,
                ) {
                    continue;
                }

                let Some(alert) = build_alert_from_detail(
                    &config.symbol,
                    &timeframe,
                    &detail,
                    price,
                    rsi,
                    candle_timestamp,
                    &mtf,
                    now,
                ) else {
                    continue;
                };

                let telegram = state.telegram.read().await.clone();
                match telegram.send_divergence_alert(&alert).await {
                    Ok(msg_id) => {
                        info!(
                            "🔔 [Divergence] {} {} · RSI {:.1} · giá {:.2} · msg_id={}",
                            alert.timeframe, alert.variant, alert.rsi, alert.price, msg_id
                        );
                        let snapshot = {
                            let mut sent = state.divergence_last_sent.write().await;
                            sent.insert(key, alert.detected_at);
                            sent.clone()
                        };
                        if cooldown_writer.send(snapshot).is_err() {
                            warn!("[Divergence] Cooldown writer unavailable");
                        }
                        let mut alerts = state.divergence_alerts.write().await;
                        alerts.insert(0, alert);
                        alerts.truncate(MAX_DIVERGENCE_ALERTS);
                    }
                    Err(err) => {
                        warn!(
                            "⚠️ [Divergence] Không gửi được cảnh báo {} {}: {}",
                            alert.timeframe, alert.variant, err
                        );
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn with_temp_store(label: &str, test: impl FnOnce(&Path)) {
        let dir = std::env::temp_dir().join(format!(
            "divergence-{label}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("divergence_last_sent.json");
        test(&path);
        if path.exists() {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn cooldown_survives_restart() {
        with_temp_store("restart", |path| {
            let now = fixed_now();
            let mut sent = LastSent::from([("H1:Bearish".into(), now)]);
            save_last_sent(path, &sent).unwrap();
            sent.insert("H4:HiddenBullish".into(), now);
            save_last_sent(path, &sent).unwrap();
            let restart = now + chrono::Duration::minutes(10);
            let loaded = load_last_sent(path, restart);
            assert_eq!(loaded, sent);
            assert!(!should_alert(
                true,
                true,
                loaded.get("H1:Bearish").copied(),
                60,
                restart
            ));
        });
    }

    #[test]
    fn missing_cooldown_file_starts_empty() {
        with_temp_store("missing", |path| {
            assert!(load_last_sent(path, fixed_now()).is_empty())
        });
    }

    #[test]
    fn corrupt_cooldown_file_starts_empty() {
        with_temp_store("corrupt", |path| {
            std::fs::write(path, b"{broken").unwrap();
            assert!(load_last_sent(path, fixed_now()).is_empty());
        });
    }

    #[test]
    fn load_drops_only_cooldowns_older_than_seven_days() {
        with_temp_store("expiry", |path| {
            let cutoff = fixed_now() - chrono::Duration::days(7);
            let kept = LastSent::from([("M15:HiddenBearish".into(), cutoff)]);
            let mut sent = kept.clone();
            sent.insert("H1:Bearish".into(), cutoff - chrono::Duration::seconds(1));
            save_last_sent(path, &sent).unwrap();
            assert_eq!(load_last_sent(path, fixed_now()), kept);
        });
    }

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 12, 12, 0, 0)
            .single()
            .expect("valid datetime")
    }

    #[test]
    fn divergence_note_matches_regular_and_hidden_directions() {
        assert_eq!(
            divergence_note("Bearish"),
            "Giá tạo đỉnh cao hơn nhưng RSI tạo đỉnh thấp hơn — cảnh báo đảo chiều giảm."
        );
        assert_eq!(
            divergence_note("bullish"),
            "Giá tạo đáy thấp hơn nhưng RSI tạo đáy cao hơn — cảnh báo đảo chiều tăng."
        );
        assert_eq!(
            divergence_note("HiddenBearish"),
            "Giá tạo đỉnh thấp hơn nhưng RSI tạo đỉnh cao hơn — cảnh báo tiếp diễn giảm."
        );
        assert_eq!(
            divergence_note("hiddenbullish"),
            "Giá tạo đáy cao hơn nhưng RSI tạo đáy thấp hơn — cảnh báo tiếp diễn tăng."
        );
        assert!(divergence_note("unknown").contains("cảnh báo động lượng"));
    }

    #[test]
    fn should_alert_respects_enabled_flags_and_missing_last_sent() {
        let now = fixed_now();

        assert!(!should_alert(false, true, None, 60, now));
        assert!(!should_alert(true, false, None, 60, now));
        assert!(!should_alert(false, false, None, 60, now));
        assert!(should_alert(true, true, None, 60, now));
    }

    #[test]
    fn should_alert_enforces_cooldown_boundary() {
        let now = fixed_now();
        let last = now - chrono::Duration::minutes(59);
        assert!(!should_alert(true, true, Some(last), 60, now));

        let last = now - chrono::Duration::minutes(60);
        assert!(should_alert(true, true, Some(last), 60, now));

        let last = now - chrono::Duration::minutes(61);
        assert!(should_alert(true, true, Some(last), 60, now));
    }

    #[test]
    fn should_alert_clamps_cooldown_to_five_minutes() {
        let now = fixed_now();
        let last = now - chrono::Duration::minutes(4);
        assert!(!should_alert(true, true, Some(last), 0, now));

        let last = now - chrono::Duration::minutes(5);
        assert!(should_alert(true, true, Some(last), 0, now));
    }

    #[test]
    fn should_alert_blocks_clock_skew() {
        let now = fixed_now();
        let last = now + chrono::Duration::minutes(5);
        assert!(!should_alert(true, true, Some(last), 60, now));
    }

    #[test]
    fn build_alert_returns_none_without_divergence_or_with_invalid_values() {
        let now = fixed_now();

        assert!(build_alert("XAU/USD", "M15", RsiDivergence::None, 2400.0, 55.0, 1, now).is_none());

        for price in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                build_alert(
                    "XAU/USD",
                    "M15",
                    RsiDivergence::Bearish,
                    price,
                    55.0,
                    1,
                    now
                )
                .is_none(),
                "price {price} must be rejected"
            );
        }

        for rsi in [-1.0, 100.1, f64::NAN, f64::INFINITY] {
            assert!(
                build_alert(
                    "XAU/USD",
                    "M15",
                    RsiDivergence::Bullish,
                    2400.0,
                    rsi,
                    1,
                    now
                )
                .is_none(),
                "rsi {rsi} must be rejected"
            );
        }
    }

    #[test]
    fn build_alert_accepts_rsi_zero_as_valid_oversold_extreme() {
        let now = fixed_now();
        let alert = build_alert(
            "XAU/USD",
            "M15",
            RsiDivergence::Bullish,
            2400.0,
            0.0,
            1,
            now,
        )
        .expect("RSI 0 is a valid extreme value");

        assert_eq!(alert.rsi, 0.0);
    }

    #[test]
    fn build_alert_populates_dashboard_and_telegram_fields() {
        let now = fixed_now();
        let alert = build_alert(
            "XAU/USD",
            "h4",
            RsiDivergence::Bearish,
            2412.34,
            68.2,
            1_700_000_000_000,
            now,
        )
        .expect("valid alert");

        assert!(alert.id.starts_with("DIV-H4-Bearish-1700000000000-"));
        assert_eq!(alert.symbol, "XAU/USD");
        assert_eq!(alert.timeframe, "H4");
        assert_eq!(alert.direction, "Bearish");
        assert_eq!(alert.kind, "Regular");
        assert_eq!(alert.variant, "Bearish");
        assert_eq!(alert.price, 2412.34);
        assert_eq!(alert.rsi, 68.2);
        assert_eq!(alert.candle_timestamp, 1_700_000_000_000);
        assert_eq!(alert.detected_at, now);
        assert_eq!(
            alert.note,
            "Giá tạo đỉnh cao hơn nhưng RSI tạo đỉnh thấp hơn — cảnh báo đảo chiều giảm."
        );
        assert_eq!(alert.meaning, alert.note);
        assert!(alert.action_bias.contains("chưa phải SELL"));
    }

    #[test]
    fn build_alert_accepts_bullish_direction() {
        let alert = build_alert(
            "XAU/USD",
            "H1",
            RsiDivergence::Bullish,
            2380.0,
            32.5,
            42,
            fixed_now(),
        )
        .expect("valid bullish alert");

        assert_eq!(alert.direction, "Bullish");
        assert_eq!(alert.kind, "Regular");
        assert_eq!(alert.variant, "Bullish");
        assert_eq!(
            alert.note,
            "Giá tạo đáy thấp hơn nhưng RSI tạo đáy cao hơn — cảnh báo đảo chiều tăng."
        );
    }

    #[test]
    fn build_alert_from_detail_carries_mtf_context_and_hidden_label() {
        let now = fixed_now();
        let detail = DivergenceDetail {
            kind: RsiDivergence::HiddenBearish,
            leg: "high".to_string(),
            price_first: 3760.0,
            price_second: 3750.0,
            rsi_first: 52.0,
            rsi_second: 61.0,
            pivot_first: 8,
            pivot_second: 20,
        };
        let mtf = MtfContext {
            d1_bias: "BEARISH".to_string(),
            h4_bias: "BEARISH".to_string(),
            h1_bias: "BEARISH".to_string(),
            other: vec![
                ("H4".to_string(), RsiDivergence::HiddenBearish),
                ("M15".to_string(), RsiDivergence::Bearish),
            ],
        };

        let alert = build_alert_from_detail("XAU/USD", "H1", &detail, 3755.0, 58.0, 123, &mtf, now)
            .expect("hidden bearish alert");

        assert_eq!(alert.kind, "Hidden");
        assert_eq!(alert.variant, "HiddenBearish");
        assert_eq!(alert.direction, "Bearish");
        assert!(alert.mtf_context.contains("H4 BEARISH"));
        assert!(alert.mtf_context.contains("H4 Bearish (cùng hướng)"));
        assert!(alert.action_bias.contains("Canh SELL thuận trend"));
        assert_eq!(alert.price_first, Some(3760.0));
        assert_eq!(alert.price_second, Some(3750.0));
        assert_eq!(alert.rsi_first, Some(52.0));
        assert_eq!(alert.rsi_second, Some(61.0));
        assert!(alert.confirmation.contains("CHoCH"));
    }

    #[test]
    fn alert_serializes_context_fields_for_api_and_ui() {
        let now = fixed_now();
        let detail = DivergenceDetail {
            kind: RsiDivergence::HiddenBearish,
            leg: "high".to_string(),
            price_first: 3760.0,
            price_second: 3750.0,
            rsi_first: 52.0,
            rsi_second: 61.0,
            pivot_first: 8,
            pivot_second: 20,
        };
        let mtf = MtfContext {
            d1_bias: "BEARISH".to_string(),
            h4_bias: "BEARISH".to_string(),
            h1_bias: "BEARISH".to_string(),
            other: vec![("M15".to_string(), RsiDivergence::Bearish)],
        };
        let alert = build_alert_from_detail("XAU/USD", "H4", &detail, 3755.0, 58.0, 123, &mtf, now)
            .expect("alert");

        let value = serde_json::to_value(&alert).expect("serialize alert");
        assert_eq!(value["kind"], "Hidden");
        assert_eq!(value["variant"], "HiddenBearish");
        assert_eq!(value["direction"], "Bearish");
        assert_eq!(value["price_first"], 3760.0);
        assert_eq!(value["rsi_second"], 61.0);
        assert_eq!(value["leg"], "high");
        assert!(value["mtf_context"]
            .as_str()
            .expect("mtf context")
            .contains("H4 BEARISH"));
        assert!(value["action_bias"]
            .as_str()
            .expect("action")
            .contains("Canh SELL"));
    }

    #[test]
    fn build_mtf_context_separates_reversal_continuation_and_conflict() {
        let reversal = MtfContext {
            d1_bias: "BULLISH".to_string(),
            h4_bias: "BULLISH".to_string(),
            h1_bias: "BULLISH".to_string(),
            other: vec![("M15".to_string(), RsiDivergence::Bearish)],
        };
        let (context, action) = build_mtf_context("H4", RsiDivergence::Bearish, &reversal);
        assert!(action.contains("Canh SELL đảo chiều"));
        assert!(context.contains("M15 Bearish (cùng hướng)"));

        let continuation = MtfContext {
            d1_bias: "BEARISH".to_string(),
            h4_bias: "BEARISH".to_string(),
            h1_bias: "BEARISH".to_string(),
            other: vec![("M15".to_string(), RsiDivergence::Bearish)],
        };
        let (context, action) =
            build_mtf_context("H1", RsiDivergence::HiddenBearish, &continuation);
        assert!(action.contains("Canh SELL thuận trend giảm"));
        assert!(context.contains("H4 BEARISH"));

        let conflict = MtfContext {
            d1_bias: "BEARISH".to_string(),
            h4_bias: "BULLISH".to_string(),
            h1_bias: "BULLISH".to_string(),
            other: vec![("M15".to_string(), RsiDivergence::Bullish)],
        };
        let (context, action) = build_mtf_context("H1", RsiDivergence::HiddenBearish, &conflict);
        assert!(action.contains("hidden bearish ngược H4 tăng"));
        assert!(context.contains("M15 Bullish (xung đột)"));
    }
}
