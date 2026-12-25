//! Daily plan anchor: one frozen scenario set per session-relative VN slot.
//!
//! The daily view and the scanner share the same levels for a slot. A refresh
//! must not re-anchor the plan to the latest price; only a new slot (or an
//! explicit invalidation) may replace it.
//!
//! Slots are DST-aware:
//! - 08:00 VN morning slot (fixed)
//! - 30 minutes before London open
//! - 30 minutes before NYSE open
//!
//! Winter: 08:00 / 14:30 / 21:00 VN. Summer: 08:00 / 13:30 / 20:00 VN.

use crate::models::{Candle, Timeframe};
use crate::scenarios::ScenarioResponse;
use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc, Weekday};
use chrono_tz::{America::New_York, Europe::London};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::warn;

pub const MORNING_HOUR_VN: u32 = 8;
pub const DEFAULT_SESSION_LEAD_MINUTES: i64 = 30;
/// The Daily View waits for the first M15 bar that closes after the nominal
/// slot (14:30 slot -> 14:30 bar closes 14:45). This gives it the freshest
/// complete bar instead of the 13:45 bar.
pub const SLOT_DATA_DELAY_MINUTES: i64 = 15;

/// True when weekday plan scenarios are complete enough to send as the daily plan.
/// A fallback `no_data` / empty PRIMARY response must never be sent as a plan.
pub fn scenarios_ready(scenarios: &ScenarioResponse) -> bool {
    scenarios.status == "ok"
        && scenarios
            .scenarios
            .iter()
            .any(|scenario| scenario.role.eq_ignore_ascii_case("PRIMARY"))
}

/// Scheduler readiness: scenarios must belong to the current morning (08:00 VN)
/// slot, not the previous session's frozen plan when waking a few ms early.
pub fn morning_plan_ready(scenarios: &ScenarioResponse, slot: &PlanSlot) -> bool {
    if !slot.key.ends_with(":0800") || !scenarios_ready(scenarios) {
        return false;
    }
    DateTime::parse_from_rfc3339(scenarios.generated_at.trim())
        .map(|at| at.with_timezone(&Utc) == slot.generated_at)
        .unwrap_or(false)
}

/// Open time (ms) of the latest M15 bar that has closed at `now`.
pub fn last_closed_m15_open_ms(now: DateTime<Utc>) -> i64 {
    let step = Timeframe::M15.duration_millis();
    now.timestamp_millis().div_euclid(step) * step - step
}

/// `candles` already contains the latest closed M15 bar for `now`.
pub fn candles_include_last_closed_m15(candles: &[Candle], now: DateTime<Utc>) -> bool {
    let Some(last) = candles.last() else {
        return false;
    };
    let expected_open = last_closed_m15_open_ms(now);
    // Exact match rejects both a stale last bar and a forming bar that opened
    // after the latest close. A forming bar must never be treated as closed.
    last.timeframe == Timeframe::M15
        && last.timestamp == expected_open
        && last
            .timestamp
            .saturating_add(Timeframe::M15.duration_millis())
            <= now.timestamp_millis()
}

/// Candles closed by the first M15 close after `slot_time`, plus a hard check
/// that the expected bar is present. Used to freeze a Daily View plan with the
/// freshest complete bar, not the bar of a late restart.
pub fn candles_closed_by_slot(candles: &[Candle], slot_time: DateTime<Utc>) -> Option<Vec<Candle>> {
    let step = Timeframe::M15.duration_millis();
    let data_ready_ms = slot_time.timestamp_millis() + SLOT_DATA_DELAY_MINUTES * 60 * 1000;
    let expected_open = data_ready_ms.div_euclid(step) * step - step;
    let closed: Vec<Candle> = candles
        .iter()
        .filter(|candle| {
            candle.timeframe == Timeframe::M15 && candle.timestamp + step <= data_ready_ms
        })
        .cloned()
        .collect();
    let last = closed.last()?;
    (last.timestamp == expected_open).then_some(closed)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyPlan {
    /// `YYYY-MM-DD:HHMM` in Vietnam time.
    pub slot_key: String,
    pub generated_at: DateTime<Utc>,
    pub valid_until: DateTime<Utc>,
    /// Morning | London brief | New York brief (best-effort for old files).
    #[serde(default)]
    pub session_label: String,
    pub scenarios: ScenarioResponse,
}

#[derive(Debug, Clone)]
pub struct DailyPlanStore {
    path: PathBuf,
}

impl DailyPlanStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn from_env() -> Self {
        let path =
            std::env::var("DAILY_PLAN_PATH").unwrap_or_else(|_| "data/daily_plan.json".to_string());
        Self::new(path)
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn load(&self) -> Option<DailyPlan> {
        let content = fs::read_to_string(&self.path).ok()?;
        match serde_json::from_str::<DailyPlan>(&content) {
            Ok(plan) => Some(plan),
            Err(err) => {
                warn!(
                    "⚠️ [DailyPlan] File {} không hợp lệ ({}), bỏ qua.",
                    self.path.display(),
                    err
                );
                None
            }
        }
    }

    pub fn save(&self, plan: &DailyPlan) -> Result<(), String> {
        static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        // Unique temp names: market view and daily-signal workers can freeze the
        // same slot concurrently. A shared temp path made one rename lose ENOENT.
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = self
            .path
            .with_extension(format!("json.tmp.{}.{}", std::process::id(), counter));
        let payload = serde_json::to_string_pretty(plan).map_err(|err| err.to_string())?;
        fs::write(&temp, payload).map_err(|err| err.to_string())?;
        fs::rename(&temp, &self.path).map_err(|err| err.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanSlot {
    pub key: String,
    pub generated_at: DateTime<Utc>,
    pub valid_until: DateTime<Utc>,
    /// Nominal slot HH:MM in Vietnam time (plan anchor).
    pub label: String,
    /// First M15 close after the slot — the data cut actually used.
    pub data_at: DateTime<Utc>,
    /// HH:MM in Vietnam time of `data_at` (user-facing Daily View time).
    pub data_label: String,
    /// Morning | London brief | New York brief.
    pub session_label: String,
}

fn session_open_utc(
    date: NaiveDate,
    timezone: chrono_tz::Tz,
    hour: u32,
    minute: u32,
) -> Option<DateTime<Utc>> {
    timezone
        .with_ymd_and_hms(date.year(), date.month(), date.day(), hour, minute, 0)
        .single()
        .map(|local| local.with_timezone(&Utc))
}

/// Session-relative slots for one Vietnam calendar date, sorted by time.
fn slots_for_vn_date(date: NaiveDate, lead_minutes: i64) -> Vec<PlanSlot> {
    if matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
        return Vec::new();
    }
    let lead = lead_minutes.max(0);
    let mut raw: Vec<(DateTime<Utc>, String, String)> = Vec::new();

    // 08:00 VN morning slot.
    if let Some(local) = date.and_hms_opt(MORNING_HOUR_VN, 0, 0) {
        let generated_at = Utc.from_utc_datetime(&local) - Duration::hours(7);
        raw.push((
            generated_at,
            format!("{MORNING_HOUR_VN:02}:00"),
            "Morning".to_string(),
        ));
    }

    // London open 08:00 Europe/London.
    if let Some(open) = session_open_utc(date, London, 8, 0) {
        let generated_at = open - Duration::minutes(lead);
        let vn = generated_at + Duration::hours(7);
        raw.push((
            generated_at,
            vn.format("%H:%M").to_string(),
            "London brief".to_string(),
        ));
    }

    // NYSE open 09:30 America/New_York.
    if let Some(open) = session_open_utc(date, New_York, 9, 30) {
        let generated_at = open - Duration::minutes(lead);
        let vn = generated_at + Duration::hours(7);
        raw.push((
            generated_at,
            vn.format("%H:%M").to_string(),
            "New York brief".to_string(),
        ));
    }

    raw.sort_by_key(|(generated_at, _, _)| *generated_at);
    raw.dedup_by_key(|(generated_at, _, _)| *generated_at);

    raw.into_iter()
        .map(|(generated_at, label, session_label)| {
            let vn = generated_at + Duration::hours(7);
            let data_at = generated_at + Duration::minutes(SLOT_DATA_DELAY_MINUTES);
            PlanSlot {
                key: format!("{}:{}", vn.format("%Y-%m-%d"), vn.format("%H%M")),
                generated_at,
                // Filled by the caller with the next slot; keep a safe fallback.
                valid_until: generated_at + Duration::hours(1),
                label,
                data_at,
                data_label: (data_at + Duration::hours(7)).format("%H:%M").to_string(),
                session_label,
            }
        })
        .collect()
}

/// Next session-relative slot strictly after `after`.
pub fn next_slot_with_lead(after: DateTime<Utc>, lead_minutes: i64) -> DateTime<Utc> {
    let vn_date = (after + Duration::hours(7)).date_naive();
    for day_offset in 0..=12 {
        let date = vn_date + Duration::days(day_offset);
        for slot in slots_for_vn_date(date, lead_minutes) {
            if slot.generated_at > after {
                return slot.generated_at;
            }
        }
    }
    after + Duration::hours(1)
}

pub fn next_slot(after: DateTime<Utc>) -> DateTime<Utc> {
    next_slot_with_lead(after, DEFAULT_SESSION_LEAD_MINUTES)
}

/// Latest weekday slot at or before `now` (Vietnam time), DST-aware.
pub fn current_slot_with_lead(now: DateTime<Utc>, lead_minutes: i64) -> PlanSlot {
    let vn_date = (now + Duration::hours(7)).date_naive();
    for day_offset in 0..=12 {
        let date = vn_date - Duration::days(day_offset);
        let mut slots = slots_for_vn_date(date, lead_minutes);
        slots.sort_by_key(|slot| slot.generated_at);
        for mut slot in slots.into_iter().rev() {
            if slot.generated_at <= now {
                slot.valid_until = next_slot_with_lead(slot.generated_at, lead_minutes);
                return slot;
            }
        }
    }
    PlanSlot {
        key: format!(
            "{}:{}",
            vn_date.format("%Y-%m-%d"),
            (now + Duration::hours(7)).format("%H%M")
        ),
        generated_at: now,
        valid_until: now + Duration::hours(1),
        label: (now + Duration::hours(7)).format("%H:%M").to_string(),
        data_at: now,
        data_label: (now + Duration::hours(7)).format("%H:%M").to_string(),
        session_label: "Unknown".to_string(),
    }
}

pub fn current_slot(now: DateTime<Utc>) -> PlanSlot {
    current_slot_with_lead(now, DEFAULT_SESSION_LEAD_MINUTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).single().unwrap()
    }

    #[test]
    fn weekday_morning_uses_previous_new_york_slot() {
        // Monday 06:00 VN = Sunday 23:00 UTC -> Friday 21:00 VN slot.
        let slot = current_slot_with_lead(utc(2026, 11, 22, 23, 0), 30);
        assert_eq!(slot.key, "2026-11-20:2100");
        assert_eq!(slot.session_label, "New York brief");
        assert_eq!(slot.valid_until, utc(2026, 11, 23, 1, 0)); // Monday 08:00 VN = 01:00 UTC
    }

    #[test]
    fn monday_after_open_uses_monday_morning_slot() {
        // Monday 08:01 VN = Monday 01:01 UTC.
        let slot = current_slot_with_lead(utc(2026, 11, 23, 1, 1), 30);
        assert_eq!(slot.key, "2026-11-23:0800");
        assert_eq!(slot.session_label, "Morning");
        assert_eq!(slot.label, "08:00");
        assert_eq!(slot.data_label, "08:15");
        assert_eq!(slot.valid_until, utc(2026, 11, 23, 7, 30)); // 14:30 VN
    }

    #[test]
    fn winter_london_and_new_york_slots_are_1430_and_2100_vn() {
        // 2026-11-26 07:30 UTC = 14:30 VN (London slot).
        let london = current_slot_with_lead(utc(2026, 11, 26, 7, 30), 30);
        assert_eq!(london.key, "2026-11-26:1430");
        assert_eq!(london.session_label, "London brief");
        assert_eq!(london.label, "14:30");
        assert_eq!(london.data_label, "14:45");

        // 2026-11-26 14:00 UTC = 21:00 VN (NYSE slot).
        let new_york = current_slot_with_lead(utc(2026, 11, 26, 14, 0), 30);
        assert_eq!(new_york.key, "2026-11-26:2100");
        assert_eq!(new_york.session_label, "New York brief");
        assert_eq!(new_york.label, "21:00");
        assert_eq!(new_york.data_label, "21:15");
        assert_eq!(new_york.valid_until, utc(2026, 11, 27, 1, 0)); // next 08:00 VN = 01:00 UTC
    }

    #[test]
    fn summer_slots_follow_dst() {
        // 2026-07-15 06:30 UTC = 13:30 VN (London slot in BST).
        let london = current_slot_with_lead(utc(2026, 7, 15, 6, 30), 30);
        assert_eq!(london.key, "2026-07-15:1330");
        assert_eq!(london.session_label, "London brief");
        assert_eq!(london.label, "13:30");
        assert_eq!(london.data_label, "13:45");

        // 2026-07-15 13:00 UTC = 20:00 VN (NYSE slot in EDT).
        let new_york = current_slot_with_lead(utc(2026, 7, 15, 13, 0), 30);
        assert_eq!(new_york.key, "2026-07-15:2000");
        assert_eq!(new_york.session_label, "New York brief");
        assert_eq!(new_york.label, "20:00");
        assert_eq!(new_york.data_label, "20:15");
    }

    #[test]
    fn friday_evening_keeps_the_new_york_slot_until_monday() {
        // Friday 20:00 VN = Friday 13:00 UTC -> still the 14:30 London slot.
        let slot = current_slot_with_lead(utc(2026, 11, 20, 13, 0), 30);
        assert_eq!(slot.key, "2026-11-20:1430");
        assert_eq!(slot.valid_until, utc(2026, 11, 20, 14, 0)); // 21:00 VN

        // Saturday 03:00 VN = Friday 20:00 UTC -> Friday 21:00 slot.
        let slot = current_slot_with_lead(utc(2026, 11, 20, 20, 0), 30);
        assert_eq!(slot.key, "2026-11-20:2100");
        assert_eq!(slot.valid_until, utc(2026, 11, 23, 1, 0)); // Monday 08:00 VN = 01:00 UTC
    }

    #[test]
    fn next_slot_crosses_the_weekend() {
        // Friday 20:30 VN -> Monday 08:00 VN.
        let next = next_slot_with_lead(utc(2026, 11, 20, 13, 30), 60);
        assert_eq!(next, utc(2026, 11, 23, 1, 0));
    }

    fn candle_at(y: i32, m: u32, d: u32, h: u32, min: u32) -> Candle {
        Candle {
            timestamp: utc(y, m, d, h, min).timestamp_millis(),
            open: 3660.0,
            high: 3665.0,
            low: 3655.0,
            close: 3662.0,
            volume: 100.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }
    }

    #[test]
    fn slot_snapshot_uses_the_first_m15_close_after_the_slot() {
        let candles = vec![
            candle_at(2026, 11, 30, 13, 30),
            candle_at(2026, 11, 30, 13, 45),
            candle_at(2026, 11, 30, 14, 0),
            candle_at(2026, 11, 30, 14, 15),
        ];
        let slot = candles_closed_by_slot(&candles, utc(2026, 11, 30, 14, 0)).unwrap();
        assert_eq!(slot.len(), 3);
        assert_eq!(
            slot.last().map(|c| c.timestamp),
            Some(utc(2026, 11, 30, 14, 0).timestamp_millis())
        );
    }

    #[test]
    fn slot_snapshot_requires_m15_even_at_the_exact_slot_timestamp() {
        let slot = utc(2026, 11, 30, 14, 0);
        let mut hourly = candle_at(2026, 11, 30, 14, 0);
        hourly.timeframe = Timeframe::H1;
        let mut candles = vec![candle_at(2026, 11, 30, 13, 45), hourly];
        assert!(candles_closed_by_slot(&candles, slot).is_none());

        candles.push(candle_at(2026, 11, 30, 14, 0));
        let snapshot = candles_closed_by_slot(&candles, slot).unwrap();
        assert_eq!(snapshot.len(), 2);
        assert!(snapshot.iter().all(|c| c.timeframe == Timeframe::M15));
    }

    #[test]
    fn slot_snapshot_rejects_a_missing_slot_bar() {
        let candles = vec![
            candle_at(2026, 11, 30, 13, 30),
            candle_at(2026, 11, 30, 13, 45),
        ];
        assert!(candles_closed_by_slot(&candles, utc(2026, 11, 30, 14, 0)).is_none());
    }

    #[test]
    fn scenarios_ready_requires_ok_and_primary() {
        let mut response = ScenarioResponse {
            status: "no_data".to_string(),
            generated_at: String::new(),
            price: None,
            source: String::new(),
            volume_source: String::new(),
            market: None,
            scenarios: Vec::new(),
            warnings: vec!["Chờ nến M15 đóng".to_string()],
        };
        assert!(!scenarios_ready(&response));
        response.status = "ok".to_string();
        response.scenarios.push(crate::scenarios::Scenario {
            id: "bearish_breakdown".to_string(),
            name: "Bearish breakdown".to_string(),
            bias: "BEARISH".to_string(),
            trigger: "close below".to_string(),
            condition: String::new(),
            entry: Some(3581.0),
            stop_loss: Some(3601.0),
            take_profit_1: Some(3561.0),
            take_profit_2: Some(3531.0),
            risk_reward: Some(2.5),
            trigger_price: Some(3581.0),
            trigger_direction: "BELOW".to_string(),
            trigger_timeframe: "M15".to_string(),
            invalidation: String::new(),
            confidence: 85,
            macro_alignment: "ALIGNED".to_string(),
            valid: true,
            role: "PRIMARY".to_string(),
            priority: 90,
            notes: Vec::new(),
        });
        assert!(scenarios_ready(&response));

        let morning = current_slot_with_lead(utc(2026, 12, 23, 1, 0), 30);
        assert_eq!(morning.key, "2026-12-23:0800");
        response.generated_at = morning.generated_at.to_rfc3339();
        assert!(morning_plan_ready(&response, &morning));
        let previous = current_slot_with_lead(utc(2026, 12, 23, 0, 59), 30);
        assert_ne!(previous.key, morning.key);
        let mut stale = response.clone();
        stale.generated_at = previous.generated_at.to_rfc3339();
        assert!(!morning_plan_ready(&stale, &morning));
        assert!(!morning_plan_ready(&response, &previous));
    }

    #[test]
    fn last_closed_m15_open_tracks_brief_and_scan_offsets() {
        assert_eq!(
            last_closed_m15_open_ms(utc(2026, 11, 30, 14, 10)),
            utc(2026, 11, 30, 13, 45).timestamp_millis()
        );
        assert_eq!(
            last_closed_m15_open_ms(utc(2026, 11, 30, 14, 30)),
            utc(2026, 11, 30, 14, 15).timestamp_millis()
        );
        assert!(candles_include_last_closed_m15(
            &[candle_at(2026, 11, 30, 13, 45)],
            utc(2026, 11, 30, 14, 10)
        ));
        assert!(!candles_include_last_closed_m15(
            &[candle_at(2026, 11, 30, 13, 30)],
            utc(2026, 11, 30, 14, 10)
        ));
        let mut hourly = candle_at(2026, 11, 30, 13, 45);
        hourly.timeframe = Timeframe::H1;
        assert!(!candles_include_last_closed_m15(
            &[hourly],
            utc(2026, 11, 30, 14, 10)
        ));
        // A forming 14:00 bar must not pass just because it is newer.
        assert!(!candles_include_last_closed_m15(
            &[
                candle_at(2026, 11, 30, 13, 45),
                candle_at(2026, 11, 30, 14, 0)
            ],
            utc(2026, 11, 30, 14, 10)
        ));
    }
}
