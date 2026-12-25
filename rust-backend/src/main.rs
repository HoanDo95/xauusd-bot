use axum::extract::DefaultBodyLimit;
use axum::http::HeaderValue;
use gold_signal_bot::api::{create_router, AppState};
use gold_signal_bot::daily_plan::DailyPlanStore;
use gold_signal_bot::divergence_alerts::{load_last_sent, LAST_SENT_PATH};
use gold_signal_bot::macro_flow;
use gold_signal_bot::market_feed::MarketDataFeed;
use gold_signal_bot::news_filter::{NewsFilterConfig, NewsFilterService};
use gold_signal_bot::news_impact::NewsImpactStore;
use gold_signal_bot::scheduler::DailyScheduler;
use gold_signal_bot::storage::PersistentStore;
use gold_signal_bot::telegram::TelegramNotifier;
use gold_signal_bot::trigger_journal::TriggerJournal;
use gold_signal_bot::worker;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};
use tracing_subscriber::{EnvFilter, FmtSubscriber};

const MAX_REQUEST_BODY_BYTES: usize = 256 * 1024;

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            warn!("⚠️ Không lắng nghe được tín hiệu Ctrl+C: {}", err);
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                warn!("⚠️ Không lắng nghe được tín hiệu SIGTERM: {}", err);
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("🛑 Nhận Ctrl+C — đang dừng server an toàn..."),
        _ = terminate => info!("🛑 Nhận SIGTERM — đang dừng server an toàn..."),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();

    // 1. Tracing/Logging chuẩn production (tôn trọng RUST_LOG từ env/.env)
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let subscriber = FmtSubscriber::builder()
        .with_env_filter(env_filter)
        .with_target(true)
        .with_thread_ids(true)
        .compact()
        .finish();
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|err| format!("Thiết lập hệ thống log thất bại: {}", err))?;

    info!("🚀 Đang khởi động Gold Quant & Signal Bot (Rust High-Performance Architecture)...");

    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "8080".to_string())
        .parse::<u16>()
        .unwrap_or(8080);
    let env_bot_token = std::env::var("TELEGRAM_BOT_TOKEN").unwrap_or_default();
    let env_chat_id = std::env::var("TELEGRAM_CHAT_ID").unwrap_or_default();
    let env_alert_chat_ids = std::env::var("TELEGRAM_ALERT_CHAT_IDS").unwrap_or_default();
    let env_webhook_passphrase = std::env::var("WEBHOOK_PASSPHRASE").unwrap_or_default();

    // 2. Nạp trạng thái bền vững từ data/bot_state.json
    let store = PersistentStore::new("data/bot_state.json");
    let journal_path = store.path().with_file_name("trigger_journal.jsonl");
    let news_impact_path = store.path().with_file_name("news_reactions.json");
    let news_impact_store = NewsImpactStore::new(news_impact_path);
    let initial_news_impact = news_impact_store.load();
    let mut persisted = store.load();
    // The single frozen `active_watch_setup` belonged to the old PRIMARY-only
    // watcher. The realtime engine tracks every enabled scenario in
    // `setup_alerts`; a stale legacy setup must not block the scanner.
    if persisted.active_watch_setup.is_some() {
        info!("🧹 Bỏ legacy active_watch_setup; setup engine đã thay thế watcher PRIMARY-only.");
        persisted.active_watch_setup = None;
    }
    let daily_plan_store = DailyPlanStore::from_env();
    let initial_daily_plan = daily_plan_store.load();
    let mut config = persisted.config.sanitized();
    if config.telegram_bot_token.trim().is_empty() {
        config.telegram_bot_token = env_bot_token.clone();
    }
    if config.telegram_chat_id.trim().is_empty() {
        config.telegram_chat_id = env_chat_id.clone();
    }
    // Scalp/alert channels (Daily signal, News Impact). Dashboard value wins;
    // the env value only fills an empty config, like TELEGRAM_CHAT_ID.
    if config.telegram_alert_chat_ids.trim().is_empty() {
        config.telegram_alert_chat_ids = env_alert_chat_ids.trim().to_string();
    }
    if config.webhook_passphrase.trim().is_empty() {
        config.webhook_passphrase = env_webhook_passphrase;
    }
    worker::normalize_data_source(&mut config);

    // Config guard: surface frozen-profile drift at startup, before any worker
    // can act on a changed timeframe/confirmation/risk profile.
    for warning in gold_signal_bot::config_guard::evaluate(&config) {
        if warning.severity == "error" {
            error!("🛡️ [Config Guard] {}: {}", warning.code, warning.message);
        } else {
            warn!("🛡️ [Config Guard] {}: {}", warning.code, warning.message);
        }
    }

    if config.telegram_bot_token.trim().is_empty() {
        warn!("🔐 Telegram token chưa cấu hình — dashboard sẽ không gửi được alert.");
    }
    info!(
        "🤖 AI providers (thứ tự fallback): {}",
        gold_signal_bot::ai_providers::describe_ai_chain()
    );
    let webhook_passphrase = config.webhook_passphrase.trim();
    if webhook_passphrase.is_empty() {
        warn!(
            "🔐 Webhook passphrase đang trống — chỉ an toàn trong Tailscale; nên đặt WEBHOOK_PASSPHRASE và cấu hình TradingView."
        );
    } else if webhook_passphrase.chars().count() < 16 {
        warn!(
            "🔐 Webhook passphrase chỉ dài {} ký tự — nên dùng tối thiểu 16 ký tự ngẫu nhiên.",
            webhook_passphrase.chars().count()
        );
    }

    // 3. OHLCV theo `data_source`: Binance PAXGUSDT (mặc định, có volume) hoặc
    // TwelveData XAU/USD + Yahoo GC=F volume (fallback PAXG). Spot /price chỉ
    // dùng để căn basis PAXG.
    let market_feed = MarketDataFeed::new();
    market_feed.set_yahoo_futures_volume_enabled(config.yahoo_futures_volume_enabled);
    let mut cached_spot: Option<(f64, Instant)> = None;

    let mut initial_snapshot = market_feed
        .fetch_market_snapshot(
            config.timeframe,
            300,
            &config.data_source,
            config.broker_price_offset,
        )
        .await;

    let initial_spot = worker::apply_spot_basis(
        &mut initial_snapshot,
        &config,
        &market_feed,
        &mut cached_spot,
    )
    .await;
    let (initial_spot_price, initial_spot_basis) = match initial_spot {
        Some((spot, basis)) => (Some(spot), Some(basis)),
        None => (None, None),
    };

    if initial_snapshot.source == "FALLBACK_SEED" {
        warn!(
            "⚠️ Không có dữ liệu thị trường thật lúc khởi động — dùng nến fallback cho UI, KHÔNG phân tích."
        );
    } else if initial_snapshot.source == "BINANCE_PAXG"
        && config.use_auto_spot_basis
        && initial_spot_basis.is_none()
    {
        warn!("⚠️ Không có spot XAU/USD lúc khởi động — chỉ dùng broker offset thủ công.");
    }

    let initial_live_price = initial_snapshot.live_price;
    let initial_data_source = initial_snapshot.source.clone();
    let initial_volume_source = initial_snapshot.volume_source.clone();
    let initial_live_spread = if initial_data_source.eq_ignore_ascii_case("EXNESS") {
        market_feed.exness_spread()
    } else {
        None
    };
    let initial_candles = initial_snapshot.candles;
    info!(
        "📊 Đã nạp {} cây nến đã đóng cửa từ {} (live={:?})",
        initial_candles.len(),
        initial_data_source,
        initial_live_price
    );

    // 3b. Bối cảnh đa khung D1/H4/H1 (read-only) — cùng nguồn với nến tín hiệu.
    let initial_htf = worker::fetch_market_context(
        &market_feed,
        &config.data_source,
        initial_spot_basis,
        config.broker_price_offset,
    )
    .await;
    let (initial_market_context, initial_h4_candles, initial_d1_candles) = match initial_htf {
        Some((context, h4, d1)) => (Some(context), h4, d1),
        None => (None, Vec::new(), Vec::new()),
    };
    if let Some(context) = initial_market_context.as_ref() {
        info!(
            "🧭 [HTF Context] D1={} ({} nến) · H4={} ({} nến) · H1={} ({} nến) · source={}",
            context.d1.bias,
            context.d1.candles,
            context.h4.bias,
            context.h4.candles,
            context.h1.bias,
            context.h1.candles,
            context.price_source
        );
    } else {
        warn!("⚠️ [HTF Context] Chưa sẵn sàng — dashboard sẽ hiển thị trạng thái chờ.");
    }

    // 4. Nạp lịch tin kinh tế thật từ ForexFactory (fallback an toàn nếu offline)
    // AI là tùy chọn; from_env tự chọn Gemini/OpenRouter hoặc EMA fallback.
    let scheduler = DailyScheduler::from_env();
    let mut news_filter = NewsFilterService::new(NewsFilterConfig::default());
    let initial_events = scheduler.fetch_daily_economic_events().await;
    info!("📅 Đã nạp {} sự kiện kinh tế USD.", initial_events.len());
    news_filter.update_events(initial_events);

    // 5. Khởi tạo Shared State
    let notification_store =
        Arc::new(gold_signal_bot::notifications::NotificationStore::from_env());
    if notification_store.telegram_delivery_enabled() {
        info!("📨 Kênh thông báo: Telegram + Dashboard.");
    } else {
        warn!("📭 Kênh thông báo: chỉ Dashboard — đặt TELEGRAM_DELIVERY_ENABLED=true để gửi Telegram.");
    }
    let telegram_notifier = TelegramNotifier::new(
        config.telegram_bot_token.clone(),
        config.telegram_chat_id.clone(),
    )
    .with_notifications(notification_store.clone());
    let state = AppState {
        config: Arc::new(RwLock::new(config.clone())),
        candles: Arc::new(RwLock::new(initial_candles)),
        signals: Arc::new(RwLock::new(persisted.signals)),
        signal_stream: Arc::default(),
        notifications: notification_store,
        telegram: Arc::new(RwLock::new(telegram_notifier)),
        news_filter: Arc::new(RwLock::new(news_filter)),
        daily_report: Arc::new(RwLock::new(persisted.daily_report)),
        store: Arc::new(store),
        market_feed: Arc::new(market_feed),
        live_price: Arc::new(RwLock::new(initial_live_price)),
        live_spread: Arc::new(RwLock::new(initial_live_spread)),
        active_data_source: Arc::new(RwLock::new(initial_data_source)),
        active_volume_source: Arc::new(RwLock::new(initial_volume_source)),
        spot_price: Arc::new(RwLock::new(initial_spot_price)),
        spot_basis: Arc::new(RwLock::new(initial_spot_basis)),
        sent_session_alerts: Arc::new(RwLock::new(persisted.sent_session_alerts)),
        news_impact_alerts_sent: Arc::new(RwLock::new(persisted.news_impact_alerts_sent)),
        daily_signal_state: Arc::new(RwLock::new(persisted.daily_signal_state)),
        daily_plan_lock: Arc::new(tokio::sync::Mutex::new(())),
        market_context: Arc::new(RwLock::new(initial_market_context)),
        htf_h4_candles: Arc::new(RwLock::new(initial_h4_candles)),
        htf_d1_candles: Arc::new(RwLock::new(initial_d1_candles)),
        signal_gate: Arc::new(tokio::sync::Mutex::new(())),
        persist_lock: Arc::new(tokio::sync::Mutex::new(())),
        last_scan_at: Arc::new(RwLock::new(None)),
        spot_basis_at: Arc::new(RwLock::new(initial_spot_basis.map(|_| chrono::Utc::now()))),
        divergence_alerts: Arc::new(RwLock::new(Vec::new())),
        divergence_last_sent: Arc::new(RwLock::new(load_last_sent(
            LAST_SENT_PATH.as_ref(),
            chrono::Utc::now(),
        ))),
        action_trigger_last_sent: Arc::new(RwLock::new(persisted.action_watch_last_sent)),
        active_watch_setup: Arc::new(RwLock::new(persisted.active_watch_setup)),
        setup_alerts: Arc::new(RwLock::new(persisted.setup_alerts)),
        daily_view_sent: Arc::new(RwLock::new(persisted.daily_view_sent)),
        daily_plan_sent: Arc::new(RwLock::new(persisted.daily_plan_sent)),
        daily_plan: Arc::new(RwLock::new(initial_daily_plan)),
        daily_plan_store,
        retest_watch: Arc::new(RwLock::new(persisted.retest_watch)),
        active_retest_trade: Arc::new(RwLock::new(persisted.retest_trade)),
        market_strategist_view: Arc::new(RwLock::new(None)),
        trigger_journal: Arc::new(TriggerJournal::new(journal_path)),
        macro_flow: Arc::new(RwLock::new(None)),
        macro_flow_updated_at: Arc::new(RwLock::new(None)),
        last_ai_decision: Arc::new(RwLock::new(None)),
        news_impact: Arc::new(RwLock::new(initial_news_impact)),
        news_impact_store: Arc::new(news_impact_store),
        topdown_shadow: Arc::new(RwLock::new(
            gold_signal_bot::topdown_shadow::TopDownApiSnapshot::default(),
        )),
        swing_ftmo_shadow: Arc::new(RwLock::new(
            gold_signal_bot::swing_ftmo_shadow::SwingFtmoApiSnapshot::default(),
        )),
    };

    let profile = std::env::var("BOT_PROFILE").unwrap_or_else(|_| "swing".to_string());
    info!("🧩 Bot profile: {}", profile);

    // Common workers: market data/context, macro, trigger-journal outcomes.
    worker::spawn_scanner(state.clone(), cached_spot);
    worker::spawn_htf_context(state.clone());
    macro_flow::spawn_macro_flow_worker(state.clone());
    gold_signal_bot::trigger_journal_worker::spawn_trigger_journal_worker(state.clone());

    worker::spawn_daily_scheduler(state.clone(), scheduler);
    worker::spawn_session_alerts(state.clone());
    gold_signal_bot::divergence_alerts::spawn_divergence_worker(state.clone());
    gold_signal_bot::action_alerts::spawn_action_trigger_worker(state.clone());
    gold_signal_bot::retest_shadow::spawn_retest_shadow_worker(state.clone());
    gold_signal_bot::session_shadow::spawn_session_shadow_worker(state.clone());
    gold_signal_bot::market_view_worker::spawn_market_view_worker(state.clone());
    gold_signal_bot::news_impact_worker::spawn_news_impact_worker(state.clone());
    gold_signal_bot::news_refresh_worker::spawn_news_refresh_worker(state.clone());
    gold_signal_bot::daily_signal::spawn_daily_signal_worker(state.clone());
    gold_signal_bot::ict_shadow::spawn_ict_shadow_worker(state.clone());
    gold_signal_bot::rsi50_shadow::spawn_rsi50_shadow_worker(state.clone());
    gold_signal_bot::rsi50_swing::spawn_rsi50_swing_worker(state.clone());
    gold_signal_bot::telegram_commands::spawn_telegram_command_worker(state.clone());
    gold_signal_bot::topdown_pa_worker::spawn_topdown_shadow_worker(state.clone());
    gold_signal_bot::swing_ftmo_shadow::spawn_swing_ftmo_shadow_worker(state.clone());
    gold_signal_bot::swing_ftmo_live::spawn_swing_ftmo_live_worker(state.clone());
    gold_signal_bot::topdown_live::spawn_topdown_live_worker(state.clone());

    // 9. CORS + Router
    // Same-origin dashboard không cần CORS; chỉ mở cho các origin được cấu hình.
    let cors_origins = std::env::var("CORS_ORIGINS").unwrap_or_else(|_| {
        "http://localhost:3000,http://127.0.0.1:3000,https://xauusd-bot.tailec308e.ts.net"
            .to_string()
    });
    let origins: Vec<HeaderValue> = cors_origins
        .split(',')
        .filter_map(|origin| origin.trim().parse().ok())
        .collect();
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods(Any)
        .allow_headers(Any);

    let persist_lock = state.persist_lock.clone();
    let app = create_router(state)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(cors)
        .layer(TraceLayer::new_for_http());

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    info!(
        "🌐 Axum REST API & Webhook Server đang lắng nghe tại: http://{}",
        addr
    );

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // Đợi các tác vụ persist_state đang chạy ghi xong xuống đĩa trước khi thoát.
    let _persist_guard = persist_lock.lock().await;
    info!("✅ Server đã dừng an toàn.");

    Ok(())
}
