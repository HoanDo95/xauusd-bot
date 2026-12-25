use crate::ai_decision::AiDecision;
use crate::divergence_alerts::DivergenceAlert;
use crate::macro_flow::{align_signal_with_macro_flow, MacroFlowSnapshot};
use crate::market_context::{htf_allows_signal, MarketContext};
use crate::market_feed::MarketDataFeed;
use crate::market_strategist::StrategistView;
use crate::models::{BotConfig, Candle, DailyMacroReport, Signal, SignalStatus, Timeframe};
use crate::news_filter::NewsFilterService;
use crate::news_impact::{NewsImpactRecord, NewsImpactStore};
use crate::rsi::{divergence_label, rsi_allows_signal, rsi_snapshot, RsiSnapshot};
use crate::scenarios::WatchedSetup;
use crate::signal_review::{review_blocks_signal, review_signal};
use crate::storage::{PersistentState, PersistentStore};
use crate::telegram::TelegramNotifier;
use crate::tracker::{evaluate_active_signals_with_sources, PendingConfirmation};
use crate::trigger_journal::TriggerJournal;
use crate::volume_delta::delta_allows_signal;
use axum::{
    routing::{get, post},
    Router,
};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};
use tracing::warn;

mod action;
mod ai;
mod ai_benchmark;
mod config;
mod daily_signal_preview;
mod divergence;
mod entry_check;
mod health;
mod ict_shadow;
mod journal;
mod live;
mod macro_flow;
mod market;
pub(crate) mod market_view;
mod news;
mod news_impact;
mod notifications;
mod rsi50_shadow;
mod rsi50_swing;
mod scanner;
mod scenarios;
mod setup_inbox;
mod signals;
mod simulation;
mod stream;
mod swing_ftmo;
mod swing_shadow;
mod telegram;
mod topdown;
mod webhooks;
mod workflow;

use action::get_action_view;
use ai::ai_review_signal;
use ai_benchmark::ai_benchmark;
use config::{calculate_lot, get_config, update_config};
use daily_signal_preview::get_daily_signal_preview;
use divergence::get_divergence_alerts;
use entry_check::entry_check;
use health::health_check;
use ict_shadow::get_ict_shadow;
use live::get_live_view;
use macro_flow::get_macro_flow;
use market::{get_htf_candles, get_market_context, get_recent_candles};
use news::{
    get_latest_macro_bias, get_news_calendar, refresh_news_calendar, send_daily_plan_telegram,
    trigger_daily_macro_cron,
};
use news_impact::{get_news_impact, get_news_impact_preview, get_news_impact_summary};
use notifications::{get_notifications, mark_notifications_read, stream_notifications};
use rsi50_shadow::get_rsi50_shadow;
use rsi50_swing::get_rsi50_swing;
use scanner::{send_scenario_telegram, start_scanner, stop_scanner};
use scenarios::get_scenarios;
use setup_inbox::get_setup_inbox;
use signals::{archive_signal, close_all_signals, get_all_signals, get_stats};
use simulation::simulate_setup;
use stream::stream_signals;
pub use stream::SignalStream;
use swing_ftmo::get_swing_ftmo_shadow;
use swing_shadow::get_swing_shadow;
use telegram::{send_signal_telegram, trigger_test_telegram};
use topdown::get_topdown_pa;
use webhooks::{receive_candle_webhook, receive_tradingview_webhook};
use workflow::get_workflow_events;

// Shared by the Telegram command worker (`/start`, `/stop`, `/view`, `/start-entry`).
pub(crate) use entry_check::run_entry_check;
pub use entry_check::{EntryCheckResult, EntryPlan};
pub(crate) use live::current_live_view;
pub(crate) use market_view::compute_market_outlook;
pub(crate) use market_view::refresh_market_strategist;
pub(crate) use market_view::spread_proxy_atr;
pub(crate) use scanner::{start_scanner_inner, stop_scanner_inner};
pub(crate) use scenarios::{current_scenarios, preview_scenarios_from_latest};

/// Trạng thái ứng dụng chia sẻ an toàn giữa các luồng (Thread-safe Shared State)
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RwLock<BotConfig>>,
    pub candles: Arc<RwLock<Vec<Candle>>>,
    pub signals: Arc<RwLock<Vec<Signal>>>,
    pub signal_stream: Arc<SignalStream>,
    /// Persistent dashboard notification center (Telegram replacement).
    pub notifications: Arc<crate::notifications::NotificationStore>,
    pub telegram: Arc<RwLock<TelegramNotifier>>,
    pub news_filter: Arc<RwLock<NewsFilterService>>,
    pub daily_report: Arc<RwLock<Option<DailyMacroReport>>>,
    /// Bộ lưu trữ bền vững `data/bot_state.json`.
    pub store: Arc<PersistentStore>,
    /// Nguồn dữ liệu nến thật Binance/TwelveData.
    pub market_feed: Arc<MarketDataFeed>,
    /// Giá live gần nhất từ nến đang chạy (nếu có).
    pub live_price: Arc<RwLock<Option<f64>>>,
    /// Spread bid/ask thật từ Exness tick (USD/oz), None khi stale/không có.
    pub live_spread: Arc<RwLock<Option<f64>>>,
    /// Nguồn dữ liệu thực tế đang hoạt động: TWELVEDATA / BINANCE_PAXG / FALLBACK_SEED.
    pub active_data_source: Arc<RwLock<String>>,
    /// Nguồn volume thực tế: BINANCE_PAXG / BINANCE_PAXG_PROXY / NONE.
    pub active_volume_source: Arc<RwLock<String>>,
    /// Giá spot XAU/USD tham chiếu gần nhất (TwelveData/gold-api.com, cache 300s).
    pub spot_price: Arc<RwLock<Option<f64>>>,
    /// Basis PAXG → spot đang áp dụng; None = chỉ dùng broker_price_offset thủ công.
    pub spot_basis: Arc<RwLock<Option<f64>>>,
    /// Dedup key các briefing trước phiên đã gửi (mới nhất ở cuối).
    pub sent_session_alerts: Arc<RwLock<Vec<String>>>,
    /// Dedup keys cho Telegram News Impact alerts (advisory, high-USD only).
    pub news_impact_alerts_sent: Arc<RwLock<Vec<String>>>,
    /// Daily View signal engine state (PRIMARY+ALTERNATE, one active direction).
    pub daily_signal_state: Arc<RwLock<crate::daily_signal::DailySignalState>>,
    /// Serializes the first scenario build/freeze of a daily slot.
    pub daily_plan_lock: Arc<Mutex<()>>,
    /// Bối cảnh D1/H4/H1 read-only (None khi chưa fetch được HTF).
    pub market_context: Arc<RwLock<Option<MarketContext>>>,
    /// Nến H4 đã đóng (đã căn spot basis) cho chart "view toàn cảnh".
    pub htf_h4_candles: Arc<RwLock<Vec<Candle>>>,
    /// Nến D1 đã đóng (đã căn spot basis) cho chart "view toàn cảnh".
    pub htf_d1_candles: Arc<RwLock<Vec<Candle>>>,
    /// Cổng tuần tự hóa bước cuối: dedup/quota -> Telegram -> lưu tín hiệu.
    /// Giữ khóa này xuyên suốt send/insert/persist để hai luồng không thể cùng
    /// vượt qua dedup/quota tại một thời điểm.
    pub signal_gate: Arc<Mutex<()>>,
    /// Tuần tự hóa việc ghi `data/bot_state.json` để các save đồng thời không
    /// giẫm lên cùng một file tạm.
    pub persist_lock: Arc<Mutex<()>>,
    /// Thời điểm tick quét gần nhất của scanner (dùng cho health trung thực).
    pub last_scan_at: Arc<RwLock<Option<chrono::DateTime<chrono::Utc>>>>,
    /// Thời điểm áp dụng spot basis hợp lệ gần nhất.
    pub spot_basis_at: Arc<RwLock<Option<chrono::DateTime<chrono::Utc>>>>,
    /// Cảnh báo phân kỳ RSI gần nhất (tối đa 50, chỉ giữ trong RAM).
    pub divergence_alerts: Arc<RwLock<Vec<DivergenceAlert>>>,
    /// Cooldown theo khóa "{timeframe}:{divergence_label}", lưu trong divergence_last_sent.json.
    pub divergence_last_sent: Arc<RwLock<HashMap<String, DateTime<Utc>>>>,
    /// Cooldown cảnh báo SETUP WATCHING theo vùng trigger
    /// "{scenario_id}:{direction}:{zone_bucket}". Lưu bền vững trong bot_state.
    pub action_trigger_last_sent: Arc<RwLock<HashMap<String, DateTime<Utc>>>>,
    /// Setup đang theo dõi (đã gửi 1 watching alert). None = chưa có setup.
    pub active_watch_setup: Arc<RwLock<Option<WatchedSetup>>>,
    /// Realtime setup-alert state for every enabled scenario.
    pub setup_alerts: Arc<RwLock<crate::setup_state::SetupAlertStore>>,
    /// Các slot Daily View đã gửi, key `YYYY-MM-DD:HH` theo giờ Việt Nam.
    pub daily_view_sent: Arc<RwLock<HashMap<String, DateTime<Utc>>>>,
    /// Các kỳ Daily Plan scheduler đã gửi, key `YYYY-MM-DD:0800` theo giờ VN.
    pub daily_plan_sent: Arc<RwLock<HashMap<String, DateTime<Utc>>>>,
    /// Daily plan đã freeze cho slot hiện tại (session-relative VN). Scanner + Market View
    /// dùng cùng levels; refresh không re-anchor.
    pub daily_plan: Arc<RwLock<Option<crate::daily_plan::DailyPlan>>>,
    pub daily_plan_store: crate::daily_plan::DailyPlanStore,
    /// Retest shadow research watch (không phải signal/quota).
    pub retest_watch: Arc<RwLock<Option<crate::retest_shadow::RetestWatch>>>,
    /// Retest shadow trade being tracked to TP/SL/timeout.
    pub active_retest_trade: Arc<RwLock<Option<crate::retest_shadow::RetestTrade>>>,
    /// AI Market Strategist cache cho H1 Market View (advisory, không phải signal).
    pub market_strategist_view: Arc<RwLock<Option<StrategistView>>>,
    /// Append-only trigger journal (analysis log, not live trade state).
    pub trigger_journal: Arc<TriggerJournal>,
    /// Snapshot Macro & Flow read-only (FRED/Yahoo/CFTC), không tham gia tín hiệu.
    pub macro_flow: Arc<RwLock<Option<MacroFlowSnapshot>>>,
    /// Thời điểm snapshot Macro & Flow được làm mới gần nhất.
    pub macro_flow_updated_at: Arc<RwLock<Option<DateTime<Utc>>>>,
    /// Quyết định AI gần nhất (BUY/SELL/STANDBY), chỉ giữ trong RAM.
    /// Chỉ được ghi khi AI Decision Mode chạy; không phải lệnh tự động.
    pub last_ai_decision: Arc<RwLock<Option<AiDecision>>>,
    /// News impact/reaction records (advisory, measurement-only).
    pub news_impact: Arc<RwLock<Vec<NewsImpactRecord>>>,
    /// Atomic store for `data/news_reactions.json`.
    pub news_impact_store: Arc<NewsImpactStore>,
    /// Top-Down PA + Momentum V1 shadow snapshot (read-only API, no live signals).
    pub topdown_shadow: Arc<RwLock<crate::topdown_shadow::TopDownApiSnapshot>>,
    /// FTMO 0.05-lot shadow snapshot for the two passing variants (read-only).
    pub swing_ftmo_shadow: Arc<RwLock<crate::swing_ftmo_shadow::SwingFtmoApiSnapshot>>,
}

/// Ghi snapshot Config + Signals + DailyReport + session alert dedup xuống đĩa
/// (không block async runtime).
pub async fn persist_state(state: &AppState) -> Result<(), String> {
    // Chỉ một save tại một thời điểm: tránh hai tác vụ cùng ghi file tạm
    // `bot_state.json.tmp` rồi rename đè lên nhau.
    let _persist_guard = state.persist_lock.lock().await;

    let snapshot = PersistentState {
        config: state.config.read().await.clone(),
        signals: state.signals.read().await.clone(),
        daily_report: state.daily_report.read().await.clone(),
        sent_session_alerts: state.sent_session_alerts.read().await.clone(),
        news_impact_alerts_sent: state.news_impact_alerts_sent.read().await.clone(),
        daily_signal_state: state.daily_signal_state.read().await.clone(),
        active_watch_setup: state.active_watch_setup.read().await.clone(),
        action_watch_last_sent: state.action_trigger_last_sent.read().await.clone(),
        setup_alerts: state.setup_alerts.read().await.clone(),
        daily_view_sent: state.daily_view_sent.read().await.clone(),
        daily_plan_sent: state.daily_plan_sent.read().await.clone(),
        retest_watch: state.retest_watch.read().await.clone(),
        retest_trade: state.active_retest_trade.read().await.clone(),
    };
    let store = state.store.clone();

    tokio::task::spawn_blocking(move || store.save(&snapshot))
        .await
        .map_err(|err| format!("Không thể hoàn tất tác vụ ghi trạng thái: {}", err))??;
    state.signal_stream.changed.notify_waiters();
    Ok(())
}

/// Khởi tạo Axum Router với đầy đủ REST Endpoints, TradingView Webhook & Daily Scheduler
pub fn create_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health_check))
        .route("/api/health", get(health_check))
        .route("/api/signals", get(get_all_signals))
        .route("/api/signals/archive", post(archive_signal))
        .route("/api/stream/signals", get(stream_signals))
        .route("/api/notifications", get(get_notifications))
        .route("/api/notifications/read", post(mark_notifications_read))
        .route("/api/notifications/stream", get(stream_notifications))
        .route("/api/signals/close-all", post(close_all_signals))
        .route("/api/stats", get(get_stats))
        .route("/api/candles", get(get_recent_candles))
        .route("/api/candles/webhook", post(receive_candle_webhook))
        // Trigger journal read-only (analysis log, never trade state)
        .route("/api/trigger-journal", get(journal::get_trigger_journal))
        .route(
            "/api/trigger-journal/summary",
            get(journal::get_trigger_journal_summary),
        )
        // Setup Inbox: read-only grouped setups + recent events + signals
        .route("/api/setup-inbox", get(get_setup_inbox))
        .route("/api/market-view", get(market_view::get_market_view))
        .route(
            "/api/market-view/strategist",
            post(market_view::refresh_market_strategist_view),
        )
        .route(
            "/api/market-view/send",
            post(market_view::send_daily_view_now),
        )
        // Bối cảnh đa khung D1/H4/H1 (read-only, 204 khi chưa sẵn sàng)
        .route("/api/context", get(get_market_context))
        // Nến H4/D1 đã đóng cho chart "view toàn cảnh" (read-only)
        .route("/api/htf-candles", get(get_htf_candles))
        // Endpoint nhận TradingView Webhook Alert (cả 2 alias)
        .route("/api/webhook", post(receive_tradingview_webhook))
        .route(
            "/api/webhook/tradingview",
            post(receive_tradingview_webhook),
        )
        // Endpoint cấu hình, tính Lot & Telegram
        .route("/api/config", get(get_config).post(update_config))
        .route("/api/calculate-lot", post(calculate_lot))
        .route("/api/news-calendar", get(get_news_calendar))
        .route("/api/news-impact", get(get_news_impact))
        .route("/api/news-impact/summary", get(get_news_impact_summary))
        .route("/api/news-impact/preview", get(get_news_impact_preview))
        .route("/api/daily-signal/preview", get(get_daily_signal_preview))
        .route("/api/ict-shadow", get(get_ict_shadow))
        .route("/api/rsi50-shadow", get(get_rsi50_shadow))
        .route("/api/rsi50-swing", get(get_rsi50_swing))
        .route("/api/workflow-events", get(get_workflow_events))
        .route("/api/swing-shadow", get(get_swing_shadow))
        .route("/api/telegram/test", post(trigger_test_telegram))
        .route("/api/test-telegram", post(trigger_test_telegram))
        .route("/api/telegram/send-signal", post(send_signal_telegram))
        // Endpoint Daily Cron & Macro Connector
        .route("/api/macro-bias/latest", get(get_latest_macro_bias))
        .route(
            "/api/cron/trigger-daily-macro",
            post(trigger_daily_macro_cron),
        )
        .route("/api/news/refresh", post(refresh_news_calendar))
        // Gửi lại kế hoạch ngày 08:00 theo yêu cầu (read-only, không quota)
        .route("/api/daily-plan/telegram", post(send_daily_plan_telegram))
        .route(
            "/api/market-view/telegram",
            post(market_view::send_market_view_telegram),
        )
        .route(
            "/api/session-alerts/telegram",
            post(telegram::send_session_alert),
        )
        // Endpoint giả lập setup (is_simulated = true, không tiêu hao quota thật)
        .route("/api/simulate-setup", post(simulate_setup))
        // Review thử tín hiệu bằng AI Risk Officer (không gửi Telegram, không tiêu hao quota)
        .route("/api/ai/review-signal", post(ai_review_signal))
        // AI Entry Check thủ công: AI decision + entry plan tham khảo, không signal/quota/Telegram
        .route("/api/ai/entry-check", post(entry_check))
        .route("/api/ai/benchmark", post(ai_benchmark))
        // Cảnh báo phân kỳ RSI độc lập (advisory, không phải entry, không tiêu hao quota)
        .route("/api/divergence-alerts", get(get_divergence_alerts))
        // Preview read-only: không gửi Telegram, không lưu tín hiệu, không tiêu hao quota
        .route("/api/live-view", get(get_live_view))
        // 4 kịch bản tham khảo read-only: không phải entry, không gửi Telegram/quota
        .route("/api/scenarios", get(get_scenarios))
        // "Should I enter now?" read-only: chỉ báo verdict, không Telegram/quota/tín hiệu
        .route("/api/action-view", get(get_action_view))
        // Start/Stop scanner chỉ đổi is_active; Start gửi scenario view tham khảo
        .route("/api/scanner/start", post(start_scanner))
        .route("/api/scanner/stop", post(stop_scanner))
        // Nút "Gửi Telegram" thủ công cho Scenario View (không quota/tín hiệu)
        .route("/api/scenarios/telegram", post(send_scenario_telegram))
        // Macro & Flow read-only: bối cảnh vĩ mô/dòng tiền, không phải entry
        .route("/api/macro-flow", get(get_macro_flow))
        .route("/api/topdown-pa", get(get_topdown_pa))
        .route("/api/swing-ftmo-shadow", get(get_swing_ftmo_shadow))
        .with_state(state)
}

/// Cập nhật TP1/TP2/SL cho các tín hiệu đang mở dựa trên nến hiện có.
pub(crate) async fn evaluate_outcomes(state: &AppState) -> usize {
    let config = state.config.read().await.clone();
    let candles = state.candles.read().await.clone();
    let primary_source = state.active_data_source.read().await.clone();
    let exness_candles = state
        .market_feed
        .fresh_exness_candles("M15", Timeframe::M15, 300);
    let (updates, recovered_tp1) = {
        let mut signals = state.signals.write().await;
        evaluate_active_signals_with_sources(
            &mut signals,
            &candles,
            &primary_source,
            exness_candles.as_deref(),
            PendingConfirmation {
                enabled: config.trigger_confirmation_enabled,
                volume_ratio: config.quantum_volume_confirm_ratio,
            },
        )
    };
    if recovered_tp1 || !updates.is_empty() {
        dispatch_signal_outcomes(state, &config, &updates).await;
        if let Err(err) = persist_state(state).await {
            warn!("⚠️ Không lưu được kết quả TP/SL: {}", err);
        }
    }
    updates.len()
}

#[derive(Debug, PartialEq, Eq)]
enum OutcomeChannel {
    Scalp,
    Primary,
}

fn outcome_channel(signal: &Signal) -> Option<OutcomeChannel> {
    if signal.is_simulated {
        None
    } else if signal.ledger() != crate::models::LEDGER_LEGACY
        || signal.dedup_key.starts_with("DAILY_")
        || signal.dedup_key.starts_with("RSI50SWING_")
        || signal.dedup_key.starts_with("SWINGLIVE_")
    {
        Some(OutcomeChannel::Scalp)
    } else {
        Some(OutcomeChannel::Primary)
    }
}

fn outcome_stage(signal: &Signal) -> Option<&'static str> {
    if signal.dedup_key.starts_with("RSI50SWING_") {
        return None;
    }
    match signal.status {
        SignalStatus::Target1Hit => Some("TP1"),
        SignalStatus::Target2Hit => Some("TP2"),
        SignalStatus::StopLossHit => Some("SL"),
        SignalStatus::Cancelled => Some("CANCELLED"),
        SignalStatus::Active | SignalStatus::Target1Closed => None,
    }
}

pub(crate) async fn dispatch_signal_outcomes(
    state: &AppState,
    config: &BotConfig,
    updates: &[Signal],
) {
    // Journal the whole batch before any Telegram request can delay it.
    for update in updates {
        if let Some(stage) = outcome_stage(update) {
            crate::workflow_events::record_at(
                &update.id,
                stage,
                update.outcome_at.unwrap_or_else(Utc::now),
                "done",
                format!("{:?} · outcome", update.status),
            );
        }
    }

    let extra_chat_ids = crate::telegram::parse_chat_ids(&config.telegram_alert_chat_ids);
    for update in updates {
        let Some(channel) = outcome_channel(update) else {
            continue;
        };
        let telegram = state.telegram.read().await.clone();
        let result = match channel {
            OutcomeChannel::Scalp => telegram
                .send_outcome_alert_to_chats(update, &extra_chat_ids)
                .await
                .map(|_| ()),
            OutcomeChannel::Primary => telegram.send_outcome_alert(update).await.map(|_| ()),
        };
        if let Err(err) = result {
            warn!("⚠️ Không gửi được Telegram outcome: {}", err);
        }
    }
}

/// Trả lý do chặn nếu bộ lọc H4/D1 đang bật, context sẵn sàng và tín hiệu bị chặn.
pub(crate) async fn htf_block_reason(
    state: &AppState,
    config: &BotConfig,
    signal_type: &str,
) -> Option<String> {
    if !config.htf_h4_filter_enabled && !config.htf_d1_filter_enabled {
        return None;
    }

    let guard = state.market_context.read().await;
    let context = guard.as_ref()?;
    let (allowed, reason) = htf_allows_signal(
        signal_type,
        context,
        config.htf_h4_filter_enabled,
        config.htf_d1_filter_enabled,
    );
    if allowed {
        None
    } else {
        Some(reason)
    }
}

/// Final deterministic gate for live view-only streams that bypass the legacy
/// scanner. Checks the operator's HTF/counter-macro settings, daily fill quota
/// (00:00 CE(S)T day) and portfolio guardrails (concurrent, daily loss, daily
/// risk budget, same-direction cooldown) before send.
pub(crate) async fn live_signal_block_reason(
    state: &AppState,
    config: &BotConfig,
    signal: &Signal,
    check_htf: bool,
) -> Option<String> {
    if check_htf {
        if let Some(reason) = htf_block_reason(state, config, signal.signal_type.as_str()).await {
            return Some(reason);
        }
    }
    if let Some(reason) = crate::risk_guardrails::counter_macro_block_reason(config, signal) {
        return Some(reason);
    }
    let signals = state.signals.read().await.clone();
    let now = Utc::now();
    let ledger = signal.ledger();
    if config.daily_quota_enabled
        && PersistentStore::has_reached_daily_quota_in_ledger(
            &signals,
            config.max_signals_per_day,
            now,
            ledger,
        )
    {
        return Some(format!(
            "Daily quota: đã đủ {} tín hiệu live hôm nay cho sổ {} (reset 00:00 CE(S)T).",
            config.max_signals_per_day, ledger
        ));
    }
    let decision = crate::risk_guardrails::evaluate_risk_guardrails_for_ledger(
        config,
        &signals,
        now,
        Some(signal.signal_type),
        None,
        ledger,
    );
    if !decision.allowed {
        return decision.reason;
    }
    None
}

/// Áp bộ lọc Volume Delta/CVD cho tín hiệu thật. Trả lý do nếu bị chặn;
/// nếu cho qua thì điền delta_ratio/cvd/delta vào signal.
pub(crate) fn apply_volume_delta_filter(
    config: &BotConfig,
    signal: &mut Signal,
    candles: &[Candle],
) -> Option<String> {
    if !config.volume_delta_filter_enabled || signal.is_simulated {
        return None;
    }

    let (allowed, reason, snapshot) =
        delta_allows_signal(signal.signal_type.as_str(), candles, config);
    if !allowed {
        return Some(reason);
    }

    signal.delta_ratio = Some(snapshot.delta_ratio);
    signal.cvd = Some(snapshot.cvd);
    signal.delta = Some(snapshot.delta);
    None
}

/// Gắn RSI context (M15) vào tín hiệu để dashboard/Telegram/AI cùng thấy.
pub(crate) fn attach_rsi_snapshot(signal: &mut Signal, snapshot: &RsiSnapshot) {
    signal.rsi_value = snapshot.value;
    signal.rsi_state = Some(snapshot.state.clone());
    signal.rsi_divergence = Some(divergence_label(snapshot.divergence));
}

/// Gắn đối chiếu macro/flow (advisory) vào tín hiệu. Không bao giờ chặn tín hiệu.
pub(crate) fn attach_macro_flow_alignment(
    signal: &mut Signal,
    macro_flow: Option<&MacroFlowSnapshot>,
) {
    let alignment = align_signal_with_macro_flow(signal.signal_type.as_str(), macro_flow);
    signal.macro_flow_alignment = Some(alignment.alignment);
    signal.macro_flow_note = Some(alignment.note);
}

/// Áp bộ lọc RSI cứng cho tín hiệu thật. Trả lý do nếu bị chặn.
/// Mặc định filter OFF => luôn None (không đổi hành vi).
pub(crate) fn rsi_block_reason(
    config: &BotConfig,
    signal: &Signal,
    snapshot: &RsiSnapshot,
) -> Option<String> {
    if !config.rsi_filter_enabled || signal.is_simulated {
        return None;
    }

    let (allowed, reason) = rsi_allows_signal(signal.signal_type.as_str(), snapshot, config);
    (!allowed).then_some(reason)
}

/// Chạy AI Risk Officer cho tín hiệu thật và trả lý do nếu bị chặn.
/// Tín hiệu giả lập bỏ qua hoàn toàn. AI không bao giờ sửa SL/TP.
pub(crate) async fn ai_review_block_reason(
    state: &AppState,
    config: &BotConfig,
    signal: &mut Signal,
) -> Option<String> {
    if !config.ai_signal_review_enabled || signal.is_simulated {
        return None;
    }

    let mut context = state.market_context.read().await.clone();
    if let Some(context) = context.as_mut() {
        let candles = state.candles.read().await.clone();
        context.rsi_m15 = Some(rsi_snapshot(
            &candles,
            config.rsi_period,
            config.rsi_overbought,
            config.rsi_oversold,
            config.rsi_divergence_lookback,
            config.rsi_pivot_k,
        ));
    }
    let events = state.news_filter.read().await.calendar_events.clone();
    let macro_flow = state.macro_flow.read().await.clone();
    match review_signal(
        signal,
        context.as_ref(),
        macro_flow.as_ref(),
        config,
        &events,
    )
    .await
    {
        Some(review) => {
            signal.ai_verdict = Some(review.action.clone());
            signal.ai_confidence = Some(review.confidence_score);
            signal.ai_reason = Some(review.reason.clone());
            if let Some(alignment) = review.macro_flow_alignment.clone() {
                signal.macro_flow_alignment = Some(alignment);
            }
            if let Some(note) = review.macro_flow_note.clone() {
                signal.macro_flow_note = Some(note);
            }
            let (blocked, reason) =
                review_blocks_signal(signal, &review, config.ai_signal_review_min_confidence);
            blocked.then_some(reason)
        }
        None => {
            if config.ai_signal_review_fail_open {
                warn!(
                    "⚠️ [AI Risk Officer] Không có review cho {} {} — fail-open, cho tín hiệu qua.",
                    signal.signal_type, signal.symbol
                );
                None
            } else {
                Some(format!(
                    "AI risk review unavailable cho {} {} — fail-closed (ai_signal_review_fail_open=false).",
                    signal.signal_type, signal.symbol
                ))
            }
        }
    }
}

/// Nhãn nguồn giá hiển thị cho dashboard: nêu rõ spot reference khi basis đang bật.
pub(crate) fn price_source_label(active_data_source: &str, spot_basis: Option<f64>) -> String {
    if spot_basis.is_some() && active_data_source.eq_ignore_ascii_case("BINANCE_PAXG") {
        "BINANCE_PAXG+TWELVEDATA_SPOT".to_string()
    } else {
        active_data_source.to_string()
    }
}

pub(crate) fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::config::{calculate_lot_response, default_current_price};
    use super::*;
    use crate::risk_manager::PositionSizer;
    use crate::storage::tests::sample_signal;

    #[test]
    fn only_live_view_streams_send_outcomes_to_scalp_chats() {
        for key in ["DAILY_1", "RSI50SWING_1", "SWINGLIVE_1"] {
            let signal = sample_signal("test", Utc::now(), false, key);
            assert_eq!(outcome_channel(&signal), Some(OutcomeChannel::Scalp));
        }
        for ledger in [
            crate::models::LEDGER_SWING_FTMO_FILTER,
            crate::models::LEDGER_SWING_FTMO_FIXED,
            crate::models::LEDGER_TOPDOWN_V22,
        ] {
            let mut signal = sample_signal("test", Utc::now(), false, "XAUUSD_M15_1");
            signal.ledger_key = ledger.to_string();
            assert_eq!(outcome_channel(&signal), Some(OutcomeChannel::Scalp));
        }
        for key in ["XAUUSD_M15_1", "SWING_1", "OTHER_DAILY_1", "DAILY"] {
            let signal = sample_signal("test", Utc::now(), false, key);
            assert_eq!(outcome_channel(&signal), Some(OutcomeChannel::Primary));
        }
        for key in ["SWING_1", "DAILY_1", "RSI50SWING_1", "SWINGLIVE_1"] {
            let signal = sample_signal("test", Utc::now(), true, key);
            assert_eq!(outcome_channel(&signal), None);
        }
    }

    #[test]
    fn outcome_stages_include_shadow_but_skip_rsi50_and_non_outcomes() {
        for (status, stage) in [
            (SignalStatus::Target1Hit, Some("TP1")),
            (SignalStatus::Target2Hit, Some("TP2")),
            (SignalStatus::StopLossHit, Some("SL")),
            (SignalStatus::Cancelled, Some("CANCELLED")),
            (SignalStatus::Active, None),
            (SignalStatus::Target1Closed, None),
        ] {
            for (key, simulated) in [
                ("SWING_1", true),
                ("SWINGLIVE_1", false),
                ("DAILY_1", false),
                ("XAUUSD_M15_1", false),
            ] {
                let mut signal = sample_signal("test", Utc::now(), simulated, key);
                signal.status = status;
                assert_eq!(outcome_stage(&signal), stage);
            }
            let mut rsi50 = sample_signal("test", Utc::now(), false, "RSI50SWING_1");
            rsi50.status = status;
            assert_eq!(outcome_stage(&rsi50), None);
        }
    }

    #[test]
    fn default_price_prefers_live_then_last_close() {
        assert_eq!(default_current_price(Some(2690.5), Some(2680.0)), 2690.5);
        assert_eq!(default_current_price(None, Some(2680.0)), 2680.0);
        assert_eq!(default_current_price(Some(0.0), Some(2680.0)), 2680.0);
        assert_eq!(default_current_price(None, None), 2684.50);
    }

    #[test]
    fn calculate_lot_response_exposes_snake_and_camel_case_keys() {
        let result =
            PositionSizer::calculate_lot_size(10000.0, 1.0, 13.0, 26.0, 39.0, 2680.0, 100.0);
        let payload = calculate_lot_response(&result);

        for key in [
            "lot_size",
            "risk_amount_usd",
            "potential_profit_tp1_usd",
            "potential_profit_tp2_usd",
            "estimated_margin_usd",
            "risk_assessment",
            "lotSize",
            "riskAmountUsd",
            "potentialProfitTp1Usd",
            "potentialProfitTp2Usd",
            "estimatedMarginUsd",
            "riskAssessment",
        ] {
            assert!(payload.get(key).is_some(), "missing key: {}", key);
        }

        assert_eq!(payload["lot_size"], 0.07);
        assert_eq!(payload["lotSize"], 0.07);
        assert_eq!(payload["risk_amount_usd"], 91.0);
        assert_eq!(payload["riskAmountUsd"], 91.0);
        assert_eq!(payload["potential_profit_tp1_usd"], 182.0);
        assert_eq!(payload["potentialProfitTp1Usd"], 182.0);
        assert_eq!(payload["potential_profit_tp2_usd"], 273.0);
        assert_eq!(payload["potentialProfitTp2Usd"], 273.0);
    }

    #[test]
    fn price_source_labels_spot_calibrated_binance_feed() {
        assert_eq!(
            price_source_label("BINANCE_PAXG", Some(5.07)),
            "BINANCE_PAXG+TWELVEDATA_SPOT"
        );
        assert_eq!(price_source_label("BINANCE_PAXG", None), "BINANCE_PAXG");
        assert_eq!(
            price_source_label("FALLBACK_SEED", Some(5.07)),
            "FALLBACK_SEED"
        );
    }
}
