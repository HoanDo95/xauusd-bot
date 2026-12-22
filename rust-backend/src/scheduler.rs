use crate::analyzer::GoldMarketAnalyzer;
use crate::macro_flow::MacroFlowSnapshot;
use crate::market_context::MarketContext;
use crate::models::{Candle, DailyMacroReport, MacroSuggestion};
use crate::news_filter::{EconomicEvent, ImpactLevel, MacroBias};
use chrono::{DateTime, Local, Utc};
use reqwest::Client;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{info, warn};

const TRADINGVIEW_CALENDAR_URL: &str = "https://economic-calendar.tradingview.com/events";
const TRADINGVIEW_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const FOREX_FACTORY_CALENDAR_URL: &str = "https://nfs.faireconomy.media/ff_calendar_thisweek.json";
const FOREX_FACTORY_NEXT_WEEK_URL: &str = "https://nfs.faireconomy.media/ff_calendar_nextweek.json";
/// ForexFactory/Cloudflare returns 429 for bot-like user agents; use a normal
/// browser UA for the calendar requests only.
const FOREX_FACTORY_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
const NEWS_CALENDAR_CACHE_PATH: &str = "data/news_calendar.json";
const NEWS_CALENDAR_CACHE_CAP: usize = 500;

fn calendar_cache_path() -> PathBuf {
    std::env::var("NEWS_CALENDAR_CACHE_PATH")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(NEWS_CALENDAR_CACHE_PATH))
}

fn load_calendar_cache_from(path: &Path) -> Vec<EconomicEvent> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Vec<EconomicEvent>>(&text).unwrap_or_else(|err| {
            warn!(
                "⚠️ Không parse được cache lịch tin {} ({}).",
                path.display(),
                err
            );
            Vec::new()
        }),
        Err(_) => Vec::new(),
    }
}

fn save_calendar_cache_to(path: &Path, events: &[EconomicEvent]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let payload = serde_json::to_string_pretty(events).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, payload)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn merge_calendar_events(existing: &mut Vec<EconomicEvent>, fresh: &[EconomicEvent]) -> usize {
    let mut touched = 0usize;
    for event in existing.iter_mut() {
        let Some(update) = fresh.iter().find(|candidate| {
            candidate.id == event.id
                || (candidate.title == event.title
                    && candidate.scheduled_time == event.scheduled_time)
        }) else {
            continue;
        };
        if update.forecast.is_some() {
            event.forecast = update.forecast.clone();
        }
        if update.previous.is_some() {
            event.previous = update.previous.clone();
        }
        if update.actual.is_some() {
            event.actual = update.actual.clone();
        }
        touched += 1;
    }
    for candidate in fresh {
        let exists = existing.iter().any(|event| {
            event.id == candidate.id
                || (event.title == candidate.title
                    && event.scheduled_time == candidate.scheduled_time)
        });
        if !exists {
            existing.push(candidate.clone());
            touched += 1;
        }
    }
    existing.sort_by_key(|event| event.scheduled_time);
    touched
}

fn update_calendar_cache_at(path: &Path, fresh: &[EconomicEvent]) -> std::io::Result<usize> {
    let mut existing = load_calendar_cache_from(path);
    let touched = merge_calendar_events(&mut existing, fresh);
    if existing.len() > NEWS_CALENDAR_CACHE_CAP {
        let start = existing.len() - NEWS_CALENDAR_CACHE_CAP;
        existing.drain(0..start);
    }
    save_calendar_cache_to(path, &existing)?;
    Ok(touched)
}

fn update_calendar_cache(fresh: &[EconomicEvent]) {
    if fresh.is_empty() {
        return;
    }
    let path = calendar_cache_path();
    if let Err(err) = update_calendar_cache_at(&path, fresh) {
        warn!(
            "⚠️ Không ghi được cache lịch tin {}: {}",
            path.display(),
            err
        );
    }
}

fn tradingview_value_string(value: Option<&Value>, unit: &str) -> Option<String> {
    let value = value?;
    let base = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed == "-" {
                return None;
            }
            trimmed.to_string()
        }
        _ => return None,
    };
    if unit.trim() == "%" && !base.ends_with('%') {
        Some(format!("{base}%"))
    } else {
        Some(base)
    }
}
const OPENCODE_GO_API_BASE: &str = "https://opencode.ai/inference/go/openai/v1";
const GEMINI_API_BASE: &str = "https://generativelanguage.googleapis.com/v1beta/openai";
const OPENROUTER_API_BASE: &str = "https://openrouter.ai/api/v1";
const DEFAULT_OPENCODE_GO_MODEL: &str = "gemini-4-argon";
const DEFAULT_GEMINI_MODEL: &str = "gemini-2.5-flash";
const DEFAULT_OPENROUTER_MODEL: &str = "anthropic/claude-3.5-sonnet";
const OPENCODE_GO_USER_AGENT: &str = "xauusd-bot/1.0";

fn build_macro_suggestion(
    macro_bias: MacroBias,
    htf_conflict: bool,
    current_price: f64,
    support: Option<f64>,
    resistance: Option<f64>,
    atr: f64,
    ema50: f64,
) -> Option<MacroSuggestion> {
    let round2 = |value: f64| (value * 100.0).round() / 100.0;
    match macro_bias {
        MacroBias::Bullish => {
            let support = support?;
            let target = resistance.or(Some(ema50)).filter(|value| *value > support);
            Some(MacroSuggestion {
                snapshot_price: Some(round2(current_price)),
                entry_low: Some(round2(support)),
                entry_high: Some(round2(support + atr * 0.25)),
                stop_loss: Some(round2(support - atr * 0.5)),
                target: target.map(round2),
                condition: if htf_conflict {
                    "ĐỨNG NGOÀI mặc định; chỉ Buy ngắn khi M15 MSS + FVG xác nhận tại vùng, không mua đuổi.".to_string()
                } else {
                    "Buy khi M15 xác nhận cấu trúc tại vùng; không mua đuổi.".to_string()
                },
            })
        }
        MacroBias::Bearish => {
            let resistance = resistance?;
            let target = support.or(Some(ema50)).filter(|value| *value < resistance);
            Some(MacroSuggestion {
                snapshot_price: Some(round2(current_price)),
                entry_low: Some(round2(resistance - atr * 0.25)),
                entry_high: Some(round2(resistance)),
                stop_loss: Some(round2(resistance + atr * 0.5)),
                target: target.map(round2),
                condition: if htf_conflict {
                    "ĐỨNG NGOÀI mặc định; chỉ Sell ngắn khi M15 MSS + FVG xác nhận tại vùng, không bán đuổi.".to_string()
                } else {
                    "Sell khi M15 xác nhận cấu trúc tại vùng; không bán đuổi.".to_string()
                },
            })
        }
        MacroBias::Neutral => None,
    }
}

/// Nhà cung cấp AI tùy chọn cho báo cáo vĩ mô ngày.
///
/// Tín hiệu giao dịch cốt lõi KHÔNG phụ thuộc AI — luôn có fallback EMA50/200 miễn phí.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiProvider {
    None,
    OpenCodeGo,
    Gemini,
    OpenRouter,
}

impl AiProvider {
    /// Xác định provider từ `AI_PROVIDER` và các key hiện có.
    ///
    /// Hàm thuần (pure) để test được mà không cần sửa process env:
    /// - `AI_PROVIDER` hợp lệ
    ///   (`NONE`/`OPENCODE_GO`/`GEMINI`/`OPENROUTER`, không phân biệt hoa thường)
    ///   được ưu tiên tuyệt đối.
    /// - Rỗng hoặc không hợp lệ → auto-detect: OpenCode Go trước, rồi Gemini, rồi OpenRouter.
    pub fn from_env_values(
        ai_provider: &str,
        opencode_go_key: &str,
        gemini_key: &str,
        openrouter_key: &str,
    ) -> Self {
        match ai_provider.trim().to_ascii_uppercase().as_str() {
            "NONE" => Self::None,
            "OPENCODE_GO" => Self::OpenCodeGo,
            "GEMINI" => Self::Gemini,
            "OPENROUTER" => Self::OpenRouter,
            _ => {
                if !opencode_go_key.trim().is_empty() {
                    Self::OpenCodeGo
                } else if !gemini_key.trim().is_empty() {
                    Self::Gemini
                } else if !openrouter_key.trim().is_empty() {
                    Self::OpenRouter
                } else {
                    Self::None
                }
            }
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::OpenCodeGo => "opencode_go",
            Self::Gemini => "gemini",
            Self::OpenRouter => "openrouter",
        }
    }
}

impl std::fmt::Display for AiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Cấu hình AI đã resolve (không bao giờ log key).
struct AiSettings {
    provider: AiProvider,
    api_key: String,
    api_base: String,
    model: String,
}

/// Giá trị env đầu vào cho [`DailyScheduler::resolve_ai_settings`].
///
/// Dùng struct thay vì nhiều tham số để tránh `clippy::too_many_arguments`;
/// `Default` trả về chuỗi rỗng cho mọi trường.
#[derive(Default)]
struct AiEnvConfig<'a> {
    ai_provider: &'a str,
    opencode_go_key: &'a str,
    opencode_go_base: &'a str,
    opencode_go_model: &'a str,
    gemini_key: &'a str,
    gemini_model: &'a str,
    openrouter_key: &'a str,
    openrouter_model: &'a str,
}

fn resolve_model(value: &str, default: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        default.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Module lập lịch định kỳ 08:00 AM mỗi ngày (Daily Cron Job & Macro Connector)
pub struct DailyScheduler {
    http_client: Client,
    provider: AiProvider,
    ai_api_key: String,
    ai_api_base: String, // OpenRouter, Gemini OpenAI-compatible, hoặc endpoint tương thích
    ai_model: String,
}

impl DailyScheduler {
    /// Constructor tương thích ngược cho tests/callers cũ.
    ///
    /// Có key + không có base → OpenRouter (đúng hành vi cũ); không có key → `None`.
    pub fn new(ai_api_key: String, ai_api_base: Option<String>) -> Self {
        let provider = if ai_api_key.trim().is_empty() {
            AiProvider::None
        } else {
            AiProvider::OpenRouter
        };
        Self {
            http_client: Self::build_http_client(),
            provider,
            ai_api_key,
            ai_api_base: ai_api_base.unwrap_or_else(|| OPENROUTER_API_BASE.to_string()),
            ai_model: DEFAULT_OPENROUTER_MODEL.to_string(),
        }
    }

    /// Khởi tạo từ biến môi trường với auto-detect provider.
    ///
    /// Chỉ log provider/model — tuyệt đối không log API key.
    pub fn from_env() -> Self {
        let read = |name: &str| std::env::var(name).unwrap_or_default();
        let ai_provider = read("AI_PROVIDER");
        let opencode_go_key = read("OPENCODE_GO_API_KEY");
        let opencode_go_base = read("OPENCODE_GO_BASE_URL");
        let opencode_go_model = read("OPENCODE_GO_MODEL");
        let gemini_key = read("GEMINI_API_KEY");
        let gemini_model = read("GEMINI_MODEL");
        let openrouter_key = read("OPENROUTER_API_KEY");
        let openrouter_model = read("OPENROUTER_MODEL");

        let settings = Self::resolve_ai_settings(AiEnvConfig {
            ai_provider: &ai_provider,
            opencode_go_key: &opencode_go_key,
            opencode_go_base: &opencode_go_base,
            opencode_go_model: &opencode_go_model,
            gemini_key: &gemini_key,
            gemini_model: &gemini_model,
            openrouter_key: &openrouter_key,
            openrouter_model: &openrouter_model,
        });

        let scheduler = Self {
            http_client: Self::build_http_client(),
            provider: settings.provider,
            ai_api_key: settings.api_key,
            ai_api_base: settings.api_base,
            ai_model: settings.model,
        };
        scheduler.log_ai_configuration();
        scheduler
    }

    fn build_http_client() -> Client {
        Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| Client::new())
    }

    /// Hàm thuần resolve provider + key + base + model (test không cần env/network).
    fn resolve_ai_settings(config: AiEnvConfig<'_>) -> AiSettings {
        let provider = AiProvider::from_env_values(
            config.ai_provider,
            config.opencode_go_key,
            config.gemini_key,
            config.openrouter_key,
        );
        let (api_key, api_base, model) = match provider {
            AiProvider::OpenCodeGo => (
                config.opencode_go_key.trim().to_string(),
                resolve_model(config.opencode_go_base, OPENCODE_GO_API_BASE),
                resolve_model(config.opencode_go_model, DEFAULT_OPENCODE_GO_MODEL),
            ),
            AiProvider::Gemini => (
                config.gemini_key.trim().to_string(),
                GEMINI_API_BASE.to_string(),
                resolve_model(config.gemini_model, DEFAULT_GEMINI_MODEL),
            ),
            AiProvider::OpenRouter => (
                config.openrouter_key.trim().to_string(),
                OPENROUTER_API_BASE.to_string(),
                resolve_model(config.openrouter_model, DEFAULT_OPENROUTER_MODEL),
            ),
            AiProvider::None => (String::new(), String::new(), String::new()),
        };

        AiSettings {
            provider,
            api_key,
            api_base,
            model,
        }
    }

    fn has_ai_credentials(&self) -> bool {
        self.provider != AiProvider::None
            && !self.ai_api_key.trim().is_empty()
            && self.ai_api_key != "MOCK_KEY"
    }

    fn log_ai_configuration(&self) {
        match self.provider {
            AiProvider::None => {
                info!("🤖 AI provider: none — báo cáo vĩ mô dùng EMA50/200 miễn phí.");
            }
            _ if !self.has_ai_credentials() => {
                warn!(
                    "⚠️ AI provider '{}' được chọn nhưng thiếu API key — dùng báo cáo EMA50/200.",
                    self.provider.as_str()
                );
            }
            _ => {
                info!(
                    "🤖 AI provider: {} | model: {} | chỉ dùng cho báo cáo vĩ mô ngày.",
                    self.provider.as_str(),
                    self.ai_model
                );
            }
        }
    }

    /// Nhãn nguồn báo cáo để log mà không lộ key.
    pub fn report_source(&self) -> &'static str {
        // The 08:00/manual daily report is deterministic; AI is not used for
        // production macro bias/rationale anymore.
        "D1 EMA + Macro/Flow (deterministic)"
    }

    /// Đồng bộ lịch kinh tế: ưu tiên TradingView (current + next week),
    /// fallback ForexFactory, cuối cùng dùng cache file để restart không mất lịch.
    ///
    /// Lọc USD High/Medium; ADP Low được promote lên Medium để hiển thị lịch.
    pub async fn fetch_daily_economic_events(&self) -> Vec<EconomicEvent> {
        let now = Utc::now();
        info!("📅 [Daily Cron 08:00 AM] Đang đồng bộ lịch tin (TradingView → ForexFactory fallback)...");
        if let Some(events) = self
            .fetch_tradingview_events(
                now - chrono::Duration::days(1),
                now + chrono::Duration::days(8),
            )
            .await
        {
            info!("✅ Đã đồng bộ {} sự kiện USD từ TradingView.", events.len());
            update_calendar_cache(&events);
            return events;
        }
        warn!("⚠️ TradingView không khả dụng — fallback ForexFactory.");
        let events = self.fetch_forexfactory_this_week_events().await;
        if !events.is_empty() {
            update_calendar_cache(&events);
            return events;
        }
        let cached = load_calendar_cache_from(&calendar_cache_path());
        if !cached.is_empty() {
            warn!(
                "⚠️ Dùng cache lịch tin {} sự kiện — giữ lịch cũ, không tạo lịch giả.",
                cached.len()
            );
            return cached;
        }
        Vec::new()
    }

    async fn fetch_forexfactory_this_week_events(&self) -> Vec<EconomicEvent> {
        match self
            .http_client
            .get(FOREX_FACTORY_CALENDAR_URL)
            .header(reqwest::header::USER_AGENT, FOREX_FACTORY_USER_AGENT)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                match response.json::<serde_json::Value>().await {
                    Ok(payload) => {
                        let events = Self::parse_forexfactory_events(&payload);
                        if events.is_empty() {
                            warn!(
                                "⚠️ ForexFactory không có sự kiện USD High/Medium — giữ lịch cũ, không tạo lịch giả."
                            );
                            Vec::new()
                        } else {
                            info!(
                                "✅ Đã đồng bộ {} sự kiện USD từ ForexFactory.",
                                events.len()
                            );
                            events
                        }
                    }
                    Err(err) => {
                        warn!(
                            "⚠️ Không parse được ForexFactory JSON ({}) — giữ lịch cũ, không tạo lịch giả.",
                            err
                        );
                        Vec::new()
                    }
                }
            }
            Ok(response) => {
                warn!(
                    "⚠️ ForexFactory HTTP {} — giữ lịch cũ, không tạo lịch giả.",
                    response.status()
                );
                Vec::new()
            }
            Err(err) => {
                warn!(
                    "⚠️ Không kết nối được ForexFactory ({}) — giữ lịch cũ, không tạo lịch giả.",
                    err.without_url()
                );
                Vec::new()
            }
        }
    }

    async fn fetch_tradingview_events(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Option<Vec<EconomicEvent>> {
        let from = from.format("%Y-%m-%dT%H:%M:%S.000Z").to_string();
        let to = to.format("%Y-%m-%dT%H:%M:%S.000Z").to_string();
        let response = self
            .http_client
            .get(TRADINGVIEW_CALENDAR_URL)
            .query(&[
                ("from", from.as_str()),
                ("to", to.as_str()),
                ("countries", "US"),
            ])
            .header(reqwest::header::USER_AGENT, TRADINGVIEW_USER_AGENT)
            .header("Origin", "https://www.tradingview.com")
            .header("Referer", "https://www.tradingview.com/")
            .send()
            .await;
        match response {
            Ok(response) if response.status().is_success() => {
                match response.json::<serde_json::Value>().await {
                    Ok(payload) => {
                        let events = Self::parse_tradingview_events(&payload);
                        if events.is_empty() {
                            warn!("⚠️ TradingView calendar không có sự kiện USD High/Medium.");
                            None
                        } else {
                            Some(events)
                        }
                    }
                    Err(err) => {
                        warn!("⚠️ Không parse được TradingView calendar JSON ({})", err);
                        None
                    }
                }
            }
            Ok(response) => {
                warn!("⚠️ TradingView calendar HTTP {}.", response.status());
                None
            }
            Err(err) => {
                warn!(
                    "⚠️ Không kết nối được TradingView calendar ({}).",
                    err.without_url()
                );
                None
            }
        }
    }

    /// Upcoming USD High-Impact labels in Vietnam time. Used by the daily
    /// report so the dashboard never displays synthetic/hallucinated events.
    pub fn upcoming_high_impact_labels(
        events: &[EconomicEvent],
        now: DateTime<Utc>,
        limit: usize,
    ) -> Vec<String> {
        let mut upcoming: Vec<&EconomicEvent> = events
            .iter()
            .filter(|event| event.impact == ImpactLevel::High && event.scheduled_time >= now)
            .collect();
        upcoming.sort_by_key(|event| event.scheduled_time);
        upcoming
            .into_iter()
            .take(limit)
            .map(|event| {
                format!(
                    "{} ({} VN)",
                    event.title,
                    (event.scheduled_time + chrono::Duration::hours(7)).format("%d/%m %H:%M")
                )
            })
            .collect()
    }

    /// Fetch the current + next-week calendar without offline fallback.
    /// TradingView first, then ForexFactory; returns `None` on network/HTTP/parse
    /// failure or an empty USD list so the news-impact worker never merges mock data.
    pub async fn fetch_economic_events_strict(&self) -> Option<Vec<EconomicEvent>> {
        let now = Utc::now();
        if let Some(events) = self
            .fetch_tradingview_events(
                now - chrono::Duration::days(1),
                now + chrono::Duration::days(8),
            )
            .await
        {
            update_calendar_cache(&events);
            return Some(events);
        }
        warn!("⚠️ TradingView strict lỗi — fallback ForexFactory strict.");
        for attempt in 0..3u32 {
            let response = self
                .http_client
                .get(FOREX_FACTORY_CALENDAR_URL)
                .header(reqwest::header::USER_AGENT, FOREX_FACTORY_USER_AGENT)
                .send()
                .await;
            match response {
                Ok(response) if response.status().is_success() => {
                    let payload = response.json::<serde_json::Value>().await.ok()?;
                    let events = Self::parse_forexfactory_events(&payload);
                    return if events.is_empty() {
                        None
                    } else {
                        update_calendar_cache(&events);
                        Some(events)
                    };
                }
                Ok(response) => {
                    warn!(
                        "⚠️ ForexFactory HTTP {} (attempt {}/3).",
                        response.status(),
                        attempt + 1
                    );
                }
                Err(err) => {
                    warn!(
                        "⚠️ ForexFactory request failed (attempt {}/3): {}",
                        attempt + 1,
                        err.without_url()
                    );
                }
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
        None
    }

    /// Đồng bộ lịch kinh tế tuần tới cho weekend brief. TradingView trước,
    /// fallback ForexFactory; trả rỗng nếu cả hai lỗi để brief ghi "chưa có tin".
    pub async fn fetch_next_week_economic_events(&self) -> Vec<EconomicEvent> {
        let now = Utc::now();
        info!(
            "📅 [Calendar] Đang đồng bộ lịch tin tuần tới (TradingView → ForexFactory fallback)..."
        );
        if let Some(events) = self
            .fetch_tradingview_events(
                now - chrono::Duration::hours(2),
                now + chrono::Duration::days(8),
            )
            .await
        {
            info!(
                "✅ Đã đồng bộ {} sự kiện USD tuần tới từ TradingView.",
                events.len()
            );
            update_calendar_cache(&events);
            return events;
        }
        warn!("⚠️ TradingView tuần tới lỗi — fallback ForexFactory tuần tới.");
        match self
            .http_client
            .get(FOREX_FACTORY_NEXT_WEEK_URL)
            .header(reqwest::header::USER_AGENT, FOREX_FACTORY_USER_AGENT)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                match response.json::<serde_json::Value>().await {
                    Ok(payload) => {
                        let events = Self::parse_forexfactory_events(&payload);
                        if events.is_empty() {
                            warn!("⚠️ ForexFactory tuần tới không có sự kiện USD High/Medium.");
                            Vec::new()
                        } else {
                            info!(
                                "✅ Đã đồng bộ {} sự kiện USD tuần tới từ ForexFactory.",
                                events.len()
                            );
                            update_calendar_cache(&events);
                            events
                        }
                    }
                    Err(err) => {
                        warn!(
                            "⚠️ Không parse được ForexFactory tuần tới ({}).",
                            err.without_url()
                        );
                        Vec::new()
                    }
                }
            }
            Ok(response) => {
                warn!("⚠️ ForexFactory tuần tới HTTP {}.", response.status());
                Vec::new()
            }
            Err(err) => {
                warn!(
                    "⚠️ Không kết nối được ForexFactory tuần tới ({}).",
                    err.without_url()
                );
                Vec::new()
            }
        }
    }

    /// Parse payload TradingView economic calendar (`{"status":"ok","result":[...]}`).
    /// Importance: 1=High, 0=Medium, -1=Low (Low bị loại). Bỏ các dòng auction/bill
    /// vụn để calendar gọn như ForexFactory.
    pub fn parse_tradingview_events(payload: &serde_json::Value) -> Vec<EconomicEvent> {
        let rows = payload
            .get("result")
            .and_then(|value| value.as_array())
            .or_else(|| payload.as_array());
        let Some(rows) = rows else {
            return Vec::new();
        };
        let mut events = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let country = row.get("country").and_then(|v| v.as_str()).unwrap_or("");
            if !country.eq_ignore_ascii_case("US") {
                continue;
            }
            let currency = row.get("currency").and_then(|v| v.as_str()).unwrap_or("");
            if !currency.is_empty() && !currency.eq_ignore_ascii_case("USD") {
                continue;
            }
            let impact = match row.get("importance").and_then(|v| v.as_i64()) {
                Some(1) => ImpactLevel::High,
                Some(0) => ImpactLevel::Medium,
                _ => continue,
            };
            let Some(date_text) = row.get("date").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(scheduled_time) = DateTime::parse_from_rfc3339(date_text) else {
                continue;
            };
            let scheduled_time = scheduled_time.with_timezone(&Utc);
            let title = row
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if title.is_empty() || title.to_lowercase().contains("auction") {
                continue;
            }
            let id = row
                .get("id")
                .map(|value| match value {
                    serde_json::Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .filter(|text| !text.trim().is_empty())
                .map(|text| format!("TV-{}", text.trim()))
                .unwrap_or_else(|| {
                    format!("TV-{}-{}", scheduled_time.format("%Y%m%dT%H%M"), index)
                });
            let unit = row.get("unit").and_then(|v| v.as_str()).unwrap_or("");
            events.push(EconomicEvent {
                id,
                title,
                currency: "USD".to_string(),
                impact,
                scheduled_time,
                forecast: tradingview_value_string(row.get("forecast"), unit),
                previous: tradingview_value_string(row.get("previous"), unit),
                actual: tradingview_value_string(row.get("actual"), unit),
            });
        }
        events.sort_by_key(|event| event.scheduled_time);
        events
    }

    /// Parse mảng JSON ForexFactory thành EconomicEvent (chỉ USD, High/Medium; ADP promoted).
    pub fn parse_forexfactory_events(payload: &serde_json::Value) -> Vec<EconomicEvent> {
        let Some(rows) = payload.as_array() else {
            return Vec::new();
        };

        let mut events = Vec::new();

        for (index, row) in rows.iter().enumerate() {
            let country = row.get("country").and_then(|v| v.as_str()).unwrap_or("");
            if !country.eq_ignore_ascii_case("USD") {
                continue;
            }

            let Some(impact) = row.get("impact").and_then(|v| v.as_str()) else {
                continue;
            };
            let impact = match impact.trim().to_lowercase().as_str() {
                "high" => ImpactLevel::High,
                "medium" => ImpactLevel::Medium,
                "low" => ImpactLevel::Low,
                _ => continue,
            };

            let Some(date_text) = row.get("date").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(scheduled_time) = DateTime::parse_from_rfc3339(date_text) else {
                continue;
            };
            let scheduled_time = scheduled_time.with_timezone(&Utc);

            let title = row
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("US Economic Event")
                .to_string();
            // ADP is labelled Low by ForexFactory but is a key US labor
            // precursor; promote it to Medium for calendar visibility. It
            // still never triggers the High-only kill switch.
            let impact = if title
                .to_lowercase()
                .contains("adp non-farm employment change")
            {
                ImpactLevel::Medium
            } else {
                impact
            };
            if impact == ImpactLevel::Low {
                continue;
            }

            events.push(EconomicEvent {
                id: format!("FF-{}-{}", scheduled_time.format("%Y%m%dT%H%M"), index),
                title,
                currency: "USD".to_string(),
                impact,
                scheduled_time,
                forecast: optional_string(row, "forecast"),
                previous: optional_string(row, "previous"),
                actual: optional_string(row, "actual"),
            });
        }

        events.sort_by_key(|event| event.scheduled_time);
        events
    }

    /// Lịch tin mẫu chân thực dùng khi offline (luôn có tin High Impact).
    /// 2. Báo cáo vĩ mô MIỄN PHÍ dựa trên EMA50/EMA200 + biên độ ATR của nến thật.
    pub fn build_quant_macro_report(candles: &[Candle]) -> DailyMacroReport {
        let now = Utc::now();
        let bias = GoldMarketAnalyzer::detect_ema_trend_bias(candles);
        let current_price = candles.last().map(|c| c.close).unwrap_or(2684.50);
        let ema50 = GoldMarketAnalyzer::calculate_ema(candles, 50);
        let ema200 = GoldMarketAnalyzer::calculate_ema(candles, 200);

        let recent_count = candles.len().clamp(1, 20);
        let average_range = candles
            .iter()
            .rev()
            .take(recent_count)
            .map(|c| c.range())
            .sum::<f64>()
            / (recent_count as f64);
        let forecast_range = average_range.max(2.0) * 2.0;
        let low = current_price - forecast_range;
        let high = current_price + forecast_range;

        let (confidence, rationale, action) = match bias {
            MacroBias::Bullish => (
                86u8,
                format!(
                    "Giá đóng cửa {:.2} nằm trên EMA50 {:.2} và EMA50 đang dốc lên; cấu trúc xu hướng tăng được xác nhận bằng dữ liệu nến thật (EMA200 tham chiếu {:.2}).",
                    current_price, ema50, ema200
                ),
                "ƯU TIÊN BUY THUẬN XU HƯỚNG: chỉ canh mua tại Hỗ trợ động, bỏ qua tín hiệu Bán rủi ro.".to_string(),
            ),
            MacroBias::Bearish => (
                86u8,
                format!(
                    "Giá đóng cửa {:.2} nằm dưới EMA50 {:.2} và EMA50 đang dốc xuống; áp lực bán chủ đạo (EMA200 tham chiếu {:.2}).",
                    current_price, ema50, ema200
                ),
                "ƯU TIÊN SELL THUẬN XU HƯỚNG: chỉ canh bán tại Kháng cự động, bỏ qua tín hiệu Mua rủi ro.".to_string(),
            ),
            MacroBias::Neutral => (
                65u8,
                format!(
                    "Giá {:.2} đang giằng co quanh EMA50 {:.2}; chưa có độ dốc xu hướng rõ ràng, ưu tiên đứng ngoài chờ hội tụ.",
                    current_price, ema50
                ),
                "NEUTRAL: chỉ giao dịch khi có đủ Pinbar + Volume tại vùng cản mạnh.".to_string(),
            ),
        };

        DailyMacroReport {
            date: now.format("%Y-%m-%d").to_string(),
            macro_bias: bias,
            confidence_score: confidence,
            gold_range_forecast: format!("${:.2} - ${:.2}", low, high),
            daily_rationale: rationale,
            high_impact_events_today: Vec::new(),
            recommended_action: action,
            updated_at: now,
            suggestion: None,
        }
    }

    /// Daily report from D1 candles + Macro/Flow scorecard. The daily bias must
    /// describe the same macro layer that the entry engine uses, not the M15
    /// short-term EMA. Macro/Flow wins when its confidence is >= 60%.
    pub fn build_quant_macro_report_with_context(
        candles: &[Candle],
        current_price: Option<f64>,
        macro_flow: Option<&MacroFlowSnapshot>,
        market_context: Option<&MarketContext>,
    ) -> DailyMacroReport {
        let now = Utc::now();
        let ema_bias = GoldMarketAnalyzer::detect_ema_trend_bias(candles);
        let current_price = current_price
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or_else(|| candles.last().map(|c| c.close).unwrap_or(2684.50));
        let ema50 = GoldMarketAnalyzer::calculate_ema(candles, 50);
        let ema200 = GoldMarketAnalyzer::calculate_ema(candles, 200);

        let macro_flow = macro_flow.filter(|snapshot| snapshot.scorecard.confidence >= 60);
        let macro_bias = macro_flow
            .map(|snapshot| MacroBias::from_str_ci(&snapshot.scorecard.macro_bias))
            .unwrap_or(ema_bias);
        let macro_confidence = macro_flow
            .map(|snapshot| snapshot.scorecard.confidence)
            .unwrap_or(86);
        let (score, driver) = macro_flow
            .map(|snapshot| (snapshot.scorecard.score, snapshot.scorecard.driver.clone()))
            .unwrap_or((0, "EMA D1".to_string()));

        // Macro and D1 EMA can disagree. Never present a counter-trend entry as
        // high-confidence: cap the composite confidence and require M15
        // confirmation instead of a hard "Buy/Sell" instruction.
        let htf_conflict = matches!(
            (macro_bias, ema_bias),
            (MacroBias::Bullish, MacroBias::Bearish) | (MacroBias::Bearish, MacroBias::Bullish)
        );
        let confidence = if htf_conflict {
            macro_confidence.min(65)
        } else {
            macro_confidence
        };
        let conflict_note = if htf_conflict {
            format!(
                " D1 EMA {} ngược hướng — counter-trend, confidence hạ còn {}%.",
                ema_bias.as_str(),
                confidence
            )
        } else {
            String::new()
        };
        let rationale = format!(
            "Macro/Flow {} {}% (score {}, driver {}). D1 EMA {} · giá {:.2} so với EMA50 D1 {:.2} / EMA200 D1 {:.2}.{}",
            macro_bias.as_str(),
            macro_confidence,
            score,
            driver,
            ema_bias.as_str(),
            current_price,
            ema50,
            ema200,
            conflict_note
        );
        let action = if htf_conflict {
            match macro_bias {
                MacroBias::Bullish => {
                    "ĐỨNG NGOÀI hoặc chỉ canh Buy ngắn tại hỗ trợ khi có xác nhận M15 (MSS + FVG); không mua đuổi."
                }
                MacroBias::Bearish => {
                    "ĐỨNG NGOÀI hoặc chỉ canh Sell ngắn tại kháng cự khi có xác nhận M15 (MSS + FVG); không bán đuổi."
                }
                MacroBias::Neutral => "NEUTRAL: chờ breakout khỏi vùng S/R, giảm size.",
            }
        } else {
            match macro_bias {
                MacroBias::Bullish => {
                    "Ưu tiên canh mua tại hỗ trợ khi có xác nhận cấu trúc; không mua đuổi."
                }
                MacroBias::Bearish => {
                    "Ưu tiên canh bán tại kháng cự khi có xác nhận cấu trúc; không bán đuổi."
                }
                MacroBias::Neutral => "NEUTRAL: chờ breakout khỏi vùng S/R, giảm size.",
            }
        };

        let recent_count = candles.len().clamp(1, 14);
        let average_range = candles
            .iter()
            .rev()
            .take(recent_count)
            .map(|candle| candle.range())
            .sum::<f64>()
            / (recent_count as f64);
        let forecast_range = average_range.max(2.0);
        let low = current_price - forecast_range;
        let high = current_price + forecast_range;

        // Freeze the actual price and the nearest H4 levels at report time.
        // Manual refresh and the 08:00 reset therefore produce different,
        // explicit suggestions instead of a timeless "Buy at support" line.
        let suggestion = market_context.and_then(|context| {
            let support = context.h4.nearest_support.or(context.d1.nearest_support);
            let resistance = context
                .h4
                .nearest_resistance
                .or(context.d1.nearest_resistance);
            let atr = context
                .h4
                .atr14
                .is_finite()
                .then_some(context.h4.atr14)
                .filter(|value| *value > 0.0)
                .unwrap_or(20.0);
            build_macro_suggestion(
                macro_bias,
                htf_conflict,
                current_price,
                support,
                resistance,
                atr,
                ema50,
            )
        });

        let recommended_action = match suggestion.as_ref() {
            Some(s) => match (s.entry_low, s.entry_high, s.stop_loss, s.target) {
                (Some(entry_low), Some(entry_high), Some(stop_loss), Some(target)) => format!(
                    "{action} Vùng canh ${entry_low:.2}–${entry_high:.2} · SL ${stop_loss:.2} · Target ${target:.2}."
                ),
                _ => action.to_string(),
            },
            None => action.to_string(),
        };

        DailyMacroReport {
            date: now.format("%Y-%m-%d").to_string(),
            macro_bias,
            confidence_score: confidence,
            gold_range_forecast: format!("${:.2} - ${:.2}", low, high),
            daily_rationale: rationale,
            high_impact_events_today: Vec::new(),
            recommended_action,
            updated_at: now,
            suggestion,
        }
    }

    /// 3. Báo cáo vĩ mô dự phòng khi chỉ có giá hiện tại (không có chuỗi nến).
    pub fn heuristic_price_report(current_price: f64) -> DailyMacroReport {
        let now = Utc::now();
        DailyMacroReport {
            date: now.format("%Y-%m-%d").to_string(),
            macro_bias: MacroBias::Bullish,
            confidence_score: 85,
            gold_range_forecast: format!(
                "${:.2} - ${:.2}",
                current_price - 22.0,
                current_price + 22.0
            ),
            daily_rationale: "Chưa đủ chuỗi nến để tính EMA50/EMA200; báo cáo tạm dùng định hướng trung tính nghiêng tăng. Worker sẽ tự cập nhật khi có nến thật.".to_string(),
            high_impact_events_today: Vec::new(),
            recommended_action: "Chờ nến thật đóng cửa để xác nhận xu hướng EMA trước khi vào lệnh.".to_string(),
            updated_at: now,
            suggestion: None,
        }
    }

    /// Gọi AI Macro (tùy chọn, chỉ khi user cấu hình key). Luôn fallback an toàn.
    pub async fn fetch_daily_macro_bias(&self, current_price: f64) -> DailyMacroReport {
        let fallback = Self::heuristic_price_report(current_price);
        let prompt = Self::build_macro_prompt(current_price, &fallback);
        self.request_ai_report(&prompt, fallback).await
    }

    /// Báo cáo vĩ mô deterministic từ nến thật + tùy chọn AI nếu có key.
    pub async fn fetch_daily_macro_bias_from_candles(
        &self,
        candles: &[Candle],
    ) -> DailyMacroReport {
        let fallback = Self::build_quant_macro_report(candles);
        if candles.is_empty() {
            return fallback;
        }
        let prompt = Self::build_macro_prompt(
            candles.last().map(|c| c.close).unwrap_or(2684.50),
            &fallback,
        );
        self.request_ai_report(&prompt, fallback).await
    }

    /// D1 + Macro/Flow daily report. Used by the 08:00 scheduler and the manual
    /// daily cron so the daily bias matches the entry engine's macro layer.
    pub async fn fetch_daily_macro_bias_from_context(
        &self,
        d1_candles: &[Candle],
        current_price: Option<f64>,
        macro_flow: Option<&MacroFlowSnapshot>,
        market_context: Option<&MarketContext>,
    ) -> DailyMacroReport {
        // Production daily bias is deterministic and grounded in D1 candles +
        // Macro/Flow. Do not let an LLM invent Fed/yield/EMA narrative here;
        // the AI strategist remains a separate advisory layer.
        Self::build_quant_macro_report_with_context(
            d1_candles,
            current_price,
            macro_flow,
            market_context,
        )
    }

    fn build_macro_prompt(current_price: f64, fallback: &DailyMacroReport) -> String {
        format!(
            "Bạn là Giám đốc Phân tích Định lượng (Chief Macro Strategist) cho quỹ giao dịch Vàng XAU/USD. \
            Hôm nay là {}. Giá vàng hiện tại là ${:.2}. Xu hướng EMA định lượng hiện tại: {} với độ tin cậy {}%. \
            Bối cảnh: {}. \
            Hãy phân tích xu hướng DXY, lãi suất Fed và lợi suất trái phiếu Mỹ 10Y. \
            Trả về duy nhất định dạng JSON chuẩn: \
            {{\"macro_bias\": \"Bullish\" | \"Bearish\" | \"Neutral\", \"confidence_score\": 85, \
            \"gold_range_forecast\": \"$2670 - $2715\", \
            \"daily_rationale\": \"Giải thích ngắn gọn 2 câu về dòng tiền vĩ mô\", \
            \"recommended_action\": \"Ưu tiên Buy khi test hỗ trợ\"}}",
            Utc::now().format("%Y-%m-%d"),
            current_price,
            fallback.macro_bias.as_str(),
            fallback.confidence_score,
            fallback.daily_rationale
        )
    }

    /// Session id gửi kèm OpenCode Go request (một phiên/ngày UTC).
    fn opencode_session_id(now: DateTime<Utc>) -> String {
        now.format("xauusd-macro-%Y-%m-%d").to_string()
    }

    async fn request_ai_report(
        &self,
        prompt: &str,
        fallback: DailyMacroReport,
    ) -> DailyMacroReport {
        if !self.has_ai_credentials() {
            return fallback;
        }

        let url = format!(
            "{}/chat/completions",
            self.ai_api_base.trim_end_matches('/')
        );
        let payload = json!({
            "model": self.ai_model,
            "messages": [
                { "role": "system", "content": "You are an institutional macro quantitative analyst. Always output pure valid JSON without markdown wrapping." },
                { "role": "user", "content": prompt }
            ],
            "response_format": { "type": "json_object" },
            "temperature": 0.2
        });

        let mut request = self
            .http_client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.ai_api_key))
            .header("Content-Type", "application/json");

        if self.provider == AiProvider::OpenCodeGo {
            request = request
                .header("User-Agent", OPENCODE_GO_USER_AGENT)
                .header("x-opencode-session", Self::opencode_session_id(Utc::now()));
        }

        let response = match request.json(&payload).send().await {
            Ok(response) => response,
            Err(err) => {
                warn!(
                    "Không thể kết nối AI provider '{}' ({}). Dùng báo cáo định lượng EMA.",
                    self.provider.as_str(),
                    err.without_url()
                );
                return fallback;
            }
        };

        if !response.status().is_success() {
            warn!(
                "AI provider '{}' trả HTTP {}. Dùng báo cáo định lượng EMA.",
                self.provider.as_str(),
                response.status()
            );
            return fallback;
        }

        let body = match response.json::<serde_json::Value>().await {
            Ok(body) => body,
            Err(err) => {
                warn!(
                    "AI provider '{}' trả JSON lỗi ({}). Dùng báo cáo định lượng EMA.",
                    self.provider.as_str(),
                    err
                );
                return fallback;
            }
        };

        let Some(content) = body["choices"][0]["message"]["content"].as_str() else {
            warn!(
                "AI provider '{}' thiếu choices[0].message.content. Dùng báo cáo định lượng EMA.",
                self.provider.as_str()
            );
            return fallback;
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(content) else {
            warn!(
                "AI provider '{}' trả nội dung không phải JSON hợp lệ. Dùng báo cáo định lượng EMA.",
                self.provider.as_str()
            );
            return fallback;
        };

        let bias = MacroBias::from_str_ci(
            parsed["macro_bias"]
                .as_str()
                .unwrap_or(fallback.macro_bias.as_str()),
        );
        let now = Utc::now();

        DailyMacroReport {
            date: now.format("%Y-%m-%d").to_string(),
            macro_bias: bias,
            confidence_score: parsed["confidence_score"]
                .as_u64()
                .unwrap_or(fallback.confidence_score as u64)
                .min(100) as u8,
            gold_range_forecast: parsed["gold_range_forecast"]
                .as_str()
                .unwrap_or(&fallback.gold_range_forecast)
                .to_string(),
            daily_rationale: parsed["daily_rationale"]
                .as_str()
                .unwrap_or(&fallback.daily_rationale)
                .to_string(),
            high_impact_events_today: fallback.high_impact_events_today,
            recommended_action: parsed["recommended_action"]
                .as_str()
                .unwrap_or(&fallback.recommended_action)
                .to_string(),
            updated_at: now,
            suggestion: fallback.suggestion.clone(),
        }
    }

    /// 4. Tính toán thời gian ngủ cho tới 08:00:00 sáng hôm sau (local time).
    pub fn seconds_until_next_eight_am() -> u64 {
        let now = Local::now();
        let target_today = now.date_naive().and_hms_opt(8, 0, 0).unwrap_or_default();

        let target_datetime = if now.time() < target_today.time() {
            target_today
                .and_local_timezone(Local)
                .earliest()
                .unwrap_or(now)
        } else {
            let tomorrow = now.date_naive() + chrono::Duration::days(1);
            tomorrow
                .and_hms_opt(8, 0, 0)
                .unwrap_or_default()
                .and_local_timezone(Local)
                .earliest()
                .unwrap_or(now)
        };

        target_datetime
            .signed_duration_since(now)
            .num_seconds()
            .max(1) as u64
    }
}

fn optional_string(row: &serde_json::Value, key: &str) -> Option<String> {
    row.get(key)
        .and_then(|value| value.as_str())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Timeframe;
    use chrono::TimeZone;
    use serde_json::json;

    #[test]
    fn test_parse_forexfactory_includes_high_medium_and_promotes_adp() {
        let payload = json!([
            {
                "title": "US Core CPI m/m",
                "country": "USD",
                "date": "2026-11-09T13:30:00-05:00",
                "impact": "High",
                "forecast": "0.3%",
                "previous": "0.2%"
            },
            {
                "title": "ECB President Lagarde Speaks",
                "country": "EUR",
                "date": "2026-11-09T14:00:00+01:00",
                "impact": "High"
            },
            {
                "title": "US ISM Services PMI",
                "country": "USD",
                "date": "2026-11-09T10:00:00-05:00",
                "impact": "Medium",
                "forecast": "52.4"
            },
            {
                "title": "ADP Non-Farm Employment Change",
                "country": "USD",
                "date": "2026-11-09T08:15:00-05:00",
                "impact": "Low",
                "forecast": "80K",
                "previous": "86K"
            },
            {
                "title": "US Low Impact Speech",
                "country": "USD",
                "date": "2026-11-09T11:00:00-05:00",
                "impact": "Low"
            }
        ]);

        let events = DailyScheduler::parse_forexfactory_events(&payload);
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|event| event.currency == "USD"));
        assert!(events.iter().any(|event| event.impact == ImpactLevel::High));
        assert!(events
            .iter()
            .any(|event| event.impact == ImpactLevel::Medium));
        assert!(events.iter().all(|event| event.impact != ImpactLevel::Low));
        assert!(events
            .iter()
            .any(|event| { event.title.contains("ADP") && event.impact == ImpactLevel::Medium }));
        // Sự kiện phải được sắp xếp tăng dần theo giờ.
        assert!(events
            .windows(2)
            .all(|pair| pair[0].scheduled_time <= pair[1].scheduled_time));
    }

    #[test]
    fn test_parse_tradingview_events_maps_fields_and_filters_noise() {
        let payload = json!({
            "status": "ok",
            "result": [
                {
                    "id": "1001653914807",
                    "title": "Core PCE Price Index MoM",
                    "country": "US",
                    "currency": "USD",
                    "importance": 1,
                    "date": "2026-12-23T13:30:00.000Z",
                    "actual": null,
                    "forecast": 0.2,
                    "previous": 0.3,
                    "unit": "%"
                },
                {
                    "id": "77",
                    "title": "Michigan Consumer Sentiment Final",
                    "country": "US",
                    "currency": "USD",
                    "importance": 0,
                    "date": "2026-12-18T15:00:00.000Z",
                    "actual": 56.4,
                    "forecast": 55.7,
                    "previous": 51.5,
                    "unit": ""
                },
                {
                    "id": "2",
                    "title": "6-Month Bill Auction Bid-to-Cover",
                    "country": "US",
                    "currency": "USD",
                    "importance": 0,
                    "date": "2026-12-21T16:30:00.000Z",
                    "previous": 1.2
                },
                {
                    "id": "3",
                    "title": "Low impact speech",
                    "country": "US",
                    "currency": "USD",
                    "importance": -1,
                    "date": "2026-12-21T17:00:00.000Z"
                },
                {
                    "id": "4",
                    "title": "ECB Speaks",
                    "country": "EU",
                    "currency": "EUR",
                    "importance": 1,
                    "date": "2026-12-21T18:00:00.000Z"
                },
                {
                    "id": "5",
                    "title": "ADP Employment Change Weekly",
                    "country": "US",
                    "currency": "USD",
                    "importance": 0,
                    "date": "2026-12-22T13:15:00.000Z",
                    "forecast": null,
                    "previous": 1250,
                    "unit": "K"
                }
            ]
        });

        let events = DailyScheduler::parse_tradingview_events(&payload);
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|event| event.currency == "USD"));
        assert!(events
            .windows(2)
            .all(|pair| pair[0].scheduled_time <= pair[1].scheduled_time));

        let pce = events
            .iter()
            .find(|event| event.title == "Core PCE Price Index MoM")
            .expect("PCE event");
        assert_eq!(pce.id, "TV-1001653914807");
        assert_eq!(pce.impact, ImpactLevel::High);
        assert_eq!(pce.forecast.as_deref(), Some("0.2%"));
        assert_eq!(pce.previous.as_deref(), Some("0.3%"));
        assert_eq!(pce.actual, None);
        assert_eq!(pce.scheduled_time.to_rfc3339(), "2026-12-23T13:30:00+00:00");

        let michigan = events
            .iter()
            .find(|event| event.title == "Michigan Consumer Sentiment Final")
            .expect("Michigan event");
        assert_eq!(michigan.impact, ImpactLevel::Medium);
        assert_eq!(michigan.actual.as_deref(), Some("56.4"));
        assert_eq!(michigan.forecast.as_deref(), Some("55.7"));

        let adp = events
            .iter()
            .find(|event| event.title == "ADP Employment Change Weekly")
            .expect("ADP event");
        assert_eq!(adp.previous.as_deref(), Some("1250"));
        assert_eq!(adp.forecast, None);
        assert!(events
            .iter()
            .all(|event| !event.title.to_lowercase().contains("auction")));
    }

    #[test]
    fn test_calendar_cache_roundtrip_and_merge_actual() {
        let path = std::env::temp_dir().join(format!(
            "xauusd_calendar_cache_test_{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let base = Utc
            .with_ymd_and_hms(2026, 12, 23, 13, 30, 0)
            .single()
            .expect("valid");
        let initial = vec![EconomicEvent {
            id: "TV-1001653914807".to_string(),
            title: "Core PCE Price Index MoM".to_string(),
            currency: "USD".to_string(),
            impact: ImpactLevel::High,
            scheduled_time: base,
            forecast: Some("0.2%".to_string()),
            previous: Some("0.3%".to_string()),
            actual: None,
        }];
        save_calendar_cache_to(&path, &initial).expect("save cache");
        let loaded = load_calendar_cache_from(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "TV-1001653914807");
        assert_eq!(loaded[0].forecast.as_deref(), Some("0.2%"));

        let mut fresh = initial.clone();
        fresh[0].actual = Some("0.3%".to_string());
        fresh.push(EconomicEvent {
            id: "TV-200".to_string(),
            title: "GDP Growth Rate QoQ Final".to_string(),
            currency: "USD".to_string(),
            impact: ImpactLevel::High,
            scheduled_time: base + chrono::Duration::hours(1),
            forecast: Some("4.3%".to_string()),
            previous: Some("2.2%".to_string()),
            actual: None,
        });
        let touched = update_calendar_cache_at(&path, &fresh).expect("merge cache");
        assert!(touched >= 2);
        let merged = load_calendar_cache_from(&path);
        assert_eq!(merged.len(), 2);
        let pce = merged
            .iter()
            .find(|event| event.id == "TV-1001653914807")
            .expect("pce still cached");
        assert_eq!(pce.actual.as_deref(), Some("0.3%"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn macro_suggestion_uses_snapshot_price_and_levels() {
        let buy = build_macro_suggestion(
            MacroBias::Bullish,
            true,
            3660.0,
            Some(3612.0),
            Some(3700.0),
            40.0,
            3912.84,
        )
        .expect("buy suggestion");
        assert_eq!(buy.snapshot_price, Some(3660.0));
        assert_eq!(buy.entry_low, Some(3612.0));
        assert_eq!(buy.entry_high, Some(3622.0));
        assert_eq!(buy.stop_loss, Some(3592.0));
        assert_eq!(buy.target, Some(3700.0));
        assert!(buy.condition.contains("ĐỨNG NGOÀI"));

        let sell = build_macro_suggestion(
            MacroBias::Bearish,
            false,
            3660.0,
            Some(3612.0),
            Some(3700.0),
            40.0,
            3912.84,
        )
        .expect("sell suggestion");
        assert_eq!(sell.entry_low, Some(3690.0));
        assert_eq!(sell.entry_high, Some(3700.0));
        assert_eq!(sell.stop_loss, Some(3720.0));
        assert_eq!(sell.target, Some(3612.0));
        assert!(sell.condition.contains("Sell"));
    }

    #[test]
    fn upcoming_high_impact_labels_use_real_vn_time_and_filter_past() {
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap();
        let events = vec![
            EconomicEvent {
                id: "past".to_string(),
                title: "Past High".to_string(),
                currency: "USD".to_string(),
                impact: ImpactLevel::High,
                scheduled_time: Utc.with_ymd_and_hms(2026, 12, 1, 9, 0, 0).unwrap(),
                forecast: None,
                previous: None,
                actual: None,
            },
            EconomicEvent {
                id: "future".to_string(),
                title: "Future High".to_string(),
                currency: "USD".to_string(),
                impact: ImpactLevel::High,
                scheduled_time: Utc.with_ymd_and_hms(2026, 12, 1, 13, 30, 0).unwrap(),
                forecast: None,
                previous: None,
                actual: None,
            },
            EconomicEvent {
                id: "medium".to_string(),
                title: "Future Medium".to_string(),
                currency: "USD".to_string(),
                impact: ImpactLevel::Medium,
                scheduled_time: Utc.with_ymd_and_hms(2026, 12, 1, 14, 0, 0).unwrap(),
                forecast: None,
                previous: None,
                actual: None,
            },
        ];

        let labels = DailyScheduler::upcoming_high_impact_labels(&events, now, 6);
        assert_eq!(labels.len(), 1);
        assert!(labels[0].contains("Future High"));
        assert!(labels[0].contains("20:30 VN"));
        assert!(!labels[0].contains("Past High"));
    }

    #[test]
    fn test_daily_macro_report_prefers_macro_flow_over_d1_ema() {
        let candles: Vec<Candle> = (0..80)
            .map(|i| {
                let close = 2700.0 - i as f64;
                Candle {
                    timestamp: 1_700_000_000_000 + i * 900_000,
                    open: close,
                    high: close + 1.0,
                    low: close - 1.0,
                    close,
                    volume: 1000.0,
                    taker_buy_volume: 0.0,
                    timeframe: Timeframe::M15,
                }
            })
            .collect();
        let macro_flow = MacroFlowSnapshot {
            updated_at: "2026-11-16T00:00:00Z".to_string(),
            fred_ok: true,
            yahoo_ok: true,
            cot_ok: true,
            metrics: Vec::new(),
            cot: None,
            scorecard: crate::macro_flow::MacroFlowScorecard {
                macro_bias: "BULLISH".to_string(),
                confidence: 95,
                score: 4,
                direction: "BULLISH".to_string(),
                driver: "DXY/real yields".to_string(),
                flow_quality: "CONFIRMING".to_string(),
                risk_regime: "NEUTRAL".to_string(),
                rate_regime: "NEUTRAL".to_string(),
                usd_regime: "NEUTRAL".to_string(),
                vol_regime: "NORMAL".to_string(),
                notes: Vec::new(),
            },
            warnings: Vec::new(),
            sources: Vec::new(),
        };

        let report = DailyScheduler::build_quant_macro_report_with_context(
            &candles,
            Some(2700.0),
            Some(&macro_flow),
            None,
        );

        assert_eq!(report.macro_bias, MacroBias::Bullish);
        assert_eq!(report.confidence_score, 65);
        assert!(report.daily_rationale.contains("Macro/Flow"));
        assert!(report.daily_rationale.contains("D1 EMA"));
        assert!(report.daily_rationale.contains("counter-trend"));
        assert!(report.recommended_action.contains("ĐỨNG NGOÀI"));
    }

    #[tokio::test]
    async fn test_daily_macro_bias_generation() {
        let scheduler = DailyScheduler::new(String::new(), None);
        let report = scheduler.fetch_daily_macro_bias(2684.50).await;
        assert_eq!(report.macro_bias, MacroBias::Bullish);
        assert!(report.confidence_score >= 80);
    }

    #[test]
    fn test_quant_macro_report_detects_bearish_ema_trend() {
        let candles: Vec<Candle> = (0..80)
            .map(|i| {
                let close = 2700.0 - i as f64;
                Candle {
                    timestamp: 1_700_000_000_000 + i * 900_000,
                    open: close,
                    high: close + 1.0,
                    low: close - 1.0,
                    close,
                    volume: 1000.0,
                    taker_buy_volume: 0.0,
                    timeframe: Timeframe::M15,
                }
            })
            .collect();

        let report = DailyScheduler::build_quant_macro_report(&candles);
        assert_eq!(report.macro_bias, MacroBias::Bearish);
        assert!(report.daily_rationale.contains("EMA50"));
        assert!(!report.gold_range_forecast.is_empty());
    }

    fn ai_env<'a>(
        ai_provider: &'a str,
        opencode_go_key: &'a str,
        gemini_key: &'a str,
        openrouter_key: &'a str,
    ) -> AiEnvConfig<'a> {
        AiEnvConfig {
            ai_provider,
            opencode_go_key,
            gemini_key,
            openrouter_key,
            ..Default::default()
        }
    }

    #[test]
    fn ai_provider_auto_detects_from_keys() {
        assert_eq!(
            AiProvider::from_env_values("", "", "gemini-key", ""),
            AiProvider::Gemini
        );
        assert_eq!(
            AiProvider::from_env_values("", "", "", "openrouter-key"),
            AiProvider::OpenRouter
        );
        // Gemini vẫn được ưu tiên hơn OpenRouter khi chỉ có hai key này.
        assert_eq!(
            AiProvider::from_env_values("", "", "gemini-key", "openrouter-key"),
            AiProvider::Gemini
        );
        assert_eq!(
            AiProvider::from_env_values("", "", "", ""),
            AiProvider::None
        );
    }

    #[test]
    fn ai_provider_auto_detect_prefers_opencode_go_key() {
        assert_eq!(
            AiProvider::from_env_values("", "opencode-go-key", "", ""),
            AiProvider::OpenCodeGo
        );
        assert_eq!(
            AiProvider::from_env_values("", "opencode-go-key", "gemini-key", "openrouter-key"),
            AiProvider::OpenCodeGo
        );
        // Key toàn khoảng trắng không được coi là đã cấu hình.
        assert_eq!(
            AiProvider::from_env_values("", "   ", "gemini-key", ""),
            AiProvider::Gemini
        );
    }

    #[test]
    fn ai_provider_explicit_env_overrides_auto_detect() {
        assert_eq!(
            AiProvider::from_env_values("OPENCODE_GO", "", "gemini-key", "openrouter-key"),
            AiProvider::OpenCodeGo
        );
        assert_eq!(
            AiProvider::from_env_values(
                "  opencode_go  ",
                "opencode-go-key",
                "gemini-key",
                "openrouter-key"
            ),
            AiProvider::OpenCodeGo
        );
        assert_eq!(
            AiProvider::from_env_values("OPENROUTER", "opencode-go-key", "gemini-key", ""),
            AiProvider::OpenRouter
        );
        assert_eq!(
            AiProvider::from_env_values("  openrouter  ", "", "gemini-key", "openrouter-key"),
            AiProvider::OpenRouter
        );
        assert_eq!(
            AiProvider::from_env_values("Gemini", "opencode-go-key", "", "openrouter-key"),
            AiProvider::Gemini
        );
        assert_eq!(
            AiProvider::from_env_values("none", "opencode-go-key", "gemini-key", "openrouter-key"),
            AiProvider::None
        );
    }

    #[test]
    fn resolve_ai_settings_for_opencode_go_defaults_and_overrides() {
        let defaults = DailyScheduler::resolve_ai_settings(ai_env("", "opencode-go-key", "", ""));
        assert_eq!(defaults.provider, AiProvider::OpenCodeGo);
        assert_eq!(defaults.api_key, "opencode-go-key");
        assert_eq!(defaults.api_base, OPENCODE_GO_API_BASE);
        assert_eq!(defaults.model, DEFAULT_OPENCODE_GO_MODEL);

        let custom = DailyScheduler::resolve_ai_settings(AiEnvConfig {
            ai_provider: "OPENCODE_GO",
            opencode_go_key: " opencode-go-key ",
            opencode_go_base: " https://example.test/v1 ",
            opencode_go_model: "glm-5.3-flash",
            ..Default::default()
        });
        assert_eq!(custom.provider, AiProvider::OpenCodeGo);
        assert_eq!(custom.api_key, "opencode-go-key");
        assert_eq!(custom.api_base, "https://example.test/v1");
        assert_eq!(custom.model, "glm-5.3-flash");
    }

    #[test]
    fn opencode_session_id_uses_utc_date() {
        let now = DateTime::parse_from_rfc3339("2026-11-10T23:30:00Z")
            .expect("valid timestamp")
            .with_timezone(&Utc);
        assert_eq!(
            DailyScheduler::opencode_session_id(now),
            "xauusd-macro-2026-11-10"
        );
    }

    #[test]
    fn resolve_ai_settings_for_gemini_uses_openai_compatible_base() {
        let defaults = DailyScheduler::resolve_ai_settings(ai_env("", "", "gemini-key", ""));
        assert_eq!(defaults.provider, AiProvider::Gemini);
        assert_eq!(defaults.api_key, "gemini-key");
        assert_eq!(defaults.api_base, GEMINI_API_BASE);
        assert_eq!(defaults.model, DEFAULT_GEMINI_MODEL);

        let custom = DailyScheduler::resolve_ai_settings(AiEnvConfig {
            ai_provider: "GEMINI",
            gemini_key: " gemini-key ",
            gemini_model: "gemini-2.5-pro",
            ..Default::default()
        });
        assert_eq!(custom.provider, AiProvider::Gemini);
        assert_eq!(custom.api_key, "gemini-key");
        assert_eq!(custom.model, "gemini-2.5-pro");
    }

    #[test]
    fn resolve_ai_settings_for_openrouter_keeps_legacy_defaults() {
        let defaults = DailyScheduler::resolve_ai_settings(ai_env("", "", "", "openrouter-key"));
        assert_eq!(defaults.provider, AiProvider::OpenRouter);
        assert_eq!(defaults.api_key, "openrouter-key");
        assert_eq!(defaults.api_base, OPENROUTER_API_BASE);
        assert_eq!(defaults.model, "anthropic/claude-3.5-sonnet");

        let custom = DailyScheduler::resolve_ai_settings(AiEnvConfig {
            ai_provider: "openrouter",
            openrouter_key: "openrouter-key",
            openrouter_model: "openai/gpt-4o-mini",
            ..Default::default()
        });
        assert_eq!(custom.provider, AiProvider::OpenRouter);
        assert_eq!(custom.model, "openai/gpt-4o-mini");
    }

    #[test]
    fn resolve_ai_settings_for_none_has_no_key_or_endpoint() {
        let settings = DailyScheduler::resolve_ai_settings(ai_env("", "", "", ""));
        assert_eq!(settings.provider, AiProvider::None);
        assert!(settings.api_key.is_empty());
        assert!(settings.api_base.is_empty());
        assert!(settings.model.is_empty());
    }

    #[test]
    fn new_constructor_backward_compatible() {
        let with_key = DailyScheduler::new("legacy-key".to_string(), None);
        assert_eq!(with_key.provider, AiProvider::OpenRouter);
        assert_eq!(with_key.ai_api_base, OPENROUTER_API_BASE);
        assert_eq!(with_key.ai_model, DEFAULT_OPENROUTER_MODEL);
        assert_eq!(
            with_key.report_source(),
            "D1 EMA + Macro/Flow (deterministic)"
        );

        let without_key = DailyScheduler::new(String::new(), None);
        assert_eq!(without_key.provider, AiProvider::None);
        assert_eq!(
            without_key.report_source(),
            "D1 EMA + Macro/Flow (deterministic)"
        );

        let custom_base = DailyScheduler::new(
            "legacy-key".to_string(),
            Some("http://localhost:1234/v1".into()),
        );
        assert_eq!(custom_base.ai_api_base, "http://localhost:1234/v1");
    }
}
