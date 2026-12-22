//! Refresh the ForexFactory calendar at 08:00 / 13:00 / 20:00 Vietnam time.
//!
//! The 08:00 daily scheduler also fetches the calendar, but it sleeps until the
//! next morning; this worker adds the two intraday milestones (and fills the
//! 08:00 slot after a late restart) so new/updated events appear in the
//! dashboard, session briefings and kill switch without waiting a day.
//!
//! It uses `merge_event_details` (not replace) so `actual` values collected by
//! the news-impact worker are not wiped.

use crate::api::AppState;
use crate::scheduler::DailyScheduler;
use chrono::{Datelike, Duration, Timelike, Utc, Weekday};
use tokio::time::{interval, Duration as TokioDuration};
use tracing::{info, warn};

const REFRESH_INTERVAL_SECS: u64 = 60;
const REFRESH_HOURS_VN: [u32; 3] = [8, 13, 20];

fn refresh_key(vn: chrono::DateTime<Utc>) -> String {
    format!("{}:{:02}", vn.format("%Y-%m-%d"), vn.hour())
}

/// Next week's ForexFactory calendar is usually available from Friday evening.
/// Merge it so the News tab has upcoming events before the weekend brief.
fn should_load_next_week(vn: chrono::DateTime<Utc>) -> bool {
    matches!(vn.weekday(), Weekday::Sat | Weekday::Sun)
        || (vn.weekday() == Weekday::Fri && vn.hour() >= 20)
}

/// Spawn the intraday calendar refresh worker.
pub fn spawn_news_refresh_worker(state: AppState) {
    tokio::spawn(async move {
        info!("📅 [News Calendar] Refresh worker khởi động (08:00 / 13:00 / 20:00 VN).");
        let scheduler = DailyScheduler::from_env();
        let mut ticker = interval(TokioDuration::from_secs(REFRESH_INTERVAL_SECS));
        let mut last_key: Option<String> = None;
        let mut startup_catchup_done = false;
        let mut startup_catchup_attempts = 0u32;

        loop {
            ticker.tick().await;
            let now = Utc::now();
            let vn = now + Duration::hours(7);
            if matches!(vn.weekday(), Weekday::Sat | Weekday::Sun) {
                continue;
            }

            let hour = vn.hour();
            let key = refresh_key(vn);
            let due = REFRESH_HOURS_VN.contains(&hour) && last_key.as_deref() != Some(&key);
            // If the bot starts after a slot (08/13/20), catch up once
            // immediately; do not wait for the next fixed hour.
            let startup_catchup =
                !startup_catchup_done && (8..22).contains(&hour) && startup_catchup_attempts < 5;
            if !due && !startup_catchup {
                continue;
            }

            match scheduler.fetch_economic_events_strict().await {
                Some(events) => {
                    let touched = {
                        let mut news = state.news_filter.write().await;
                        news.merge_event_details(&events)
                    };
                    info!(
                        "📅 [News Calendar] Refresh {} VN: {} events, {} merged/added.",
                        vn.format("%H:%M"),
                        events.len(),
                        touched
                    );
                    if should_load_next_week(vn) {
                        let next_week = scheduler.fetch_next_week_economic_events().await;
                        if !next_week.is_empty() {
                            let touched = {
                                let mut news = state.news_filter.write().await;
                                news.merge_event_details(&next_week)
                            };
                            info!(
                                "📅 [News Calendar] Đã merge {} sự kiện tuần tới ({} mới/cập nhật).",
                                next_week.len(),
                                touched
                            );
                        }
                    }
                    last_key = Some(key);
                    if startup_catchup {
                        startup_catchup_done = true;
                    }
                }
                None => {
                    warn!(
                        "⚠️ [News Calendar] Không refresh được lịch ForexFactory tại {} VN; giữ lịch cũ.",
                        vn.format("%H:%M")
                    );
                    if startup_catchup {
                        startup_catchup_attempts += 1;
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

    #[test]
    fn refreshes_at_required_vietnam_hours() {
        assert_eq!(REFRESH_HOURS_VN, [8, 13, 20]);
    }

    #[test]
    fn next_week_loads_from_friday_evening() {
        let friday_19 = Utc
            .with_ymd_and_hms(2026, 11, 27, 19, 0, 0)
            .single()
            .expect("valid");
        let friday_20 = Utc
            .with_ymd_and_hms(2026, 11, 27, 20, 0, 0)
            .single()
            .expect("valid");
        assert!(!should_load_next_week(friday_19));
        assert!(should_load_next_week(friday_20));
        assert!(should_load_next_week(
            Utc.with_ymd_and_hms(2026, 11, 28, 3, 0, 0)
                .single()
                .expect("valid")
        ));
    }

    #[test]
    fn refresh_key_is_unique_per_hour_and_day() {
        let first = Utc
            .with_ymd_and_hms(2026, 11, 26, 6, 0, 0)
            .single()
            .expect("valid time");
        let second = first + Duration::hours(1);
        assert_ne!(refresh_key(first), refresh_key(second));
        assert_ne!(refresh_key(first), refresh_key(first + Duration::days(1)));
        assert_eq!(
            refresh_key(first),
            refresh_key(first + Duration::minutes(45))
        );
    }
}
