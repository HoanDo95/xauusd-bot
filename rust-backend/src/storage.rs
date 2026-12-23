use crate::models::{BotConfig, DailyMacroReport, Signal};
use crate::retest_shadow::{RetestTrade, RetestWatch};
use crate::scenarios::WatchedSetup;
use crate::setup_state::SetupAlertStore;
use chrono::{DateTime, Datelike, Duration, Timelike, Utc, Weekday};
use chrono_tz::Europe::Prague;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tracing::{info, warn};

/// Ghi nguyên tử bền vững: tạo file tạm duy nhất -> write_all -> sync_all (fsync) -> rename.
/// Dọn file tạm nếu có lỗi để tránh file rác và chống mất dữ liệu khi mất điện.
pub(crate) fn write_atomic_durable(path: &Path, data: &[u8]) -> io::Result<()> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(format!(".tmp.{}.{}", std::process::id(), counter));
    let tmp_path = PathBuf::from(tmp_name);

    let write_result = (|| -> io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }

    Ok(())
}

/// Toàn bộ trạng thái bền vững được ghi xuống `data/bot_state.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistentState {
    #[serde(default)]
    pub config: BotConfig,
    #[serde(default)]
    pub signals: Vec<Signal>,
    #[serde(default)]
    pub daily_report: Option<DailyMacroReport>,
    /// Dedup keys của các briefing trước phiên đã gửi (mới nhất ở cuối).
    #[serde(default)]
    pub sent_session_alerts: Vec<String>,
    /// Dedup keys cho Telegram News Impact alerts (`event_id:stage:label`).
    /// Lưu bền vững để restart/deploy không gửi lại cùng một tin.
    #[serde(default)]
    pub news_impact_alerts_sent: Vec<String>,
    /// Daily View signal engine state (armed scenarios, triggered/blocked ids,
    /// active direction and last evaluated candle).
    #[serde(default)]
    pub daily_signal_state: crate::daily_signal::DailySignalState,
    /// Setup đang được theo dõi. Mỗi setup chỉ gửi 1 SETUP WATCHING cho đến khi
    /// trigger hoặc invalid; lưu bền vững để restart/deploy không spam lại.
    #[serde(default)]
    pub active_watch_setup: Option<WatchedSetup>,
    /// Backstop cooldown theo vùng trigger (scenario + direction + zone bucket).
    #[serde(default)]
    pub action_watch_last_sent: HashMap<String, DateTime<Utc>>,
    /// Realtime setup-alert state: PRE_ALERT/TRIGGERED/INVALIDATED transitions,
    /// frozen scenario levels and restart-safe dedup keys.
    #[serde(default)]
    pub setup_alerts: SetupAlertStore,
    /// Các slot Daily View đã gửi, key `YYYY-MM-DD:HH` theo giờ Việt Nam.
    #[serde(default)]
    pub daily_view_sent: HashMap<String, DateTime<Utc>>,
    /// Các kỳ Daily Plan scheduler đã gửi, key `YYYY-MM-DD:0800` theo giờ VN.
    #[serde(default)]
    pub daily_plan_sent: HashMap<String, DateTime<Utc>>,
    /// Retest shadow research watch (không phải signal).
    #[serde(default)]
    pub retest_watch: Option<RetestWatch>,
    /// Retest shadow trade being tracked to TP/SL/timeout.
    #[serde(default)]
    pub retest_trade: Option<RetestTrade>,
}

/// Bộ lưu trữ JSON nguyên tử (atomic write) cho server chạy 24/7.
#[derive(Debug, Clone)]
pub struct PersistentStore {
    path: PathBuf,
    backup_pending: Arc<AtomicBool>,
}

impl PersistentStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            backup_pending: Arc::default(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Nạp trạng thái cũ; file thiếu/hỏng sẽ trả về trạng thái mặc định (không panic).
    pub fn load(&self) -> PersistentState {
        match fs::read_to_string(&self.path).and_then(|content| {
            serde_json::from_str::<PersistentState>(&content).map_err(io::Error::other)
        }) {
            Ok(state) => {
                self.backup_pending.store(false, Ordering::Release);
                info!(
                    "✅ Đã nạp {} tín hiệu từ {}",
                    state.signals.len(),
                    self.path.display()
                );
                state
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.backup_pending.store(false, Ordering::Release);
                info!(
                    "ℹ️ Không tìm thấy file trạng thái {}, khởi tạo mặc định.",
                    self.path.display()
                );
                PersistentState::default()
            }
            Err(err) => {
                warn!(
                    "⚠️ Không thể nạp trạng thái {} ({}), dùng mặc định.",
                    self.path.display(),
                    err
                );
                self.backup_pending.store(true, Ordering::Release);
                if let Err(err) = self.backup_corrupt_state() {
                    warn!(
                        "Cannot back up {}: {err}. Will retry before saving.",
                        self.path.display()
                    );
                }
                PersistentState::default()
            }
        }
    }

    fn backup_corrupt_state(&self) -> io::Result<()> {
        if !fs::metadata(&self.path)?.is_file() {
            return Err(io::Error::other("state path is not a regular file"));
        }
        let timestamp = Utc::now().timestamp_millis();
        let mut counter = 0_u64;
        let backup = loop {
            let mut name = self.path.as_os_str().to_owned();
            name.push(format!(".corrupt.{timestamp}.{counter}"));
            let path = PathBuf::from(name);
            // Reserve the name atomically since rename and copy can both overwrite.
            match fs::File::create_new(&path) {
                Ok(_) => break path,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => counter += 1,
                Err(err) => return Err(err),
            }
        };
        if let Err(rename_err) = fs::rename(&self.path, &backup) {
            if let Err(copy_err) = fs::copy(&self.path, &backup) {
                let _ = fs::remove_file(&backup);
                return Err(io::Error::other(format!(
                    "{}: rename failed ({rename_err}), copy failed ({copy_err})",
                    backup.display()
                )));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(err) = fs::set_permissions(&backup, fs::Permissions::from_mode(0o600)) {
                warn!("Cannot restrict permissions on {}: {err}", backup.display());
            }
        }
        self.backup_pending.store(false, Ordering::Release);
        warn!("Preserved unreadable bot state at {}", backup.display());
        Ok(())
    }

    /// Ghi nguyên tử bền vững: serialize -> file tạm (sync_all) -> rename đè file chính.
    pub fn save(&self, state: &PersistentState) -> Result<(), String> {
        // A transient backup failure must not let the first save erase the original.
        if self.backup_pending.load(Ordering::Acquire) {
            self.backup_corrupt_state()
                .map_err(|err| format!("Cannot preserve {}: {err}", self.path.display()))?;
        }

        let data = serde_json::to_string_pretty(state)
            .map_err(|e| format!("Không serialize được trạng thái bot: {}", e))?;

        write_atomic_durable(&self.path, data.as_bytes()).map_err(|e| {
            format!(
                "Không thể ghi bền vững file trạng thái {}: {}",
                self.path.display(),
                e
            )
        })
    }

    /// Khóa ngày giao dịch theo 00:00 CE(S)T (Europe/Prague) — mốc reset daily
    /// loss/quota của FTMO, định dạng YYYY-MM-DD. Tự đổi CET/CEST theo DST.
    pub fn trading_day_key(dt: DateTime<Utc>) -> String {
        dt.with_timezone(&Prague).format("%Y-%m-%d").to_string()
    }

    /// Đếm số tín hiệu THẬT (bỏ qua simulation) đã phát trong ngày giao dịch hiện tại.
    pub fn count_live_signals_today(signals: &[Signal], now: DateTime<Utc>) -> usize {
        let today = Self::trading_day_key(now);
        signals
            .iter()
            .filter(|signal| {
                !signal.is_simulated && Self::trading_day_key(signal.created_at) == today
            })
            .count()
    }

    /// Number of live signals that actually filled today. Pending/cancelled
    /// alerts do not consume the fill quota.
    pub fn count_live_fills_today(signals: &[Signal], now: DateTime<Utc>) -> usize {
        let today = Self::trading_day_key(now);
        signals
            .iter()
            .filter(|signal| {
                !signal.is_simulated
                    && signal.is_entry_filled
                    && Self::trading_day_key(signal.created_at) == today
            })
            .count()
    }

    /// Number of live fills today inside one ledger (FTMO books are isolated).
    pub fn count_live_fills_today_in_ledger(
        signals: &[Signal],
        now: DateTime<Utc>,
        ledger: &str,
    ) -> usize {
        let today = Self::trading_day_key(now);
        signals
            .iter()
            .filter(|signal| {
                !signal.is_simulated
                    && signal.is_entry_filled
                    && signal.ledger() == ledger
                    && Self::trading_day_key(signal.created_at) == today
            })
            .count()
    }

    /// Daily fill quota scoped to one ledger.
    pub fn has_reached_daily_quota_in_ledger(
        signals: &[Signal],
        max_per_day: usize,
        now: DateTime<Utc>,
        ledger: &str,
    ) -> bool {
        Self::count_live_fills_today_in_ledger(signals, now, ledger) >= max_per_day
    }

    /// Đã chạm quota số fill thật/ngày hay chưa (legacy shared ledger).
    ///
    /// Quota counts fills, not alerts: a pending signal cancelled before entry
    /// must not consume one of the daily trade slots.
    pub fn has_reached_daily_quota(
        signals: &[Signal],
        max_per_day: usize,
        now: DateTime<Utc>,
    ) -> bool {
        Self::has_reached_daily_quota_in_ledger(
            signals,
            max_per_day,
            now,
            crate::models::LEDGER_LEGACY,
        )
    }

    /// Quota tùy chọn có cho phép thêm một tín hiệu thật hay không.
    /// Khi `daily_quota_enabled = false`, mọi setup đủ điều kiện đều được phép.
    pub fn daily_quota_allows(config: &BotConfig, signals: &[Signal], now: DateTime<Utc>) -> bool {
        !config.daily_quota_enabled
            || !Self::has_reached_daily_quota(signals, config.max_signals_per_day, now)
    }

    /// Chống bắn lặp trên cùng một cây nến thông qua dedup_key.
    /// Bỏ qua tín hiệu mô phỏng để lệnh test không chặn tín hiệu thật cùng nến.
    pub fn is_duplicate_candle(signals: &[Signal], dedup_key: &str) -> bool {
        !dedup_key.is_empty()
            && signals
                .iter()
                .any(|signal| !signal.is_simulated && signal.dedup_key == dedup_key)
    }

    /// True when a live signal already exists for this exact M15 candle.
    ///
    /// Scenario signals use a dedup key that contains the scenario id and
    /// entry, so two rebuilds of the same candle can produce different keys.
    /// The candle timestamp is the stable identity for "one signal per candle".
    pub fn is_duplicate_candle_timestamp(signals: &[Signal], candle_timestamp: i64) -> bool {
        signals.iter().any(|signal| {
            !signal.is_simulated
                && !signal.dedup_key.starts_with("RSI50SWING_")
                && signal.candle_timestamp == candle_timestamp
        })
    }

    /// True when a simulated swing-shadow record already exists for this candle.
    /// Swing shadow is journal-only but must not re-run AI/risk gates every
    /// scanner cycle on the same closed candle.
    pub fn has_swing_shadow_for_candle(signals: &[Signal], candle_timestamp: i64) -> bool {
        signals.iter().any(|signal| {
            signal.is_simulated
                && signal.dedup_key.starts_with("SWING_")
                && signal.candle_timestamp == candle_timestamp
        })
    }

    /// Giữ tối đa 40 dedup key briefing gần nhất (mới nhất ở cuối, cắt từ đầu).
    pub fn prune_session_alerts(keys: &mut Vec<String>) {
        const MAX_SESSION_ALERTS: usize = 40;
        if keys.len() > MAX_SESSION_ALERTS {
            let excess = keys.len() - MAX_SESSION_ALERTS;
            keys.drain(0..excess);
        }
    }

    /// Đã gửi briefing cho phiên/ngày này chưa (chống trùng sau restart).
    pub fn has_sent_session_alert(keys: &[String], key: &str) -> bool {
        keys.iter().any(|sent| sent == key)
    }

    /// Legacy 13:00–23:00 VN window. Kept as the fixed session-shadow/report
    /// baseline; the live scanner uses `is_within_split_session`.
    pub fn is_within_golden_session(now: DateTime<Utc>, session_filter_enabled: bool) -> bool {
        if !session_filter_enabled {
            return true;
        }

        let vietnam_now = now + Duration::hours(7);
        if matches!(vietnam_now.weekday(), Weekday::Sat | Weekday::Sun) {
            return false;
        }

        (13..=23).contains(&(vietnam_now.hour() as i64))
    }

    /// Live split session: 08:00-05:00 VN (off 05:00–08:00).
    ///
    /// Includes the London–NY overlap 20:00–00:00; the only daily gap is the
    /// low-liquidity 05:00-08:00 window. Weekends are always closed.
    pub const LIVE_SESSION_LABEL: &'static str = "08:00-05:00 VN";

    pub fn is_within_split_session(now: DateTime<Utc>, session_filter_enabled: bool) -> bool {
        if !session_filter_enabled {
            return true;
        }

        let vietnam_now = now + Duration::hours(7);
        if matches!(vietnam_now.weekday(), Weekday::Sat | Weekday::Sun) {
            return false;
        }

        let hour = vietnam_now.hour() as i64;
        (8..24).contains(&hour) || hour < 5
    }

    /// Hard weekend gate: XAU/USD is closed on Saturday/Sunday (Vietnam time),
    /// regardless of `session_filter_enabled`. Used to suppress trade signals
    /// and all entry/action alerts while keeping the weekend brief.
    pub fn is_market_closed_weekend(now: DateTime<Utc>) -> bool {
        let vietnam_now = now + Duration::hours(7);
        matches!(vietnam_now.weekday(), Weekday::Sat | Weekday::Sun)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::models::{EntryType, SignalStatus, SignalType, Timeframe};
    use chrono::TimeZone;

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0)
            .single()
            .expect("valid UTC datetime")
    }

    pub(crate) fn sample_signal(
        id: &str,
        created_at: DateTime<Utc>,
        is_simulated: bool,
        dedup_key: &str,
    ) -> Signal {
        Signal {
            id: id.to_string(),
            symbol: "XAU/USD".to_string(),
            signal_type: SignalType::Buy,
            timeframe: Timeframe::M15,
            entry_price: 2675.0,
            stop_loss: 2665.0,
            take_profit_1: 2695.0,
            take_profit_2: 2705.0,
            risk_points: 10.0,
            reward_points_tp1: 20.0,
            reward_points_tp2: 30.0,
            risk_reward_ratio: 2.0,
            volume_surge_ratio: 1.9,
            recommended_lot_size: 0.1,
            risk_amount_usd: 100.0,
            potential_profit_tp1_usd: 200.0,
            potential_profit_tp2_usd: 300.0,
            price_action_notes: "test".to_string(),
            volume_analysis_notes: "test".to_string(),
            full_rationale: "test".to_string(),
            status: SignalStatus::Active,
            created_at,
            telegram_message_id: None,
            dedup_key: dedup_key.to_string(),
            candle_timestamp: created_at.timestamp_millis(),
            tp1_hit_candle_timestamp: None,
            is_simulated,
            confluence_score: 90,
            outcome_at: None,
            invalidation_price: None,
            exit_price: None,
            entry_type: EntryType::Market,
            candle_close_price: 2675.0,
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
            ledger_key: String::new(),
            entry_reason: String::new(),
            sl_reason: String::new(),
        }
    }

    #[test]
    fn test_daily_quota_one_signal_per_day() {
        let now = at(2026, 11, 9, 12, 0);
        let signals = vec![sample_signal(
            "SIG-1",
            at(2026, 11, 9, 8, 0),
            false,
            "XAU/USD_M15_1",
        )];

        assert_eq!(PersistentStore::count_live_signals_today(&signals, now), 1);
        assert!(PersistentStore::has_reached_daily_quota(&signals, 1, now));
        assert!(!PersistentStore::has_reached_daily_quota(&signals, 2, now));
    }

    #[test]
    fn pending_and_cancelled_alerts_do_not_consume_fill_quota() {
        let now = at(2026, 11, 9, 12, 0);
        let mut pending = sample_signal("SIG-PENDING", at(2026, 11, 9, 8, 0), false, "k1");
        pending.is_entry_filled = false;
        let mut cancelled = sample_signal("SIG-CANCELLED", at(2026, 11, 9, 9, 0), false, "k2");
        cancelled.is_entry_filled = false;
        cancelled.status = SignalStatus::Cancelled;
        let filled = sample_signal("SIG-FILLED", at(2026, 11, 9, 10, 0), false, "k3");
        let signals = vec![pending, cancelled, filled];

        assert_eq!(PersistentStore::count_live_signals_today(&signals, now), 3);
        assert_eq!(PersistentStore::count_live_fills_today(&signals, now), 1);
        assert!(!PersistentStore::has_reached_daily_quota(&signals, 2, now));
        assert!(PersistentStore::has_reached_daily_quota(&signals, 1, now));
    }

    #[test]
    fn test_daily_quota_disabled_allows_multiple_signals() {
        let now = at(2026, 11, 9, 12, 0);
        let signals = vec![
            sample_signal("SIG-1", at(2026, 11, 9, 8, 0), false, "XAU/USD_M15_1"),
            sample_signal("SIG-2", at(2026, 11, 9, 9, 0), false, "XAU/USD_M15_2"),
            sample_signal("SIG-3", at(2026, 11, 9, 10, 0), false, "XAU/USD_M15_3"),
        ];
        let config = BotConfig::default();

        assert!(!config.daily_quota_enabled);
        assert_eq!(PersistentStore::count_live_signals_today(&signals, now), 3);
        assert!(PersistentStore::has_reached_daily_quota(&signals, 1, now));
        assert!(PersistentStore::daily_quota_allows(&config, &signals, now));

        let limited = BotConfig {
            daily_quota_enabled: true,
            max_signals_per_day: 2,
            ..BotConfig::default()
        };
        assert!(!PersistentStore::daily_quota_allows(
            &limited, &signals, now
        ));
    }

    #[test]
    fn test_simulation_signal_does_not_consume_quota() {
        let now = at(2026, 11, 9, 12, 0);
        let signals = vec![sample_signal(
            "SIM-1",
            at(2026, 11, 9, 8, 0),
            true,
            "XAU/USD_M15_2",
        )];

        assert_eq!(PersistentStore::count_live_signals_today(&signals, now), 0);
        assert!(!PersistentStore::has_reached_daily_quota(&signals, 1, now));
    }

    #[test]
    fn test_dedup_key_prevents_duplicate_alert() {
        let now = at(2026, 11, 9, 12, 0);
        let signals = vec![sample_signal(
            "SIG-1",
            now,
            false,
            "XAU/USD_M15_1700000000000",
        )];

        assert!(PersistentStore::is_duplicate_candle(
            &signals,
            "XAU/USD_M15_1700000000000"
        ));
        assert!(!PersistentStore::is_duplicate_candle(
            &signals,
            "XAU/USD_M15_1700000900000"
        ));
        assert!(!PersistentStore::is_duplicate_candle(&signals, ""));
    }

    #[test]
    fn test_simulated_signal_does_not_block_real_signal_on_same_candle() {
        let now = at(2026, 11, 9, 12, 0);
        let signals = vec![sample_signal(
            "SIM-1",
            now,
            true,
            "XAU/USD_M15_1700000000000",
        )];

        // Lệnh test cùng nến không được chặn lệnh thật.
        assert!(!PersistentStore::is_duplicate_candle(
            &signals,
            "XAU/USD_M15_1700000000000"
        ));
        assert!(!PersistentStore::is_duplicate_candle_timestamp(
            &signals,
            now.timestamp_millis()
        ));
    }

    #[test]
    fn test_candle_timestamp_dedup_blocks_different_scenario_keys() {
        let now = at(2026, 11, 9, 12, 0);
        let signals = vec![sample_signal(
            "SIG-1",
            now,
            false,
            "XAU/USD_M15_1700000000000_SCENARIO_bearish_breakdown_3850.21",
        )];

        // Cùng nến nhưng key khác (scenario/entry đổi) vẫn là trùng.
        assert!(PersistentStore::is_duplicate_candle_timestamp(
            &signals,
            now.timestamp_millis()
        ));
        assert!(!PersistentStore::is_duplicate_candle_timestamp(
            &signals,
            now.timestamp_millis() + 1
        ));
    }

    #[test]
    fn rsi50_swing_signal_does_not_block_scanner_candle() {
        let now = at(2026, 11, 27, 2, 15);
        let signals = vec![sample_signal(
            "SIG-RSI50SWING-1",
            now,
            false,
            "RSI50SWING_1764219300000_BUY",
        )];
        assert!(!PersistentStore::is_duplicate_candle_timestamp(
            &signals,
            now.timestamp_millis()
        ));
    }

    #[test]
    fn swing_shadow_dedup_is_per_candle() {
        let now = at(2026, 11, 27, 2, 15);
        let signals = vec![
            sample_signal("SIG-SWING-1", now, true, "SWING_LEGACY_1"),
            sample_signal("SIM-OTHER", now, true, "SIM_OTHER"),
        ];

        assert!(PersistentStore::has_swing_shadow_for_candle(
            &signals,
            now.timestamp_millis()
        ));
        assert!(!PersistentStore::has_swing_shadow_for_candle(
            &signals,
            now.timestamp_millis() + 900_000
        ));
        assert!(!PersistentStore::has_swing_shadow_for_candle(
            &[],
            now.timestamp_millis()
        ));
    }

    #[test]
    fn live_signal_is_not_a_swing_shadow_record() {
        let now = at(2026, 11, 27, 2, 15);
        let signals = vec![sample_signal("SIG-1", now, false, "SWING_LEGACY_1")];
        assert!(!PersistentStore::has_swing_shadow_for_candle(
            &signals,
            now.timestamp_millis()
        ));
    }

    #[test]
    fn test_trading_day_uses_cest_timezone() {
        // Mùa đông CET = UTC+1: 23:00 UTC 09/11 = 00:00 CET 10/11.
        assert_eq!(
            PersistentStore::trading_day_key(at(2026, 11, 9, 23, 0)),
            "2026-11-10"
        );
        assert_eq!(
            PersistentStore::trading_day_key(at(2026, 11, 9, 22, 59)),
            "2026-11-09"
        );
        // Mùa hè CEST = UTC+2: 22:00 UTC 15/07 = 00:00 CEST 16/07.
        assert_eq!(
            PersistentStore::trading_day_key(at(2026, 7, 15, 22, 0)),
            "2026-07-16"
        );
        assert_eq!(
            PersistentStore::trading_day_key(at(2026, 7, 15, 21, 59)),
            "2026-07-15"
        );
    }

    #[test]
    fn test_daily_quota_respects_cest_day_boundary() {
        let now = at(2026, 11, 10, 0, 30); // 00:30 CET ngày 10/11
        let signals = vec![
            sample_signal("SIG-OLD", at(2026, 11, 9, 22, 30), false, "key-old"), // 23:30 CET 09/11
            sample_signal("SIG-NEW", at(2026, 11, 9, 23, 30), false, "key-new"), // 00:30 CET 10/11
        ];

        // Chỉ tín hiệu lúc 23:30 UTC (00:30 CET ngày 10/11) thuộc ngày giao dịch hiện tại.
        assert_eq!(PersistentStore::count_live_signals_today(&signals, now), 1);
    }

    #[test]
    fn test_golden_session_filter() {
        // 06:30 UTC = 13:30 giờ Việt Nam -> trong phiên vàng.
        assert!(PersistentStore::is_within_golden_session(
            at(2026, 11, 9, 6, 30),
            true
        ));
        // 03:00 UTC = 10:00 giờ Việt Nam -> ngoài phiên.
        assert!(!PersistentStore::is_within_golden_session(
            at(2026, 11, 9, 3, 0),
            true
        ));
        // Tắt filter -> luôn cho phép.
        assert!(PersistentStore::is_within_golden_session(
            at(2026, 11, 9, 3, 0),
            false
        ));
    }

    #[test]
    fn test_golden_session_filter_excludes_weekends() {
        // Thứ Bảy 07/11/2026 12:00 UTC = 19:00 giờ Việt Nam.
        assert!(!PersistentStore::is_within_golden_session(
            at(2026, 11, 7, 12, 0),
            true
        ));
        // Chủ Nhật 08/11/2026 06:00 UTC = 13:00 giờ Việt Nam.
        assert!(!PersistentStore::is_within_golden_session(
            at(2026, 11, 8, 6, 0),
            true
        ));
        // Thứ Hai 09/11/2026 06:00 UTC = 13:00 giờ Việt Nam.
        assert!(PersistentStore::is_within_golden_session(
            at(2026, 11, 9, 6, 0),
            true
        ));
        // Tắt session filter -> cho phép cả cuối tuần.
        assert!(PersistentStore::is_within_golden_session(
            at(2026, 11, 7, 12, 0),
            false
        ));
    }

    #[test]
    fn test_split_session_filter_boundaries() {
        // UTC -> VN (+7h). Monday 09/11/2026.
        let cases = [
            // 00:30 UTC = 07:30 VN -> out.
            (0, 30, false),
            // 01:00 UTC = 08:00 VN -> in.
            (1, 0, true),
            // 05:30 UTC = 12:30 VN -> in.
            (5, 30, true),
            // 12:59 UTC = 19:59 VN -> in.
            (12, 59, true),
            // 13:00 UTC = 20:00 VN -> in (overlap now included).
            (13, 0, true),
            // 14:00 UTC = 21:00 VN -> in.
            (14, 0, true),
            // 15:00 UTC = 22:00 VN -> in.
            (15, 0, true),
            // 21:30 UTC = 04:30 VN next day -> in.
            (21, 30, true),
            // 22:00 UTC = 05:00 VN next day -> out.
            (22, 0, false),
            // 22:30 UTC = 05:30 VN next day -> out.
            (22, 30, false),
            // 23:30 UTC = 06:30 VN next day -> out.
            (23, 30, false),
            // 00:00 UTC next day = 07:00 VN -> out.
            (0, 0, false),
        ];

        for (hour, minute, expected) in cases {
            assert_eq!(
                PersistentStore::is_within_split_session(at(2026, 11, 9, hour, minute), true),
                expected,
                "UTC {hour:02}:{minute:02} should map to split={expected}"
            );
        }
    }

    #[test]
    fn test_split_session_filter_disabled_and_weekend() {
        // Monday 09/11/2026 12:00 UTC = 19:00 VN.
        assert!(!PersistentStore::is_within_split_session(
            at(2026, 11, 7, 12, 0),
            true
        ));
        assert!(!PersistentStore::is_within_split_session(
            at(2026, 11, 8, 6, 0),
            true
        ));
        assert!(PersistentStore::is_within_split_session(
            at(2026, 11, 7, 12, 0),
            false
        ));
    }

    #[test]
    fn test_weekend_market_gate_is_independent_of_session_filter() {
        // Saturday 07/11/2026 12:00 UTC = 19:00 VN.
        assert!(PersistentStore::is_market_closed_weekend(at(
            2026, 11, 7, 12, 0
        )));
        // Sunday 08/11/2026 06:00 UTC = 13:00 VN.
        assert!(PersistentStore::is_market_closed_weekend(at(
            2026, 11, 8, 6, 0
        )));
        // Monday 09/11/2026 06:00 UTC = 13:00 VN.
        assert!(!PersistentStore::is_market_closed_weekend(at(
            2026, 11, 9, 6, 0
        )));
    }

    #[test]
    fn test_has_sent_session_alert() {
        let keys = vec![
            "SESSION_LONDON_2026-11-09".to_string(),
            "SESSION_NEW_YORK_2026-11-09".to_string(),
        ];

        assert!(PersistentStore::has_sent_session_alert(
            &keys,
            "SESSION_LONDON_2026-11-09"
        ));
        assert!(!PersistentStore::has_sent_session_alert(
            &keys,
            "SESSION_LONDON_2026-11-10"
        ));
        assert!(!PersistentStore::has_sent_session_alert(&[], "any-key"));
    }

    #[test]
    fn test_prune_session_alerts_keeps_newest_40() {
        let mut keys: Vec<String> = (0..45).map(|index| format!("key-{index:02}")).collect();

        PersistentStore::prune_session_alerts(&mut keys);

        assert_eq!(keys.len(), 40);
        assert_eq!(keys.first().map(String::as_str), Some("key-05"));
        assert_eq!(keys.last().map(String::as_str), Some("key-44"));

        let mut short: Vec<String> = vec!["only".to_string()];
        PersistentStore::prune_session_alerts(&mut short);
        assert_eq!(short, vec!["only".to_string()]);
    }

    #[test]
    fn test_persistent_store_round_trip() {
        let unique = format!(
            "gold-signal-bot-test-{}-{}.json",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let path = std::env::temp_dir().join(unique);
        let store = PersistentStore::new(&path);

        let mut state = PersistentState::default();
        state.config.max_signals_per_day = 1;
        state.signals.push(sample_signal(
            "SIG-1",
            at(2026, 11, 9, 8, 0),
            false,
            "XAU/USD_M15_1",
        ));
        state
            .sent_session_alerts
            .push("SESSION_LONDON_2026-11-09".to_string());
        state
            .news_impact_alerts_sent
            .push("FF-1:15m:BEARISH|NEUTRAL".to_string());

        store.save(&state).expect("save state");
        let loaded = store.load();

        assert_eq!(loaded.signals.len(), 1);
        assert_eq!(loaded.signals[0].dedup_key, "XAU/USD_M15_1");
        assert_eq!(loaded.config.max_signals_per_day, 1);
        assert_eq!(loaded.sent_session_alerts, state.sent_session_alerts);
        assert_eq!(
            loaded.news_impact_alerts_sent,
            state.news_impact_alerts_sent
        );

        let _ = fs::remove_file(&path);
    }

    fn test_store(label: &str) -> PersistentStore {
        let dir = std::env::temp_dir().join(format!(
            "bot-state-{label}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir(&dir).unwrap();
        PersistentStore::new(dir.join("bot_state.json"))
    }

    fn backups(store: &PersistentStore) -> Vec<PathBuf> {
        fs::read_dir(store.path().parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("bot_state.json.corrupt.")
            })
            .collect()
    }

    #[test]
    fn corrupt_state_survives_default_save() {
        let store = test_store("corrupt");
        let original = br#"{"signals": [{"id": "incomplete"#;
        fs::write(store.path(), original).unwrap();
        let loaded = store.load();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(PersistentState::default()).unwrap()
        );
        let files = backups(&store);
        assert_eq!(files.len(), 1);
        assert_eq!(fs::read(&files[0]).unwrap(), original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        store.save(&loaded).unwrap();
        assert_eq!(fs::read(&files[0]).unwrap(), original);
        fs::remove_dir_all(store.path().parent().unwrap()).unwrap();
    }

    #[test]
    fn consecutive_corrupt_loads_preserve_both_originals() {
        let store = test_store("repeated");
        fs::write(store.path(), b"broken json").unwrap();
        store.load();
        let first = backups(&store).pop().unwrap();
        // Invalid UTF-8 exercises the read failure path before JSON parsing.
        fs::write(store.path(), [0xff, 0xfe]).unwrap();
        store.load();
        let files = backups(&store);
        assert_eq!(files.len(), 2);
        let second = files.iter().find(|path| **path != first).unwrap();
        assert_eq!(fs::read(first).unwrap(), b"broken json");
        assert_eq!(fs::read(second).unwrap(), [0xff, 0xfe]);
        fs::remove_dir_all(store.path().parent().unwrap()).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn locked_state_is_copied_when_rename_is_denied() {
        use std::os::windows::fs::OpenOptionsExt;

        let store = test_store("copy");
        fs::write(store.path(), b"corrupt").unwrap();
        // Allow readers, but deny deletion/rename while this handle is open.
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(store.path())
            .unwrap();
        let loaded = store.load();
        assert!(store.path().exists());
        drop(handle);
        store.save(&loaded).unwrap();
        let files = backups(&store);
        assert_eq!(files.len(), 1);
        assert_eq!(fs::read(&files[0]).unwrap(), b"corrupt");
        fs::remove_dir_all(store.path().parent().unwrap()).unwrap();
    }

    #[test]
    fn failed_backup_is_retried_before_overwriting_state() {
        let store = test_store("retry");
        fs::create_dir(store.path()).unwrap();
        let loaded = store.load();
        assert!(store.save(&loaded).is_err());
        assert!(backups(&store).is_empty());
        fs::remove_dir(store.path()).unwrap();
        fs::write(store.path(), b"unreadable").unwrap();
        store.save(&loaded).unwrap();
        assert_eq!(fs::read(&backups(&store)[0]).unwrap(), b"unreadable");
        fs::remove_dir_all(store.path().parent().unwrap()).unwrap();
    }

    #[test]
    fn write_atomic_durable_cleans_up_temp_files_on_success_and_error() {
        let store = test_store("atomic");
        let dir = store.path().parent().unwrap();
        let tmp_count = || {
            fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
                .count()
        };

        write_atomic_durable(store.path(), br#"{"ok":true}"#).unwrap();
        assert_eq!(fs::read(store.path()).unwrap(), br#"{"ok":true}"#);
        assert_eq!(tmp_count(), 0);

        // Replacing a directory with a file fails rename; temp file must be cleaned up.
        let blocked = dir.join("dir_target");
        fs::create_dir(&blocked).unwrap();
        assert!(write_atomic_durable(&blocked, b"payload").is_err());
        assert_eq!(tmp_count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_persistent_store_sets_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let unique = format!(
            "gold-signal-bot-perms-{}-{}.json",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let path = std::env::temp_dir().join(unique);
        let store = PersistentStore::new(&path);

        store
            .save(&PersistentState::default())
            .expect("save state with private permissions");

        let mode = fs::metadata(&path)
            .expect("state metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn daily_fill_quota_scopes_to_ledger() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 9, 0, 0).unwrap();
        let mut fill = sample_signal("SIG-FILL", now, false, "LEGACY_A");
        fill.ledger_key = crate::models::LEDGER_LEGACY.to_string();
        let mut ftmo = sample_signal("SIG-FTMO", now, false, "SWFTMO_A");
        ftmo.ledger_key = crate::models::LEDGER_SWING_FTMO_FIXED.to_string();
        let signals = vec![fill, ftmo];

        assert_eq!(
            PersistentStore::count_live_fills_today_in_ledger(
                &signals,
                now,
                crate::models::LEDGER_LEGACY
            ),
            1
        );
        assert!(PersistentStore::has_reached_daily_quota_in_ledger(
            &signals,
            1,
            now,
            crate::models::LEDGER_LEGACY
        ));
        assert!(!PersistentStore::has_reached_daily_quota_in_ledger(
            &signals,
            1,
            now,
            crate::models::LEDGER_SWING_FTMO_FILTER
        ));
        assert_eq!(
            PersistentStore::count_live_fills_today_in_ledger(
                &signals,
                now,
                crate::models::LEDGER_SWING_FTMO_FIXED
            ),
            1
        );
    }

    #[test]
    fn daily_plan_sent_defaults_and_roundtrips() {
        let legacy: PersistentState = serde_json::from_str("{}").unwrap();
        assert!(legacy.daily_plan_sent.is_empty());

        let unique = format!(
            "gold-signal-bot-daily-plan-sent-{}-{}.json",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let path = std::env::temp_dir().join(unique);
        let store = PersistentStore::new(&path);
        let mut state = PersistentState::default();
        let at = DateTime::parse_from_rfc3339("2026-12-23T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        state
            .daily_plan_sent
            .insert("2026-12-23:0800".to_string(), at);
        store.save(&state).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.daily_plan_sent.get("2026-12-23:0800"), Some(&at));
        let _ = fs::remove_file(&path);
    }
}
