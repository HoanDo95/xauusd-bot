use super::AppState;
use crate::models::{BotConfig, Signal};
use crate::storage::PersistentStore;
use axum::{
    extract::State,
    response::sse::{Event, KeepAlive, Sse},
};
use chrono::{DateTime, Utc};
use futures_util::stream::try_unfold;
use serde::Serialize;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify, RwLock};

#[derive(Default)]
pub struct SignalStream {
    cached: Mutex<Option<(u64, Arc<String>)>>,
    pub(super) changed: Notify,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot<'a> {
    signals: &'a [Signal],
    signals_today: usize,
    max_signals_per_day: usize,
    daily_quota_enabled: bool,
    daily_quota_reached: bool,
}

fn fingerprint(signals: &[Signal], max: usize, enabled: bool, day: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    (max, enabled, day, signals.len()).hash(&mut hash);
    for signal in signals {
        // Exhaustive destructuring makes new Signal fields a compile-time reminder
        // to include them in the fingerprint. Floats are hashed by their bits.
        macro_rules! hash_fields {
            (plain: $($plain:ident),+; enums: $($kind:ident),+;
             floats: $($float:ident),+; optional_floats: $($opt:ident),+ $(,)?) => {
                let Signal { $($plain,)+ $($kind,)+ $($float,)+ $($opt,)+ } = signal;
                $($plain.hash(&mut hash);)+
                $(std::mem::discriminant($kind).hash(&mut hash);)+
                $($float.to_bits().hash(&mut hash);)+
                $($opt.map(f64::to_bits).hash(&mut hash);)+
            };
        }
        hash_fields! {
            plain: id, symbol, price_action_notes, volume_analysis_notes, full_rationale,
                created_at, telegram_message_id, dedup_key, candle_timestamp,
                tp1_hit_candle_timestamp, is_simulated, confluence_score, outcome_at,
                data_source, is_entry_filled, ai_verdict, ai_reason, rsi_state,
                rsi_divergence, macro_flow_alignment, macro_flow_note, cancel_reason,
                management_note, ledger_key, entry_reason, sl_reason;
            enums: signal_type, timeframe, status, entry_type;
            floats: entry_price, stop_loss, take_profit_1, take_profit_2, risk_points,
                reward_points_tp1, reward_points_tp2, risk_reward_ratio, volume_surge_ratio,
                recommended_lot_size, risk_amount_usd, potential_profit_tp1_usd,
                potential_profit_tp2_usd, candle_close_price;
            optional_floats: invalidation_price, exit_price, live_market_price, retest_limit_price,
                ai_confidence, delta_ratio, cvd, delta, rsi_value,
        }
    }
    hash.finish()
}

impl SignalStream {
    async fn snapshot(
        &self,
        signals: &RwLock<Vec<Signal>>,
        config: &RwLock<BotConfig>,
        now: DateTime<Utc>,
    ) -> serde_json::Result<Arc<String>> {
        // Only one tab can rebuild a changed snapshot. Never hold a state
        // read lock while waiting on another lock or encoding the JSON.
        let mut cached = self.cached.lock().await;
        let (max_signals_per_day, daily_quota_enabled) = {
            let config = config.read().await;
            (config.max_signals_per_day, config.daily_quota_enabled)
        };
        let day = PersistentStore::trading_day_key(now);
        let (key, signals) = {
            let signals = signals.read().await;
            let key = fingerprint(&signals, max_signals_per_day, daily_quota_enabled, &day);
            if let Some((previous, data)) = cached.as_ref() {
                if *previous == key {
                    return Ok(Arc::clone(data));
                }
            }
            (key, signals.clone())
        };
        let data = Arc::new(serde_json::to_string(&Snapshot {
            signals: &signals,
            signals_today: PersistentStore::count_live_signals_today(&signals, now),
            max_signals_per_day,
            daily_quota_enabled,
            daily_quota_reached: daily_quota_enabled
                && PersistentStore::has_reached_daily_quota(&signals, max_signals_per_day, now),
        })?);
        *cached = Some((key, Arc::clone(&data)));
        Ok(data)
    }

    async fn next_snapshot(
        &self,
        signals: &RwLock<Vec<Signal>>,
        config: &RwLock<BotConfig>,
        last: Option<&Arc<String>>,
    ) -> serde_json::Result<Arc<String>> {
        loop {
            // Subscribe before checking so a concurrent save cannot be missed.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let data = self.snapshot(signals, config, Utc::now()).await?;
            if last.is_none_or(|prev| !Arc::ptr_eq(prev, &data)) {
                return Ok(data);
            }
            // Also catch in-memory edits and the Vietnam midnight rollover.
            tokio::select! {
                _ = &mut changed => {},
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            }
        }
    }
}

/// GET /api/stream/signals
///
/// Server-Sent Events stream of the signal snapshot. A full snapshot is sent
/// whenever the persisted signal list changes; the browser workflow panel uses
/// it for near-instant updates without polling. The stream is read-only and
/// does not mutate state.
pub(super) async fn stream_signals(
    State(state): State<AppState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, serde_json::Error>>> {
    let stream = try_unfold((state, None), |(state, last)| async move {
        let data = state
            .signal_stream
            .next_snapshot(&state.signals, &state.config, last.as_ref())
            .await?;
        let event = Event::default().event("signals").data(data.as_str());
        Ok(Some((event, (state, Some(data)))))
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::SignalStatus;
    use crate::storage::tests::sample_signal;
    use chrono::TimeZone;
    use serde_json::{json, Value};

    fn parse(data: &str) -> Value {
        serde_json::from_str(data).unwrap()
    }

    #[tokio::test]
    async fn subscribers_share_one_snapshot_and_wait_for_changes() {
        let stream = SignalStream::default();
        let signals = RwLock::new(Vec::new());
        let config = RwLock::new(BotConfig::default());
        let (first, second) = tokio::join!(
            stream.next_snapshot(&signals, &config, None),
            stream.next_snapshot(&signals, &config, None)
        );
        let first = first.unwrap();
        assert!(Arc::ptr_eq(&first, &second.unwrap()));
        assert_eq!(
            parse(&first),
            json!({
                "signals": [], "signalsToday": 0, "maxSignalsPerDay": 1,
                "dailyQuotaEnabled": false, "dailyQuotaReached": false,
            })
        );

        let next = stream.next_snapshot(&signals, &config, Some(&first));
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        stream.changed.notify_waiters();
        assert!(futures_util::poll!(&mut next).is_pending());
        signals
            .write()
            .await
            .push(sample_signal("one", Utc::now(), false, "k"));
        stream.changed.notify_waiters();
        let std::task::Poll::Ready(Ok(updated)) = futures_util::poll!(&mut next) else {
            panic!("notification should deliver the new signal immediately");
        };
        assert_eq!(parse(&updated)["signals"][0]["id"], "one");
    }

    #[tokio::test]
    async fn in_place_signal_changes_invalidate_cached_json() {
        let stream = SignalStream::default();
        let now = Utc::now();
        let signals = RwLock::new(vec![sample_signal("one", now, false, "k")]);
        let config = RwLock::new(BotConfig::default());
        let first = stream.snapshot(&signals, &config, now).await.unwrap();
        config.write().await.account_balance += 1.0;
        let unchanged = stream.snapshot(&signals, &config, now).await.unwrap();
        assert!(Arc::ptr_eq(&first, &unchanged));

        signals.write().await[0].status = SignalStatus::Target1Hit;
        let status = stream.snapshot(&signals, &config, now).await.unwrap();
        assert_eq!(parse(&status)["signals"][0]["status"], "Target1Hit");
        signals.write().await[0].management_note = Some("runner".into());
        let note = stream.snapshot(&signals, &config, now).await.unwrap();
        assert_eq!(parse(&note)["signals"][0]["management_note"], "runner");
        signals.write().await[0].exit_price = Some(2700.25);
        let exit = stream.snapshot(&signals, &config, now).await.unwrap();
        assert_eq!(parse(&exit)["signals"][0]["exit_price"], 2700.25);
    }

    #[tokio::test]
    async fn quota_and_cest_midnight_refresh_the_snapshot() {
        let stream = SignalStream::default();
        // 22:59:59 UTC 09/11 = 23:59:59 CET 09/11; +1s = 00:00 CET 10/11.
        let now = Utc.with_ymd_and_hms(2026, 11, 9, 22, 59, 59).unwrap();
        let signals = RwLock::new(vec![sample_signal("one", now, false, "k")]);
        let config = RwLock::new(BotConfig::default());
        let first = stream.snapshot(&signals, &config, now).await.unwrap();
        assert_eq!(parse(&first)["dailyQuotaReached"], false);
        config.write().await.daily_quota_enabled = true;
        let enabled = stream.snapshot(&signals, &config, now).await.unwrap();
        assert_eq!(parse(&enabled)["dailyQuotaEnabled"], true);
        assert_eq!(parse(&enabled)["dailyQuotaReached"], true);
        config.write().await.max_signals_per_day = 2;
        let raised = stream.snapshot(&signals, &config, now).await.unwrap();
        assert_eq!(parse(&raised)["maxSignalsPerDay"], 2);
        assert_eq!(parse(&raised)["dailyQuotaReached"], false);
        assert_eq!(parse(&raised)["signalsToday"], 1);
        let midnight = stream
            .snapshot(&signals, &config, now + chrono::Duration::seconds(1))
            .await
            .unwrap();
        assert_eq!(parse(&midnight)["signalsToday"], 0);
        assert_eq!(parse(&midnight)["signals"], parse(&first)["signals"]);
    }
}
