use crate::analyzer::GoldMarketAnalyzer;
use crate::api::{persist_state, AppState};
use crate::models::{Candle, EconomicEvent, MacroBias, Timeframe, ZoneType};
use crate::news_filter::ImpactLevel;
use crate::storage::PersistentStore;
use chrono::{DateTime, Datelike, Duration, LocalResult, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
use tracing::{info, warn};

/// Phiên giao dịch chính có briefing đi kèm Daily View.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TradingSession {
    Morning,
    London,
    NewYork,
}

impl TradingSession {
    pub fn code(&self) -> &'static str {
        match self {
            TradingSession::Morning => "MORNING",
            TradingSession::London => "LONDON",
            TradingSession::NewYork => "NEW_YORK",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            TradingSession::Morning => "PHIÊN SÁNG (ASIA)",
            TradingSession::London => "PHIÊN ÂU (LONDON)",
            TradingSession::NewYork => "PHIÊN MỸ (NEW YORK)",
        }
    }

    pub fn timezone(&self) -> Tz {
        match self {
            TradingSession::Morning => chrono_tz::Asia::Ho_Chi_Minh,
            TradingSession::London => chrono_tz::Europe::London,
            TradingSession::NewYork => chrono_tz::America::New_York,
        }
    }
}

/// Một briefing đã đến giờ gửi (chưa xét gửi thành công hay chưa).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDue {
    pub session: TradingSession,
    pub dedup_key: String,
    pub alert_utc: DateTime<Utc>,
    pub open_utc: DateTime<Utc>,
    pub open_local_label: String,
    pub open_vn_label: String,
}

/// Vùng S/R hiển thị trong brief. `touch_count` là số **cụm nến chạm vùng**
/// có close bật lại, không phải số pivot.
#[derive(Debug, Clone)]
pub struct BriefZone {
    pub level_type: ZoneType,
    pub price: f64,
    pub min_price: f64,
    pub max_price: f64,
    pub touch_count: usize,
    pub timeframe: Timeframe,
    pub last_touch: Option<DateTime<Utc>>,
    /// Lần test gần nhất chưa close bật ra khỏi vùng.
    pub testing_now: bool,
}

/// Nội dung briefing trước phiên gửi tới Telegram.
#[derive(Debug, Clone)]
pub struct SessionBriefing {
    pub session: TradingSession,
    pub dedup_key: String,
    pub open_local_label: String,
    pub open_vn_label: String,
    pub lead_minutes: i64,
    pub manual_at: Option<DateTime<Utc>>,
    pub current_price: f64,
    pub data_source: String,
    pub data_as_of_label: String,
    /// NY-only: FX open / US data / NYSE open labels.
    pub session_timing_note: Option<String>,
    pub ema50: f64,
    pub ema200: f64,
    pub trend_bias: MacroBias,
    pub nearest_support: Option<BriefZone>,
    pub nearest_resistance: Option<BriefZone>,
    pub upcoming_events: Vec<EconomicEvent>,
    pub signals_today: usize,
}

/// Every Daily View slot gets a briefing 10 minutes later, so the paired
/// messages stay close without the brief arriving before the Daily View.
/// London/New York: with the default 30-minute daily lead this puts the brief
/// 5 minutes before the session open.
pub const SESSION_BRIEF_AFTER_DAILY_MINUTES: i64 = 10;
/// Allow the brief to wait for a slightly late Daily View without losing the
/// whole session.
pub const SESSION_BRIEF_WINDOW_MINUTES: i64 = 20;

/// The 08:00 VN Morning Daily View has no exchange open to anchor to, so its
/// briefing is fixed 10 minutes after the Daily slot.
pub const MORNING_OPEN_HOUR_VN: u32 = 8;
pub const MORNING_OPEN_MINUTE_VN: u32 = 0;

/// Brief S/R uses the last 12h of M15 bars (current session) instead of the
/// scanner's 30-bar signal lookback. 96 bars pulled in Friday touches on a
/// Monday and produced 5 touches for the 3661 zone; 48 bars gives the 3
/// current-session tests.
pub const BRIEF_SR_LOOKBACK: usize = 48;
const BRIEF_ATR_PERIOD: usize = 14;
/// Zone half-width: 0.40 × ATR(M15), clamped to 2.5–8.0 USD.
const BRIEF_ATR_FRACTION: f64 = 0.40;
const M15_MS: i64 = 15 * 60 * 1000;

/// Daily lead minus the slot data delay and the gap after the Daily View.
/// Default: 60 - 15 - 10 = 35 minutes before the session open.
pub fn brief_lead_minutes(daily_lead_minutes: i64) -> i64 {
    (daily_lead_minutes
        - crate::daily_plan::SLOT_DATA_DELAY_MINUTES
        - SESSION_BRIEF_AFTER_DAILY_MINUTES)
        .max(0)
}

/// Trả về các briefing đang nằm trong cửa sổ gửi và chưa gửi.
///
/// Morning is the fixed 08:25 VN follow-up to the 08:15 Daily View.
/// London uses its FX open 08:00 local; New York uses the NYSE open 09:30
/// local, minus the configured brief lead, so they are DST-aware
/// (London GMT/BST, New York EST/EDT). New York uses the same 09:30 NYSE
/// anchor as the Daily Plan so the brief always follows it.
pub fn check_due_session_alerts(
    now_utc: DateTime<Utc>,
    lead_minutes: i64,
    sent_keys: &[String],
) -> Vec<SessionDue> {
    let lead = lead_minutes.max(0);
    let mut due = Vec::new();

    for session in [
        TradingSession::Morning,
        TradingSession::London,
        TradingSession::NewYork,
    ] {
        let date = now_utc.with_timezone(&session.timezone()).date_naive();
        if let Some(alert) = session_for_date(session, date, lead) {
            if now_utc >= alert.alert_utc
                && now_utc < alert.alert_utc + Duration::minutes(SESSION_BRIEF_WINDOW_MINUTES)
                && !PersistentStore::has_sent_session_alert(sent_keys, &alert.dedup_key)
            {
                due.push(alert);
            }
        }
    }
    due
}

fn session_for_date(
    session: TradingSession,
    local_date: chrono::NaiveDate,
    lead: i64,
) -> Option<SessionDue> {
    if matches!(local_date.weekday(), Weekday::Sat | Weekday::Sun) {
        return None;
    }
    let tz = session.timezone();
    let (open_hour, open_minute) = match session {
        TradingSession::Morning => (MORNING_OPEN_HOUR_VN, MORNING_OPEN_MINUTE_VN),
        TradingSession::London => (8, 0),
        TradingSession::NewYork => (9, 30),
    };
    let naive_open = local_date.and_hms_opt(open_hour, open_minute, 0)?;

    let open_local = match tz.from_local_datetime(&naive_open) {
        LocalResult::Single(datetime) => datetime,
        // Thời điểm mở phiên không nằm trong khoảng DST gap thực tế; nếu có,
        // chọn mốc sớm nhất để hành vi vẫn deterministic.
        LocalResult::Ambiguous(earliest, _latest) => earliest,
        LocalResult::None => return None,
    };

    let open_utc = open_local.with_timezone(&Utc);
    let alert_utc = match session {
        // Morning has no exchange open: Daily View at 08:15, brief 10m later.
        TradingSession::Morning => {
            open_utc
                + Duration::minutes(
                    crate::daily_plan::SLOT_DATA_DELAY_MINUTES + SESSION_BRIEF_AFTER_DAILY_MINUTES,
                )
        }
        _ => open_utc - Duration::minutes(lead),
    };

    let dedup_key = format!(
        "SESSION_{}_{}",
        session.code(),
        local_date.format("%Y-%m-%d")
    );
    let open_local_label = format!(
        "{} {} ({})",
        open_local.format("%H:%M"),
        tz.name(),
        open_local.format("%Z")
    );
    let open_vn_label = format!(
        "{} VN (UTC+7)",
        (open_utc + Duration::hours(7)).format("%H:%M")
    );

    Some(SessionDue {
        session,
        dedup_key,
        alert_utc,
        open_utc,
        open_local_label,
        open_vn_label,
    })
}

// Serialize check, delivery and recording without locking market data during I/O.
static DISPATCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, PartialEq)]
pub(crate) enum DispatchError {
    Conflict(&'static str),
    Telegram,
    Persistence(i64),
}

fn manual_session(
    now: DateTime<Utc>,
    session: TradingSession,
    config: &crate::models::BotConfig,
    sent: &[String],
    daily: &std::collections::HashMap<String, DateTime<Utc>>,
) -> Result<SessionDue, DispatchError> {
    use DispatchError::Conflict;
    let date = now
        .with_timezone(&chrono_tz::Asia::Ho_Chi_Minh)
        .date_naive();
    let lead = config.session_alert_lead_minutes;
    let due =
        session_for_date(session, date, brief_lead_minutes(lead)).ok_or(Conflict("Weekend"))?;
    if PersistentStore::has_sent_session_alert(sent, &due.dedup_key) {
        return Err(Conflict("Session already sent"));
    }
    if config.timeframe != Timeframe::M15 {
        return Err(Conflict("M15 timeframe required"));
    }
    let slot = crate::daily_plan::current_slot_with_lead(due.open_utc, lead);
    if !daily.contains_key(&slot.key) {
        return Err(Conflict("Matching Daily View missing"));
    }
    Ok(due)
}

pub(crate) async fn send_manual(
    state: &AppState,
    session: TradingSession,
) -> Result<(String, i64), DispatchError> {
    let _guard = DISPATCH.lock().await;
    let config = state.config.read().await.clone();
    let now = Utc::now();
    let due = manual_session(
        now,
        session,
        &config,
        &state.sent_session_alerts.read().await,
        &*state.daily_view_sent.read().await,
    )?;
    let id = dispatch_briefing(
        state,
        &due,
        now,
        brief_lead_minutes(config.session_alert_lead_minutes),
        true,
    )
    .await?;
    Ok((due.dedup_key, id))
}

/// Quét briefing đến giờ, gửi Telegram và lưu dedup key bền vững.
/// Trả về số briefing đã gửi thành công.
pub async fn evaluate_and_dispatch(state: &AppState) -> usize {
    let _guard = DISPATCH.lock().await;
    let config = state.config.read().await.clone();
    if !config.session_alerts_enabled {
        return 0;
    }

    let now = Utc::now();
    if PersistentStore::is_market_closed_weekend(now) {
        return 0;
    }
    let sent_keys = state.sent_session_alerts.read().await.clone();
    // Keep the Daily View lead for the daily plan, but send the session brief
    // 10 minutes later so it can never arrive before the Daily View.
    let brief_lead_minutes = brief_lead_minutes(config.session_alert_lead_minutes);
    let due_alerts = check_due_session_alerts(now, brief_lead_minutes, &sent_keys);
    if due_alerts.is_empty() {
        return 0;
    }

    // Never send a session brief before its Daily View. The Daily View may be
    // delayed by the slot-time plan guard, so check the persisted sent map at
    // the actual brief time instead of assuming the 10-minute gap was enough.
    if config.market_view_telegram_enabled {
        let daily_slot =
            crate::daily_plan::current_slot_with_lead(now, config.session_alert_lead_minutes);
        let daily_sent = state.daily_view_sent.read().await;
        let Some(sent_at) = daily_sent.get(&daily_slot.key).copied() else {
            info!(
                "⏳ [Session Alert] Chờ Daily View {} VN trước khi gửi brief {}.",
                daily_slot.data_label,
                due_alerts
                    .iter()
                    .map(|due| due.session.display_name())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            return 0;
        };
        let earliest_brief = sent_at + Duration::minutes(SESSION_BRIEF_AFTER_DAILY_MINUTES);
        if now < earliest_brief {
            info!(
                "⏳ [Session Alert] Chờ đủ {} phút sau Daily View {} VN trước khi gửi brief.",
                SESSION_BRIEF_AFTER_DAILY_MINUTES, daily_slot.data_label
            );
            return 0;
        }
    }

    let mut sent_count = 0;
    for due in due_alerts {
        match dispatch_briefing(state, &due, now, brief_lead_minutes, false).await {
            Ok(_) | Err(DispatchError::Persistence(_)) => sent_count += 1,
            Err(error) => warn!("[Session Alert] {}: {:?}", due.dedup_key, error),
        }
    }
    sent_count
}

fn fresh_candle<'a>(
    candles: &'a [Candle],
    data_source: &str,
    now: DateTime<Utc>,
) -> Result<&'a Candle, DispatchError> {
    candles
        .last()
        .filter(|last| {
            data_source != "FALLBACK_SEED"
                && last.timeframe == Timeframe::M15
                && last_closed_m15_is_loaded(candles, now)
        })
        .ok_or(DispatchError::Conflict(
            "Latest closed M15 candle unavailable or stale",
        ))
}

async fn dispatch_briefing(
    state: &AppState,
    due: &SessionDue,
    now: DateTime<Utc>,
    brief_lead_minutes: i64,
    manual: bool,
) -> Result<i64, DispatchError> {
    let candles = state.candles.read().await.clone();
    let live_price = *state.live_price.read().await;
    let data_source = state.active_data_source.read().await.clone();
    let signals = state.signals.read().await.clone();
    let calendar_events = state.news_filter.read().await.calendar_events.clone();
    let telegram = state.telegram.read().await.clone();

    let last_candle = fresh_candle(&candles, &data_source, now)?;
    let current_price = live_price.unwrap_or(last_candle.close);
    if !current_price.is_finite() || current_price <= 0.0 {
        return Err(DispatchError::Conflict("Invalid current price"));
    }
    let data_as_of =
        DateTime::<Utc>::from_timestamp_millis(last_candle.timestamp + M15_MS).unwrap_or(now);
    let data_as_of_label = format!(
        "{} VN ({} UTC)",
        (data_as_of + Duration::hours(7)).format("%H:%M"),
        data_as_of.format("%H:%M")
    );

    let (supports, resistances) = detect_brief_zones(&candles);
    let ema50 = GoldMarketAnalyzer::calculate_ema(&candles, 50);
    let ema200 = GoldMarketAnalyzer::calculate_ema(&candles, 200);
    let trend_bias = GoldMarketAnalyzer::detect_ema_trend_bias(&candles);
    let signals_today = PersistentStore::count_live_signals_today(&signals, now);
    let upcoming_events = collect_upcoming_high_impact_events(&calendar_events, now);

    let session_timing_note = match due.session {
        TradingSession::NewYork => {
            let fx_open = due.open_utc - Duration::minutes(90) + Duration::hours(7);
            let data = due.open_utc - Duration::minutes(60) + Duration::hours(7);
            let nyse = due.open_utc + Duration::hours(7);
            Some(format!(
                "FX NY mở {} · Tin Mỹ {} · NYSE {}",
                fx_open.format("%H:%M"),
                data.format("%H:%M"),
                nyse.format("%H:%M")
            ))
        }
        _ => None,
    };
    let briefing = SessionBriefing {
        session: due.session,
        dedup_key: due.dedup_key.clone(),
        open_local_label: due.open_local_label.clone(),
        open_vn_label: due.open_vn_label.clone(),
        lead_minutes: brief_lead_minutes,
        manual_at: manual.then_some(now),
        current_price,
        data_source,
        data_as_of_label,
        session_timing_note,
        ema50,
        ema200,
        trend_bias,
        nearest_support: nearest_brief_support(&supports, current_price),
        nearest_resistance: nearest_brief_resistance(&resistances, current_price),
        upcoming_events,
        signals_today,
    };

    info!(
        "🌍 [Session Alert] {} | data_as_of={} | support={:?} | resistance={:?}",
        due.dedup_key,
        briefing.data_as_of_label,
        briefing.nearest_support,
        briefing.nearest_resistance
    );

    let message_id = telegram
        .send_session_alert(&briefing)
        .await
        .map_err(|_| DispatchError::Telegram)?;
    {
        let mut keys = state.sent_session_alerts.write().await;
        keys.push(due.dedup_key.clone());
        PersistentStore::prune_session_alerts(&mut keys);
    }
    let mode = if manual { "MANUAL" } else { "AUTO" };
    info!(
        "[Session Alert] [{}] sent {} message_id={}",
        mode, due.dedup_key, message_id
    );
    if persist_state(state).await.is_err() {
        warn!(
            "[Session Alert] sent {} but persistence failed",
            due.dedup_key
        );
        return Err(DispatchError::Persistence(message_id));
    }
    Ok(message_id)
}

/// High-Impact USD events trong 12 giờ tới, sắp xếp sớm → muộn, tối đa 6 tin.
fn collect_upcoming_high_impact_events(
    events: &[EconomicEvent],
    now: DateTime<Utc>,
) -> Vec<EconomicEvent> {
    let horizon = now + Duration::hours(12);
    let mut upcoming: Vec<EconomicEvent> = events
        .iter()
        .filter(|event| {
            event.impact == ImpactLevel::High
                && event.currency.eq_ignore_ascii_case("USD")
                && event.scheduled_time >= now
                && event.scheduled_time <= horizon
        })
        .cloned()
        .collect();

    upcoming.sort_by_key(|event| event.scheduled_time);
    upcoming.truncate(6);
    upcoming
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TouchSide {
    Support,
    Resistance,
}

#[derive(Debug, Clone, Copy)]
struct TouchEpisode {
    low: f64,
    max_low: f64,
    high: f64,
    min_high: f64,
    last_bar_ms: i64,
    last_index: usize,
    rejected: bool,
    failed: bool,
}

/// ATR(14) trên nến đã đóng; dùng cho độ rộng vùng S/R của brief.
fn atr14(candles: &[Candle]) -> f64 {
    if candles.is_empty() {
        return 0.0;
    }
    let period = BRIEF_ATR_PERIOD.min(candles.len());
    let start = candles.len() - period;
    let mut sum = 0.0;
    let mut count = 0usize;

    for index in start..candles.len() {
        let candle = &candles[index];
        let previous_close = if index > 0 {
            candles[index - 1].close
        } else {
            candle.close
        };
        let true_range = (candle.high - candle.low)
            .max((candle.high - previous_close).abs())
            .max((candle.low - previous_close).abs());
        if true_range.is_finite() {
            sum += true_range;
            count += 1;
        }
    }

    if count == 0 {
        0.0
    } else {
        sum / count as f64
    }
}

/// Gom các nến **liên tiếp** có râu đi vào vùng thành một lần test.
/// Một lần test chỉ được tính khi có ít nhất một nến close bật ra khỏi vùng.
fn touch_episodes(
    candles: &[Candle],
    seed_min: f64,
    seed_max: f64,
    side: TouchSide,
) -> Vec<TouchEpisode> {
    let mut episodes: Vec<TouchEpisode> = Vec::new();
    let mut current: Option<TouchEpisode> = None;

    for (index, candle) in candles.iter().enumerate() {
        let touch = match side {
            TouchSide::Support => candle.low >= seed_min && candle.low <= seed_max,
            TouchSide::Resistance => candle.high >= seed_min && candle.high <= seed_max,
        };

        if touch {
            let (rejected, failed) = match side {
                TouchSide::Support => (candle.close > seed_max, candle.close < seed_min),
                TouchSide::Resistance => (candle.close < seed_min, candle.close > seed_max),
            };
            match current.as_mut() {
                Some(episode) => {
                    episode.low = episode.low.min(candle.low);
                    episode.max_low = episode.max_low.max(candle.low);
                    episode.high = episode.high.max(candle.high);
                    episode.min_high = episode.min_high.min(candle.high);
                    episode.last_bar_ms = candle.timestamp;
                    episode.last_index = index;
                    episode.rejected |= rejected;
                    episode.failed |= failed;
                }
                None => {
                    current = Some(TouchEpisode {
                        low: candle.low,
                        max_low: candle.low,
                        high: candle.high,
                        min_high: candle.high,
                        last_bar_ms: candle.timestamp,
                        last_index: index,
                        rejected,
                        failed,
                    });
                }
            }
        } else if let Some(episode) = current.take() {
            episodes.push(episode);
        }
    }

    if let Some(episode) = current {
        episodes.push(episode);
    }

    episodes
}

fn build_brief_zones(
    candles: &[Candle],
    raw_zones: &[crate::models::SupportResistanceZone],
    side: TouchSide,
    tolerance: f64,
) -> Vec<BriefZone> {
    let mut zones = Vec::new();

    for raw in raw_zones {
        let seed_min = raw.min_price - tolerance;
        let seed_max = raw.max_price + tolerance;
        let episodes = touch_episodes(candles, seed_min, seed_max, side);
        let rejected: Vec<&TouchEpisode> = episodes.iter().filter(|e| e.rejected).collect();
        if rejected.is_empty() {
            continue;
        }

        let (min_price, max_price) = match side {
            TouchSide::Support => (
                rejected.iter().map(|e| e.low).fold(f64::INFINITY, f64::min),
                rejected
                    .iter()
                    .map(|e| e.max_low)
                    .fold(f64::NEG_INFINITY, f64::max),
            ),
            TouchSide::Resistance => (
                rejected
                    .iter()
                    .map(|e| e.min_high)
                    .fold(f64::INFINITY, f64::min),
                rejected
                    .iter()
                    .map(|e| e.high)
                    .fold(f64::NEG_INFINITY, f64::max),
            ),
        };
        if !min_price.is_finite() || !max_price.is_finite() {
            continue;
        }

        let last_touch = rejected
            .iter()
            .map(|e| e.last_bar_ms)
            .max()
            .and_then(DateTime::<Utc>::from_timestamp_millis);
        let testing_now = episodes
            .last()
            .map(|e| e.last_index + 1 == candles.len() && !e.rejected && !e.failed)
            .unwrap_or(false);

        zones.push(BriefZone {
            level_type: match side {
                TouchSide::Support => ZoneType::Support,
                TouchSide::Resistance => ZoneType::Resistance,
            },
            price: (min_price + max_price) / 2.0,
            min_price,
            max_price,
            touch_count: rejected.len(),
            timeframe: raw.timeframe,
            last_touch,
            testing_now,
        });
    }

    zones
}

/// Brief dùng 48 nến M15 (~12h) và zone rộng theo ATR, không dùng
/// `lookback_period=30` của scanner. `touch_count` là số cụm test thật.
fn detect_brief_zones(candles: &[Candle]) -> (Vec<BriefZone>, Vec<BriefZone>) {
    let lookback = BRIEF_SR_LOOKBACK.min(candles.len());
    if lookback < 20 {
        return (Vec::new(), Vec::new());
    }
    let slice = &candles[candles.len() - lookback..];
    let atr = atr14(slice);
    let tolerance = (atr * BRIEF_ATR_FRACTION).clamp(2.5, 8.0);
    let (raw_supports, raw_resistances) =
        GoldMarketAnalyzer::detect_dynamic_sr_zones(slice, lookback, tolerance);

    (
        build_brief_zones(slice, &raw_supports, TouchSide::Support, tolerance),
        build_brief_zones(slice, &raw_resistances, TouchSide::Resistance, tolerance),
    )
}

/// Hỗ trợ gần nhất: vùng có đáy dưới hoặc chứa giá hiện tại. Không fallback
/// sang vùng nằm trên giá (tránh dán nhãn kháng cự thành hỗ trợ).
fn nearest_brief_support(zones: &[BriefZone], current_price: f64) -> Option<BriefZone> {
    zones
        .iter()
        .filter(|zone| zone.min_price <= current_price + 0.01)
        .max_by(|left, right| left.max_price.total_cmp(&right.max_price))
        .cloned()
}

/// Kháng cự gần nhất: vùng có đỉnh trên hoặc chứa giá hiện tại.
fn nearest_brief_resistance(zones: &[BriefZone], current_price: f64) -> Option<BriefZone> {
    zones
        .iter()
        .filter(|zone| zone.max_price >= current_price - 0.01)
        .min_by(|left, right| left.min_price.total_cmp(&right.min_price))
        .cloned()
}

/// Open time (ms) của nến M15 đã đóng gần nhất tại `now`.
fn expected_last_closed_m15_ms(now: DateTime<Utc>) -> i64 {
    let now_ms = now.timestamp_millis();
    now_ms.div_euclid(M15_MS) * M15_MS - M15_MS
}

/// `state.candles` đã có nến M15 đóng gần nhất chưa?
fn last_closed_m15_is_loaded(candles: &[Candle], now: DateTime<Utc>) -> bool {
    let Some(last) = candles.last() else {
        return false;
    };
    last.timestamp == expected_last_closed_m15_ms(now)
        && last.timestamp.saturating_add(M15_MS) <= now.timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Timelike};

    fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("valid UTC datetime")
    }

    fn test_candle(low: f64, close: f64, timestamp: DateTime<Utc>) -> Candle {
        Candle {
            timestamp: timestamp.timestamp_millis(),
            open: close,
            high: close + 4.0,
            low,
            close,
            volume: 100.0,
            taker_buy_volume: 0.0,
            timeframe: Timeframe::M15,
        }
    }

    #[test]
    fn late_manual_session_matches_worker_and_requires_its_own_daily_slot() {
        let now = utc(2026, 12, 17, 16, 5);
        let mut config = crate::models::BotConfig {
            timeframe: Timeframe::M15,
            session_alert_lead_minutes: 30,
            ..Default::default()
        };
        let ny = TradingSession::NewYork;
        let mut daily = std::collections::HashMap::from([("2026-12-17:1430".to_string(), now)]);
        use DispatchError::Conflict;
        assert_eq!(
            manual_session(now, ny, &config, &[], &daily),
            Err(Conflict("Matching Daily View missing"))
        );
        daily.insert("2026-12-17:2100".to_string(), now);
        let due = manual_session(now, ny, &config, &[], &daily).unwrap();
        assert_eq!(due.dedup_key, "SESSION_NEW_YORK_2026-12-17");
        assert_eq!(
            check_due_session_alerts(utc(2026, 12, 17, 14, 25), 5, &[]),
            vec![due.clone()]
        );
        assert!(check_due_session_alerts(now, 5, &[]).is_empty());
        assert_eq!(
            manual_session(now, ny, &config, &[due.dedup_key], &daily),
            Err(Conflict("Session already sent"))
        );
        assert_eq!(
            manual_session(utc(2026, 12, 18, 17, 0), ny, &config, &[], &daily),
            Err(Conflict("Weekend"))
        );
        config.timeframe = Timeframe::H1;
        assert_eq!(
            manual_session(now, ny, &config, &[], &daily),
            Err(Conflict("M15 timeframe required"))
        );
    }

    #[test]
    fn shared_freshness_rejects_missing_stale_and_fallback_data() {
        let now = utc(2026, 12, 17, 16, 5);
        let fresh = [test_candle(2600., 2601., utc(2026, 12, 17, 15, 45))];
        assert!(fresh_candle(&fresh, "LIVE", now).is_ok());
        assert!(fresh_candle(&fresh, "FALLBACK_SEED", now).is_err());
        assert!(fresh_candle(&[], "LIVE", now).is_err());
        assert!(matches!(
            fresh_candle(&fresh, "LIVE", now + Duration::minutes(15)),
            Err(DispatchError::Conflict(_))
        ));
    }

    /// M15 bars around the 3661 support on 2026-11-30 (indices are 15m slots
    /// from 00:00 UTC). Mirrors the production case: wicks test the same zone
    /// on 02:00–03:00, 03:30–04:00 and 06:00–06:15, while 08:15 is still testing.
    fn build_3661_series() -> Vec<Candle> {
        let mut lows = vec![3668.0; 30];
        let mut closes = vec![3670.0; 30];
        let points = [
            (8usize, 3659.04, 3666.89),
            (9, 3661.23, 3667.22),
            (10, 3658.50, 3664.13),
            (11, 3659.06, 3665.60),
            (12, 3663.02, 3673.01),
            (14, 3661.57, 3663.49),
            (15, 3661.65, 3663.99),
            (16, 3663.43, 3670.04),
            (21, 3659.54, 3660.47),
            (22, 3646.19, 3650.18),
            (23, 3648.30, 3662.75),
            (24, 3660.32, 3668.60),
            (25, 3660.79, 3661.34),
            (26, 3652.75, 3657.42),
            (27, 3656.00, 3657.50),
            (28, 3656.20, 3661.62),
            (29, 3660.71, 3662.23),
        ];
        for (index, low, close) in points {
            lows[index] = low;
            closes[index] = close;
        }
        (0..30)
            .map(|index| {
                let minute = index * 15;
                let timestamp = utc(2026, 11, 30, (minute / 60) as u32, (minute % 60) as u32);
                test_candle(lows[index], closes[index], timestamp)
            })
            .collect()
    }

    #[test]
    fn winter_alerts_use_standard_time() {
        let morning =
            check_due_session_alerts(utc(2026, 11, 9, 1, 25), brief_lead_minutes(30), &[]);
        assert_eq!(morning.len(), 1);
        assert_eq!(morning[0].session, TradingSession::Morning);
        assert_eq!(morning[0].dedup_key, "SESSION_MORNING_2026-11-09");
        assert_eq!(morning[0].open_utc, utc(2026, 11, 9, 1, 0));
        assert_eq!(morning[0].alert_utc, utc(2026, 11, 9, 1, 25));
        assert_eq!(morning[0].open_vn_label, "08:00 VN (UTC+7)");
        assert!(morning[0]
            .open_local_label
            .starts_with("08:00 Asia/Ho_Chi_Minh"));

        let london = check_due_session_alerts(utc(2026, 11, 9, 7, 55), brief_lead_minutes(30), &[]);
        assert_eq!(london.len(), 1);
        assert_eq!(london[0].session, TradingSession::London);
        assert_eq!(london[0].dedup_key, "SESSION_LONDON_2026-11-09");
        assert_eq!(london[0].open_utc, utc(2026, 11, 9, 8, 0));
        assert_eq!(london[0].alert_utc, utc(2026, 11, 9, 7, 55));
        assert_eq!(london[0].open_local_label, "08:00 Europe/London (GMT)");
        assert_eq!(london[0].open_vn_label, "15:00 VN (UTC+7)");

        let new_york =
            check_due_session_alerts(utc(2026, 11, 9, 14, 25), brief_lead_minutes(30), &[]);
        assert_eq!(new_york.len(), 1);
        assert_eq!(new_york[0].session, TradingSession::NewYork);
        assert_eq!(new_york[0].dedup_key, "SESSION_NEW_YORK_2026-11-09");
        assert_eq!(new_york[0].open_utc, utc(2026, 11, 9, 14, 30));
        assert_eq!(new_york[0].alert_utc, utc(2026, 11, 9, 14, 25));
        assert_eq!(new_york[0].open_local_label, "09:30 America/New_York (EST)");
        assert_eq!(new_york[0].open_vn_label, "21:30 VN (UTC+7)");
    }

    #[test]
    fn summer_alerts_use_daylight_saving_time() {
        let london = check_due_session_alerts(utc(2026, 7, 15, 6, 55), brief_lead_minutes(30), &[]);
        assert_eq!(london.len(), 1);
        assert_eq!(london[0].session, TradingSession::London);
        assert_eq!(london[0].open_utc, utc(2026, 7, 15, 7, 0));
        assert_eq!(london[0].alert_utc, utc(2026, 7, 15, 6, 55));
        assert!(london[0].open_local_label.ends_with("(BST)"));

        let new_york =
            check_due_session_alerts(utc(2026, 7, 15, 13, 25), brief_lead_minutes(30), &[]);
        assert_eq!(new_york.len(), 1);
        assert_eq!(new_york[0].session, TradingSession::NewYork);
        assert_eq!(new_york[0].open_utc, utc(2026, 7, 15, 13, 30));
        assert_eq!(new_york[0].alert_utc, utc(2026, 7, 15, 13, 25));
        assert!(new_york[0].open_local_label.ends_with("(EDT)"));
    }

    #[test]
    fn weekends_have_no_alerts() {
        // Thứ Bảy và Chủ Nhật, thử đúng giờ alert của cả ba phiên.
        for day in [14, 15] {
            for (hour, minute) in [(1, 25), (7, 55), (14, 25)] {
                assert!(check_due_session_alerts(
                    utc(2026, 11, day, hour, minute),
                    brief_lead_minutes(30),
                    &[]
                )
                .is_empty());
            }
        }
    }

    #[test]
    fn already_sent_key_is_skipped() {
        let sent = vec!["SESSION_LONDON_2026-11-09".to_string()];
        assert!(
            check_due_session_alerts(utc(2026, 11, 9, 7, 55), brief_lead_minutes(30), &sent)
                .is_empty()
        );
    }

    #[test]
    fn outside_fifteen_minute_window_is_skipped() {
        // Trước alert 1 phút và đúng alert + 20 phút đều không còn due.
        assert!(
            check_due_session_alerts(utc(2026, 11, 9, 7, 54), brief_lead_minutes(30), &[])
                .is_empty()
        );
        assert!(
            check_due_session_alerts(utc(2026, 11, 9, 8, 15), brief_lead_minutes(30), &[])
                .is_empty()
        );
        assert!(
            check_due_session_alerts(utc(2026, 11, 9, 14, 15), brief_lead_minutes(30), &[])
                .is_empty()
        );
        // Trong cửa sổ 20 phút vẫn due.
        assert_eq!(
            check_due_session_alerts(utc(2026, 11, 9, 8, 14), brief_lead_minutes(30), &[]).len(),
            1
        );
    }

    #[test]
    fn brief_lead_is_always_after_daily() {
        assert_eq!(brief_lead_minutes(30), 5);
        assert_eq!(brief_lead_minutes(60), 35);
        assert_eq!(brief_lead_minutes(90), 65);
        assert_eq!(brief_lead_minutes(15), 0);
        assert_eq!(brief_lead_minutes(10), 0);
    }

    #[test]
    fn session_brief_follows_the_daily_slot() {
        // NYSE Daily View for 2026-11-09 is 14:00 UTC (21:00 VN); data closes
        // 14:15 UTC and the brief is 14:25 UTC (21:25 VN).
        let daily = crate::daily_plan::current_slot_with_lead(utc(2026, 11, 9, 14, 25), 30);
        let brief = check_due_session_alerts(utc(2026, 11, 9, 14, 25), brief_lead_minutes(30), &[]);
        assert_eq!(brief.len(), 1);
        assert_eq!(brief[0].session, TradingSession::NewYork);
        assert_eq!(daily.key, "2026-11-09:2100");
        assert!(brief[0].alert_utc > daily.generated_at);
    }

    #[test]
    fn morning_brief_follows_morning_daily() {
        let daily = crate::daily_plan::current_slot_with_lead(utc(2026, 11, 9, 1, 25), 30);
        let brief = check_due_session_alerts(utc(2026, 11, 9, 1, 25), brief_lead_minutes(30), &[]);
        assert_eq!(daily.key, "2026-11-09:0800");
        assert_eq!(brief.len(), 1);
        assert_eq!(brief[0].session, TradingSession::Morning);
        assert!(brief[0].alert_utc > daily.generated_at);
        assert_eq!(
            brief[0].alert_utc - daily.generated_at,
            Duration::minutes(
                crate::daily_plan::SLOT_DATA_DELAY_MINUTES + SESSION_BRIEF_AFTER_DAILY_MINUTES
            )
        );
    }

    #[test]
    fn custom_daily_lead_shifts_london_alert_time() {
        let alerts = check_due_session_alerts(utc(2026, 11, 9, 6, 55), brief_lead_minutes(90), &[]);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].session, TradingSession::London);
        assert_eq!(alerts[0].alert_utc, utc(2026, 11, 9, 6, 55));
    }

    #[test]
    fn expected_last_closed_m15_matches_brief_offsets() {
        assert_eq!(
            expected_last_closed_m15_ms(utc(2026, 11, 30, 7, 10)),
            utc(2026, 11, 30, 6, 45).timestamp_millis()
        );
        assert_eq!(
            expected_last_closed_m15_ms(utc(2026, 11, 30, 7, 30)),
            utc(2026, 11, 30, 7, 15).timestamp_millis()
        );
    }

    #[test]
    fn freshness_guard_rejects_one_bar_behind() {
        let now = utc(2026, 11, 30, 7, 30).with_second(6).unwrap();
        let fresh = vec![test_candle(3660.0, 3662.0, utc(2026, 11, 30, 7, 15))];
        let stale = vec![test_candle(3660.0, 3662.0, utc(2026, 11, 30, 7, 0))];
        assert!(last_closed_m15_is_loaded(&fresh, now));
        assert!(!last_closed_m15_is_loaded(&stale, now));
    }

    #[test]
    fn brief_touch_count_uses_episodes_not_pivots() {
        let candles = build_3661_series();
        let raw = crate::models::SupportResistanceZone {
            level_type: ZoneType::Support,
            price: 3660.04,
            min_price: 3658.50,
            max_price: 3661.57,
            touch_count: 2,
            timeframe: Timeframe::M15,
            strength_score: 0.5,
        };

        let zones = build_brief_zones(&candles, &[raw], TouchSide::Support, 3.65);
        assert_eq!(zones.len(), 1);
        let zone = &zones[0];
        assert_eq!(zone.touch_count, 3);
        assert!((zone.min_price - 3658.50).abs() < 0.01);
        assert!((zone.max_price - 3663.43).abs() < 0.01);
        assert!(zone.testing_now);
        assert!(zone.last_touch.is_some());
    }

    #[test]
    fn detect_brief_zones_returns_atr_based_support() {
        let candles = build_3661_series();
        let (supports, _) = detect_brief_zones(&candles);
        assert!(!supports.is_empty());
        assert!(supports.iter().any(|zone| zone.touch_count >= 1));
    }

    #[test]
    fn nearest_brief_support_never_uses_a_zone_above_price() {
        let zone = BriefZone {
            level_type: ZoneType::Support,
            price: 3705.0,
            min_price: 3700.0,
            max_price: 3710.0,
            touch_count: 3,
            timeframe: Timeframe::M15,
            last_touch: None,
            testing_now: false,
        };
        assert!(nearest_brief_support(std::slice::from_ref(&zone), 3650.0).is_none());
        assert!(nearest_brief_resistance(std::slice::from_ref(&zone), 3650.0).is_some());
    }
}
