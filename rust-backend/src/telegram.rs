use crate::ai_decision::AiDecision;
use crate::api::EntryCheckResult;
use crate::divergence_alerts::DivergenceAlert;
use crate::market_panorama::{HtfLevelView, MarketPanorama, PanoramaScenario, ZoneView};
use crate::market_view::{MarketOutlook, OutlookScenario};
use crate::models::{
    DailyMacroReport, EconomicEvent, EntryType, ImpactLevel, Signal, SignalStatus, SignalType,
};
use crate::news_impact::{NewsImpactRecord, Reaction};
use crate::notifications::NotificationStore;
use crate::retest_shadow::RetestLevels;
use crate::scenarios::{is_reference_only_scenario, Scenario, ScenarioResponse};
use crate::session_alerts::{BriefZone, SessionBriefing, TradingSession};
use crate::signal_review::truncate_sentences;
use crate::zone_plan;
use chrono::Duration;
use reqwest::Client;
use serde_json::json;
use std::sync::Arc;
use tracing::{error, info};

/// Soft cap for the reference-scenario Telegram message (Telegram hard limit is 4096).
const MAX_SCENARIO_MESSAGE_CHARS: usize = 3500;

const TELEGRAM_API_BASE: &str = "https://api.telegram.org";

#[derive(Clone)]
pub struct TelegramNotifier {
    client: Client,
    api_base: String,
    bot_token: String,
    chat_id: String,
    notifications: Option<Arc<NotificationStore>>,
}

/// Parse a comma-separated chat ID / channel username list.
pub fn parse_chat_ids(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

/// Dashboard-only delivery uses `0` as "no network message" sentinel; only
/// strictly positive ids are real Telegram message ids.
pub(crate) fn positive_message_id(id: i64) -> Option<i64> {
    (id > 0).then_some(id)
}

/// First real Telegram message id from a multi-chat send result.
pub(crate) fn first_positive_message_id(sent: &[(String, i64)]) -> Option<i64> {
    sent.iter().find_map(|(_, id)| positive_message_id(*id))
}

/// True when a signal/outcome alert should call the notifier: either a real
/// Telegram target exists or the notifier is in dashboard-only mode (where the
/// call persists an internal notification without network).
pub(crate) fn should_attempt_delivery(
    dashboard_mode: bool,
    enabled: bool,
    chat_count: usize,
) -> bool {
    enabled && (dashboard_mode || chat_count > 0)
}

/// Workflow `TELEGRAM` event status/detail for a signal delivery result.
pub(crate) fn telegram_workflow_event(message_id: Option<i64>) -> (&'static str, String) {
    match message_id.and_then(positive_message_id) {
        Some(id) => ("done", format!("scalp message {id}")),
        None => ("skipped", "dashboard-only · không gửi Telegram".to_string()),
    }
}

/// Multi-chat delivery outcome: dashboard-only success is skipped, real send
/// errors must surface as `failed` (never silently reported as dashboard-only).
pub(crate) fn telegram_delivery_from_result(
    result: Result<Vec<(String, i64)>, String>,
) -> (Option<i64>, &'static str, String) {
    match result {
        Ok(sent) => {
            let id = first_positive_message_id(&sent);
            let (status, detail) = telegram_workflow_event(id);
            (id, status, detail)
        }
        Err(err) => (None, "failed", format!("Telegram delivery failed: {err}")),
    }
}

/// Single-chat delivery outcome (legacy scanner SendResult<i64>).
pub(crate) fn telegram_delivery_from_single(
    result: Result<i64, String>,
) -> (Option<i64>, &'static str, String) {
    match result {
        Ok(raw) => {
            let id = positive_message_id(raw);
            let (status, detail) = telegram_workflow_event(id);
            (id, status, detail)
        }
        Err(err) => (None, "failed", format!("Telegram delivery failed: {err}")),
    }
}

/// A scenario is actionable for the scalp mirror when it is not reference-only
/// and either structurally valid or already triggered by price.
fn scenario_is_actionable(scenario: &Scenario, price: Option<f64>) -> bool {
    if is_reference_only_scenario(&scenario.id) {
        return false;
    }
    if scenario.valid {
        return true;
    }
    let (Some(trigger), Some(price)) = (scenario.trigger_price, price) else {
        return false;
    };
    match scenario.trigger_direction.trim().to_uppercase().as_str() {
        "ABOVE" => price > trigger,
        "BELOW" => price < trigger,
        // TOUCH needs candle wick data; only structural validity is available
        // in the frozen scenario response.
        _ => false,
    }
}

/// True when the scenario response contains at least one actionable setup.
pub fn scenarios_are_actionable(response: &ScenarioResponse) -> bool {
    response
        .scenarios
        .iter()
        .any(|scenario| scenario_is_actionable(scenario, response.price))
}

/// True when the daily view has a valid/triggered PRIMARY.
pub fn daily_view_is_actionable(outlook: &MarketOutlook) -> bool {
    outlook.plan_status.eq_ignore_ascii_case("TRIGGERED")
        || outlook
            .primary
            .as_ref()
            .is_some_and(|primary| primary.valid)
}

fn zone_alert_mode_enabled() -> bool {
    std::env::var("ZONE_ALERT_MODE")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

impl TelegramNotifier {
    pub fn new(bot_token: String, chat_id: String) -> Self {
        Self {
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
            api_base: TELEGRAM_API_BASE.to_string(),
            bot_token,
            chat_id,
            notifications: None,
        }
    }

    fn api_url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api_base, self.bot_token)
    }

    /// Attach a dashboard notification store. By default the notifier then runs
    /// dashboard-only and never performs any Telegram network call; a store with
    /// Telegram delivery enabled records on the dashboard *and* sends for real.
    pub fn with_notifications(mut self, store: Arc<NotificationStore>) -> Self {
        self.notifications = Some(store);
        self
    }

    /// Dashboard-only: alerts are stored internally and Telegram is not called.
    /// Without a bot token there is nothing to deliver to, even when enabled.
    pub fn dashboard_mode(&self) -> bool {
        self.notifications.as_ref().is_some_and(|store| {
            !store.telegram_delivery_enabled() || self.bot_token.trim().is_empty()
        })
    }

    /// Alerts are recorded on the dashboard, with or without Telegram delivery.
    pub fn has_dashboard(&self) -> bool {
        self.notifications.is_some()
    }

    fn channel_for_chat(&self, chat_id: &str) -> &'static str {
        let trimmed = chat_id.trim();
        if trimmed.is_empty() || trimmed == self.chat_id.trim() {
            "primary"
        } else {
            "scalp"
        }
    }

    /// Dashboard-only: the record is the delivery, so a storage error is an
    /// error. With Telegram delivery on, the record is a best-effort copy: it
    /// never blocks the real send, and callers that retry a failed send do not
    /// pile up identical dashboard entries.
    async fn record_dashboard(
        &self,
        channel: &str,
        category: Option<&str>,
        text: &str,
        signal_id: Option<&str>,
    ) -> Result<(), String> {
        let Some(store) = &self.notifications else {
            return Ok(());
        };
        if self.dashboard_mode() {
            store.try_push(channel, category, text, signal_id).await?;
        } else if !store.has_recent(channel, text).await {
            store.push(channel, category, text, signal_id).await;
        }
        Ok(())
    }

    /// Long-poll `getUpdates` for the command worker. Empty token is a no-op so
    /// tests and unconfigured deployments never touch the network.
    pub async fn get_updates(
        &self,
        offset: i64,
        timeout_secs: u64,
    ) -> Result<Vec<serde_json::Value>, String> {
        if self.dashboard_mode() {
            return Ok(Vec::new());
        }
        if self.bot_token.trim().is_empty() {
            return Ok(Vec::new());
        }

        let url = self.api_url("getUpdates");
        let request = self
            .client
            .get(&url)
            .query(&[
                ("offset", offset.to_string()),
                ("timeout", timeout_secs.to_string()),
                ("allowed_updates", "[\"message\"]".to_string()),
            ])
            .timeout(std::time::Duration::from_secs(
                timeout_secs.saturating_add(10),
            ));

        match request.send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    Ok(body
                        .get("result")
                        .and_then(|value| value.as_array())
                        .cloned()
                        .unwrap_or_default())
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    Err(format!("Telegram API Error: {err_text}"))
                }
            }
            Err(err) => {
                let err = err.without_url();
                Err(format!("Network Error: {err}"))
            }
        }
    }

    /// Send one HTML-formatted message to the configured chat. Empty
    /// token/chat keeps the simulator behavior used by the rest of the bot.
    pub async fn send_html_message(&self, text: &str) -> Result<i64, String> {
        self.record_dashboard("primary", None, text, None).await?;
        self.deliver_html_message(text).await
    }

    /// Network half of `send_html_message`, for callers that already recorded
    /// the alert under their own category.
    async fn deliver_html_message(&self, text: &str) -> Result<i64, String> {
        if self.dashboard_mode() {
            return Ok(0);
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!("⚠️ [Telegram Simulator] HTML message (chưa cấu hình token/chat)");
            return Ok(1001);
        }

        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    let msg_id = body["result"]["message_id"].as_i64().unwrap_or(0);
                    info!("✅ Đã gửi lệnh Telegram! Message ID: {}", msg_id);
                    Ok(msg_id)
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    error!("❌ Telegram command API lỗi: {}", err_text);
                    Err(format!("Telegram API Error: {err_text}"))
                }
            }
            Err(err) => {
                let err = err.without_url();
                error!("❌ Không thể gửi lệnh Telegram: {}", err);
                Err(format!("Network Error: {err}"))
            }
        }
    }

    /// Send one HTML message to an explicit chat ID using the configured bot
    /// token. Used by the setup-alert fan-out so the primary channel and the
    /// optional secondary channel receive the same event.
    pub async fn send_html_message_to(&self, chat_id: &str, text: &str) -> Result<i64, String> {
        let channel = self.channel_for_chat(chat_id);
        self.record_dashboard(channel, None, text, None).await?;
        self.deliver_html_message_to(chat_id, text).await
    }

    async fn deliver_html_message_to(&self, chat_id: &str, text: &str) -> Result<i64, String> {
        if self.dashboard_mode() {
            return Ok(0);
        }
        if self.bot_token.is_empty() || chat_id.trim().is_empty() {
            info!("⚠️ [Telegram Simulator] HTML message tới chat trống (chưa cấu hình)");
            return Ok(1001);
        }

        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": chat_id.trim(),
            "text": text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    Ok(body["result"]["message_id"].as_i64().unwrap_or(0))
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    Err(format!("Telegram API Error: {err_text}"))
                }
            }
            Err(err) => Err(format!("Network Error: {}", err.without_url())),
        }
    }

    fn mirror_chat_ids(&self, extra_chat_ids: &[String]) -> Vec<String> {
        extra_chat_ids
            .iter()
            .filter(|chat_id| chat_id.trim() != self.chat_id.trim())
            .cloned()
            .collect()
    }

    /// Send one HTML message to an explicit list of chat IDs. Returns every
    /// successful `(chat_id, message_id)` pair; a partial failure is logged but
    /// does not hide successful sends.
    pub async fn send_html_message_to_chats(
        &self,
        text: &str,
        chat_ids: &[String],
    ) -> Result<Vec<(String, i64)>, String> {
        if self.has_dashboard() {
            let mut sent = Vec::new();
            let mut seen: Vec<String> = Vec::new();
            for chat_id in chat_ids {
                let trimmed = chat_id.trim();
                if trimmed.is_empty() || seen.iter().any(|v| v == trimmed) {
                    continue;
                }
                seen.push(trimmed.to_string());
                let channel = self.channel_for_chat(trimmed);
                self.record_dashboard(channel, None, text, None).await?;
                sent.push((trimmed.to_string(), 0));
            }
            if self.dashboard_mode() {
                return Ok(sent);
            }
        }
        self.deliver_html_message_to_chats(text, chat_ids).await
    }

    /// Network half of `send_html_message_to_chats` (no dashboard record).
    async fn deliver_html_message_to_chats(
        &self,
        text: &str,
        chat_ids: &[String],
    ) -> Result<Vec<(String, i64)>, String> {
        if self.bot_token.is_empty() {
            info!("⚠️ [Telegram Simulator] HTML fan-out (chưa cấu hình token)");
            return Ok(Vec::new());
        }

        let mut sent = Vec::new();
        let mut errors = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for chat_id in chat_ids {
            let chat_id = chat_id.trim();
            if chat_id.is_empty() || seen.iter().any(|value| value == chat_id) {
                continue;
            }
            seen.push(chat_id.to_string());
            match self.deliver_html_message_to(chat_id, text).await {
                Ok(message_id) => sent.push((chat_id.to_string(), message_id)),
                Err(err) => errors.push(format!("{chat_id}: {err}")),
            }
        }

        if sent.is_empty() && !errors.is_empty() {
            Err(errors.join("; "))
        } else {
            if !errors.is_empty() {
                error!(
                    "❌ Telegram fan-out gửi lỗi một phần: {}",
                    errors.join("; ")
                );
            }
            Ok(sent)
        }
    }

    /// Fan out one setup event to the primary chat and optional extra chats.
    /// Returns every successful `(chat_id, message_id)` pair. A failure on one
    /// extra channel does not hide a successful primary-channel send.
    pub async fn send_setup_alert_text(
        &self,
        text: &str,
        extra_chat_ids: &[String],
    ) -> Result<Vec<(String, i64)>, String> {
        if self.has_dashboard() {
            let mut targets: Vec<String> = Vec::new();
            if !self.chat_id.trim().is_empty() {
                targets.push(self.chat_id.trim().to_string());
            }
            targets.extend(extra_chat_ids.iter().cloned());
            if targets.is_empty() {
                self.record_dashboard("primary", Some("setup"), text, None)
                    .await?;
                return Ok(Vec::new());
            }
            return self.send_html_message_to_chats(text, &targets).await;
        }
        if self.bot_token.is_empty() {
            info!("⚠️ [Telegram Simulator] Setup alert (chưa cấu hình token)");
            return Ok(Vec::new());
        }

        let mut targets: Vec<String> = Vec::new();
        if !self.chat_id.trim().is_empty() {
            targets.push(self.chat_id.trim().to_string());
        }
        targets.extend(extra_chat_ids.iter().cloned());
        if targets.is_empty() {
            info!("⚠️ [Telegram Simulator] Setup alert (chưa cấu hình chat ID)");
            return Ok(Vec::new());
        }

        self.send_html_message_to_chats(text, &targets).await
    }

    /// Plain-language direction for a measured reaction.
    fn reaction_label(reaction: Reaction) -> &'static str {
        match reaction {
            Reaction::Up => "BULLISH",
            Reaction::Down => "BEARISH",
            Reaction::Flat => "NEUTRAL",
            Reaction::Unknown => "CHƯA ĐO",
        }
    }

    fn format_pct_points(value: Option<f64>) -> String {
        value
            .filter(|value| value.is_finite())
            .map(|value| format!("{value:+.2}%"))
            .unwrap_or_else(|| "n/a".to_string())
    }

    fn format_reaction_points(value: Option<f64>) -> String {
        value
            .filter(|value| value.is_finite())
            .map(|value| format!("{value:+.2}"))
            .unwrap_or_else(|| "n/a".to_string())
    }

    fn format_reaction_pct(value: Option<f64>) -> String {
        value
            .filter(|value| value.is_finite())
            .map(|value| format!("{value:+.2}%"))
            .unwrap_or_else(|| "n/a".to_string())
    }

    /// Advisory Telegram alert after a High-Impact USD event.
    ///
    /// `stage` is `"15m"` (initial) or `"60m"` (update). The message never
    /// contains Entry/SL/TP or a BUY/SELL instruction.
    pub fn format_news_impact_message(record: &NewsImpactRecord, stage: &str) -> String {
        let title = Self::escape_html(&record.title);
        let time_vn = (record.scheduled_time + Duration::hours(7)).format("%d/%m %H:%M");
        let actual = Self::escape_html(record.actual.as_deref().unwrap_or("n/a"));
        let forecast = Self::escape_html(record.forecast.as_deref().unwrap_or("n/a"));
        let gold_label = Self::reaction_label(record.reaction);
        let usd_label = record
            .usd
            .as_ref()
            .map(|usd| Self::reaction_label(usd.reaction))
            .unwrap_or("CHƯA ĐO");
        let is_update = stage.eq_ignore_ascii_case("60m");
        let stage_label = if is_update {
            "CẬP NHẬT +60m"
        } else {
            "SƠ BỘ +15m"
        };

        let gold_detail = if is_update {
            format!(
                "+15m {} pts ({}) · +60m {} pts ({})",
                Self::format_reaction_points(record.return_15m),
                Self::format_reaction_pct(record.return_15m_pct),
                Self::format_reaction_points(record.return_60m),
                Self::format_reaction_pct(record.return_60m_pct),
            )
        } else {
            format!(
                "+15m {} pts ({})",
                Self::format_reaction_points(record.return_15m),
                Self::format_reaction_pct(record.return_15m_pct),
            )
        };
        let usd_detail = match record.usd.as_ref() {
            Some(usd) if is_update => format!(
                "+15m {} · +60m {}",
                Self::format_pct_points(usd.return_15m_pct),
                Self::format_pct_points(usd.return_60m_pct),
            ),
            Some(usd) => format!("+15m {}", Self::format_pct_points(usd.return_15m_pct)),
            None => "chưa có dữ liệu DXY".to_string(),
        };

        format!(
            "🔴 <b>TIN ĐỎ USD — NEWS IMPACT</b>\n<b>{title}</b>\n{time_vn} VN · High · USD · Thực tế {actual} / Dự báo {forecast}\n⏱ <b>{stage_label}</b>\n\n📊 <b>VÀNG:</b> {gold_label} · {gold_detail}\n💵 <b>USD/DXY:</b> {usd_label} · {usd_detail}\n\n⚠️ Advisory — đo phản ứng sau tin, không phải Entry/SL/TP; không ảnh hưởng tín hiệu."
        )
    }

    /// Send the advisory News Impact alert to the primary chat.
    pub async fn send_news_impact_alert(
        &self,
        record: &NewsImpactRecord,
        stage: &str,
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let text = Self::format_news_impact_message(record, stage);
            self.record_dashboard("primary", Some("news_impact"), &text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        let text = Self::format_news_impact_message(record, stage);
        self.deliver_html_message(&text).await
    }

    /// Send the advisory News Impact alert to an explicit chat list (scalp).
    pub async fn send_news_impact_alert_to_chats(
        &self,
        record: &NewsImpactRecord,
        stage: &str,
        chat_ids: &[String],
    ) -> Result<Vec<(String, i64)>, String> {
        if self.has_dashboard() {
            let text = Self::format_news_impact_message(record, stage);
            if chat_ids.is_empty() {
                self.record_dashboard("scalp", Some("news_impact"), &text, None)
                    .await?;
                return Ok(vec![("scalp".to_string(), 0)]);
            }
            return self.send_html_message_to_chats(&text, chat_ids).await;
        }
        if chat_ids.is_empty() {
            return Ok(Vec::new());
        }
        let text = Self::format_news_impact_message(record, stage);
        self.deliver_html_message_to_chats(&text, chat_ids).await
    }

    /// Escape các ký tự đặc biệt của Telegram HTML parse mode.
    /// Bắt buộc với mọi dữ liệu động (ticker, comment webhook, ghi chú phân tích),
    /// nếu không Telegram sẽ trả `400 Bad Request: can't parse entities`.
    pub(crate) fn escape_html(input: &str) -> String {
        input
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    /// Zone-advisory alert: fixed 20-point SL, TP1 20 (50% partial), TP2 40-50.
    /// Never shows lot, account %, risk budget or position management.
    pub fn format_zone_signal_message(signal: &Signal) -> String {
        let side = match signal.signal_type {
            SignalType::Buy => "BUY",
            SignalType::Sell => "SELL",
        };
        let symbol = Self::escape_html(&signal.symbol);
        let (stop_loss, take_profit_1, take_profit_2, tp2_points) =
            zone_plan::levels(signal.entry_price, side, Some(signal.take_profit_2));
        let rr2 = tp2_points / zone_plan::SL_POINTS;
        format!(
            "🎯 <b>ZONE ALERT — {symbol} · {side}</b>\n\
             Entry (trigger) <code>{:.2}</code>\n\
             SL <b>{:.0} giá</b> → {:.2} · TP1 <b>{:.0} giá</b> → {:.2} (chốt 50%, BE+1)\n\
             TP2 <b>{:.0}–{:.0} giá</b> → {:.2} ({:.1} giá) · R:R TP2 1:{:.2}\n\
             ⚠️ Reference only: không lot/risk/account %, không auto-trade, không phải GOLD SIGNAL.",
            signal.entry_price,
            zone_plan::SL_POINTS,
            stop_loss,
            zone_plan::TP1_POINTS,
            take_profit_1,
            zone_plan::TP2_MIN_POINTS,
            zone_plan::TP2_MAX_POINTS,
            take_profit_2,
            tp2_points,
            rr2
        )
    }

    pub fn format_signal_message(signal: &Signal) -> String {
        if zone_alert_mode_enabled() {
            return Self::format_zone_signal_message(signal);
        }
        let (action_icon, action_text) = match signal.signal_type {
            SignalType::Buy => ("🟢", "BUY / LONG"),
            SignalType::Sell => ("🔴", "SELL / SHORT"),
        };

        let symbol = Self::escape_html(&signal.symbol);
        let entry_label = signal.entry_type.as_str();
        let data_source = Self::escape_html(&signal.data_source);
        let retest_line = signal
            .retest_limit_price
            .map(|price| format!("🔁 <b>Vùng Limit Retest:</b> <code>${:.2}</code>\n", price))
            .unwrap_or_default();
        let fill_line = match signal.entry_type {
            EntryType::Limit | EntryType::Breakout => {
                let mut line = format!(
                    "{} <b>Trạng thái khớp:</b> {}\n",
                    if signal.is_entry_filled { "✅" } else { "⏳" },
                    if signal.is_entry_filled {
                        "FILLED"
                    } else {
                        "PENDING"
                    }
                );
                if !signal.is_entry_filled {
                    line.push_str(&format!(
                        "⚠️ <b>PENDING</b> — chỉ khớp khi giá chạm <code>${:.2}</code>; \
                         KHÔNG market sell/chase tại giá hiện tại.\n",
                        signal.entry_price
                    ));
                }
                line
            }
            EntryType::Market => String::new(),
        };
        let price_action = Self::escape_html(&signal.price_action_notes);
        let volume_analysis = Self::escape_html(&signal.volume_analysis_notes);
        let rationale = Self::escape_html(&signal.full_rationale);
        let ai_review_line = signal
            .ai_verdict
            .as_deref()
            .map(|verdict| {
                let confidence = signal.ai_confidence.unwrap_or(0.0).clamp(0.0, 1.0) * 100.0;
                let reason = signal.ai_reason.as_deref().unwrap_or("");
                format!(
                    "🤖 <b>AI Risk Officer:</b> {} · confidence {:.0}%\n• {}\n",
                    Self::escape_html(verdict),
                    confidence,
                    Self::escape_html(reason)
                )
            })
            .unwrap_or_default();
        let volume_delta_line = signal
            .delta_ratio
            .map(|ratio| {
                format!(
                    "📊 <b>Volume Delta:</b> <code>{:.2}</code> | CVD: <code>{:.0}</code>\n",
                    ratio,
                    signal.cvd.unwrap_or(0.0)
                )
            })
            .unwrap_or_default();
        let rsi_line = signal
            .rsi_value
            .map(|value| {
                let state = Self::escape_html(signal.rsi_state.as_deref().unwrap_or("Neutral"));
                let divergence = signal
                    .rsi_divergence
                    .as_deref()
                    .filter(|label| !label.eq_ignore_ascii_case("none"))
                    .map(|label| format!(" · {} Divergence", Self::escape_html(label)))
                    .unwrap_or_default();
                format!(
                    "📐 <b>RSI M15:</b> <code>{:.1}</code> · {}{}\n",
                    value, state, divergence
                )
            })
            .unwrap_or_default();
        let macro_flow_line = signal
            .macro_flow_alignment
            .as_deref()
            .map(|alignment| {
                let note = signal
                    .macro_flow_note
                    .as_deref()
                    .filter(|note| !note.is_empty())
                    .map(|note| format!(" — {}", Self::escape_html(note)))
                    .unwrap_or_default();
                format!(
                    "🌐 <b>Macro/Flow:</b> {}{}\n",
                    Self::escape_html(alignment),
                    note
                )
            })
            .unwrap_or_default();

        format!(
            "🚨 <b>GOLD SIGNAL ALERT | {}</b> 🚨\n\
            ━━━━━━━━━━━━━━━━━━━━━━\n\
            📊 <b>Lệnh:</b> {} <code>{}</code>\n\
            ⏱ <b>Khung:</b> <code>{}</code>\n\
            💵 <b>Entry ({}):</b> <code>${:.2}</code>\n\
            🕯 <b>Giá đóng nến gần nhất:</b> <code>${:.2}</code>\n\
            {}\
            📡 <b>Nguồn giá:</b> <code>{}</code>\n\
            {}\
            🎯 <b>Take Profit 1 (1:2):</b> <code>${:.2}</code> (+{:.1} pts)\n\
            🚀 <b>Take Profit 2 (1:3):</b> <code>${:.2}</code> (+{:.1} pts)\n\
            🛑 <b>Stop Loss:</b> <code>${:.2}</code> (-{:.1} pts)\n\
            ⚖️ <b>Tỷ lệ R:R:</b> <b>1:{:.2}</b>\n\
            ━━━━━━━━━━━━━━━━━━━━━━\n\
            🔍 <b>Phân tích Kỹ thuật & Volume:</b>\n\
            • <b>Price Action:</b> {}\n\
            • <b>Volume Absorption:</b> {}\n\
            {}\
            {}\
            {}\
            • <b>Đánh giá:</b> {}\n\
            {}\
            ━━━━━━━━━━━━━━━━━━━━━━\n\
            ⚠️ <i>View-only: không tính lot/risk; người dùng tự quyết định khối lượng.</i>\n\
            ⚡ <i>Engine: Rust Gold Signal Bot v1.0 (Tokio/Axum)</i>",
            symbol,
            action_icon,
            action_text,
            signal.timeframe,
            entry_label,
            signal.entry_price,
            signal.candle_close_price,
            retest_line,
            data_source,
            fill_line,
            signal.take_profit_1,
            signal.reward_points_tp1,
            signal.take_profit_2,
            signal.reward_points_tp2,
            signal.stop_loss,
            signal.risk_points,
            signal.risk_reward_ratio,
            price_action,
            volume_analysis,
            volume_delta_line,
            rsi_line,
            macro_flow_line,
            rationale,
            ai_review_line
        )
    }

    /// Gửi thông báo tín hiệu tới Telegram Channel / Group / DM
    /// Send one Telegram message with bounded retries for transient failures.
    /// Critical alerts (signal/outcome) use this instead of a single attempt.
    async fn send_message_with_retry(
        &self,
        payload: &serde_json::Value,
        label: &str,
    ) -> Result<i64, String> {
        let url = self.api_url("sendMessage");
        let mut last_error = String::new();
        for attempt in 0..3u32 {
            match self.client.post(&url).json(payload).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    return Ok(body["result"]["message_id"].as_i64().unwrap_or(0));
                }
                Ok(resp) => {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    last_error = format!("Telegram API Error: {err_text}");
                    error!(
                        "❌ Telegram {} attempt {}/3 failed: {}",
                        label,
                        attempt + 1,
                        last_error
                    );
                }
                Err(err) => {
                    last_error = format!("Network Error: {}", err.without_url());
                    error!(
                        "❌ Telegram {} attempt {}/3 failed: {}",
                        label,
                        attempt + 1,
                        last_error
                    );
                }
            }
            if attempt < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(500 * (attempt as u64 + 1)))
                    .await;
            }
        }
        Err(last_error)
    }

    pub async fn send_signal_alert(&self, signal: &Signal) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_signal_message(signal);
            self.record_dashboard("primary", Some("signal"), &message_text, Some(&signal.id))
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            let msg = "Telegram Bot Token hoặc Chat ID chưa được cấu hình!".to_string();
            info!("⚠️ [Telegram Simulator] {}", msg);
            return Ok(1001); // Giả lập thành công khi test local
        }

        let message_text = Self::format_signal_message(signal);
        let payload = json!({
            "chat_id": self.chat_id,
            "text": message_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        let msg_id = self.send_message_with_retry(&payload, "signal").await?;
        info!(
            "✅ Đã gửi tín hiệu thành công tới Telegram! Message ID: {}",
            msg_id
        );
        Ok(msg_id)
    }

    /// Định dạng cảnh báo phân kỳ RSI — advisory, không chứa entry/SL/TP.
    pub fn format_divergence_message(alert: &DivergenceAlert) -> String {
        let timeframe = Self::escape_html(&alert.timeframe);
        let symbol = Self::escape_html(&alert.symbol);
        let bias = if alert.direction.trim().eq_ignore_ascii_case("BEARISH") {
            "GIẢM"
        } else {
            "TĂNG"
        };
        let hidden = alert.kind.trim().eq_ignore_ascii_case("HIDDEN");
        let kind = if hidden { "ẨN " } else { "" };
        let note = Self::escape_html(if alert.meaning.trim().is_empty() {
            &alert.note
        } else {
            &alert.meaning
        });
        let mtf = Self::escape_html(&alert.mtf_context);
        let action = Self::escape_html(&alert.action_bias);
        let confirmation = Self::escape_html(&alert.confirmation);

        let legs = match (
            alert.price_first,
            alert.price_second,
            alert.rsi_first,
            alert.rsi_second,
        ) {
            (Some(price_first), Some(price_second), Some(rsi_first), Some(rsi_second)) => {
                let leg_label = match alert.leg.trim().to_lowercase().as_str() {
                    "high" => "Giá (đỉnh):",
                    "low" => "Giá (đáy):",
                    _ => "Giá:",
                };
                format!(
                    "{leg_label} {:.2} → {:.2}\nRSI: {:.1} → {:.1}\n",
                    price_first, price_second, rsi_first, rsi_second
                )
            }
            _ => String::new(),
        };

        let context_line = if mtf.trim().is_empty() {
            String::new()
        } else {
            format!("{mtf}\n")
        };
        let action_line = if action.trim().is_empty() {
            String::new()
        } else {
            format!("Ưu tiên: {action}\n")
        };
        let confirmation_line = if confirmation.trim().is_empty() {
            String::new()
        } else {
            format!("{confirmation}\n")
        };

        format!(
            "⚠️ <b>PHÂN KỲ {kind}{bias}</b> · {timeframe}\n\
             {symbol} · Giá {:.2}\n\
             RSI(14): {:.1}\n\
             {legs}{note}\n\
             {context_line}{action_line}{confirmation_line}\
             Cảnh báo động lượng — không phải điểm entry.",
            alert.price, alert.rsi
        )
    }

    /// Gửi cảnh báo phân kỳ RSI. Token/Chat trống = simulator thành công (Ok(1001)).
    /// Hàm này không đụng tới quota hay danh sách tín hiệu giao dịch.
    pub async fn send_divergence_alert(&self, alert: &DivergenceAlert) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_divergence_message(alert);
            self.record_dashboard("primary", Some("divergence"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!(
                "⚠️ [Telegram Simulator] Divergence alert {} {} (chưa cấu hình token)",
                alert.timeframe, alert.direction
            );
            return Ok(1001);
        }

        let message_text = Self::format_divergence_message(alert);
        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": message_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    let msg_id = body["result"]["message_id"].as_i64().unwrap_or(0);
                    info!(
                        "✅ Đã gửi cảnh báo phân kỳ {} {} tới Telegram! Message ID: {}",
                        alert.timeframe, alert.direction, msg_id
                    );
                    Ok(msg_id)
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    error!("❌ Telegram divergence API lỗi: {}", err_text);
                    Err(format!("Telegram API Error: {}", err_text))
                }
            }
            Err(err) => {
                let err = err.without_url();
                error!("❌ Không thể gửi cảnh báo phân kỳ tới Telegram: {}", err);
                Err(format!("Network Error: {}", err))
            }
        }
    }

    /// Định dạng cảnh báo trigger của PRIMARY scenario trên nến M15 đã đóng.
    ///
    /// Đây là cảnh báo trigger read-only, KHÔNG phải trade signal đã xác nhận:
    /// không có quota, không lưu signal và không tự vào lệnh. Mọi text động đều
    /// được escape HTML trước khi gửi.
    pub fn format_action_trigger_message(scenario: &Scenario, candle_close: f64) -> String {
        let name = Self::escape_html(&truncate_chars(&scenario.name, 80));
        let direction_raw = scenario.trigger_direction.trim().to_uppercase();
        let direction = if direction_raw.is_empty() {
            "NONE".to_string()
        } else {
            Self::escape_html(&truncate_chars(&direction_raw, 16))
        };
        let timeframe = {
            let value = scenario.trigger_timeframe.trim();
            if value.is_empty() {
                "M15".to_string()
            } else {
                Self::escape_html(&truncate_chars(value, 12))
            }
        };
        let macro_alignment = Self::escape_html(&truncate_chars(&scenario.macro_alignment, 40));
        let trigger_price = format_level(scenario.trigger_price);
        let entry = format_level(scenario.entry);
        let stop_loss = format_level(scenario.stop_loss);
        let take_profit_1 = format_level(scenario.take_profit_1);
        let take_profit_2 = format_level(scenario.take_profit_2);
        let risk_reward = scenario
            .risk_reward
            .filter(|value| value.is_finite())
            .map(|value| format!("{value:.2}"))
            .unwrap_or_else(|| "—".to_string());

        format!(
            "🎯 <b>SCENARIO TRIGGER — DISCRETIONARY</b> — {name}\n\
             XAU/USD · {timeframe} close {candle_close:.2} {direction} {trigger_price}\n\
             Entry {entry} · SL {stop_loss} · TP1 {take_profit_1} · TP2 {take_profit_2} · R:R 1:{risk_reward}\n\
             Macro/Flow: {macro_alignment}\n\
             Volume: tick/proxy tùy nguồn — chỉ là volume tương đối, không phải volume XAU/USD thật.\n\
             Đây là cảnh báo trigger của kịch bản, KHÔNG phải sniper signal đã xác nhận."
        )
    }

    fn setup_flags_line(flags: &[String]) -> String {
        if flags.is_empty() {
            "Flags: —".to_string()
        } else {
            format!(
                "Flags: <b>{}</b>",
                flags
                    .iter()
                    .map(|flag| Self::escape_html(flag))
                    .collect::<Vec<_>>()
                    .join(" · ")
            )
        }
    }

    fn setup_structure_note(flags: &[String]) -> &'static str {
        if flags.iter().any(|flag| flag == "STRUCTURE_INVALID") {
            "⚠️ Structure INVALID — zone reference only; không phải qualified signal.\n"
        } else {
            ""
        }
    }

    fn setup_session_label(in_session: bool) -> &'static str {
        if in_session {
            "IN"
        } else {
            "OUT"
        }
    }

    fn setup_side(scenario: &Scenario) -> &'static str {
        match scenario.bias.trim().to_uppercase().as_str() {
            "BULLISH" => "BUY",
            "BEARISH" => "SELL",
            _ => "NONE",
        }
    }

    fn setup_trigger_condition(scenario: &Scenario) -> String {
        match (scenario.trigger_price, scenario.trigger_direction.as_str()) {
            (Some(price), "ABOVE") => format!("M15 close &gt; {price:.2}"),
            (Some(price), "BELOW") => format!("M15 close &lt; {price:.2}"),
            (Some(price), "TOUCH") => format!("M15 touch {price:.2}"),
            (Some(price), _) => format!("M15 {price:.2}"),
            (None, _) => "—".to_string(),
        }
    }

    /// PRE_ALERT: price is inside/near the scenario zone but the M15 candle has
    /// NOT confirmed the trigger. Deliberately contains **no Entry/SL/TP/Lot**.
    #[allow(clippy::too_many_arguments)]
    pub fn format_pre_alert_message(
        scenario: &Scenario,
        price: f64,
        distance: f64,
        watch_distance: f64,
        distance_atr: Option<f64>,
        in_session: bool,
        flags: &[String],
        zone_low: f64,
        zone_high: f64,
        confirmation: &str,
        context_line: &str,
    ) -> String {
        let name = Self::escape_html(&truncate_chars(&scenario.name, 80));
        let side = Self::setup_side(scenario);
        let trigger = Self::setup_trigger_condition(scenario);
        let distance_atr = distance_atr
            .map(|value| format!("{value:.2}×ATR"))
            .unwrap_or_else(|| "—".to_string());
        let alignment = Self::escape_html(&truncate_chars(&scenario.macro_alignment, 40));
        let confirmation = Self::escape_html(&truncate_chars(confirmation, 160));
        let invalidation = Self::escape_html(&truncate_chars(&scenario.invalidation, 180));
        let context_line = Self::escape_html(&truncate_chars(context_line, 180));
        let setup_text = Self::escape_html(&truncate_chars(&scenario.trigger, 180));
        let structure_note = Self::setup_structure_note(flags);
        format!(
            "👀 <b>PRE_ALERT — SETUP WATCHING</b> — {name}\n\
             XAU/USD · <b>{side}</b> · Conf {confidence}% · M15 close <code>{price:.2}</code> · session {session} · {flags}\n\
             Zone test <code>{zone_low:.2}–{zone_high:.2}</code> · Trigger {trigger}\n\
             Setup: {setup_text}\n\
             Cách trigger <code>{distance:.2}</code> điểm ({distance_atr}) · ngưỡng watch {watch_distance:.2}\n\
             Context: {context_line}\n\
             Confirmation: {confirmation}\n\
             Invalidation: {invalidation}\n\
             Macro/Flow: {alignment}\n\
             {structure_note}⏳ <b>CHƯA phải entry.</b> Chờ nến M15 đóng xác nhận. Không lot/risk/account %.",
            confidence = scenario.confidence,
            session = Self::setup_session_label(in_session),
            flags = Self::setup_flags_line(flags)
        )
    }

    /// TRIGGERED: the scenario trigger was confirmed by a closed M15 candle.
    /// Full reference levels + flags, but still view-only (no lot/risk).
    #[allow(clippy::too_many_arguments)]
    pub fn format_triggered_message(
        scenario: &Scenario,
        candle_close: f64,
        in_session: bool,
        flags: &[String],
        zone_low: f64,
        zone_high: f64,
        retest_low: f64,
        retest_high: f64,
        confirmation: &str,
        context_line: &str,
    ) -> String {
        let name = Self::escape_html(&truncate_chars(&scenario.name, 80));
        let role = Self::escape_html(&truncate_chars(&scenario.role, 24));
        let side = Self::setup_side(scenario);
        let trigger = Self::setup_trigger_condition(scenario);
        let entry = scenario
            .entry
            .or(scenario.trigger_price)
            .unwrap_or(candle_close);
        let (stop_loss, take_profit_1, take_profit_2, tp2_points) =
            zone_plan::levels(entry, side, scenario.take_profit_2);
        let alignment = Self::escape_html(&truncate_chars(&scenario.macro_alignment, 40));
        let confirmation = Self::escape_html(&truncate_chars(confirmation, 160));
        let invalidation = Self::escape_html(&truncate_chars(&scenario.invalidation, 180));
        let context_line = Self::escape_html(&truncate_chars(context_line, 180));
        let setup_text = Self::escape_html(&truncate_chars(&scenario.trigger, 180));
        let structure_note = Self::setup_structure_note(flags);
        format!(
            "🎯 <b>CONFIRMED SIGNAL — SETUP TRIGGERED</b> — {name}\n\
             XAU/USD · <b>{side}</b> · M15 close <code>{candle_close:.2}</code> · session {session}\n\
             {role} · Conf {confidence}% · {flags}\n\
             Trigger {trigger} · Zone <code>{zone_low:.2}–{zone_high:.2}</code>\n\
             Setup: {setup_text}\n\
             Context: {context_line}\n\
             Entry <code>{entry:.2}</code> · SL 20 giá → {stop_loss:.2} · TP1 20 giá → {take_profit_1:.2} (50%, BE+1) · TP2 40–50 giá → {take_profit_2:.2} ({tp2_points:.1} giá) · R:R TP2 1:{rr:.2}\n\
             Retest zone <code>{retest_low:.2}–{retest_high:.2}</code> · Confirmation: {confirmation}\n\
             Invalidation: {invalidation}\n\
             Macro/Flow: {alignment}\n\
             {structure_note}🔒 <b>View-only:</b> không lot, không risk %, không account size.\n\
             ✅ Đã ghi nhận là SIGNAL xác nhận (view-only). Không phải sniper signal AI; không auto-trade.",
            confidence = scenario.confidence,
            session = Self::setup_session_label(in_session),
            flags = Self::setup_flags_line(flags),
            rr = tp2_points / zone_plan::SL_POINTS
        )
    }

    /// INVALIDATED: the tracked setup violated its structural invalidation.
    /// No new entry is offered; this only cancels the reference plan.
    pub fn format_invalidated_message(
        scenario: &Scenario,
        candle_close: f64,
        in_session: bool,
        flags: &[String],
        reason: &str,
    ) -> String {
        let name = Self::escape_html(&truncate_chars(&scenario.name, 80));
        let role = Self::escape_html(&truncate_chars(&scenario.role, 24));
        let side = Self::setup_side(scenario);
        let alignment = Self::escape_html(&truncate_chars(&scenario.macro_alignment, 40));
        let invalidation = Self::escape_html(&truncate_chars(&scenario.invalidation, 180));
        let reason = Self::escape_html(&truncate_chars(reason, 220));
        format!(
            "🛑 <b>INVALIDATED — SETUP CANCELLED</b> — {name}\n\
             XAU/USD · <b>{side}</b> · M15 close <code>{candle_close:.2}</code> · session {session}\n\
             {role} · {flags}\n\
             Lý do: {reason}\n\
             Invalidation: {invalidation}\n\
             Macro/Flow: {alignment}\n\
             🚫 Setup đã hủy — không còn entry/SL/TP active. Không vào lệnh mới.\n\
             🔒 View-only: không lot, không risk %, không account size.",
            session = Self::setup_session_label(in_session),
            flags = Self::setup_flags_line(flags)
        )
    }

    /// Gửi cảnh báo trigger kịch bản. Token/Chat trống = simulator thành công (Ok(1001)).
    /// Hàm này không đụng tới quota, danh sách tín hiệu hay trạng thái giao dịch.
    /// Setup-watching alert: price is approaching a valid trigger, but the M15
    /// candle has NOT confirmed it. Deliberately contains no Entry/SL/TP/Lot.
    pub fn format_setup_watching_message(scenario: &Scenario, price: f64, distance: f64) -> String {
        let name = Self::escape_html(&truncate_chars(&scenario.name, 80));
        let trigger = Self::escape_html(&truncate_chars(&scenario.trigger, 180));
        let alignment = Self::escape_html(&truncate_chars(&scenario.macro_alignment, 40));

        format!(
            "👀 <b>SETUP WATCHING</b> — {name}\n\
             XAU/USD · giá <code>{price:.2}</code> · cách trigger <code>{distance:.2}</code> điểm\n\
             {trigger}\n\
             ⏳ Chờ nến M15 đóng cửa xác nhận. <b>CHƯA phải entry</b> — chỉ là vùng theo dõi.\n\
             🔒 Setup này chỉ báo 1 lần; bot im lặng đến khi trigger hoặc invalid.\n\
             Macro/Flow: {alignment}"
        )
    }

    /// Gửi cảnh báo SETUP WATCHING. Không đụng quota/signal/AI.
    pub async fn send_setup_watching_alert(
        &self,
        scenario: &Scenario,
        price: f64,
        distance: f64,
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_setup_watching_message(scenario, price, distance);
            self.record_dashboard("primary", Some("setup"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!(
                "⚠️ [Telegram Simulator] Setup watching {} (chưa cấu hình token)",
                scenario.id
            );
            return Ok(1001);
        }

        let message_text = Self::format_setup_watching_message(scenario, price, distance);
        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": message_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    let msg_id = body["result"]["message_id"].as_i64().unwrap_or(0);
                    info!(
                        "✅ Đã gửi setup watching {} tới Telegram! Message ID: {}",
                        scenario.id, msg_id
                    );
                    Ok(msg_id)
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    error!("❌ Telegram setup watching API lỗi: {}", err_text);
                    Err(format!("Telegram API Error: {err_text}"))
                }
            }
            Err(err) => {
                let err = err.without_url();
                error!("❌ Không thể gửi setup watching tới Telegram: {}", err);
                Err(format!("Network Error: {err}"))
            }
        }
    }

    /// Format the H1 MARKET VIEW. Levels are reference plan only; never a
    /// confirmed entry and never a Lot size.
    pub fn format_market_view_message(outlook: &MarketOutlook) -> String {
        let mut lines = Vec::new();
        if let Some(reason) = outlook.no_trade_reason.as_ref() {
            lines.push(format!(
                "⛔ <b>NO_TRADE</b> — {}",
                Self::escape_html(reason)
            ));
        }
        lines.push("🧭 <b>MARKET VIEW</b> — XAU/USD".to_string());
        lines.push(format!(
            "State: <b>{}</b> · Structure: <b>{}</b>",
            outlook.bot_state.as_str(),
            Self::escape_html(&outlook.structure)
        ));
        lines.push(format!(
            "Plan: <b>{}</b> · valid until {}",
            Self::escape_html(&outlook.plan_status),
            Self::escape_html(&outlook.valid_until)
        ));
        lines.push(format!(
            "D1 {} / H4 {} / H1 {} · Giá {} · H4 ATR {}",
            Self::escape_html(&outlook.d1_bias),
            Self::escape_html(&outlook.h4_bias),
            Self::escape_html(&outlook.h1_bias),
            format_level(outlook.price),
            format_level(outlook.h4_atr)
        ));
        if let Some(score) = outlook.score.as_ref() {
            lines.push(format!(
                "Score 60/30/10: {}/100 · Structure {}/60 · Trigger {}/30 · Macro {}/10",
                score.total, score.structure, score.trigger, score.macro_score
            ));
        }
        lines.push(Self::escape_html(&outlook.market_view));
        lines.push(String::new());
        match outlook.primary.as_ref() {
            Some(primary) => lines.push(Self::format_outlook_scenario("🎯 PRIMARY", primary)),
            None => lines.push("🎯 PRIMARY: chưa có scenario hợp lệ.".to_string()),
        }
        if let Some(alternative) = outlook.alternative.as_ref() {
            lines.push(String::new());
            lines.push(Self::format_outlook_scenario("🔄 ALTERNATIVE", alternative));
        }
        if let Some(strategist) = outlook.strategist.as_ref() {
            lines.push(String::new());
            lines.push(format!(
                "🧠 <b>AI Strategist</b> — {} · {} · {}",
                Self::escape_html(&strategist.model),
                Self::escape_html(&strategist.prompt_version),
                Self::escape_html(&strategist.structure)
            ));
            lines.push(Self::escape_html(&strategist.market_view));
            if let Some(primary_id) = strategist.primary_scenario_id.as_ref() {
                lines.push(format!(
                    "Chọn PRIMARY: {} · {}",
                    Self::escape_html(primary_id),
                    Self::escape_html(strategist.primary_action.as_deref().unwrap_or("—"))
                ));
            }
            if let Some(alternative_id) = strategist.alternative_scenario_id.as_ref() {
                lines.push(format!(
                    "Chọn ALTERNATIVE: {}",
                    Self::escape_html(alternative_id)
                ));
            }
            for note in &strategist.risk_notes {
                lines.push(format!("• {}", Self::escape_html(note)));
            }
        }
        lines.push(String::new());
        lines.push("⚠️ <b>Risk</b>".to_string());
        for note in &outlook.risk_notes {
            lines.push(format!("• {}", Self::escape_html(note)));
        }
        lines.push(String::new());
        lines.push("KẾ HOẠCH THAM KHẢO — DISCRETIONARY; KHÔNG PHẢI SNIPER SIGNAL.".to_string());
        lines.join("\n").chars().take(3500).collect()
    }

    /// Daily View header + full Market View. AI is mandatory for daily slots;
    /// when the provider is unavailable, the deterministic plan is still sent
    /// with an explicit warning.
    pub fn format_daily_view_message(
        outlook: &MarketOutlook,
        slot: &str,
        data_as_of: &str,
        carry_note: Option<&str>,
    ) -> String {
        let mut message = format!(
            "📅 <b>DAILY VIEW — {slot} VN</b>\n\
             📊 <b>Nến M15 đến:</b> <code>{}</code>\n",
            Self::escape_html(data_as_of)
        );
        if let Some(note) = carry_note.filter(|note| !note.trim().is_empty()) {
            message.push_str(&format!("🔁 <b>Carry:</b> {}\n", Self::escape_html(note)));
        }
        message.push_str(&Self::format_market_view_message(outlook));
        if outlook.strategist.is_none() {
            message.push_str("\n🧠 <b>AI Strategist</b>: unavailable — deterministic view only.");
        }
        message
    }

    /// Compact no-plan message for a daily slot where PRIMARY is missing,
    /// invalid, or below the 60% confidence threshold. Contains no levels.
    pub fn format_daily_view_no_plan(
        slot: &str,
        reason: &str,
        data_as_of: &str,
        carry_note: Option<&str>,
    ) -> String {
        let carry_line = carry_note
            .filter(|note| !note.trim().is_empty())
            .map(|note| format!("🔁 <b>Carry:</b> {}\n", Self::escape_html(note)))
            .unwrap_or_default();
        format!(
            "📅 <b>DAILY VIEW — {slot} VN</b>\n\
             📊 <b>Nến M15 đến:</b> <code>{}</code>\n\
             {carry_line}\
             ⛔ <b>NO QUALIFIED PLAN</b>\n\
             Lý do: {}\n\
             Không có Entry/SL/TP. Bot tiếp tục theo dõi.\n\
             ⚠️ DISCRETIONARY; KHÔNG PHẢI SNIPER SIGNAL.",
            Self::escape_html(data_as_of),
            Self::escape_html(&truncate_chars(reason, 300))
        )
    }

    fn format_outlook_scenario(label: &str, scenario: &OutlookScenario) -> String {
        let h1 = scenario
            .h1_confirmation
            .as_ref()
            .map(|h1| {
                let momentum = h1
                    .momentum_atr
                    .map(|value| format!("{value:.2}×ATR"))
                    .unwrap_or_else(|| "n/a".to_string());
                let zone = match (h1.m15_entry_zone_low, h1.m15_entry_zone_high) {
                    (Some(low), Some(high)) => format!("{low:.2}–{high:.2}"),
                    _ => "n/a".to_string(),
                };
                format!(
                    "\nH1: <b>{}</b> · bias {} · momentum {}\nM15 entry: <code>{}</code>\n{}",
                    Self::escape_html(&h1.status),
                    Self::escape_html(&h1.bias),
                    momentum,
                    zone,
                    Self::escape_html(&h1.note)
                )
            })
            .unwrap_or_default();
        let side = if scenario.action.to_uppercase().contains("SELL") {
            "SELL"
        } else if scenario.action.to_uppercase().contains("BUY") {
            "BUY"
        } else {
            ""
        };
        let zone_plan = if side.is_empty() {
            String::new()
        } else {
            let entry = (scenario.zone_low + scenario.zone_high) / 2.0;
            let (stop_loss, take_profit_1, take_profit_2, tp2_points) =
                zone_plan::levels(entry, side, scenario.take_profit_2);
            let rr2 = tp2_points / zone_plan::SL_POINTS;
            format!(
                "\n🎯 Zone plan: Limit <code>{entry:.2}</code> · SL {:.0} giá → {stop_loss:.2} · TP1 {:.0} giá → {take_profit_1:.2} (50%, BE+1) · TP2 {:.0}–{:.0} giá → {take_profit_2:.2} ({tp2_points:.1} giá) · R:R TP2 1:{rr2:.2} (reference, no lot/risk)",
                zone_plan::SL_POINTS,
                zone_plan::TP1_POINTS,
                zone_plan::TP2_MIN_POINTS,
                zone_plan::TP2_MAX_POINTS
            )
        };
        let reference_note = if is_reference_only_scenario(&scenario.scenario_id) {
            "\n⚠️ REFERENCE ONLY — backtest 2022–2026 âm; không phải qualified PRIMARY."
        } else {
            ""
        };
        format!(
            "{} — <b>{}</b>\nZone: <code>{:.2}–{:.2}</code>\nTrigger: {}{zone_plan}\nConf {}%\nInvalidation: {}{}{reference_note}",
            label,
            Self::escape_html(&scenario.action),
            scenario.zone_low,
            scenario.zone_high,
            Self::escape_html(&scenario.trigger),
            scenario.confidence,
            Self::escape_html(&scenario.invalidation),
            h1
        )
    }

    /// Gửi MARKET VIEW H1. Read-only: không signal, không quota, không Lot.
    /// Research-only retest shadow message. Never a signal or quota event.
    pub fn format_retest_shadow_message(
        scenario: &Scenario,
        levels: &RetestLevels,
        candle_close: f64,
    ) -> String {
        let name = Self::escape_html(&truncate_chars(&scenario.name, 80));
        let direction = Self::escape_html(&truncate_chars(&scenario.trigger_direction, 16));
        let risk_reward = if levels.risk_reward.is_finite() {
            format!("{:.2}", levels.risk_reward)
        } else {
            "—".to_string()
        };
        format!(
            "🧪 <b>RESEARCH — RETEST SHADOW</b> — {name}\n\
             XAU/USD · {direction} · M15 close {candle_close:.2}\n\
             Retest level <code>{:.2}</code> · SL {:.2} · TP1 {:.2} · TP2 {:.2} · R:R 1:{risk_reward}\n\
             ⚠️ Chỉ để đo forward test. Không phải signal, không auto-trade.",
            levels.entry, levels.stop_loss, levels.take_profit_1, levels.take_profit_2
        )
    }

    pub async fn send_retest_shadow_alert(
        &self,
        scenario: &Scenario,
        levels: &RetestLevels,
        candle_close: f64,
    ) -> Result<i64, String> {
        let message_text = Self::format_retest_shadow_message(scenario, levels, candle_close);
        self.send_html_message(&message_text).await
    }

    /// Research-only session shadow alert. Never a signal or quota event.
    pub fn format_session_shadow_message(
        scenario: &Scenario,
        signal: &Signal,
        candle_close: f64,
        session: &str,
    ) -> String {
        let name = Self::escape_html(&truncate_chars(&scenario.name, 80));
        let session = Self::escape_html(&truncate_chars(session, 8));
        format!(
            "🧭 <b>RESEARCH — SESSION SHADOW</b> — {name}\n\
             XAU/USD · {} · {session} · M15 close {candle_close:.2}\n\
             Entry <code>{:.2}</code> · SL {:.2} · TP1 {:.2} · TP2 {:.2}\n\
             ⚠️ Research only: confirmed scenario in all sessions. Không phải GOLD SIGNAL, không AI, không auto-trade.",
            signal.signal_type.as_str(),
            signal.entry_price,
            signal.stop_loss,
            signal.take_profit_1,
            signal.take_profit_2
        )
    }

    pub async fn send_session_shadow_alert(
        &self,
        scenario: &Scenario,
        signal: &Signal,
        candle_close: f64,
        session: &str,
    ) -> Result<i64, String> {
        let message_text =
            Self::format_session_shadow_message(scenario, signal, candle_close, session);
        self.send_html_message(&message_text).await
    }

    pub async fn send_daily_view(
        &self,
        outlook: &MarketOutlook,
        slot: &str,
        data_as_of: &str,
        carry_note: Option<&str>,
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text =
                Self::format_daily_view_message(outlook, slot, data_as_of, carry_note);
            self.record_dashboard("primary", Some("daily_view"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        let message_text = Self::format_daily_view_message(outlook, slot, data_as_of, carry_note);
        self.deliver_html_message(&message_text).await
    }

    /// Send the daily view to the primary chat and mirror it to extra channels
    /// only when the PRIMARY is valid or already triggered.
    pub async fn send_daily_view_with_actionable_extra(
        &self,
        outlook: &MarketOutlook,
        slot: &str,
        data_as_of: &str,
        carry_note: Option<&str>,
        extra_chat_ids: &[String],
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text =
                Self::format_daily_view_message(outlook, slot, data_as_of, carry_note);
            self.record_dashboard("primary", Some("daily_view"), &message_text, None)
                .await?;
            if daily_view_is_actionable(outlook) && !extra_chat_ids.is_empty() {
                self.record_dashboard("scalp", Some("daily_view"), &message_text, None)
                    .await?;
            }
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        let message_text = Self::format_daily_view_message(outlook, slot, data_as_of, carry_note);
        let primary = self.deliver_html_message(&message_text).await?;
        if daily_view_is_actionable(outlook) && !extra_chat_ids.is_empty() {
            if let Err(err) = self
                .deliver_html_message_to_chats(&message_text, extra_chat_ids)
                .await
            {
                error!("❌ Daily View mirror lỗi: {}", err);
            }
        }
        Ok(primary)
    }

    pub async fn send_daily_view_no_plan(
        &self,
        slot: &str,
        reason: &str,
        data_as_of: &str,
        carry_note: Option<&str>,
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text =
                Self::format_daily_view_no_plan(slot, reason, data_as_of, carry_note);
            self.record_dashboard("primary", Some("daily_view"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        let message_text = Self::format_daily_view_no_plan(slot, reason, data_as_of, carry_note);
        self.deliver_html_message(&message_text).await
    }

    pub async fn send_action_trigger_alert(
        &self,
        scenario: &Scenario,
        candle_close: f64,
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_action_trigger_message(scenario, candle_close);
            self.record_dashboard("primary", Some("setup"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!(
                "⚠️ [Telegram Simulator] Action trigger {} (chưa cấu hình token)",
                scenario.id
            );
            return Ok(1001);
        }

        let message_text = Self::format_action_trigger_message(scenario, candle_close);
        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": message_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    let msg_id = body["result"]["message_id"].as_i64().unwrap_or(0);
                    info!(
                        "✅ Đã gửi action trigger {} tới Telegram! Message ID: {}",
                        scenario.id, msg_id
                    );
                    Ok(msg_id)
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    error!("❌ Telegram action trigger API lỗi: {}", err_text);
                    Err(format!("Telegram API Error: {err_text}"))
                }
            }
            Err(err) => {
                let err = err.without_url();
                error!("❌ Không thể gửi action trigger tới Telegram: {}", err);
                Err(format!("Network Error: {err}"))
            }
        }
    }

    /// Định dạng snapshot kịch bản tham khảo khi Scanner Start.
    ///
    /// Đây là view tham khảo, KHÔNG phải tín hiệu vào lệnh: không quota, không
    /// lưu signal. Mọi text động đều được escape HTML trước khi gửi.
    pub fn format_scenario_summary(
        live_view: &serde_json::Value,
        scenarios: &ScenarioResponse,
    ) -> String {
        let market = scenarios.market.as_ref();
        let symbol = live_view
            .get("signal")
            .and_then(|signal| signal.get("symbol"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("XAU/USD");

        let price = live_view
            .get("signal")
            .and_then(|signal| json_number(signal, "entry_price"))
            .or_else(|| json_number(live_view, "last_close"))
            .or(scenarios.price);

        let source = live_view
            .get("source")
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&scenarios.source);

        let macro_flow = live_view.get("macroFlow");
        let macro_bias = macro_flow
            .and_then(|flow| flow.get("bias"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
            .or_else(|| market.map(|market| market.macro_bias.clone()))
            .unwrap_or_else(|| "UNKNOWN".to_string());
        let macro_confidence = macro_flow
            .and_then(|flow| flow.get("confidence"))
            .and_then(|value| value.as_u64())
            .map(|value| value.min(100) as u8)
            .or_else(|| market.map(|market| market.macro_confidence))
            .unwrap_or(0);
        let flow_quality = macro_flow
            .and_then(|flow| flow.get("flowQuality"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty());

        let mut macro_line = format!(
            "Macro/Flow: {} · {}%",
            Self::escape_html(&truncate_chars(&macro_bias, 40)),
            macro_confidence
        );
        if let Some(flow_quality) = flow_quality {
            macro_line.push_str(&format!(
                " · {}",
                Self::escape_html(&truncate_chars(flow_quality, 40))
            ));
        }

        let mut header_lines = vec![
            format!(
                "▶️ <b>SCANNER STARTED</b> · {}",
                Self::escape_html(&truncate_chars(symbol, 40))
            ),
            format!(
                "Giá: {} · Nguồn: {}",
                price
                    .filter(|value| value.is_finite())
                    .map(|value| format!("{value:.2}"))
                    .unwrap_or_else(|| "—".to_string()),
                Self::escape_html(&truncate_chars(source, 80))
            ),
            macro_line,
        ];
        if let Some(market) = market {
            header_lines.push(format!(
                "D1 {} · H4 {} · H1 {} · ATR H4 {:.1}",
                Self::escape_html(&truncate_chars(&market.d1_bias, 40)),
                Self::escape_html(&truncate_chars(&market.h4_bias, 40)),
                Self::escape_html(&truncate_chars(&market.h1_bias, 40)),
                market.h4_atr
            ));
        }

        let footer = "\nBot sẽ gửi tín hiệu thật khi đủ điều kiện.\n\
                      Đây là kịch bản tham khảo, không phải entry đã xác nhận.";

        Self::format_scenario_body(scenarios, &header_lines.join("\n"), footer)
    }

    /// Định dạng AI Market Brief khi Scanner Start ở chế độ DECISION.
    ///
    /// Đây là nhận định AI + scenario tham khảo, KHÔNG phải lệnh tự động và
    /// không tiêu hao quota. Mọi text động đều được escape HTML.
    pub fn format_ai_market_brief(
        decision: &AiDecision,
        scenarios: &ScenarioResponse,
        live_view: &serde_json::Value,
    ) -> String {
        let symbol = live_view
            .get("signal")
            .and_then(|signal| signal.get("symbol"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("XAU/USD");
        let price = live_view
            .get("signal")
            .and_then(|signal| json_number(signal, "entry_price"))
            .or_else(|| json_number(live_view, "last_close"))
            .or(scenarios.price);
        let source = live_view
            .get("source")
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&scenarios.source);

        let action = Self::escape_html(&truncate_chars(&decision.action, 16));
        let confidence = if decision.confidence_score.is_finite() {
            (decision.confidence_score * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8
        } else {
            0
        };
        let confidence_text = if decision.action.eq_ignore_ascii_case("STANDBY") && confidence == 0
        {
            "—".to_string()
        } else {
            format!("{confidence}%")
        };
        let selected = decision
            .selected_scenario
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("NONE");
        let reason = Self::escape_html(&truncate_chars(&decision.reason, 300));
        let alignment = Self::escape_html(&truncate_chars(
            decision
                .macro_flow_alignment
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("UNKNOWN"),
            24,
        ));
        let macro_note = decision
            .macro_flow_note
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(|note| Self::escape_html(&truncate_chars(note, 200)));

        let mut macro_line = format!("Macro/Flow: {alignment}");
        if let Some(note) = macro_note {
            macro_line.push_str(&format!(" — {note}"));
        }

        let header_lines = [
            format!(
                "🧠 <b>AI MARKET BRIEF</b> — {}",
                Self::escape_html(&truncate_chars(symbol, 40))
            ),
            format!(
                "Action: <b>{action}</b> · confidence {confidence_text}\nSelected: {}",
                Self::escape_html(&truncate_chars(selected, 24))
            ),
            format!("Reason: {reason}"),
            macro_line,
            format!(
                "Giá: {} · Nguồn: {}",
                price
                    .filter(|value| value.is_finite())
                    .map(|value| format!("{value:.2}"))
                    .unwrap_or_else(|| "—".to_string()),
                Self::escape_html(&truncate_chars(source, 80))
            ),
        ];
        let footer = "\nĐây là nhận định AI, không phải lệnh tự động.";

        Self::format_scenario_body(scenarios, &header_lines.join("\n"), footer)
    }

    /// Shared PRIMARY/ALTERNATE/WATCHLIST renderer used by the scanner-start
    /// summary and the 08:00 daily plan. The header and footer are provided by
    /// the caller; all scenario fields are escaped here.
    fn format_scenario_body(scenarios: &ScenarioResponse, header: &str, footer: &str) -> String {
        let primary_index = scenarios
            .scenarios
            .iter()
            .position(|scenario| scenario.role.eq_ignore_ascii_case("PRIMARY"))
            .or_else(|| (!scenarios.scenarios.is_empty()).then_some(0));
        let alternate_index = scenarios
            .scenarios
            .iter()
            .enumerate()
            .find_map(|(index, scenario)| {
                (Some(index) != primary_index && scenario.role.eq_ignore_ascii_case("ALTERNATE"))
                    .then_some(index)
            })
            .or_else(|| {
                scenarios
                    .scenarios
                    .iter()
                    .enumerate()
                    .find_map(|(index, _)| (Some(index) != primary_index).then_some(index))
            });
        let watchlist: Vec<&Scenario> = scenarios
            .scenarios
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != primary_index && Some(*index) != alternate_index)
            .map(|(_, scenario)| scenario)
            .collect();

        let render = |alternate_details: bool, watchlist_limit: usize, truncated: bool| {
            let mut message = String::new();
            if !header.is_empty() {
                message.push_str(header);
                message.push_str("\n\n");
            }

            match primary_index {
                Some(index) => {
                    message.push_str(&scenario_primary_block(&scenarios.scenarios[index]))
                }
                None => message.push_str("Chưa đủ dữ liệu để dựng kịch bản tham khảo.\n"),
            }

            if let Some(index) = alternate_index {
                message.push_str("\n\n");
                message.push_str(&scenario_alternate_block(
                    &scenarios.scenarios[index],
                    alternate_details,
                ));
            }

            if watchlist_limit > 0 && !watchlist.is_empty() {
                message.push_str("\n\n");
                let limit = watchlist_limit.min(watchlist.len());
                message.push_str(&scenario_watchlist_line(
                    &watchlist[..limit],
                    limit < watchlist.len(),
                ));
            }

            if truncated {
                message.push_str("\n…");
            }
            message.push_str(footer);
            message
        };

        let full = render(true, watchlist.len(), false);
        if full.chars().count() <= MAX_SCENARIO_MESSAGE_CHARS {
            return full;
        }

        // Too long: drop ALTERNATE details first, then trim the watchlist from
        // the end. PRIMARY stays intact unless even the minimal render overflows.
        let compact_alternate = render(false, watchlist.len(), true);
        if compact_alternate.chars().count() <= MAX_SCENARIO_MESSAGE_CHARS {
            return compact_alternate;
        }
        for limit in (0..watchlist.len()).rev() {
            let candidate = render(false, limit, true);
            if candidate.chars().count() <= MAX_SCENARIO_MESSAGE_CHARS {
                return candidate;
            }
        }

        let minimal = render(false, 0, true);
        hard_truncate_scenario_message(&minimal, footer)
    }

    /// Định dạng kế hoạch ngày 08:00: macro/news + PRIMARY/ALTERNATE/WATCHLIST.
    ///
    /// Read-only/advisory: dùng cùng builder live view + scenarios, không gọi
    /// Action View endpoint, không quota và không phải trade signal đã xác nhận.
    pub fn format_daily_plan(
        live_view: &serde_json::Value,
        scenarios: &ScenarioResponse,
        events: &[EconomicEvent],
        report: &DailyMacroReport,
    ) -> String {
        let market = scenarios.market.as_ref();
        let date = Self::escape_html(&truncate_chars(&report.date, 40));
        let macro_bias = Self::escape_html(&truncate_chars(report.macro_bias.as_str(), 40));
        let flow_quality = live_view
            .get("macroFlow")
            .and_then(|flow| flow.get("flowQuality"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty());

        let mut macro_line = format!("Macro: {} · {}%", macro_bias, report.confidence_score);
        if let Some(flow_quality) = flow_quality {
            macro_line.push_str(&format!(
                " · {}",
                Self::escape_html(&truncate_chars(flow_quality, 40))
            ));
        }

        let mut header_lines = vec![
            format!("📅 <b>KẾ HOẠCH NGÀY {date}</b> · XAU/USD"),
            macro_line,
        ];
        if let Some(market) = market {
            header_lines.push(format!(
                "D1 {} · H4 {} · H1 {} · ATR H4 {:.1}",
                Self::escape_html(&truncate_chars(&market.d1_bias, 40)),
                Self::escape_html(&truncate_chars(&market.h4_bias, 40)),
                Self::escape_html(&truncate_chars(&market.h1_bias, 40)),
                market.h4_atr
            ));
        }

        let red_news = events
            .iter()
            .filter(|event| {
                event.impact == ImpactLevel::High && event.currency.eq_ignore_ascii_case("USD")
            })
            .take(4)
            .map(|event| {
                format!(
                    "{} {}",
                    Self::escape_html(&truncate_chars(&event.title, 48)),
                    event.scheduled_time.format("%H:%M")
                )
            })
            .collect::<Vec<_>>();
        let news_line = if red_news.is_empty() {
            "Tin đỏ USD: không có tin High Impact hôm nay.".to_string()
        } else {
            format!("Tin đỏ USD: {} (tối đa 4 tin)", red_news.join(" · "))
        };
        header_lines.push(news_line);

        let action = match scenarios
            .scenarios
            .iter()
            .find(|scenario| scenario.role.eq_ignore_ascii_case("PRIMARY"))
        {
            Some(scenario) if scenario.valid => "WAIT — chờ trigger của PRIMARY.",
            Some(_) => "NO_TRADE — kịch bản PRIMARY chưa valid.",
            None => "NO_TRADE — chưa có kịch bản PRIMARY.",
        };
        let footer = format!(
            "\nAction: {action}\nĐây là kế hoạch tham khảo, không phải trade signal đã xác nhận."
        );

        Self::format_scenario_body(scenarios, &header_lines.join("\n"), &footer)
    }

    /// Gửi kế hoạch ngày 08:00 tới Telegram. Token/Chat trống = simulator
    /// thành công (Ok(1001)). Không đụng tới quota hay danh sách tín hiệu.
    pub async fn send_daily_plan(
        &self,
        live_view: &serde_json::Value,
        scenarios: &ScenarioResponse,
        events: &[EconomicEvent],
        report: &DailyMacroReport,
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_daily_plan(live_view, scenarios, events, report);
            self.record_dashboard("primary", Some("daily_plan"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!("⚠️ [Telegram Simulator] Daily plan 08:00 (chưa cấu hình token/chat)");
            return Ok(1001);
        }

        let message_text = Self::format_daily_plan(live_view, scenarios, events, report);
        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": message_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    let msg_id = body["result"]["message_id"].as_i64().unwrap_or(0);
                    info!(
                        "✅ Đã gửi daily plan 08:00 tới Telegram! Message ID: {}",
                        msg_id
                    );
                    Ok(msg_id)
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    error!("❌ Telegram daily plan API lỗi: {}", err_text);
                    Err(format!("Telegram API Error: {}", err_text))
                }
            }
            Err(err) => {
                let err = err.without_url();
                error!("❌ Không thể gửi daily plan tới Telegram: {}", err);
                Err(format!("Network Error: {}", err))
            }
        }
    }

    /// Send the 08:00 daily plan to the primary chat and mirror it to extra
    /// channels only when at least one non-reference setup is actionable.
    pub async fn send_daily_plan_with_actionable_extra(
        &self,
        live_view: &serde_json::Value,
        scenarios: &ScenarioResponse,
        events: &[EconomicEvent],
        report: &DailyMacroReport,
        extra_chat_ids: &[String],
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_daily_plan(live_view, scenarios, events, report);
            self.record_dashboard("primary", Some("daily_plan"), &message_text, None)
                .await?;
            if scenarios_are_actionable(scenarios) && !extra_chat_ids.is_empty() {
                self.record_dashboard("scalp", Some("daily_plan"), &message_text, None)
                    .await?;
            }
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        let message_text = Self::format_daily_plan(live_view, scenarios, events, report);
        let primary = self.deliver_html_message(&message_text).await?;
        let mirror = self.mirror_chat_ids(extra_chat_ids);
        if scenarios_are_actionable(scenarios) && !mirror.is_empty() {
            if let Err(err) = self
                .deliver_html_message_to_chats(&message_text, &mirror)
                .await
            {
                error!("❌ Daily Plan mirror lỗi: {}", err);
            }
        }
        Ok(primary)
    }

    /// Weekend brief: news for next week + weekly assessment. It intentionally
    /// contains no entry/SL/TP and no trade signal; gold is closed Sat/Sun.
    pub fn format_weekend_brief(
        live_view: &serde_json::Value,
        scenarios: &ScenarioResponse,
        events: &[EconomicEvent],
        report: &DailyMacroReport,
    ) -> String {
        let market = scenarios.market.as_ref();
        let macro_bias = Self::escape_html(&truncate_chars(report.macro_bias.as_str(), 40));
        let flow_quality = live_view
            .get("macroFlow")
            .and_then(|flow| flow.get("flowQuality"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty());
        let mut macro_line = format!("Macro: {macro_bias} · {}%", report.confidence_score);
        if let Some(flow_quality) = flow_quality {
            macro_line.push_str(&format!(
                " · {}",
                Self::escape_html(&truncate_chars(flow_quality, 40))
            ));
        }

        let mut lines = vec![
            "🌙 <b>CUỐI TUẦN — XAU/USD WEEKEND BRIEF</b>".to_string(),
            "Thị trường vàng đóng cửa Thứ Bảy/Chủ Nhật — không gửi entry/SL/TP hay trade alert."
                .to_string(),
            macro_line,
        ];

        if let Some(market) = market {
            lines.push(format!(
                "D1 {} · H4 {} · H1 {} · ATR H4 {:.1}",
                Self::escape_html(&truncate_chars(&market.d1_bias, 40)),
                Self::escape_html(&truncate_chars(&market.h4_bias, 40)),
                Self::escape_html(&truncate_chars(&market.h1_bias, 40)),
                market.h4_atr
            ));
            let rsi_h1 = market
                .rsi_h1
                .map(|value| format!("{value:.1}"))
                .unwrap_or_else(|| "—".to_string());
            let rsi_h4 = market
                .rsi_h4
                .map(|value| format!("{value:.1}"))
                .unwrap_or_else(|| "—".to_string());
            let daily_change = market
                .daily_change_pct
                .map(|value| format!("{value:+.2}%"))
                .unwrap_or_else(|| "—".to_string());
            lines.push(format!(
                "RSI M15 {} · H1 {rsi_h1} · H4 {rsi_h4} · Daily {daily_change}",
                market
                    .rsi_m15
                    .map(|value| format!("{value:.1}"))
                    .unwrap_or_else(|| "—".to_string())
            ));
            lines.push(format!(
                "Support {} · Resistance {}",
                format_level(market.nearest_support),
                format_level(market.nearest_resistance)
            ));
        }

        let mut high_impact = events
            .iter()
            .filter(|event| {
                event.impact == ImpactLevel::High && event.currency.eq_ignore_ascii_case("USD")
            })
            .take(6)
            .map(|event| {
                format!(
                    "• {} — {}",
                    event.scheduled_time.format("%a %d/%m %H:%M UTC"),
                    Self::escape_html(&truncate_chars(&event.title, 64))
                )
            })
            .collect::<Vec<_>>();
        if high_impact.is_empty() {
            high_impact.push("• Chưa có tin High Impact USD cho tuần tới.".to_string());
        }
        lines.push("📰 <b>Tin ảnh hưởng vàng tuần tới:</b>".to_string());
        lines.extend(high_impact);

        let macro_bias_upper = report.macro_bias.as_str().to_uppercase();
        let d1 = market
            .map(|market| market.d1_bias.to_uppercase())
            .unwrap_or_default();
        let h4 = market
            .map(|market| market.h4_bias.to_uppercase())
            .unwrap_or_default();
        let assessment = if macro_bias_upper == "BEARISH" && d1 == "BEARISH" && h4 == "BEARISH" {
            "BEARISH — ưu tiên canh bán tại kháng cự, tránh mua đuổi."
        } else if macro_bias_upper == "BULLISH" && d1 == "BULLISH" && h4 == "BULLISH" {
            "BULLISH — ưu tiên canh mua tại hỗ trợ, tránh bán đuổi."
        } else {
            "NEUTRAL — chờ breakout khỏi vùng S/R, giảm size."
        };
        let rsi_h4 = market.and_then(|market| market.rsi_h4);
        let rsi_risk = if rsi_h4.is_some_and(|value| value < 30.0) {
            "RSI H4 quá bán — có thể có relief rally; không chase."
        } else if rsi_h4.is_some_and(|value| value > 70.0) {
            "RSI H4 quá mua — có thể có nhịp điều chỉnh; không chase."
        } else {
            "RSI H4 neutral."
        };
        let event_risk = if events.iter().any(|event| event.impact == ImpactLevel::High) {
            "Có tin High Impact USD tuần tới — giảm size quanh giờ tin."
        } else {
            "Không có tin High Impact USD nổi bật."
        };

        lines.push("🧭 <b>Đánh giá tuần tới:</b>".to_string());
        lines.push(format!("• Bias: {assessment}"));
        lines.push(format!("• Rủi ro: {rsi_risk} {event_risk}"));
        lines.push(
            "Đây là đánh giá cuối tuần, không phải entry/SL/TP. Không có trade signal vào cuối tuần."
                .to_string(),
        );
        lines.join("\n")
    }

    /// Gửi weekend brief 08:00 Thứ Bảy/Chủ Nhật. Token/Chat trống = simulator.
    pub async fn send_weekend_brief(
        &self,
        live_view: &serde_json::Value,
        scenarios: &ScenarioResponse,
        events: &[EconomicEvent],
        report: &DailyMacroReport,
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_weekend_brief(live_view, scenarios, events, report);
            self.record_dashboard("primary", Some("weekend_brief"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!("⚠️ [Telegram Simulator] Weekend brief (chưa cấu hình token/chat)");
            return Ok(1001);
        }

        let message_text = Self::format_weekend_brief(live_view, scenarios, events, report);
        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": message_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    let msg_id = body["result"]["message_id"].as_i64().unwrap_or(0);
                    info!(
                        "✅ Đã gửi weekend brief tới Telegram! Message ID: {}",
                        msg_id
                    );
                    Ok(msg_id)
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    error!("❌ Telegram weekend brief API lỗi: {}", err_text);
                    Err(format!("Telegram API Error: {}", err_text))
                }
            }
            Err(err) => {
                let err = err.without_url();
                error!("❌ Không thể gửi weekend brief tới Telegram: {}", err);
                Err(format!("Network Error: {}", err))
            }
        }
    }

    /// Gửi snapshot kịch bản tham khảo tới Telegram. Token/Chat trống = simulator.
    /// Hàm này không đụng tới quota hay danh sách tín hiệu giao dịch.
    pub async fn send_scenario_summary(
        &self,
        live_view: &serde_json::Value,
        scenarios: &ScenarioResponse,
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_scenario_summary(live_view, scenarios);
            self.record_dashboard("primary", Some("scenario"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!("⚠️ [Telegram Simulator] Scenario summary (chưa cấu hình token)");
            return Ok(1001);
        }

        let message_text = Self::format_scenario_summary(live_view, scenarios);
        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": message_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    let msg_id = body["result"]["message_id"].as_i64().unwrap_or(0);
                    info!(
                        "✅ Đã gửi scenario summary tới Telegram! Message ID: {}",
                        msg_id
                    );
                    Ok(msg_id)
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    error!("❌ Telegram scenario summary API lỗi: {}", err_text);
                    Err(format!("Telegram API Error: {}", err_text))
                }
            }
            Err(err) => {
                let err = err.without_url();
                error!("❌ Không thể gửi scenario summary tới Telegram: {}", err);
                Err(format!("Network Error: {}", err))
            }
        }
    }

    /// Send the scenario summary to the primary chat and mirror it to extra
    /// channels only when at least one non-reference setup is actionable.
    pub async fn send_scenario_summary_with_actionable_extra(
        &self,
        live_view: &serde_json::Value,
        scenarios: &ScenarioResponse,
        extra_chat_ids: &[String],
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_scenario_summary(live_view, scenarios);
            self.record_dashboard("primary", Some("scenario"), &message_text, None)
                .await?;
            if scenarios_are_actionable(scenarios) && !extra_chat_ids.is_empty() {
                self.record_dashboard("scalp", Some("scenario"), &message_text, None)
                    .await?;
            }
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!("⚠️ [Telegram Simulator] Scenario summary (chưa cấu hình token)");
            return Ok(1001);
        }

        let message_text = Self::format_scenario_summary(live_view, scenarios);
        let primary = self.deliver_html_message(&message_text).await?;
        if scenarios_are_actionable(scenarios) && !extra_chat_ids.is_empty() {
            if let Err(err) = self
                .deliver_html_message_to_chats(&message_text, extra_chat_ids)
                .await
            {
                error!("❌ Scenario View mirror lỗi: {}", err);
            }
        }
        Ok(primary)
    }

    /// Định dạng AI Entry Check thủ công.
    ///
    /// Đây là check theo yêu cầu: AI decision + entry plan tham khảo từ
    /// candidate/scenario. KHÔNG phải trade signal, không quota, không auto-trade.
    /// Mọi text động đều được escape HTML trước khi gửi.
    fn panorama_trigger_status(scenario: &PanoramaScenario, price: Option<f64>) -> &'static str {
        if is_reference_only_scenario(&scenario.scenario_id) {
            return "REFERENCE ONLY";
        }
        if !scenario.enabled {
            return "DISABLED";
        }
        let Some(price) = price.filter(|value| value.is_finite() && *value > 0.0) else {
            return "WAITING";
        };
        if let Some(stop_loss) = scenario.stop_loss.filter(|value| value.is_finite()) {
            let invalidated = match scenario.bias.trim().to_uppercase().as_str() {
                "BEARISH" => price >= stop_loss,
                "BULLISH" => price <= stop_loss,
                _ => false,
            };
            if invalidated {
                return "INVALIDATED";
            }
        }
        let triggered = match scenario.trigger_direction.trim().to_uppercase().as_str() {
            "ABOVE" => scenario
                .trigger_price
                .is_some_and(|trigger| price > trigger),
            "BELOW" => scenario
                .trigger_price
                .is_some_and(|trigger| price < trigger),
            "TOUCH" => price >= scenario.zone_low && price <= scenario.zone_high,
            _ => false,
        };
        if triggered {
            "TRIGGERED"
        } else {
            "WAITING"
        }
    }

    fn format_panorama_scenario(scenario: &PanoramaScenario, price: Option<f64>) -> String {
        let role = Self::escape_html(&truncate_chars(&scenario.role, 24));
        let name = Self::escape_html(&truncate_chars(&scenario.name, 80));
        let action = Self::escape_html(&truncate_chars(&scenario.action, 24));
        let reference_only = is_reference_only_scenario(&scenario.scenario_id);
        let status = Self::panorama_trigger_status(scenario, price);
        let trigger = match (scenario.trigger_price, scenario.trigger_direction.as_str()) {
            (Some(price), "ABOVE") => format!("M15 close &gt; {price:.2}"),
            (Some(price), "BELOW") => format!("M15 close &lt; {price:.2}"),
            (Some(price), "TOUCH") => format!("M15 touch {price:.2}"),
            (Some(price), _) => format!("M15 {price:.2}"),
            (None, _) => "—".to_string(),
        };
        let side = if scenario.action.to_uppercase().contains("SELL") {
            "SELL"
        } else if scenario.action.to_uppercase().contains("BUY") {
            "BUY"
        } else {
            ""
        };
        let zone_entry = scenario
            .entry
            .unwrap_or((scenario.zone_low + scenario.zone_high) / 2.0);
        let levels_line = if side.is_empty() {
            "SL — · TP1 — · TP2 — · R:R —".to_string()
        } else {
            let (stop_loss, take_profit_1, take_profit_2, tp2_points) =
                zone_plan::levels(zone_entry, side, scenario.take_profit_2);
            format!(
                "SL {:.0} giá → {:.2} · TP1 {:.0} giá → {:.2} · TP2 {:.0}–{:.0} giá → {:.2} · R:R TP2 1:{:.2}",
                zone_plan::SL_POINTS,
                stop_loss,
                zone_plan::TP1_POINTS,
                take_profit_1,
                zone_plan::TP2_MIN_POINTS,
                zone_plan::TP2_MAX_POINTS,
                take_profit_2,
                tp2_points / zone_plan::SL_POINTS
            )
        };
        let trigger_type = if scenario.trigger_type.trim().is_empty() {
            "NONE"
        } else {
            scenario.trigger_type.as_str()
        };
        let retest_line = match (scenario.retest_low, scenario.retest_high) {
            (Some(low), Some(high)) => format!(
                "Retest zone <code>{low:.2}–{high:.2}</code> · Xác nhận: {}",
                Self::escape_html(&truncate_chars(&scenario.confirmation, 160))
            ),
            _ => format!(
                "Xác nhận: {}",
                Self::escape_html(&truncate_chars(&scenario.confirmation, 160))
            ),
        };
        let mut lines = vec![
            format!(
                "{role} — <b>{name}</b> · {action} · Conf {}% · {status}",
                scenario.confidence
            ),
            format!(
                "Zone <code>{:.2}–{:.2}</code> · Trigger {trigger} ({trigger_type})",
                scenario.zone_low, scenario.zone_high
            ),
            retest_line,
            levels_line,
            format!(
                "Invalidation: {}",
                Self::escape_html(&truncate_chars(&scenario.invalidation, 180))
            ),
        ];
        if reference_only {
            lines.push(
                "⚠️ REFERENCE ONLY — backtest 2022–2026 âm; không phải qualified PRIMARY."
                    .to_string(),
            );
        } else if !scenario.enabled {
            lines.push("⚠️ DISABLED — không bắn TRIGGERED; chỉ hiển thị tham khảo.".to_string());
        }
        if let Some(h1) = scenario.h1_confirmation.as_ref() {
            let momentum = h1
                .momentum_atr
                .map(|value| format!("{value:.2}×ATR"))
                .unwrap_or_else(|| "n/a".to_string());
            lines.push(format!(
                "H1: <b>{}</b> · bias {} · momentum {}",
                Self::escape_html(&truncate_chars(&h1.status, 16)),
                Self::escape_html(&truncate_chars(&h1.bias, 16)),
                momentum
            ));
        }
        lines.join("\n")
    }

    /// Display-only reclassification: a level above current price is resistance,
    /// below is support. This prevents stale analyzer labels from showing an
    /// "S" above the live price or an "R" below it.
    fn panorama_zone_groups(panorama: &MarketPanorama) -> (Vec<&ZoneView>, Vec<&ZoneView>) {
        let Some(price) = panorama
            .price
            .filter(|value| value.is_finite() && *value > 0.0)
        else {
            return (
                panorama.zones.supports.iter().take(3).collect(),
                panorama.zones.resistances.iter().take(3).collect(),
            );
        };

        let mut zones: Vec<&ZoneView> = panorama
            .zones
            .supports
            .iter()
            .chain(panorama.zones.resistances.iter())
            .collect();
        zones.sort_by(|left, right| left.distance_usd.total_cmp(&right.distance_usd));
        zones.dedup_by(|left, right| (left.price - right.price).abs() < 0.01);

        let mut supports = Vec::new();
        let mut resistances = Vec::new();
        for zone in zones {
            if zone.price < price && supports.len() < 3 {
                supports.push(zone);
            } else if zone.price > price && resistances.len() < 3 {
                resistances.push(zone);
            }
        }
        (supports, resistances)
    }

    /// Render HTF levels as a separate block. Dynamic S/R is reclassified by
    /// current price first, so a stale "S" above price cannot hide the ceiling.
    fn panorama_htf_lines(panorama: &MarketPanorama) -> Vec<String> {
        let Some(price) = panorama
            .price
            .filter(|value| value.is_finite() && *value > 0.0)
        else {
            return Vec::new();
        };
        let atr = panorama.volatility.h4_atr.unwrap_or(10.0).max(1.0);
        let tolerance = (atr * 0.10).max(1.0);
        let (supports, resistances) = Self::panorama_zone_groups(panorama);
        let dynamic: Vec<&ZoneView> = supports.iter().chain(resistances.iter()).copied().collect();

        let mut levels: Vec<&HtfLevelView> = panorama.zones.htf_levels.iter().collect();
        levels.sort_by(|left, right| {
            (left.price - price)
                .abs()
                .total_cmp(&(right.price - price).abs())
        });

        let mut lines = Vec::new();
        let mut shown_resistance = 0;
        let mut shown_support = 0;
        for level in levels {
            if level.price.is_finite() && level.price > price && shown_resistance < 2 {
                if dynamic.iter().any(|zone| {
                    level.price >= zone.min_price - tolerance
                        && level.price <= zone.max_price + tolerance
                }) {
                    continue;
                }
                lines.push(format!(
                    "R {:.2} · {} · {} ATR",
                    level.price,
                    Self::escape_html(&truncate_chars(&level.timeframe, 12)),
                    level
                        .distance_atr
                        .map(|value| format!("{value:.2}"))
                        .unwrap_or_else(|| "—".to_string())
                ));
                shown_resistance += 1;
                continue;
            }
            if level.price.is_finite() && level.price < price && shown_support < 2 {
                if dynamic.iter().any(|zone| {
                    level.price >= zone.min_price - tolerance
                        && level.price <= zone.max_price + tolerance
                }) {
                    continue;
                }
                lines.push(format!(
                    "S {:.2} · {} · {} ATR",
                    level.price,
                    Self::escape_html(&truncate_chars(&level.timeframe, 12)),
                    level
                        .distance_atr
                        .map(|value| format!("{value:.2}"))
                        .unwrap_or_else(|| "—".to_string())
                ));
                shown_support += 1;
            }
        }
        lines
    }

    fn format_panorama_block(panorama: &MarketPanorama) -> String {
        let mut lines = Vec::new();
        lines.push("🧭 <b>MARKET PANORAMA</b>".to_string());
        let atr_pct = panorama
            .volatility
            .atr_pct
            .map(|value| format!("{value:.2}%"))
            .unwrap_or_else(|| "—".to_string());
        let daily_change = panorama
            .volatility
            .daily_change_pct
            .map(|value| format!("{value:+.2}%"))
            .unwrap_or_else(|| "—".to_string());
        let spread = panorama
            .volatility
            .spread_usd
            .map(|value| format!("{value:.2}"))
            .unwrap_or_else(|| "—".to_string());
        let m15_range = panorama
            .volatility
            .m15_range
            .map(|value| format!("{value:.2}"))
            .unwrap_or_else(|| "—".to_string());
        lines.push(format!(
            "📊 <b>Biến động</b>: giá {} · H4 ATR {} ({atr_pct}) · daily {daily_change} · spread {spread} USD · M15 range {m15_range} · regime {}",
            format_level(panorama.price),
            format_level(panorama.volatility.h4_atr),
            Self::escape_html(&panorama.volatility.regime)
        ));
        lines.push(format!(
            "🧱 <b>Cấu trúc</b>: D1 {} ({}) / H4 {} ({}) / H1 {} ({}) · {} · session {}",
            Self::escape_html(&panorama.structure.d1_bias),
            Self::escape_html(&panorama.structure.d1_structure),
            Self::escape_html(&panorama.structure.h4_bias),
            Self::escape_html(&panorama.structure.h4_structure),
            Self::escape_html(&panorama.structure.h1_bias),
            Self::escape_html(&panorama.structure.h1_structure),
            Self::escape_html(&panorama.structure.state),
            Self::escape_html(&panorama.session)
        ));
        lines.push(
            "⏱ <b>Session rule:</b> split 08:00-05:00 VN (05:00-08:00 OUT by design).".to_string(),
        );
        lines.push(
            "⚡ <b>Setup alerts:</b> rebuild trên nến M15 đã đóng; Daily View levels có thể freeze theo slot."
                .to_string(),
        );
        if let Some(score) = panorama.score.as_ref() {
            lines.push(format!(
                "Score 60/30/10: {}/100 · Structure {}/60 · Trigger {}/30 · Macro {}/10",
                score.total, score.structure, score.trigger, score.macro_score
            ));
        }

        let mut zone_lines = Vec::new();
        let (supports, resistances) = Self::panorama_zone_groups(panorama);
        for zone in supports {
            zone_lines.push(format!(
                "S {:.2}–{:.2} · {} touches · {} ATR",
                zone.min_price,
                zone.max_price,
                zone.touch_count,
                zone.distance_atr
                    .map(|value| format!("{value:.2}"))
                    .unwrap_or_else(|| "—".to_string())
            ));
        }
        for zone in resistances {
            zone_lines.push(format!(
                "R {:.2}–{:.2} · {} touches · {} ATR",
                zone.min_price,
                zone.max_price,
                zone.touch_count,
                zone.distance_atr
                    .map(|value| format!("{value:.2}"))
                    .unwrap_or_else(|| "—".to_string())
            ));
        }
        if !zone_lines.is_empty() {
            lines.push("📍 <b>Vùng theo dõi</b>".to_string());
            lines.extend(zone_lines);
        }
        let htf_lines = Self::panorama_htf_lines(panorama);
        if !htf_lines.is_empty() {
            lines.push("📍 <b>HTF levels</b> (R trên giá / S dưới giá)".to_string());
            lines.extend(htf_lines);
        }

        let scenario_limit = if panorama.scenarios.len() > 3 {
            3
        } else {
            panorama.scenarios.len()
        };
        for scenario in panorama.scenarios.iter().take(scenario_limit) {
            lines.push(String::new());
            lines.push(Self::format_panorama_scenario(scenario, panorama.price));
        }

        if let Some(macro_block) = panorama.macro_block.as_ref() {
            lines.push(String::new());
            lines.push(format!(
                "🌐 <b>Macro</b>: {} {}% · flow {} · alignment {}",
                Self::escape_html(&macro_block.bias),
                macro_block.confidence,
                Self::escape_html(&macro_block.flow_quality),
                Self::escape_html(&macro_block.alignment)
            ));
        }

        let news = &panorama.news;
        let mut news_line = String::from("📰 <b>News</b>: ");
        match news.next_high_impact_title.as_ref() {
            Some(title) => {
                news_line.push_str(&Self::escape_html(&truncate_chars(title, 120)));
                if let Some(minutes) = news.minutes_until {
                    news_line.push_str(&format!(" · sau {minutes} phút"));
                }
            }
            None => news_line.push_str("không có tin đỏ USD sắp tới"),
        }
        if news.kill_switch_active {
            news_line.push_str(" · ⛔ KILL SWITCH ACTIVE");
        }
        lines.push(news_line);
        lines.join("\n")
    }

    pub fn format_entry_check(result: &EntryCheckResult) -> String {
        let decision = &result.decision;
        let symbol = result
            .live_view
            .get("signal")
            .and_then(|signal| signal.get("symbol"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("XAU/USD");

        let action = Self::escape_html(&truncate_chars(&decision.action, 16));
        let confidence = if decision.confidence_score.is_finite() {
            (decision.confidence_score * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8
        } else {
            0
        };
        let confidence_text = if decision.action.eq_ignore_ascii_case("STANDBY") && confidence == 0
        {
            "—".to_string()
        } else {
            format!("{confidence}%")
        };
        let selected = decision
            .selected_scenario
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("NONE");
        let reason = Self::escape_html(&truncate_chars(&decision.reason, 300));
        let alignment = Self::escape_html(&truncate_chars(
            decision
                .macro_flow_alignment
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("UNKNOWN"),
            24,
        ));
        let macro_flow = result.live_view.get("macroFlow");
        let macro_bias = macro_flow
            .and_then(|flow| flow.get("bias"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
            .or_else(|| {
                result
                    .scenarios
                    .market
                    .as_ref()
                    .map(|market| market.macro_bias.clone())
            })
            .unwrap_or_else(|| "UNKNOWN".to_string());
        let macro_confidence = macro_flow
            .and_then(|flow| flow.get("confidence"))
            .and_then(|value| value.as_u64())
            .map(|value| value.min(100) as u8)
            .or_else(|| {
                result
                    .scenarios
                    .market
                    .as_ref()
                    .map(|market| market.macro_confidence)
            })
            .unwrap_or(0);

        let mut macro_line = format!(
            "Macro/Flow: {alignment} · bias {}",
            Self::escape_html(&truncate_chars(&macro_bias, 40))
        );
        if macro_confidence > 0 {
            macro_line.push_str(&format!(" · {macro_confidence}%"));
        }
        if let Some(note) = decision
            .macro_flow_note
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            macro_line.push_str(&format!(
                " — {}",
                Self::escape_html(&truncate_chars(note, 200))
            ));
        }

        let volume_source = result
            .live_view
            .get("volumeSource")
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&result.scenarios.volume_source);
        let volume_line = if volume_source.trim().is_empty() {
            "Volume: PAXG proxy".to_string()
        } else if volume_source.eq_ignore_ascii_case("YAHOO_FUTURES_PROXY") {
            format!(
                "Volume: COMEX GC=F proxy · {}",
                Self::escape_html(&truncate_chars(volume_source, 80))
            )
        } else if volume_source.eq_ignore_ascii_case("OANDA_TICK") {
            format!(
                "Volume: OANDA tick · {}",
                Self::escape_html(&truncate_chars(volume_source, 80))
            )
        } else if volume_source.eq_ignore_ascii_case("BINANCE_PAXG_PROXY")
            || volume_source.eq_ignore_ascii_case("BINANCE_PAXG")
        {
            format!(
                "Volume: PAXG proxy · {}",
                Self::escape_html(&truncate_chars(volume_source, 80))
            )
        } else {
            format!(
                "Volume: {}",
                Self::escape_html(&truncate_chars(volume_source, 80))
            )
        };

        let plan_block = match &result.entry_plan {
            Some(plan) => {
                let status = if plan.valid { "ZONE OK" } else { "INVALID" };
                let side = Self::escape_html(&truncate_chars(&plan.side, 16));
                let source = Self::escape_html(&truncate_chars(&plan.source, 24));
                let readiness = plan
                    .readiness
                    .map(|value| format!(" · readiness {value}%"))
                    .unwrap_or_default();
                let early = if plan.early_entry {
                    " · EARLY (trigger chưa xác nhận)"
                } else {
                    ""
                };
                let (zsl, ztp1, ztp2, ztp2_points) =
                    zone_plan::levels(plan.entry, &plan.side, Some(plan.take_profit_2));
                let zrr2 = ztp2_points / zone_plan::SL_POINTS;
                let mut block = format!(
                    "Plan: {source} (reference) · {side} · {status}{readiness}{early}\n\
                     🎯 Entry {:.2} · SL {:.0} giá → {:.2} · TP1 {:.0} giá → {:.2} (50%, BE+1) · TP2 {:.0}–{:.0} giá → {:.2} ({:.1} giá) · R:R TP2 1:{:.2}\n\
                     ⚠️ Reference only: không lot/risk/account %.",
                    plan.entry,
                    zone_plan::SL_POINTS,
                    zsl,
                    zone_plan::TP1_POINTS,
                    ztp1,
                    zone_plan::TP2_MIN_POINTS,
                    zone_plan::TP2_MAX_POINTS,
                    ztp2,
                    ztp2_points,
                    zrr2
                );
                if !plan.note.trim().is_empty() {
                    block.push_str(&format!(
                        "\n⚠️ {}",
                        Self::escape_html(&truncate_chars(&plan.note, 240))
                    ));
                }
                block
            }
            None => {
                "Plan: NO ACTIVE PLAN — PRIMARY invalidated hoặc chưa có setup mới.".to_string()
            }
        };

        let strategist_block = match result.market_strategist.as_ref() {
            Some(view) => {
                let mut block = format!(
                    "🧠 AI Strategist (advisory) — {} · {}\n{}",
                    Self::escape_html(&truncate_chars(&view.model, 40)),
                    Self::escape_html(&truncate_chars(&view.prompt_version, 40)),
                    Self::escape_html(&truncate_sentences(&view.market_view, 1200))
                );
                if let Some(primary_id) = view.primary_scenario_id.as_ref() {
                    block.push_str(&format!(
                        "\nChọn PRIMARY: {} · {}",
                        Self::escape_html(&truncate_chars(primary_id, 40)),
                        Self::escape_html(view.primary_action.as_deref().unwrap_or("—"))
                    ));
                }
                if let Some(alternative_id) = view.alternative_scenario_id.as_ref() {
                    block.push_str(&format!(
                        "\nChọn ALTERNATIVE: {}",
                        Self::escape_html(&truncate_chars(alternative_id, 40))
                    ));
                }
                for note in &view.risk_notes {
                    block.push_str(&format!(
                        "\n• {}",
                        Self::escape_html(&truncate_chars(note, 180))
                    ));
                }
                block
            }
            None => String::new(),
        };

        let conflict_block = if result.conflicts.is_empty() {
            String::new()
        } else {
            let mut block = "⚠️ <b>CONFLICTS / ADVISORIES</b>".to_string();
            for line in &result.conflicts {
                block.push_str(&format!(
                    "\n• {}",
                    Self::escape_html(&truncate_chars(line, 300))
                ));
            }
            block
        };

        let panorama_block = result
            .panorama
            .as_ref()
            .map(Self::format_panorama_block)
            .unwrap_or_default();
        let header = if result.panorama.is_some() {
            "🧭 <b>START-ENTRY — MARKET PANORAMA</b>"
        } else {
            "🧠 <b>AI ENTRY CHECK</b>"
        };
        let footer = if result.panorama.is_some() {
            "Đây là view tham khảo, KHÔNG phải sniper signal. Không auto-trade."
        } else {
            "Đây là check thủ công, KHÔNG phải trade signal tự động."
        };

        let body = format!(
            "{header} — {}\n\
             Action: <b>{action}</b> · confidence {confidence_text}\n\
             Selected scenario: {}\n\
             Reason: {reason}\n\
             {plan_block}\n\
             {conflict_block}\n\
             {panorama_block}\n\
             {macro_line}\n\
             {volume_line}\n\
             {strategist_block}",
            Self::escape_html(&truncate_chars(symbol, 40)),
            Self::escape_html(&truncate_chars(selected, 24))
        );
        let body: String = body.chars().take(3900).collect();
        format!("{body}\n{footer}")
    }

    /// Gửi AI Entry Check thủ công tới Telegram. Token/Chat trống = simulator
    /// thành công. Không đụng quota, tín hiệu hay trạng thái giao dịch.
    pub async fn send_entry_check(&self, result: &EntryCheckResult) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_entry_check(result);
            self.record_dashboard("primary", Some("entry_check"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!("⚠️ [Telegram Simulator] AI entry check (chưa cấu hình token/chat)");
            return Ok(1001);
        }

        let message_text = Self::format_entry_check(result);
        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": message_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    let msg_id = body["result"]["message_id"].as_i64().unwrap_or(0);
                    info!(
                        "✅ Đã gửi AI entry check tới Telegram! Message ID: {}",
                        msg_id
                    );
                    Ok(msg_id)
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    error!("❌ Telegram AI entry check API lỗi: {}", err_text);
                    Err(format!("Telegram API Error: {err_text}"))
                }
            }
            Err(err) => {
                let err = err.without_url();
                error!("❌ Không thể gửi AI entry check tới Telegram: {}", err);
                Err(format!("Network Error: {err}"))
            }
        }
    }

    /// Gửi AI Market Brief (DECISION mode) tới Telegram. Token/Chat trống =
    /// simulator thành công. Không đụng quota, tín hiệu hay trạng thái giao dịch.
    pub async fn send_ai_market_brief(
        &self,
        decision: &AiDecision,
        scenarios: &ScenarioResponse,
        live_view: &serde_json::Value,
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_ai_market_brief(decision, scenarios, live_view);
            self.record_dashboard("primary", Some("ai_brief"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!("⚠️ [Telegram Simulator] AI market brief (chưa cấu hình token/chat)");
            return Ok(1001);
        }

        let message_text = Self::format_ai_market_brief(decision, scenarios, live_view);
        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": message_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    let msg_id = body["result"]["message_id"].as_i64().unwrap_or(0);
                    info!(
                        "✅ Đã gửi AI market brief tới Telegram! Message ID: {}",
                        msg_id
                    );
                    Ok(msg_id)
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    error!("❌ Telegram AI market brief API lỗi: {}", err_text);
                    Err(format!("Telegram API Error: {}", err_text))
                }
            }
            Err(err) => {
                let err = err.without_url();
                error!("❌ Không thể gửi AI market brief tới Telegram: {}", err);
                Err(format!("Network Error: {}", err))
            }
        }
    }

    /// Send the AI market brief to the primary chat and mirror it to extra
    /// channels when the AI action is BUY/SELL or a scenario is actionable.
    pub async fn send_ai_market_brief_with_actionable_extra(
        &self,
        decision: &AiDecision,
        scenarios: &ScenarioResponse,
        live_view: &serde_json::Value,
        extra_chat_ids: &[String],
    ) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_ai_market_brief(decision, scenarios, live_view);
            self.record_dashboard("primary", Some("ai_brief"), &message_text, None)
                .await?;
            let actionable = matches!(
                decision.action.trim().to_uppercase().as_str(),
                "BUY" | "SELL"
            ) || scenarios_are_actionable(scenarios);
            if actionable && !extra_chat_ids.is_empty() {
                self.record_dashboard("scalp", Some("ai_brief"), &message_text, None)
                    .await?;
            }
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!("⚠️ [Telegram Simulator] AI market brief (chưa cấu hình token/chat)");
            return Ok(1001);
        }

        let message_text = Self::format_ai_market_brief(decision, scenarios, live_view);
        let primary = self.deliver_html_message(&message_text).await?;
        let actionable = matches!(
            decision.action.trim().to_uppercase().as_str(),
            "BUY" | "SELL"
        ) || scenarios_are_actionable(scenarios);
        if actionable && !extra_chat_ids.is_empty() {
            if let Err(err) = self
                .deliver_html_message_to_chats(&message_text, extra_chat_ids)
                .await
            {
                error!("❌ AI Market Brief mirror lỗi: {}", err);
            }
        }
        Ok(primary)
    }

    /// Định dạng briefing thông tin theo Daily View (không phải tín hiệu vào lệnh).
    pub fn format_session_alert(briefing: &SessionBriefing) -> String {
        let session_name = Self::escape_html(briefing.session.display_name());
        let lead_label = if briefing.lead_minutes == 60 {
            "1 GIỜ".to_string()
        } else {
            format!("{} PHÚT", briefing.lead_minutes)
        };
        let title = match (briefing.manual_at, briefing.session) {
            (Some(at), _) => format!(
                "🌍 <b>[MANUAL BRIEFING] {} · Gửi thủ công lúc {} VN</b>",
                session_name,
                at.with_timezone(&chrono_tz::Asia::Ho_Chi_Minh)
                    .format("%d/%m/%Y %H:%M")
            ),
            (None, TradingSession::Morning) => {
                "🌅 <b>[MORNING BRIEFING] PHIÊN SÁNG (ASIA)</b>".to_string()
            }
            (None, TradingSession::NewYork) => {
                format!("🌍 <b>[PRE-SESSION BRIEFING] {} TRƯỚC NYSE</b>", lead_label)
            }
            _ => format!(
                "🌍 <b>[PRE-SESSION BRIEFING] {} TRƯỚC {}</b>",
                lead_label, session_name
            ),
        };

        let data_source = Self::escape_html(&briefing.data_source);
        let open_local = Self::escape_html(&briefing.open_local_label);
        let open_vn = Self::escape_html(&briefing.open_vn_label);
        let data_as_of = Self::escape_html(&briefing.data_as_of_label);
        let timing_line = briefing
            .session_timing_note
            .as_deref()
            .map(|note| {
                format!(
                    "🏦 <b>Mốc phiên Mỹ:</b> <code>{}</code>",
                    Self::escape_html(note)
                )
            })
            .unwrap_or_default();
        let trend = Self::escape_html(&briefing.trend_bias.to_string());

        let support = Self::format_session_zone(briefing.nearest_support.as_ref());
        let resistance = Self::format_session_zone(briefing.nearest_resistance.as_ref());

        let events_text = if briefing.upcoming_events.is_empty() {
            "Không có tin đỏ trong 12h tới".to_string()
        } else {
            briefing
                .upcoming_events
                .iter()
                .map(|event| {
                    format!(
                        "• <b>{}</b> — {} UTC",
                        Self::escape_html(&event.title),
                        event.scheduled_time.format("%d/%m %H:%M")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        // Filled signals are shown as a count only; there is no daily limit.
        let fill_line = format!(
            "📌 <b>Lệnh thật đã fill hôm nay:</b> <code>{}</code> · view không tính",
            briefing.signals_today
        );

        format!(
            "{}\n\
            ━━━━━━━━━━━━━━━━━━━━━━\n\
            🕒 <b>Mở phiên (local):</b> <code>{}</code>\n\
            🇻🇳 <b>Giờ Việt Nam:</b> <code>{}</code>\n\
            {}\n\
            📊 <b>Nến M15 đến:</b> <code>{}</code>\n\
            💵 <b>Giá hiện tại:</b> <code>${:.2}</code> | 📡 <code>{}</code>\n\
            📈 <b>EMA50:</b> <code>${:.2}</code> | <b>EMA200:</b> <code>${:.2}</code>\n\
            🧭 <b>Xu hướng:</b> {}\n\
            🟢 <b>Hỗ trợ gần nhất:</b> {}\n\
            🔴 <b>Kháng cự gần nhất:</b> {}\n\
            📅 <b>Tin High-Impact USD 12h tới:</b>\n\
            {}\n\
            {}\n\
            ━━━━━━━━━━━━━━━━━━━━━━\n\
            ⚠️ <i>Đây chỉ là briefing tham khảo, KHÔNG phải lệnh vào trực tiếp. Hãy chờ tín hiệu Sniper từ bot.</i>\n\
            ⚡ <i>Engine: Rust Gold Signal Bot v1.0 (Tokio/Axum)</i>",
            title,
            open_local,
            open_vn,
            timing_line,
            data_as_of,
            briefing.current_price,
            data_source,
            briefing.ema50,
            briefing.ema200,
            trend,
            support,
            resistance,
            events_text,
            fill_line
        )
    }

    fn format_session_zone(zone: Option<&BriefZone>) -> String {
        match zone {
            Some(zone) => {
                let last_touch = zone
                    .last_touch
                    .map(|at| {
                        format!(
                            " · lần cuối {}",
                            (at + Duration::hours(7)).format("%d/%m %H:%M")
                        )
                    })
                    .unwrap_or_default();
                let testing = if zone.testing_now {
                    " · đang test"
                } else {
                    ""
                };
                format!(
                    "${:.2}–${:.2} ({} lần chạm · {}{}{})",
                    zone.min_price,
                    zone.max_price,
                    zone.touch_count,
                    zone.timeframe,
                    last_touch,
                    testing
                )
            }
            None => "Chưa xác định".to_string(),
        }
    }

    /// Gửi briefing trước phiên tới Telegram. Token/Chat trống = dry-run thành công.
    pub async fn send_session_alert(&self, briefing: &SessionBriefing) -> Result<i64, String> {
        if self.has_dashboard() {
            let message_text = Self::format_session_alert(briefing);
            self.record_dashboard("primary", Some("session"), &message_text, None)
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            if briefing.manual_at.is_some() {
                return Err("Telegram is not configured".into());
            }
            info!(
                "⚠️ [Telegram Simulator] Session briefing {} (chưa cấu hình token)",
                briefing.dedup_key
            );
            return Ok(1001);
        }

        let message_text = Self::format_session_alert(briefing);
        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": message_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let body: serde_json::Value =
                        resp.json().await.map_err(|e| e.without_url().to_string())?;
                    let msg_id = body["result"]["message_id"].as_i64().unwrap_or(0);
                    info!(
                        "✅ Đã gửi session briefing {} tới Telegram! Message ID: {}",
                        briefing.dedup_key, msg_id
                    );
                    Ok(msg_id)
                } else {
                    let err_text = resp
                        .text()
                        .await
                        .unwrap_or_else(|_| "Lỗi không xác định".into());
                    error!("❌ Telegram session briefing API lỗi: {}", err_text);
                    Err(format!("Telegram API Error: {}", err_text))
                }
            }
            Err(err) => {
                let err = err.without_url();
                error!("❌ Không thể gửi session briefing tới Telegram: {}", err);
                Err(format!("Network Error: {}", err))
            }
        }
    }

    /// Định dạng tin nhắn cập nhật kết quả TP1/TP2/SL.
    pub fn format_outcome_message(signal: &Signal) -> String {
        let invalidated = signal
            .cancel_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("Invalidation:"));
        let (icon, label) = match signal.status {
            SignalStatus::Target1Hit => ("✅", "TP1 HIT (runner open, 2R locked)"),
            SignalStatus::Target1Closed if crate::pnl::is_single_tp(signal) => {
                ("✅", "TP HIT (single TP)")
            }
            SignalStatus::Target2Hit if crate::pnl::is_single_tp(signal) => {
                ("✅", "TP HIT (single TP)")
            }
            SignalStatus::Target1Closed if invalidated => ("✅", "TP1 CLOSED (runner invalidated)"),
            SignalStatus::Target1Closed => ("✅", "TP1 CLOSED (runner stopped at TP1, 2R locked)"),
            SignalStatus::Target2Hit => ("🚀", "TP2 HIT"),
            SignalStatus::StopLossHit => ("🛑", "STOP LOSS HIT"),
            SignalStatus::Cancelled if invalidated => ("⚠️", "INVALIDATED"),
            SignalStatus::Cancelled => ("⚪", "CANCELLED"),
            SignalStatus::Active => ("ℹ️", "UPDATE"),
        };

        let risk = (signal.entry_price - signal.stop_loss).abs();
        let r = if risk > f64::EPSILON {
            match signal.status {
                SignalStatus::Target1Hit | SignalStatus::Target1Closed => {
                    (signal.take_profit_1 - signal.entry_price).abs() / risk
                }
                SignalStatus::Target2Hit => {
                    (signal.take_profit_2 - signal.entry_price).abs() / risk
                }
                SignalStatus::StopLossHit => -1.0,
                SignalStatus::Cancelled => signal
                    .exit_price
                    .map(|exit| match signal.signal_type {
                        SignalType::Buy => (exit - signal.entry_price) / risk,
                        SignalType::Sell => (signal.entry_price - exit) / risk,
                    })
                    .unwrap_or(0.0),
                _ => 0.0,
            }
        } else {
            0.0
        };

        let outcome_time = signal
            .outcome_at
            .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| "vừa xong".to_string());
        let cancel_line = signal
            .cancel_reason
            .as_deref()
            .filter(|reason| !reason.trim().is_empty())
            .map(|reason| {
                format!(
                    "📝 Lý do: {}\n",
                    Self::escape_html(&truncate_chars(reason, 220))
                )
            })
            .unwrap_or_default();
        let management_line = signal
            .management_note
            .as_deref()
            .filter(|note| !note.trim().is_empty())
            .map(|note| {
                format!(
                    "🛡 Quản lý: {}\n",
                    Self::escape_html(&truncate_chars(note, 260))
                )
            })
            .unwrap_or_default();
        let strategy_label = if signal.dedup_key.starts_with("RSI50SWING_") {
            "RSI50 SWING · "
        } else if signal.dedup_key.starts_with("SWINGLIVE_") {
            "SWING VIEW · "
        } else {
            ""
        };
        let source_line = if signal.dedup_key.starts_with("DAILY_")
            || signal.dedup_key.starts_with("RSI50SWING_")
            || signal.dedup_key.starts_with("SWINGLIVE_")
        {
            signal
                .price_action_notes
                .lines()
                .next()
                .filter(|line| !line.trim().is_empty())
                .map(|line| format!("📌 {}\n", Self::escape_html(&truncate_chars(line, 220))))
                .unwrap_or_default()
        } else {
            String::new()
        };

        format!(
            "{} <b>{}{} | {} {}</b>\n\
             ━━━━━━━━━━━━━━━━━━━━━━\n\
             🆔 <code>{}</code>\n\
             {source_line}\
             💵 Entry: <code>${:.2}</code>\n\
             🎯 TP1: <code>${:.2}</code> | 🚀 TP2: <code>${:.2}</code> | 🛑 SL: <code>${:.2}</code>\n\
             📊 Kết quả: <b>{:+.2}R</b>\n\
             {cancel_line}\
             {management_line}\
             ⏱ Thời điểm: {}\n\
             ━━━━━━━━━━━━━━━━━━━━━━\n\
             ⚠️ <i>Quản lý rủi ro kỷ luật. Đây không phải lời khuyên đầu tư.</i>",
            icon,
            strategy_label,
            label,
            Self::escape_html(&signal.symbol),
            signal.signal_type,
            signal.id,
            signal.entry_price,
            signal.take_profit_1,
            signal.take_profit_2,
            signal.stop_loss,
            r,
            outcome_time
        )
    }

    /// Gửi thông báo TP1/TP2/SL khi trạng thái tín hiệu thay đổi.
    pub async fn send_outcome_alert(&self, signal: &Signal) -> Result<i64, String> {
        if signal.status == SignalStatus::Active {
            return Ok(1001);
        }
        if self.has_dashboard() {
            let text = Self::format_outcome_message(signal);
            self.record_dashboard("primary", Some("outcome"), &text, Some(&signal.id))
                .await?;
            if self.dashboard_mode() {
                return Ok(0);
            }
        }
        if signal.status == SignalStatus::Active {
            // Chỉ cập nhật trạng thái khớp lệnh Limit/Breakout, không spam Telegram.
            return Ok(1001);
        }
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            info!(
                "⚠️ [Telegram Simulator] Outcome {} (chưa cấu hình token)",
                signal.id
            );
            return Ok(1001);
        }

        let text = Self::format_outcome_message(signal);
        let payload = json!({
            "chat_id": self.chat_id,
            "text": text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true
        });

        let msg_id = self.send_message_with_retry(&payload, "outcome").await?;
        info!("✅ Đã gửi outcome Telegram! Message ID: {}", msg_id);
        Ok(msg_id)
    }

    /// Daily View signal message, scalp-only. `citation` must state exactly
    /// which Daily View/slot/scenario produced the signal.
    pub fn format_daily_signal_message(signal: &Signal, citation: &str) -> String {
        let symbol = Self::escape_html(&signal.symbol);
        let side = signal.signal_type.as_str();
        let citation = Self::escape_html(citation);
        let levels = format!(
            "Entry <code>{:.2}</code> · SL <code>{:.2}</code> · TP1 <code>{:.2}</code> · TP2 <code>{:.2}</code>",
            signal.entry_price,
            signal.stop_loss,
            signal.take_profit_1,
            signal.take_profit_2
        );
        format!(
            "🎯 <b>DAILY VIEW SIGNAL — {symbol} {side}</b>\n{citation}\n\n{levels}\nR:R TP2 <b>1:{:.2}</b> · Confluence {}%\n\n⚠️ View-only: không lot/risk/account %, không auto-trade; không phải lệnh tự động.",
            signal.risk_reward_ratio,
            signal.confluence_score
        )
    }

    /// RSI50 Swing live view-only signal. Separate title from Daily View and
    /// from the legacy GOLD SIGNAL stream.
    pub fn format_rsi50_swing_signal_message(signal: &Signal, citation: &str) -> String {
        let symbol = Self::escape_html(&signal.symbol);
        let side = signal.signal_type.as_str();
        let citation = Self::escape_html(citation);
        format!(
            "⚡ <b>RSI50 SWING SIGNAL — {symbol} {side}</b>\n{citation}\n\n\
             Entry <code>{:.2}</code> · SL <code>{:.2}</code> · TP1 <code>{:.2}</code> · TP2 <code>{:.2}</code>\n\
             R:R TP2 <b>1:{:.2}</b> · Structural swing SL/TP · no time cap\n\n\
             ⚠️ View-only: không lot/risk/account %, không auto-trade; stream song song Daily View.",
            signal.entry_price,
            signal.stop_loss,
            signal.take_profit_1,
            signal.take_profit_2,
            signal.risk_reward_ratio
        )
    }

    /// GOLD SIGNAL — SWING VIEW: live view-only legacy scanner signal.
    pub fn format_swing_view_signal_message(signal: &Signal) -> String {
        let icon = match signal.signal_type {
            SignalType::Buy => "🟢",
            SignalType::Sell => "🔴",
        };
        let symbol = Self::escape_html(&signal.symbol);
        let side = signal.signal_type.as_str();
        let note = Self::escape_html(&signal.price_action_notes);
        format!(
            "💥 <b>GOLD SIGNAL — SWING VIEW | {symbol}</b>\n\
             ━━━━━━━━━━━━━━━━━━━━━━\n\
             {icon} <b>{side}</b> · <code>{}</code>\n\
             Entry <code>{:.2}</code> · SL <code>{:.2}</code> · TP1 <code>{:.2}</code> · TP2 <code>{:.2}</code>\n\
             R:R TP2 <b>1:{:.2}</b> · Structural swing SL/TP\n\
             • {}\n\
             ━━━━━━━━━━━━━━━━━━━━━━\n\
             ⚠️ View-only: không lot/risk/account %, không auto-trade.",
            signal.timeframe,
            signal.entry_price,
            signal.stop_loss,
            signal.take_profit_1,
            signal.take_profit_2,
            signal.risk_reward_ratio,
            note
        )
    }

    /// Send GOLD SIGNAL — SWING VIEW to the scalp channel only.
    pub async fn send_swing_view_signal_alert(
        &self,
        signal: &Signal,
        chat_ids: &[String],
    ) -> Result<Vec<(String, i64)>, String> {
        if self.has_dashboard() {
            let text = Self::format_swing_view_signal_message(signal);
            self.record_dashboard("scalp", Some("signal"), &text, Some(&signal.id))
                .await?;
            if self.dashboard_mode() {
                return Ok(vec![("scalp".to_string(), 0)]);
            }
        }
        if chat_ids.is_empty() {
            return Ok(Vec::new());
        }
        let text = Self::format_swing_view_signal_message(signal);
        self.deliver_html_message_to_chats(&text, chat_ids).await
    }

    /// Send an RSI50 Swing signal to the scalp channel only.
    pub async fn send_rsi50_swing_signal_alert(
        &self,
        signal: &Signal,
        citation: &str,
        chat_ids: &[String],
    ) -> Result<Vec<(String, i64)>, String> {
        if self.has_dashboard() {
            let text = Self::format_rsi50_swing_signal_message(signal, citation);
            self.record_dashboard("scalp", Some("signal"), &text, Some(&signal.id))
                .await?;
            if self.dashboard_mode() {
                return Ok(vec![("scalp".to_string(), 0)]);
            }
        }
        if chat_ids.is_empty() {
            return Ok(Vec::new());
        }
        let text = Self::format_rsi50_swing_signal_message(signal, citation);
        self.deliver_html_message_to_chats(&text, chat_ids).await
    }

    /// Send a Daily View signal to the scalp channel only.
    pub async fn send_daily_signal_alert(
        &self,
        signal: &Signal,
        citation: &str,
        chat_ids: &[String],
    ) -> Result<Vec<(String, i64)>, String> {
        if self.has_dashboard() {
            let text = Self::format_daily_signal_message(signal, citation);
            self.record_dashboard("scalp", Some("signal"), &text, Some(&signal.id))
                .await?;
            if self.dashboard_mode() {
                return Ok(vec![("scalp".to_string(), 0)]);
            }
        }
        if chat_ids.is_empty() {
            return Ok(Vec::new());
        }
        let text = Self::format_daily_signal_message(signal, citation);
        self.deliver_html_message_to_chats(&text, chat_ids).await
    }

    /// Send a Daily View outcome to the scalp channel only.
    pub async fn send_outcome_alert_to_chats(
        &self,
        signal: &Signal,
        chat_ids: &[String],
    ) -> Result<Vec<(String, i64)>, String> {
        if signal.status == SignalStatus::Active {
            return Ok(Vec::new());
        }
        if self.has_dashboard() {
            let text = Self::format_outcome_message(signal);
            self.record_dashboard("scalp", Some("outcome"), &text, Some(&signal.id))
                .await?;
            if self.dashboard_mode() {
                return Ok(vec![("scalp".to_string(), 0)]);
            }
        }
        if signal.status == SignalStatus::Active || chat_ids.is_empty() {
            return Ok(Vec::new());
        }
        let text = Self::format_outcome_message(signal);
        self.deliver_html_message_to_chats(&text, chat_ids).await
    }

    /// Gửi tin nhắn kiểm tra kết nối (Test Connection)
    pub async fn send_test_ping(&self) -> Result<String, String> {
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            return Err("Vui lòng điền Bot Token và Chat ID trước khi test!".to_string());
        }

        let text = "🔔 <b>[Gold Signal Bot - Rust Engine]</b>\n\
            ━━━━━━━━━━━━━━━━━━━━━━\n\
            ✅ Kết nối Telegram Bot API thành công!\n\
            Hệ thống phân tích XAU/USD M15/H1 đã sẵn sàng quét tín hiệu và tự động gửi cảnh báo.";

        self.record_dashboard("primary", None, text, None).await?;
        if self.dashboard_mode() {
            return Ok(
                "Đã lưu thông báo test vào Dashboard (dashboard-only) — không gửi Telegram thật."
                    .to_string(),
            );
        }

        let url = self.api_url("sendMessage");
        let payload = json!({
            "chat_id": self.chat_id,
            "text": text,
            "parse_mode": "HTML"
        });

        match self.client.post(&url).json(&payload).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    Ok("Gửi tin nhắn test thành công tới Telegram!".to_string())
                } else {
                    let err = resp.text().await.unwrap_or_default();
                    Err(format!("Lỗi từ Telegram API: {}", err))
                }
            }
            Err(e) => Err(format!("L?i k?t n?i m?ng: {}", e.without_url())),
        }
    }
}

fn scenario_status_label(scenario: &Scenario) -> &'static str {
    if is_reference_only_scenario(&scenario.id) {
        "REFERENCE"
    } else if scenario.valid {
        "VALID"
    } else {
        "NOT VALID"
    }
}

/// PRIMARY block: full trigger, levels, invalidation.
fn scenario_primary_block(scenario: &Scenario) -> String {
    let name = TelegramNotifier::escape_html(&truncate_chars(&scenario.name, 80));
    let alignment = TelegramNotifier::escape_html(&truncate_chars(&scenario.macro_alignment, 24));
    let status = scenario_status_label(scenario);
    let trigger = TelegramNotifier::escape_html(&truncate_chars(&scenario.trigger, 220));
    let mut lines = vec![
        format!(
            "🎯 PRIMARY — {name} [{alignment}] [{status}] · confluence {}",
            scenario.confidence
        ),
        format!("Trigger: {trigger}"),
    ];

    if let Some(levels) = scenario_zone_line(scenario, true) {
        lines.push(levels);
    } else {
        let note = scenario
            .notes
            .first()
            .map(String::as_str)
            .unwrap_or(&scenario.trigger);
        lines.push(format!(
            "Note: {}",
            TelegramNotifier::escape_html(&truncate_chars(note, 200))
        ));
    }

    if is_reference_only_scenario(&scenario.id) {
        lines.push(
            "⚠️ REFERENCE ONLY — backtest 2022–2026 âm; không phải qualified PRIMARY.".to_string(),
        );
    }
    lines.push(format!(
        "Invalidation: {}",
        TelegramNotifier::escape_html(&truncate_chars(&scenario.invalidation, 220))
    ));
    lines.join("\n")
}

/// ALTERNATE block: same levels on one line; details can be dropped when the
/// message is too long, leaving only the role header.
fn scenario_alternate_block(scenario: &Scenario, include_details: bool) -> String {
    let name = TelegramNotifier::escape_html(&truncate_chars(&scenario.name, 80));
    let alignment = TelegramNotifier::escape_html(&truncate_chars(&scenario.macro_alignment, 24));
    let status = scenario_status_label(scenario);
    let header = format!(
        "🔁 ALTERNATE — {name} [{alignment}] [{status}] · confluence {}",
        scenario.confidence
    );
    if !include_details {
        return header;
    }

    let mut parts = vec![format!(
        "Trigger: {}",
        TelegramNotifier::escape_html(&truncate_chars(&scenario.trigger, 120))
    )];
    if let Some(levels) = scenario_zone_line(scenario, false) {
        parts.push(levels);
    } else {
        let note = scenario
            .notes
            .first()
            .map(String::as_str)
            .unwrap_or(&scenario.trigger);
        parts.push(TelegramNotifier::escape_html(&truncate_chars(note, 120)));
    }
    if is_reference_only_scenario(&scenario.id) {
        parts.push("REFERENCE ONLY — backtest 2022–2026 âm".to_string());
    }
    format!("{header}\n{}", parts.join(" · "))
}

/// WATCHLIST compact one-liner: names only, plus valid/not-valid state.
fn scenario_watchlist_line(items: &[&Scenario], truncated: bool) -> String {
    let entries = items
        .iter()
        .map(|scenario| {
            let name = TelegramNotifier::escape_html(&truncate_chars(&scenario.name, 60));
            let status = if is_reference_only_scenario(&scenario.id) {
                "reference"
            } else if scenario.valid {
                "valid"
            } else {
                "not valid"
            };
            format!("{name} ({status})")
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let mut line = format!("👀 Watchlist: {entries}");
    if truncated {
        line.push_str(" · …");
    }
    line
}

/// Zone levels for the compact scenario blocks. Returns None when the scenario
/// has no numeric entry or no directional bias. The levels are always the
/// view-only zone profile (SL 20, TP1 20, TP2 40–50), never the structural stop.
fn scenario_zone_line(scenario: &Scenario, include_tp2: bool) -> Option<String> {
    let entry = scenario
        .entry
        .filter(|value| value.is_finite() && *value > 0.0)?;
    let side = match scenario.bias.trim().to_uppercase().as_str() {
        "BULLISH" => "BUY",
        "BEARISH" => "SELL",
        _ => return None,
    };
    let (stop_loss, take_profit_1, take_profit_2, tp2_points) =
        zone_plan::levels(entry, side, scenario.take_profit_2);
    let mut levels = vec![
        format!("Entry {entry:.2}"),
        format!("SL {:.0} giá → {stop_loss:.2}", zone_plan::SL_POINTS),
        format!("TP1 {:.0} giá → {take_profit_1:.2}", zone_plan::TP1_POINTS),
    ];
    if include_tp2 {
        levels.push(format!(
            "TP2 {:.0}–{:.0} giá → {take_profit_2:.2} ({tp2_points:.1} giá)",
            zone_plan::TP2_MIN_POINTS,
            zone_plan::TP2_MAX_POINTS
        ));
    }
    levels.push(format!(
        "R:R TP2 1:{:.2}",
        tp2_points / zone_plan::SL_POINTS
    ));
    Some(levels.join(" · "))
}

/// Last-resort cap: keep the message under Telegram's soft limit while always
/// preserving the advisory footer.
fn hard_truncate_scenario_message(message: &str, footer: &str) -> String {
    let body = message.strip_suffix(footer).unwrap_or(message);
    let budget = MAX_SCENARIO_MESSAGE_CHARS.saturating_sub(footer.chars().count() + 2);
    let mut chars = body.chars();
    let truncated: String = chars.by_ref().take(budget).collect();
    format!("{truncated}…{footer}")
}

/// Format an optional scenario level for the compact trigger alert.
fn format_level(value: Option<f64>) -> String {
    value
        .filter(|value| value.is_finite())
        .map(|value| format!("{value:.2}"))
        .unwrap_or_else(|| "—".to_string())
}

fn json_number(value: &serde_json::Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(|value| value.as_f64())
        .filter(|value| value.is_finite())
}

/// Char-safe truncation so escaped dynamic fields cannot blow the message cap.
fn truncate_chars(input: &str, max: usize) -> String {
    let mut chars = input.chars();
    let truncated: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::EntryPlan;
    use crate::market_view::{BotState, MarketOutlook, MarketScore, OutlookScenario};
    use crate::models::{EconomicEvent, EntryType, MacroBias, SignalStatus, Timeframe, ZoneType};
    use crate::news_filter::ImpactLevel;
    use crate::scenarios::ScenarioMarket;
    use crate::session_alerts::TradingSession;
    use chrono::{Duration, TimeZone, Utc};

    fn sample_signal() -> Signal {
        Signal {
            id: "SIG-TEST-TELEGRAM".to_string(),
            symbol: "XAU/USD".to_string(),
            signal_type: SignalType::Buy,
            timeframe: Timeframe::M15,
            entry_price: 2684.50,
            stop_loss: 2674.00,
            take_profit_1: 2705.50,
            take_profit_2: 2716.00,
            risk_points: 10.50,
            reward_points_tp1: 21.00,
            reward_points_tp2: 31.50,
            risk_reward_ratio: 2.00,
            volume_surge_ratio: 1.85,
            recommended_lot_size: 0.09,
            risk_amount_usd: 94.50,
            potential_profit_tp1_usd: 189.00,
            potential_profit_tp2_usd: 283.50,
            price_action_notes: "Bullish Pinbar".to_string(),
            volume_analysis_notes: "Volume 1.85x MA20".to_string(),
            full_rationale: "R:R 1:2.0".to_string(),
            status: SignalStatus::Active,
            created_at: Utc::now(),
            telegram_message_id: None,
            dedup_key: "XAU/USD_M15_1".to_string(),
            candle_timestamp: 1,
            tp1_hit_candle_timestamp: None,
            is_simulated: false,
            ledger_key: String::new(),
            entry_reason: String::new(),
            sl_reason: String::new(),
            confluence_score: 90,
            outcome_at: None,
            invalidation_price: None,
            exit_price: None,
            entry_type: EntryType::Market,
            candle_close_price: 2684.50,
            live_market_price: Some(2684.50),
            retest_limit_price: Some(2680.00),
            data_source: "TWELVEDATA".to_string(),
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
        }
    }

    #[test]
    fn escape_html_replaces_special_chars() {
        assert_eq!(
            TelegramNotifier::escape_html("a < b & c > d"),
            "a &lt; b &amp; c &gt; d"
        );
    }

    #[test]
    fn format_outcome_message_labels_tp1() {
        let mut signal = sample_signal();
        signal.status = SignalStatus::Target1Hit;
        signal.outcome_at = Some(Utc::now());

        let message = TelegramNotifier::format_outcome_message(&signal);

        assert!(message.contains("TP1 HIT"));
        assert!(message.contains("runner open"));
        assert!(message.contains("+2.00R"));
        assert!(!message.contains("<script>"));
    }

    #[test]
    fn single_tp_close_and_legacy_target2_label_as_tp_hit() {
        let mut closed = sample_signal();
        closed.take_profit_1 = closed.entry_price + 20.0;
        closed.take_profit_2 = closed.take_profit_1;
        closed.status = SignalStatus::Target1Closed;
        let text = TelegramNotifier::format_outcome_message(&closed);
        assert!(text.contains("TP HIT (single TP)"));
        assert!(!text.contains("runner stopped"));

        let mut legacy = closed.clone();
        legacy.status = SignalStatus::Target2Hit;
        let legacy_text = TelegramNotifier::format_outcome_message(&legacy);
        assert!(legacy_text.contains("TP HIT (single TP)"));
        assert!(!legacy_text.contains("TP2 HIT"));
    }

    #[test]
    fn daily_outcome_keeps_the_daily_view_citation() {
        let mut signal = sample_signal();
        signal.dedup_key = "DAILY_XAUUSD_M15_2026-11-26_1400_bearish_breakdown".to_string();
        signal.price_action_notes =
            "Nguồn: Daily View 14:00 26/11/2026 (London brief) · PRIMARY · bearish_breakdown"
                .to_string();
        signal.status = SignalStatus::Target1Hit;
        signal.outcome_at = Some(Utc::now());
        let message = TelegramNotifier::format_outcome_message(&signal);
        assert!(message.contains("📌 Nguồn: Daily View 14:00"));
    }

    #[test]
    fn format_outcome_message_includes_cancel_reason() {
        let mut signal = sample_signal();
        signal.status = SignalStatus::Cancelled;
        signal.cancel_reason = Some("Max overshoot: giá vượt entry 21.00 điểm > 0.5R.".to_string());
        signal.outcome_at = Some(Utc::now());

        let message = TelegramNotifier::format_outcome_message(&signal);

        assert!(message.contains("CANCELLED"));
        assert!(message.contains("Max overshoot"));
        assert!(message.contains("Lý do:"));
    }

    #[test]
    fn swing_view_signal_has_its_own_title() {
        let mut signal = sample_signal();
        signal.dedup_key = "SWINGLIVE_1_SELL".to_string();
        signal.signal_type = SignalType::Sell;
        let text = TelegramNotifier::format_swing_view_signal_message(&signal);
        assert!(text.contains("GOLD SIGNAL — SWING VIEW"));
        assert!(text.contains("Structural swing SL/TP"));
        assert!(text.contains("View-only"));
        assert!(!text.contains("RSI50 SWING"));
    }

    #[test]
    fn swing_view_outcome_has_its_own_prefix() {
        let mut signal = sample_signal();
        signal.dedup_key = "SWINGLIVE_1_SELL".to_string();
        signal.status = SignalStatus::Target2Hit;
        signal.outcome_at = Some(Utc::now());
        let text = TelegramNotifier::format_outcome_message(&signal);
        assert!(text.contains("SWING VIEW · TP2 HIT"));
    }

    #[test]
    fn rsi50_swing_signal_has_its_own_title() {
        let mut signal = sample_signal();
        signal.dedup_key = "RSI50SWING_1_BUY".to_string();
        let text = TelegramNotifier::format_rsi50_swing_signal_message(
            &signal,
            "Nguồn: RSI50 Swing · H4 divergence",
        );
        assert!(text.contains("RSI50 SWING SIGNAL — XAU/USD BUY"));
        assert!(text.contains("Structural swing SL/TP"));
        assert!(!text.contains("DAILY VIEW SIGNAL"));
        assert!(!text.contains("GOLD SIGNAL ALERT"));
    }

    #[test]
    fn rsi50_swing_outcome_has_its_own_prefix() {
        let mut signal = sample_signal();
        signal.dedup_key = "RSI50SWING_1_BUY".to_string();
        signal.status = SignalStatus::Target1Hit;
        signal.outcome_at = Some(Utc::now());
        let text = TelegramNotifier::format_outcome_message(&signal);
        assert!(text.contains("RSI50 SWING · TP1 HIT"));
    }

    #[test]
    fn format_signal_message_escapes_dynamic_fields() {
        let mut signal = sample_signal();
        signal.symbol = "XAU<USD>&".to_string();
        signal.price_action_notes = "break <script> & test".to_string();
        signal.data_source = "SRC<&>".to_string();

        let message = TelegramNotifier::format_signal_message(&signal);

        assert!(message.contains("XAU&lt;USD&gt;&amp;"));
        assert!(!message.contains("<script>"));
        assert!(message.contains("&lt;script&gt;"));
        assert!(message.contains("&amp; test"));
        assert!(message.contains("SRC&lt;&amp;&gt;"));
        assert!(!message.contains("SRC<&>"));
    }

    #[test]
    fn zone_plan_levels_clamp_tp2_and_use_fixed_sl() {
        assert_eq!(
            zone_plan::levels(100.0, "BUY", Some(130.0)),
            (80.0, 120.0, 140.0, 40.0)
        );
        assert_eq!(
            zone_plan::levels(100.0, "SELL", Some(50.0)),
            (120.0, 80.0, 50.0, 50.0)
        );
        assert_eq!(
            zone_plan::levels(100.0, "SELL", Some(90.0)),
            (120.0, 80.0, 60.0, 40.0)
        );
    }

    #[test]
    fn format_zone_signal_message_has_no_lot_or_risk() {
        let signal = sample_signal();
        let message = TelegramNotifier::format_zone_signal_message(&signal);
        assert!(message.contains("ZONE ALERT"));
        assert!(message.contains("SL <b>20 giá</b>"));
        assert!(message.contains("TP1 <b>20 giá</b>"));
        assert!(message.contains("TP2 <b>40–50 giá</b>"));
        assert!(message.contains("chốt 50%"));
        assert!(message.contains("không phải GOLD SIGNAL"));
        assert!(!message.contains("Lot"));
        assert!(!message.contains("Risk $"));
        assert!(!message.contains("0.01"));
    }

    #[test]
    fn format_signal_message_appends_escaped_ai_review() {
        let mut signal = sample_signal();
        signal.ai_verdict = Some("STANDBY<script>".to_string());
        signal.ai_confidence = Some(0.87);
        signal.ai_reason = Some("risk <high> & red news".to_string());

        let message = TelegramNotifier::format_signal_message(&signal);

        assert!(message.contains("AI Risk Officer:"));
        assert!(message.contains("STANDBY&lt;script&gt;"));
        assert!(message.contains("confidence 87%"));
        assert!(message.contains("risk &lt;high&gt; &amp; red news"));
        assert!(!message.contains("STANDBY<script>"));
    }

    #[test]
    fn format_signal_message_omits_ai_review_when_absent() {
        let signal = sample_signal();
        let message = TelegramNotifier::format_signal_message(&signal);
        assert!(!message.contains("AI Risk Officer"));
    }

    #[test]
    fn format_signal_message_includes_volume_delta_when_present() {
        let mut signal = sample_signal();
        signal.delta_ratio = Some(0.42);
        signal.cvd = Some(1250.0);
        signal.delta = Some(420.0);

        let message = TelegramNotifier::format_signal_message(&signal);
        assert!(message.contains("Volume Delta:"));
        assert!(message.contains("0.42"));
        assert!(message.contains("CVD: <code>1250</code>"));

        let without = TelegramNotifier::format_signal_message(&sample_signal());
        assert!(!without.contains("Volume Delta:"));
    }

    #[test]
    fn format_signal_message_appends_rsi_line_and_divergence() {
        let mut signal = sample_signal();
        signal.rsi_value = Some(76.4);
        signal.rsi_state = Some("Overbought".to_string());
        signal.rsi_divergence = Some("Bearish".to_string());

        let message = TelegramNotifier::format_signal_message(&signal);
        assert!(message.contains("RSI M15:"));
        assert!(message.contains("76.4"));
        assert!(message.contains("Overbought"));
        assert!(message.contains("Bearish Divergence"));

        signal.rsi_divergence = Some("None".to_string());
        let without_divergence = TelegramNotifier::format_signal_message(&signal);
        assert!(without_divergence.contains("RSI M15:"));
        assert!(!without_divergence.contains("None Divergence"));

        let no_rsi = TelegramNotifier::format_signal_message(&sample_signal());
        assert!(!no_rsi.contains("RSI M15:"));
    }

    #[test]
    fn format_signal_message_escapes_rsi_state() {
        let mut signal = sample_signal();
        signal.rsi_value = Some(50.0);
        signal.rsi_state = Some("Neutral<script>".to_string());
        signal.rsi_divergence = Some("Bullish<&>".to_string());

        let message = TelegramNotifier::format_signal_message(&signal);
        assert!(message.contains("Neutral&lt;script&gt;"));
        assert!(message.contains("Bullish&lt;&amp;&gt; Divergence"));
        assert!(!message.contains("Neutral<script>"));
    }

    #[test]
    fn format_signal_message_appends_macro_flow_alignment() {
        let mut signal = sample_signal();
        signal.macro_flow_alignment = Some("COUNTER".to_string());
        signal.macro_flow_note = Some("Macro BEARISH (95%) · flow CONFIRMING".to_string());

        let message = TelegramNotifier::format_signal_message(&signal);
        assert!(message.contains("Macro/Flow:"));
        assert!(message.contains("COUNTER"));
        assert!(message.contains("Macro BEARISH (95%) · flow CONFIRMING"));

        signal.macro_flow_note = None;
        let without_note = TelegramNotifier::format_signal_message(&signal);
        assert!(without_note.contains("Macro/Flow:"));
        assert!(without_note.contains("COUNTER"));
        assert!(!without_note.contains("Macro BEARISH"));

        let absent = TelegramNotifier::format_signal_message(&sample_signal());
        assert!(!absent.contains("Macro/Flow:"));
    }

    #[test]
    fn format_signal_message_escapes_macro_flow_fields() {
        let mut signal = sample_signal();
        signal.macro_flow_alignment = Some("COUNTER<script>".to_string());
        signal.macro_flow_note = Some("a < b & c > d".to_string());

        let message = TelegramNotifier::format_signal_message(&signal);
        assert!(message.contains("COUNTER&lt;script&gt;"));
        assert!(message.contains("a &lt; b &amp; c &gt; d"));
        assert!(!message.contains("COUNTER<script>"));
    }

    #[test]
    fn format_signal_message_includes_entry_type_and_source() {
        let mut signal = sample_signal();
        signal.entry_type = EntryType::Limit;
        signal.candle_close_price = 2684.50;
        signal.live_market_price = Some(2686.00);
        signal.retest_limit_price = Some(2680.00);
        signal.is_entry_filled = false;
        signal.data_source = "BINANCE_PAXG".to_string();

        let message = TelegramNotifier::format_signal_message(&signal);

        assert!(message.contains("Entry (LIMIT):"));
        assert!(message.contains("$2684.50"));
        assert!(message.contains("Giá đóng nến gần nhất:"));
        assert!(message.contains("Vùng Limit Retest:"));
        assert!(message.contains("$2680.00"));
        assert!(message.contains("Nguồn giá:"));
        assert!(message.contains("BINANCE_PAXG"));
        assert!(message.contains("Trạng thái khớp:"));
        assert!(message.contains("PENDING"));
        assert!(message.contains("KHÔNG market sell/chase"));
        assert!(!message.contains("<script>"));
    }

    #[test]
    fn format_signal_message_market_entry_hides_pending_status() {
        let signal = sample_signal();
        let message = TelegramNotifier::format_signal_message(&signal);

        assert!(message.contains("Entry (MARKET):"));
        assert!(!message.contains("Trạng thái khớp:"));
    }

    fn sample_session_briefing() -> SessionBriefing {
        SessionBriefing {
            session: TradingSession::London,
            dedup_key: "SESSION_LONDON_2026-11-09".to_string(),
            open_local_label: "08:00 Europe/London (GMT)".to_string(),
            open_vn_label: "15:00 VN (UTC+7)".to_string(),
            lead_minutes: 5,
            manual_at: None,
            current_price: 2684.50,
            data_source: "SRC<&>".to_string(),
            data_as_of_label: "14:45 VN (07:45 UTC)".to_string(),
            session_timing_note: None,
            ema50: 2678.20,
            ema200: 2650.90,
            trend_bias: MacroBias::Bullish,
            nearest_support: Some(BriefZone {
                level_type: ZoneType::Support,
                price: 2670.00,
                min_price: 2668.00,
                max_price: 2672.00,
                touch_count: 3,
                timeframe: Timeframe::M15,
                last_touch: Some(
                    Utc.with_ymd_and_hms(2026, 11, 30, 6, 15, 0)
                        .single()
                        .unwrap(),
                ),
                testing_now: false,
            }),
            nearest_resistance: Some(BriefZone {
                level_type: ZoneType::Resistance,
                price: 2695.00,
                min_price: 2693.00,
                max_price: 2697.00,
                touch_count: 2,
                timeframe: Timeframe::M15,
                last_touch: Some(
                    Utc.with_ymd_and_hms(2026, 11, 29, 22, 45, 0)
                        .single()
                        .unwrap(),
                ),
                testing_now: false,
            }),
            upcoming_events: vec![EconomicEvent {
                id: "EVT-CPI".to_string(),
                title: "US <CPI> & <script>".to_string(),
                currency: "USD".to_string(),
                impact: ImpactLevel::High,
                scheduled_time: Utc::now() + Duration::hours(2),
                forecast: Some("0.3%".to_string()),
                previous: Some("0.2%".to_string()),
                actual: None,
            }],
            signals_today: 1,
        }
    }

    #[test]
    fn manual_session_title_uses_actual_vietnam_time() {
        let mut briefing = sample_session_briefing();
        briefing.session = TradingSession::NewYork;
        briefing.manual_at = Some("2026-12-17T16:05:00Z".parse().unwrap());
        let text = TelegramNotifier::format_session_alert(&briefing);
        assert!(text.contains("MANUAL BRIEFING"));
        assert!(text.contains("17/12/2026 23:05 VN"));
        assert!(!text.contains("TRƯỚC NYSE"));
    }

    #[test]
    fn format_session_alert_escapes_dynamic_fields() {
        let briefing = sample_session_briefing();
        let message = TelegramNotifier::format_session_alert(&briefing);

        assert!(message.contains("PRE-SESSION BRIEFING] 5 PHÚT TRƯỚC PHIÊN ÂU (LONDON)"));
        assert!(message.contains("08:00 Europe/London (GMT)"));
        assert!(message.contains("15:00 VN (UTC+7)"));
        assert!(message.contains("Nến M15 đến:</b> <code>14:45 VN (07:45 UTC)</code>"));
        assert!(message.contains("$2668.00–$2672.00 (3 lần chạm · M15 · lần cuối 30/11 13:15)"));
        assert!(message.contains("$2693.00–$2697.00 (2 lần chạm · M15 · lần cuối 30/11 05:45)"));
        assert!(message.contains("$2684.50"));
        assert!(message.contains("SRC&lt;&amp;&gt;"));
        assert!(message.contains("US &lt;CPI&gt; &amp; &lt;script&gt;"));
        assert!(message.contains("KHÔNG phải lệnh vào trực tiếp"));
        assert!(message.contains("Lệnh thật đã fill hôm nay:</b> <code>1</code>"));
        assert!(!message.contains("<script>"));

        // Sau khi bỏ các thẻ HTML định dạng hợp lệ, không còn '<' thô nào.
        let stripped = message
            .replace("<b>", "")
            .replace("</b>", "")
            .replace("<i>", "")
            .replace("</i>", "")
            .replace("<code>", "")
            .replace("</code>", "");
        assert!(!stripped.contains('<'));
    }

    #[test]
    fn format_session_alert_shows_empty_news_message() {
        let mut briefing = sample_session_briefing();
        briefing.upcoming_events.clear();

        let message = TelegramNotifier::format_session_alert(&briefing);
        assert!(message.contains("Không có tin đỏ trong 12h tới"));
    }

    #[test]
    fn format_morning_session_alert_uses_morning_title() {
        let mut briefing = sample_session_briefing();
        briefing.session = TradingSession::Morning;
        briefing.dedup_key = "SESSION_MORNING_2026-11-09".to_string();
        briefing.open_local_label = "08:00 Asia/Ho_Chi_Minh (+07)".to_string();
        briefing.open_vn_label = "08:00 VN (UTC+7)".to_string();

        let message = TelegramNotifier::format_session_alert(&briefing);
        assert!(message.contains("[MORNING BRIEFING] PHIÊN SÁNG (ASIA)"));
        assert!(!message.contains("PRE-SESSION BRIEFING"));
        assert!(message.contains("08:00 Asia/Ho_Chi_Minh"));
    }

    #[test]
    fn format_new_york_session_alert_shows_fx_data_and_nyse() {
        let mut briefing = sample_session_briefing();
        briefing.session = TradingSession::NewYork;
        briefing.dedup_key = "SESSION_NEW_YORK_2026-11-09".to_string();
        briefing.open_local_label = "09:30 America/New_York (EST)".to_string();
        briefing.open_vn_label = "21:30 VN (UTC+7)".to_string();
        briefing.session_timing_note =
            Some("FX NY mở 20:00 · Tin Mỹ 20:30 · NYSE 21:30".to_string());

        let message = TelegramNotifier::format_session_alert(&briefing);
        assert!(message.contains("PRE-SESSION BRIEFING] 5 PHÚT TRƯỚC NYSE"));
        assert!(message
            .contains("Mốc phiên Mỹ:</b> <code>FX NY mở 20:00 · Tin Mỹ 20:30 · NYSE 21:30</code>"));
    }

    fn sample_divergence_alert() -> DivergenceAlert {
        DivergenceAlert {
            id: "DIV-H4-Bearish-1".to_string(),
            symbol: "XAU/USD".to_string(),
            timeframe: "H4".to_string(),
            direction: "Bearish".to_string(),
            kind: "Regular".to_string(),
            variant: "Bearish".to_string(),
            price: 2412.34,
            rsi: 68.2,
            candle_timestamp: 1_700_000_000_000,
            detected_at: Utc::now(),
            note: "Giá tạo đỉnh cao hơn nhưng RSI tạo đỉnh thấp hơn — cảnh báo đảo chiều giảm."
                .to_string(),
            meaning: "Giá tạo đỉnh cao hơn nhưng RSI tạo đỉnh thấp hơn — cảnh báo đảo chiều giảm."
                .to_string(),
            mtf_context: "Vai trò: H4 định hướng · Bias: D1 BEARISH · H4 BEARISH · H1 BEARISH\nDivergence cùng lúc: M15 Bearish (cùng hướng)"
                .to_string(),
            action_bias: "Canh SELL thuận H4; chờ M15 CHoCH.".to_string(),
            confirmation: "Chờ M15 CHoCH + FVG/EMA retest.".to_string(),
            price_first: Some(2410.0),
            price_second: Some(2412.34),
            rsi_first: Some(72.0),
            rsi_second: Some(68.2),
            leg: "high".to_string(),
        }
    }

    #[test]
    fn format_divergence_message_is_advisory_and_has_no_entry_levels() {
        let message = TelegramNotifier::format_divergence_message(&sample_divergence_alert());

        assert!(message.contains("PHÂN KỲ GIẢM"));
        assert!(message.contains("· H4"));
        assert!(message.contains("XAU/USD · Giá 2412.34"));
        assert!(message.contains("RSI(14): 68.2"));
        assert!(message.contains("Giá (đỉnh): 2410.00 → 2412.34"));
        assert!(message.contains("RSI: 72.0 → 68.2"));
        assert!(message.contains("Giá tạo đỉnh cao hơn nhưng RSI tạo đỉnh thấp hơn"));
        assert!(message.contains("Vai trò: H4 định hướng"));
        assert!(message.contains("Ưu tiên: Canh SELL thuận H4"));
        assert!(message.contains("không phải điểm entry"));
        assert!(!message.contains("Entry ("));
        assert!(!message.contains("Stop Loss"));
        assert!(!message.contains("Take Profit"));
    }

    #[test]
    fn format_divergence_message_marks_hidden_continuation() {
        let mut alert = sample_divergence_alert();
        alert.kind = "Hidden".to_string();
        alert.variant = "HiddenBearish".to_string();
        alert.meaning =
            "Giá tạo đỉnh thấp hơn nhưng RSI tạo đỉnh cao hơn — cảnh báo tiếp diễn giảm."
                .to_string();
        alert.action_bias = "Canh SELL thuận trend giảm; hidden bearish tiếp diễn.".to_string();

        let message = TelegramNotifier::format_divergence_message(&alert);

        assert!(message.contains("PHÂN KỲ ẨN GIẢM"));
        assert!(message.contains("tiếp diễn giảm"));
        assert!(message.contains("Canh SELL thuận trend giảm"));
    }

    #[test]
    fn format_divergence_message_escapes_dynamic_fields() {
        let mut alert = sample_divergence_alert();
        alert.symbol = "XAU<USD>&".to_string();
        alert.timeframe = "H4<script>".to_string();
        alert.meaning = "a < b & c > d".to_string();
        alert.mtf_context = "H4 <bearish> & D1 > neutral".to_string();
        alert.action_bias = "Canh <SELL> & chờ".to_string();
        alert.confirmation = "a < b & c > d".to_string();

        let message = TelegramNotifier::format_divergence_message(&alert);

        assert!(message.contains("H4&lt;script&gt;"));
        assert!(message.contains("XAU&lt;USD&gt;&amp;"));
        assert!(message.contains("a &lt; b &amp; c &gt; d"));
        assert!(message.contains("H4 &lt;bearish&gt; &amp; D1 &gt; neutral"));
        assert!(message.contains("Canh &lt;SELL&gt; &amp; chờ"));
        assert!(!message.contains("<script>"));
        assert!(!message.contains("XAU<USD>"));
    }

    #[test]
    fn format_action_trigger_message_includes_levels_and_disclaimer() {
        let mut scenario = base_scenario("bullish_breakout", "Bullish breakout", "BULLISH");
        scenario.trigger_price = Some(2701.0);
        scenario.trigger_direction = "ABOVE".to_string();
        scenario.entry = Some(2701.0);
        scenario.stop_loss = Some(2691.0);
        scenario.take_profit_1 = Some(2721.0);
        scenario.take_profit_2 = Some(2731.0);
        scenario.risk_reward = Some(2.0);
        scenario.macro_alignment = "ALIGNED".to_string();

        let message = TelegramNotifier::format_action_trigger_message(&scenario, 2705.25);

        assert!(message.contains("SCENARIO TRIGGER — DISCRETIONARY"));
        assert!(message.contains("Bullish breakout"));
        assert!(message.contains("M15 close 2705.25 ABOVE 2701.00"));
        assert!(message.contains("Entry 2701.00"));
        assert!(message.contains("SL 2691.00"));
        assert!(message.contains("TP1 2721.00"));
        assert!(message.contains("TP2 2731.00"));
        assert!(message.contains("R:R 1:2.00"));
        assert!(message.contains("Macro/Flow: ALIGNED"));
        assert!(message.contains("Volume: tick/proxy tùy nguồn"));
        assert!(message.contains("KHÔNG phải sniper signal đã xác nhận"));
    }

    #[test]
    fn format_action_trigger_message_escapes_dynamic_fields() {
        let mut scenario = base_scenario("test", "Break <script> & test", "BULLISH");
        scenario.trigger_price = Some(2701.0);
        scenario.trigger_direction = "ABOVE<&>".to_string();
        scenario.macro_alignment = "ALIGNED<script>".to_string();

        let message = TelegramNotifier::format_action_trigger_message(&scenario, 2705.25);

        assert!(message.contains("Break &lt;script&gt; &amp; test"));
        assert!(message.contains("ABOVE&lt;&amp;&gt;"));
        assert!(message.contains("ALIGNED&lt;script&gt;"));
        assert!(!message.contains("<script>"));
    }

    #[test]
    fn format_action_trigger_message_handles_missing_levels() {
        let scenario = base_scenario("test", "No level", "BULLISH");
        let message = TelegramNotifier::format_action_trigger_message(&scenario, 2705.25);

        assert!(message.contains("NONE —"));
        assert!(message.contains("Entry — · SL — · TP1 — · TP2 — · R:R 1:—"));
        assert!(message.contains("KHÔNG phải sniper signal"));
    }

    #[test]
    fn triggered_setup_message_shows_levels_flags_and_no_lot() {
        let scenario = base_scenario("bullish_breakout", "Bullish breakout", "BULLISH");
        let flags = vec!["COUNTER_TREND".to_string(), "OUT_SESSION".to_string()];

        let message = TelegramNotifier::format_triggered_message(
            &scenario,
            2705.25,
            false,
            &flags,
            2699.0,
            2703.0,
            2698.0,
            2702.0,
            "M15 close giữ trên 2701.00 sau retest",
            "RSI M15 55.0 · daily +0.50%",
        );

        assert!(message.contains("CONFIRMED SIGNAL — SETUP TRIGGERED"));
        assert!(message.contains("Entry <code>"));
        assert!(message.contains("SL 20 giá"));
        assert!(message.contains("TP1 20 giá"));
        assert!(message.contains("TP2 40–50 giá"));
        assert!(message.contains("Retest zone"));
        assert!(message.contains("COUNTER_TREND"));
        assert!(message.contains("OUT_SESSION"));
        assert!(message.contains("View-only"));
        assert!(!message.contains("Lot "));
    }

    #[test]
    fn triggered_message_marks_invalid_structure_as_zone_reference() {
        let mut scenario = base_scenario("bullish_breakout", "Bullish breakout", "BULLISH");
        scenario.valid = false;
        let flags = vec!["STRUCTURE_INVALID".to_string()];

        let message = TelegramNotifier::format_triggered_message(
            &scenario,
            2705.25,
            true,
            &flags,
            2699.0,
            2703.0,
            2698.0,
            2702.0,
            "M15 close giữ trên 2701.00 sau retest",
            "RSI M15 55.0 · daily +0.50%",
        );

        assert!(message.contains("STRUCTURE_INVALID"));
        assert!(message.contains("Structure INVALID"));
        assert!(message.contains("zone reference only"));
    }

    #[test]
    fn pre_alert_message_has_no_entry_sl_or_tp() {
        let scenario = base_scenario("bullish_breakout", "Bullish breakout", "BULLISH");
        let message = TelegramNotifier::format_pre_alert_message(
            &scenario,
            2698.0,
            3.0,
            10.0,
            Some(0.25),
            true,
            &[],
            2695.0,
            2705.0,
            "M15 close giữ trên 2701.00 sau retest",
            "RSI M15 55.0 · daily +0.50%",
        );

        assert!(message.contains("PRE_ALERT — SETUP WATCHING"));
        assert!(message.contains("Cách trigger"));
        assert!(message.contains("CHƯA phải entry"));
        assert!(!message.contains("Entry <code>"));
        assert!(!message.contains("SL 20 giá"));
        assert!(!message.contains("TP1"));
        assert!(!message.contains("TP2"));
        assert!(!message.contains("Lot "));
    }

    #[test]
    fn invalidated_message_cancels_without_new_entry() {
        let scenario = base_scenario("bullish_breakout", "Bullish breakout", "BULLISH");
        let message = TelegramNotifier::format_invalidated_message(
            &scenario,
            2697.0,
            true,
            &["HIGH_RISK".to_string()],
            "M15 close 2697.00 vi phạm invalidation 2698.00",
        );

        assert!(message.contains("INVALIDATED — SETUP CANCELLED"));
        assert!(message.contains("vi phạm invalidation"));
        assert!(message.contains("không còn entry/SL/TP active"));
        assert!(message.contains("HIGH_RISK"));
    }

    #[tokio::test]
    async fn setup_alert_fanout_without_token_is_a_simulator_success() {
        let notifier = TelegramNotifier::new(String::new(), String::new());
        let sent = notifier
            .send_setup_alert_text("<b>test</b>", &["-100123".to_string()])
            .await
            .expect("simulator");
        assert!(sent.is_empty());
    }

    #[test]
    fn format_market_view_contains_plan_and_no_lot() {
        let outlook = MarketOutlook {
            bot_state: BotState::MarketView,
            generated_at: "2026-11-17T03:00:00Z".to_string(),
            valid_until: "2026-11-17T04:00:00Z".to_string(),
            data_as_of: None,
            daily_view_sent_at: None,
            plan_stale: false,
            plan_carried_from: None,
            plan_origin_generated_at: None,
            plan_preview: false,
            signal_stale: false,
            signal_carried_from: None,
            signal_origin_generated_at: None,
            plan_status: "ACTIVE".to_string(),
            structure: "TECHNICAL_PULLBACK".to_string(),
            market_view: "H4/H1 bearish, M15 hồi lên kháng cự.".to_string(),
            primary: Some(OutlookScenario {
                role: "PRIMARY".to_string(),
                scenario_id: "bearish_rejection".to_string(),
                action: "WATCH_SELL".to_string(),
                valid: true,
                zone_low: 3872.0,
                zone_high: 3876.0,
                trigger: "M15 close dưới 3872".to_string(),
                stop_loss: Some(3884.0),
                take_profit_1: Some(3848.0),
                take_profit_2: Some(3835.0),
                confidence: 72,
                invalidation: "H1 close trên 3884".to_string(),
                h1_confirmation: None,
            }),
            alternative: Some(OutlookScenario {
                role: "ALTERNATE".to_string(),
                scenario_id: "bullish_bounce".to_string(),
                action: "WATCH_BUY".to_string(),
                valid: true,
                zone_low: 3860.0,
                zone_high: 3864.0,
                trigger: "M15 close trên 3864".to_string(),
                stop_loss: Some(3852.0),
                take_profit_1: Some(3880.0),
                take_profit_2: Some(3892.0),
                confidence: 65,
                invalidation: "H1 close dưới 3852".to_string(),
                h1_confirmation: None,
            }),
            risk_notes: vec!["Tin đỏ USD 21:30.".to_string()],
            no_trade_reason: None,
            session: "IN".to_string(),
            spread_proxy_atr: Some(0.2),
            d1_bias: "BEARISH".to_string(),
            h4_bias: "BEARISH".to_string(),
            h1_bias: "BEARISH".to_string(),
            price: Some(3864.0),
            h4_atr: Some(12.0),
            strategist: None,
            score: Some(MarketScore {
                structure: 40,
                trigger: 28,
                macro_score: 10,
                total: 78,
                notes: vec![],
            }),
        };
        let message = TelegramNotifier::format_market_view_message(&outlook);
        assert!(message.contains("MARKET VIEW"));
        assert!(message.contains("PRIMARY"));
        assert!(message.contains("ALTERNATIVE"));
        assert!(message.contains("3872.00"));
        assert!(message.contains("REFERENCE ONLY — backtest 2022–2026 âm"));
        assert!(message.contains("DISCRETIONARY; KHÔNG PHẢI SNIPER SIGNAL"));
        assert!(message.contains("Score 60/30/10: 78/100"));
        assert!(!message.contains("Lot "));
    }

    #[test]
    fn format_daily_view_no_plan_has_no_levels() {
        let message = TelegramNotifier::format_daily_view_no_plan(
            "07:15",
            "PRIMARY confidence 55% < 60%.",
            "07:15 VN",
            None,
        );
        assert!(message.contains("DAILY VIEW — 07:15 VN"));
        assert!(message.contains("Nến M15 đến:</b> <code>07:15 VN</code>"));
        assert!(message.contains("NO QUALIFIED PLAN"));
        assert!(message.contains("55%"));
        assert!(message.contains("60%"));
        assert!(!message.contains("Entry "));
        assert!(!message.contains("SL "));
        assert!(!message.contains("TP1"));
    }

    #[test]
    fn format_daily_view_message_adds_slot_and_ai_warning() {
        let outlook = MarketOutlook {
            bot_state: BotState::NoTrade,
            generated_at: "2026-11-18T06:00:00Z".to_string(),
            valid_until: "2026-11-18T07:00:00Z".to_string(),
            data_as_of: None,
            daily_view_sent_at: None,
            plan_stale: false,
            plan_carried_from: None,
            plan_origin_generated_at: None,
            plan_preview: false,
            signal_stale: false,
            signal_carried_from: None,
            signal_origin_generated_at: None,
            plan_status: "ACTIVE".to_string(),
            structure: "UNKNOWN".to_string(),
            market_view: "test".to_string(),
            primary: None,
            alternative: None,
            risk_notes: vec![],
            no_trade_reason: Some("test".to_string()),
            session: "OUT".to_string(),
            spread_proxy_atr: None,
            d1_bias: "NEUTRAL".to_string(),
            h4_bias: "NEUTRAL".to_string(),
            h1_bias: "NEUTRAL".to_string(),
            price: Some(3800.0),
            h4_atr: None,
            strategist: None,
            score: None,
        };
        let message = TelegramNotifier::format_daily_view_message(
            &outlook,
            "14:15",
            "14:15 VN",
            Some("Plan carry từ 2026-12-01:0700 — levels gốc; M15 close chỉ xác nhận."),
        );
        assert!(message.contains("DAILY VIEW — 14:15 VN"));
        assert!(message.contains("Nến M15 đến:</b> <code>14:15 VN</code>"));
        assert!(message.contains("Carry:</b> Plan carry từ 2026-12-01:0700"));
        assert!(message.contains("MARKET VIEW"));
        assert!(message.contains("AI Strategist"));
    }

    #[test]
    fn format_setup_watching_message_has_no_entry_levels_or_lot() {
        let mut scenario = base_scenario("test", "Bearish breakdown", "BEARISH");
        scenario.trigger = "Đóng M15 dưới 3851.15 (phá hỗ trợ 3853.27)".to_string();
        scenario.trigger_price = Some(3851.15);

        let message = TelegramNotifier::format_setup_watching_message(&scenario, 3855.20, 4.05);

        assert!(message.contains("SETUP WATCHING"));
        assert!(message.contains("3853.27"));
        assert!(message.contains("CHƯA phải entry"));
        assert!(message.contains("chỉ báo 1 lần"));
        assert!(!message.contains("Entry "));
        assert!(!message.contains("SL "));
        assert!(!message.contains("TP1"));
        assert!(!message.contains("TP2"));
        assert!(!message.contains("Lot "));
    }

    fn base_scenario(id: &str, name: &str, bias: &str) -> Scenario {
        Scenario {
            id: id.to_string(),
            name: name.to_string(),
            bias: bias.to_string(),
            trigger: "Đóng M15 xác nhận.".to_string(),
            condition: "Điều kiện tham khảo.".to_string(),
            entry: None,
            stop_loss: None,
            take_profit_1: None,
            take_profit_2: None,
            risk_reward: None,
            trigger_price: None,
            trigger_direction: "NONE".to_string(),
            trigger_timeframe: "M15".to_string(),
            invalidation: "Đóng M15 ngược hướng.".to_string(),
            confidence: 70,
            macro_alignment: "ALIGNED".to_string(),
            valid: false,
            role: "WATCHLIST".to_string(),
            priority: 70,
            notes: vec!["Chưa đủ điều kiện.".to_string()],
        }
    }

    fn sample_live_view() -> serde_json::Value {
        json!({
            "status": "no_setup",
            "last_close": 3980.5,
            "source": "TWELVEDATA",
            "volumeSource": "BINANCE_PAXG_PROXY",
            "macroFlow": {
                "bias": "BEARISH",
                "confidence": 95,
                "flowQuality": "CONFIRMING",
                "alignment": "UNKNOWN"
            }
        })
    }

    fn sample_scenario_response() -> ScenarioResponse {
        let mut breakdown = base_scenario("bearish_breakdown", "Bearish breakdown", "BEARISH");
        breakdown.trigger = "Đóng M15 dưới 3960.00 (phá hỗ trợ 3962.00)".to_string();
        breakdown.entry = Some(3960.0);
        breakdown.stop_loss = Some(3968.0);
        breakdown.take_profit_1 = Some(3944.0);
        breakdown.take_profit_2 = Some(3936.0);
        breakdown.risk_reward = Some(2.0);
        breakdown.confidence = 95;
        breakdown.macro_alignment = "ALIGNED".to_string();
        breakdown.valid = true;
        breakdown.role = "PRIMARY".to_string();
        breakdown.priority = 265;
        breakdown.notes = vec!["Kịch bản breakdown cần nến M15 đóng cửa xác nhận.".to_string()];

        let mut breakout = base_scenario("bullish_breakout", "Bullish breakout", "BULLISH");
        breakout.trigger = "Đóng M15 trên 3997.00 (phá kháng cự 3995.00)".to_string();
        breakout.entry = Some(3997.0);
        breakout.stop_loss = Some(3990.0);
        breakout.take_profit_1 = Some(4005.0);
        breakout.take_profit_2 = Some(4010.0);
        breakout.risk_reward = Some(1.142857);
        breakout.confidence = 50;
        breakout.macro_alignment = "COUNTER".to_string();
        breakout.valid = false;
        breakout.role = "ALTERNATE".to_string();
        breakout.priority = 120;
        breakout.notes = vec!["Kịch bản breakout cần nến M15 đóng cửa xác nhận.".to_string()];

        let mut bounce = base_scenario("bullish_bounce", "Bullish bounce", "BULLISH");
        bounce.confidence = 45;
        bounce.macro_alignment = "MIXED".to_string();
        bounce.role = "WATCHLIST".to_string();
        bounce.priority = 45;
        bounce.notes = vec!["Không có vùng hỗ trợ gần.".to_string()];

        let mut rejection = base_scenario("bearish_rejection", "Bearish rejection", "BEARISH");
        rejection.confidence = 40;
        rejection.macro_alignment = "MIXED".to_string();
        rejection.role = "WATCHLIST".to_string();
        rejection.priority = 40;
        rejection.notes = vec!["Không có vùng kháng cự gần.".to_string()];

        ScenarioResponse {
            status: "ok".to_string(),
            generated_at: "2026-11-12T00:00:00Z".to_string(),
            price: Some(3980.5),
            source: "TWELVEDATA".to_string(),
            volume_source: "BINANCE_PAXG_PROXY".to_string(),
            market: Some(ScenarioMarket {
                h4_bias: "BEARISH".to_string(),
                h1_bias: "NEUTRAL".to_string(),
                d1_bias: "BEARISH".to_string(),
                h4_atr: 22.5,
                nearest_support: Some(3970.0),
                nearest_resistance: Some(3995.0),
                rsi_m15: Some(48.2),
                rsi_state: "Neutral".to_string(),
                macro_bias: "BEARISH".to_string(),
                macro_confidence: 95,
                daily_change_pct: None,
                rsi_h1: None,
                rsi_h4: None,
                rsi_d1: None,
            }),
            scenarios: vec![breakdown, breakout, bounce, rejection],
            warnings: Vec::new(),
        }
    }

    #[test]
    fn format_scenario_summary_includes_primary_alternate_and_watchlist() {
        let message = TelegramNotifier::format_scenario_summary(
            &sample_live_view(),
            &sample_scenario_response(),
        );

        for expected in [
            "SCANNER STARTED",
            "· XAU/USD",
            "Giá: 3980.50 · Nguồn: TWELVEDATA",
            "Macro/Flow: BEARISH · 95% · CONFIRMING",
            "D1 BEARISH · H4 BEARISH · H1 NEUTRAL · ATR H4 22.5",
            "🎯 PRIMARY — Bearish breakdown [ALIGNED] [VALID] · confluence 95",
            "Trigger: Đóng M15 dưới 3960.00 (phá hỗ trợ 3962.00)",
            "Entry 3960.00 · SL 20 giá → 3980.00 · TP1 20 giá → 3940.00 · TP2 40–50 giá → 3920.00 (40.0 giá) · R:R TP2 1:2.00",
            "Invalidation: Đóng M15 ngược hướng.",
            "🔁 ALTERNATE — Bullish breakout [COUNTER] [NOT VALID] · confluence 50",
            "Trigger: Đóng M15 trên 3997.00 (phá kháng cự 3995.00) · Entry 3997.00 · SL 20 giá → 3977.00 · TP1 20 giá → 4017.00 · R:R TP2 1:2.00",
            "👀 Watchlist: Bullish bounce (reference) · Bearish rejection (not valid)",
            "Bot sẽ gửi tín hiệu thật khi đủ điều kiện.",
            "không phải entry đã xác nhận.",
        ] {
            assert!(
                message.contains(expected),
                "missing message text: {expected}"
            );
        }
    }

    fn sample_ai_decision() -> AiDecision {
        AiDecision {
            action: "SELL".to_string(),
            confidence_score: 0.78,
            selected_scenario: Some("PRIMARY".to_string()),
            reason: "H4/H1 supply confluence + RSI overbought".to_string(),
            execution_rule: Some("Wait for M15 close below 3960".to_string()),
            macro_flow_alignment: Some("ALIGNED".to_string()),
            macro_flow_note: Some("Real yield và DXY cùng hỗ trợ SELL.".to_string()),
            provider: "opencode_go".to_string(),
            model: "gemini-4-argon".to_string(),
        }
    }

    #[test]
    fn format_ai_market_brief_includes_decision_and_scenario_body() {
        let message = TelegramNotifier::format_ai_market_brief(
            &sample_ai_decision(),
            &sample_scenario_response(),
            &sample_live_view(),
        );

        for expected in [
            "🧠 <b>AI MARKET BRIEF</b> — XAU/USD",
            "Action: <b>SELL</b> · confidence 78%",
            "Selected: PRIMARY",
            "Reason: H4/H1 supply confluence + RSI overbought",
            "Macro/Flow: ALIGNED — Real yield và DXY cùng hỗ trợ SELL.",
            "Giá: 3980.50 · Nguồn: TWELVEDATA",
            "🎯 PRIMARY — Bearish breakdown [ALIGNED] [VALID] · confluence 95",
            "🔁 ALTERNATE — Bullish breakout [COUNTER] [NOT VALID] · confluence 50",
            "👀 Watchlist: Bullish bounce (reference) · Bearish rejection (not valid)",
            "Đây là nhận định AI, không phải lệnh tự động.",
        ] {
            assert!(
                message.contains(expected),
                "missing message text: {expected}"
            );
        }
    }

    #[test]
    fn standby_zero_confidence_is_displayed_as_dash() {
        let mut decision = sample_ai_decision();
        decision.action = "STANDBY".to_string();
        decision.confidence_score = 0.0;
        decision.selected_scenario = None;
        let message = TelegramNotifier::format_ai_market_brief(
            &decision,
            &sample_scenario_response(),
            &sample_live_view(),
        );
        assert!(message.contains("Action: <b>STANDBY</b> · confidence —"));
        assert!(!message.contains("confidence 0%"));
    }

    #[test]
    fn format_ai_market_brief_escapes_dynamic_text_and_handles_none() {
        let mut decision = sample_ai_decision();
        decision.action = "STANDBY<script>".to_string();
        decision.selected_scenario = None;
        decision.reason = "risk <high> & red news".to_string();
        decision.macro_flow_alignment = None;
        decision.macro_flow_note = Some("note <unsafe>".to_string());

        let message = TelegramNotifier::format_ai_market_brief(
            &decision,
            &sample_scenario_response(),
            &sample_live_view(),
        );

        assert!(message.contains("Action: <b>STANDBY&lt;script&gt;</b> · confidence 78%"));
        assert!(message.contains("Selected: NONE"));
        assert!(message.contains("Reason: risk &lt;high&gt; &amp; red news"));
        assert!(message.contains("Macro/Flow: UNKNOWN — note &lt;unsafe&gt;"));
        assert!(!message.contains("<script>"));
        assert!(!message.contains("<unsafe>"));
    }

    fn sample_entry_check_result() -> EntryCheckResult {
        EntryCheckResult {
            decision: sample_ai_decision(),
            live_view: sample_live_view(),
            scenarios: sample_scenario_response(),
            entry_plan: Some(EntryPlan {
                side: "SELL".to_string(),
                source: "PRIMARY".to_string(),
                entry: 3960.0,
                stop_loss: 3968.0,
                take_profit_1: 3944.0,
                take_profit_2: 3936.0,
                risk_reward: 2.0,
                valid: true,
                readiness: Some(90),
                early_entry: true,
                advisory: false,
                note: "Kế hoạch tham khảo từ kịch bản PRIMARY.".to_string(),
            }),
            generated_at: "2026-11-12T00:00:00Z".to_string(),
            market_strategist: None,
            panorama: None,
            conflicts: Vec::new(),
        }
    }

    #[test]
    fn format_entry_check_includes_decision_plan_and_disclaimer() {
        let message = TelegramNotifier::format_entry_check(&sample_entry_check_result());

        for expected in [
            "🧠 <b>AI ENTRY CHECK</b> — XAU/USD",
            "Action: <b>SELL</b> · confidence 78%",
            "Selected scenario: PRIMARY",
            "Reason: H4/H1 supply confluence + RSI overbought",
            "Plan: PRIMARY (reference) · SELL · ZONE OK · readiness 90% · EARLY (trigger chưa xác nhận)",
            "🎯 Entry 3960.00 · SL 20 giá → 3980.00 · TP1 20 giá → 3940.00 (50%, BE+1) · TP2 40–50 giá → 3920.00 (40.0 giá) · R:R TP2 1:2.00",
            "⚠️ Reference only: không lot/risk/account %.",
            "Macro/Flow: ALIGNED · bias BEARISH · 95% — Real yield và DXY cùng hỗ trợ SELL.",
            "Volume: PAXG proxy · BINANCE_PAXG_PROXY",
            "Đây là check thủ công, KHÔNG phải trade signal tự động.",
        ] {
            assert!(
                message.contains(expected),
                "missing message text: {expected}"
            );
        }
    }

    #[test]
    fn format_entry_check_renders_conflict_block() {
        let mut result = sample_entry_check_result();
        result.conflicts = vec![
            "CONFLICT: PRIMARY deterministic bullish_breakout vs AI Strategist bearish_breakdown."
                .to_string(),
            "SL reference sát support <3636.43>.".to_string(),
        ];

        let message = TelegramNotifier::format_entry_check(&result);

        assert!(message.contains("⚠️ <b>CONFLICTS / ADVISORIES</b>"));
        assert!(message.contains("CONFLICT: PRIMARY deterministic bullish_breakout"));
        assert!(message.contains("SL reference sát support &lt;3636.43&gt;."));
        assert!(!message.contains("<3636.43>"));
    }

    #[test]
    fn format_retest_shadow_message_is_research_only() {
        let scenario = base_scenario("bearish_breakdown", "Bearish breakdown", "BEARISH");
        let levels = RetestLevels {
            entry: 3800.0,
            stop_loss: 3806.0,
            take_profit_1: 3788.0,
            take_profit_2: 3782.0,
            risk_reward: 2.0,
        };
        let message = TelegramNotifier::format_retest_shadow_message(&scenario, &levels, 3799.5);
        assert!(message.contains("RESEARCH — RETEST SHADOW"));
        assert!(message.contains("Retest level <code>3800.00</code>"));
        assert!(message.contains("SL 3806.00"));
        assert!(message.contains("TP1 3788.00"));
        assert!(message.contains("TP2 3782.00"));
        assert!(message.contains("Không phải signal, không auto-trade"));
        assert!(!message.contains("GOLD SIGNAL"));
    }

    #[test]
    fn format_session_shadow_message_is_research_only_and_escapes() {
        let mut scenario = base_scenario("bearish_breakdown", "Bearish <breakdown>", "BEARISH");
        scenario.trigger_direction = "BELOW".to_string();
        let signal = sample_signal();
        let message =
            TelegramNotifier::format_session_shadow_message(&scenario, &signal, 2684.0, "IN");
        assert!(message.contains("RESEARCH — SESSION SHADOW"));
        assert!(message.contains("Bearish &lt;breakdown&gt;"));
        assert!(!message.contains("<breakdown>"));
        assert!(
            message.contains("Entry <code>2684.50</code> · SL 2674.00 · TP1 2705.50 · TP2 2716.00")
        );
        assert!(message.contains("IN"));
        assert!(message.contains("Không phải GOLD SIGNAL"));
        assert!(!message.contains("<b>GOLD SIGNAL"));
    }

    #[test]
    fn format_entry_check_includes_panorama_when_present() {
        let mut result = sample_entry_check_result();
        result.panorama = Some(MarketPanorama {
            price: Some(3800.0),
            session: "IN".to_string(),
            source: "EXNESS".to_string(),
            volume_source: "EXNESS_TICK".to_string(),
            volatility: crate::market_panorama::VolatilityBlock {
                h4_atr: Some(30.0),
                atr_pct: Some(0.79),
                regime: "NORMAL".to_string(),
                ..Default::default()
            },
            structure: crate::market_panorama::StructureBlock {
                d1_bias: "BEARISH".to_string(),
                h4_bias: "BEARISH".to_string(),
                h1_bias: "BEARISH".to_string(),
                ..Default::default()
            },
            zones: crate::market_panorama::ZonesBlock {
                supports: vec![crate::market_panorama::ZoneView {
                    price: 3810.0,
                    min_price: 3810.0,
                    max_price: 3810.0,
                    touch_count: 2,
                    strength: 1.0,
                    distance_usd: 10.0,
                    distance_atr: Some(0.5),
                }],
                resistances: vec![crate::market_panorama::ZoneView {
                    price: 3790.0,
                    min_price: 3790.0,
                    max_price: 3790.0,
                    touch_count: 2,
                    strength: 1.0,
                    distance_usd: 10.0,
                    distance_atr: Some(0.5),
                }],
                ..Default::default()
            },
            scenarios: vec![PanoramaScenario {
                role: "PRIMARY".to_string(),
                scenario_id: "bearish_breakdown".to_string(),
                name: "Bearish breakdown".to_string(),
                bias: "BEARISH".to_string(),
                action: "WATCH_SELL".to_string(),
                valid: true,
                enabled: true,
                zone_low: 3773.85,
                zone_high: 3780.43,
                trigger_price: Some(3777.14),
                trigger_direction: "BELOW".to_string(),
                trigger_timeframe: "M15".to_string(),
                trigger_type: "BREAKDOWN".to_string(),
                retest_low: Some(3770.0),
                retest_high: Some(3780.0),
                confirmation: "M15 close giữ dưới 3777.14 sau retest".to_string(),
                entry: Some(3777.14),
                stop_loss: Some(3818.25),
                take_profit_1: Some(3694.91),
                take_profit_2: Some(3653.81),
                risk_reward: Some(2.0),
                confidence: 60,
                macro_alignment: "ALIGNED".to_string(),
                invalidation: "close above 3785.36".to_string(),
                h1_confirmation: None,
            }],
            ..Default::default()
        });

        let message = TelegramNotifier::format_entry_check(&result);

        for expected in [
            "START-ENTRY — MARKET PANORAMA",
            "MARKET PANORAMA",
            "Biến động",
            "PRIMARY — <b>Bearish breakdown</b>",
            "WAITING",
            "R 3810.00–3810.00",
            "S 3790.00–3790.00",
            "Trigger M15 close &lt; 3777.14",
            "Đây là view tham khảo, KHÔNG phải sniper signal",
        ] {
            assert!(message.contains(expected), "missing: {expected}");
        }
        assert!(!message.contains("AI ENTRY CHECK"));
    }

    #[test]
    fn format_entry_check_escapes_dynamic_text() {
        let mut result = sample_entry_check_result();
        result.decision.reason = "risk <high> & <script>".to_string();
        result.decision.selected_scenario = None;
        result.live_view["signal"]["symbol"] = serde_json::json!("XAU<USD>&");
        if let Some(plan) = result.entry_plan.as_mut() {
            plan.note = "note <unsafe> & more".to_string();
            plan.source = "PRIMARY<script>".to_string();
        }

        let message = TelegramNotifier::format_entry_check(&result);

        assert!(message.contains("XAU&lt;USD&gt;&amp;"));
        assert!(message.contains("Selected scenario: NONE"));
        assert!(message.contains("Reason: risk &lt;high&gt; &amp; &lt;script&gt;"));
        assert!(message.contains("Plan: PRIMARY&lt;script&gt; (reference)"));
        assert!(message.contains("note &lt;unsafe&gt; &amp; more"));
        assert!(!message.contains("<script>"));
        assert!(!message.contains("<unsafe>"));
    }

    #[test]
    fn format_entry_check_handles_missing_plan() {
        let mut result = sample_entry_check_result();
        result.entry_plan = None;

        let message = TelegramNotifier::format_entry_check(&result);

        assert!(message.contains("Plan: NO ACTIVE PLAN"));
        assert!(!message.contains("Entry 3960.00"));
        assert!(message.contains("Đây là check thủ công, KHÔNG phải trade signal tự động."));
    }

    #[test]
    fn format_entry_check_marks_invalid_plan() {
        let mut result = sample_entry_check_result();
        if let Some(plan) = result.entry_plan.as_mut() {
            plan.valid = false;
            plan.note = "R:R dưới ngưỡng".to_string();
        }

        let message = TelegramNotifier::format_entry_check(&result);

        assert!(message.contains("Plan: PRIMARY (reference) · SELL · INVALID"));
        assert!(message.contains("⚠️ R:R dưới ngưỡng"));
    }

    #[test]
    fn format_scenario_summary_falls_back_to_first_two_scenarios() {
        let mut response = sample_scenario_response();
        for scenario in &mut response.scenarios {
            scenario.role = "WATCHLIST".to_string();
        }

        let message = TelegramNotifier::format_scenario_summary(&sample_live_view(), &response);

        assert!(message.contains("🎯 PRIMARY — Bearish breakdown"));
        assert!(message.contains("🔁 ALTERNATE — Bullish breakout"));
        assert!(message
            .contains("👀 Watchlist: Bullish bounce (reference) · Bearish rejection (not valid)"));
    }

    #[test]
    fn format_scenario_summary_escapes_dynamic_fields() {
        let mut live_view = sample_live_view();
        live_view["signal"] = json!({
            "symbol": "XAU<&>",
            "entry_price": 3980.5
        });
        live_view["source"] = json!("SRC<&>");
        live_view["macroFlow"]["bias"] = json!("BEAR<script>");

        let mut response = sample_scenario_response();
        response.scenarios[0].name = "Bear <breakdown>".to_string();
        response.scenarios[0].trigger = "Đóng <M15> & xác nhận".to_string();
        response.scenarios[1].name = "Bull <breakout>".to_string();
        response.scenarios[2].name = "Bounce <watch> & test".to_string();
        response.scenarios[2].notes = vec!["Không có <hỗ trợ> & vùng".to_string()];

        let message = TelegramNotifier::format_scenario_summary(&live_view, &response);

        assert!(message.contains("· XAU&lt;&amp;&gt;"));
        assert!(message.contains("SRC&lt;&amp;&gt;"));
        assert!(message.contains("BEAR&lt;script&gt;"));
        assert!(message.contains("Bear &lt;breakdown&gt;"));
        assert!(message.contains("Đóng &lt;M15&gt; &amp; xác nhận"));
        assert!(message.contains("Bull &lt;breakout&gt;"));
        assert!(message.contains("Bounce &lt;watch&gt; &amp; test"));
        assert!(!message.contains("<script>"));
    }

    #[test]
    fn format_scenario_summary_omits_entry_levels_for_no_level_scenario() {
        let mut response = sample_scenario_response();
        response.scenarios[0].role = "WATCHLIST".to_string();
        response.scenarios[1].role = "WATCHLIST".to_string();
        response.scenarios[2].role = "PRIMARY".to_string();
        response.scenarios[3].role = "ALTERNATE".to_string();

        let message = TelegramNotifier::format_scenario_summary(&sample_live_view(), &response);

        let start = message
            .find("🎯 PRIMARY — Bullish bounce")
            .expect("bounce primary block");
        let end = message.find("🔁 ALTERNATE").expect("alternate block");
        let no_level_block = &message[start..end];

        assert!(no_level_block.contains("Không có vùng hỗ trợ gần."));
        assert!(!no_level_block.contains("Entry "));
        assert!(!no_level_block.contains("SL "));
        assert!(!no_level_block.contains("TP1"));
        assert!(!no_level_block.contains("TP2"));
        assert!(!no_level_block.contains("R:R"));
    }

    #[test]
    fn scenario_response_is_actionable_only_when_valid_or_triggered() {
        let mut response = sample_scenario_response();
        response.price = Some(100.0);
        for scenario in &mut response.scenarios {
            scenario.valid = false;
            scenario.trigger_price = Some(50.0);
            scenario.trigger_direction = "BELOW".to_string();
        }
        assert!(!scenarios_are_actionable(&response));

        response.scenarios[0].valid = true;
        assert!(scenarios_are_actionable(&response));

        response.scenarios[0].valid = false;
        response.scenarios[0].trigger_price = Some(500.0);
        response.scenarios[0].trigger_direction = "ABOVE".to_string();
        // price 100 is below an ABOVE trigger, so it is not triggered.
        assert!(!scenarios_are_actionable(&response));
    }

    #[test]
    fn format_scenario_summary_caps_long_messages_and_trims_watchlist() {
        let mut response = sample_scenario_response();
        let mut scenarios = vec![response.scenarios[0].clone(), response.scenarios[1].clone()];
        scenarios[0].trigger = "x".repeat(300);
        scenarios[0].invalidation = "y".repeat(300);
        scenarios[1].trigger = "z".repeat(300);
        for index in 0..40 {
            let mut scenario = base_scenario(
                "long",
                &format!("Watchlist {index} {}", "w".repeat(80)),
                "BULLISH",
            );
            scenario.trigger = format!("{index} {}", "x".repeat(300));
            scenario.entry = Some(3997.0);
            scenario.stop_loss = Some(3990.0);
            scenario.take_profit_1 = Some(4005.0);
            scenario.take_profit_2 = Some(4010.0);
            scenario.risk_reward = Some(1.14);
            scenario.valid = true;
            scenario
                .notes
                .push(format!("{} {}", "note".repeat(20), index));
            scenarios.push(scenario);
        }
        response.scenarios = scenarios;

        let message = TelegramNotifier::format_scenario_summary(&sample_live_view(), &response);

        assert!(message.chars().count() <= MAX_SCENARIO_MESSAGE_CHARS);
        assert!(message.contains("🎯 PRIMARY — Bearish breakdown"));
        assert!(message.contains("🔁 ALTERNATE — Bullish breakout"));
        assert!(
            !message.contains("zzz"),
            "ALTERNATE details must be dropped before the watchlist"
        );
        assert!(message.contains("👀 Watchlist:"));
        assert!(message.contains("…"));
        assert!(message.contains("Bot sẽ gửi tín hiệu thật khi đủ điều kiện."));
    }

    fn sample_daily_report() -> DailyMacroReport {
        DailyMacroReport {
            date: "2026-11-12".to_string(),
            macro_bias: MacroBias::Bearish,
            confidence_score: 95,
            gold_range_forecast: "3960–4020".to_string(),
            daily_rationale: "DXY mạnh, EMA50/200 nghiêng xuống.".to_string(),
            high_impact_events_today: vec!["CPI 20:30 UTC".to_string()],
            recommended_action: "Ưu tiên SELL tại kháng cự.".to_string(),
            updated_at: Utc::now(),
            suggestion: None,
        }
    }

    fn sample_events() -> Vec<EconomicEvent> {
        let at = |value: &str| {
            chrono::DateTime::parse_from_rfc3339(value)
                .expect("valid event time")
                .with_timezone(&Utc)
        };
        vec![
            EconomicEvent {
                id: "CPI".to_string(),
                title: "CPI".to_string(),
                currency: "USD".to_string(),
                impact: ImpactLevel::High,
                scheduled_time: at("2026-11-12T20:30:00Z"),
                forecast: None,
                previous: None,
                actual: None,
            },
            EconomicEvent {
                id: "NFP".to_string(),
                title: "NFP".to_string(),
                currency: "USD".to_string(),
                impact: ImpactLevel::High,
                scheduled_time: at("2026-11-12T21:30:00Z"),
                forecast: None,
                previous: None,
                actual: None,
            },
            EconomicEvent {
                id: "MED".to_string(),
                title: "Retail sales".to_string(),
                currency: "USD".to_string(),
                impact: ImpactLevel::Medium,
                scheduled_time: at("2026-11-12T18:00:00Z"),
                forecast: None,
                previous: None,
                actual: None,
            },
        ]
    }

    #[test]
    fn format_daily_plan_includes_macro_news_scenarios_and_footer() {
        let message = TelegramNotifier::format_daily_plan(
            &sample_live_view(),
            &sample_scenario_response(),
            &sample_events(),
            &sample_daily_report(),
        );

        for expected in [
            "📅 <b>KẾ HOẠCH NGÀY 2026-11-12</b> · XAU/USD",
            "Macro: BEARISH · 95% · CONFIRMING",
            "D1 BEARISH · H4 BEARISH · H1 NEUTRAL · ATR H4 22.5",
            "Tin đỏ USD: CPI 20:30 · NFP 21:30 (tối đa 4 tin)",
            "🎯 PRIMARY — Bearish breakdown [ALIGNED] [VALID] · confluence 95",
            "Entry 3960.00 · SL 20 giá → 3980.00 · TP1 20 giá → 3940.00 · TP2 40–50 giá → 3920.00 (40.0 giá) · R:R TP2 1:2.00",
            "🔁 ALTERNATE — Bullish breakout [COUNTER] [NOT VALID] · confluence 50",
            "👀 Watchlist: Bullish bounce (reference) · Bearish rejection (not valid)",
            "Action: WAIT — chờ trigger của PRIMARY.",
            "Đây là kế hoạch tham khảo, không phải trade signal đã xác nhận.",
        ] {
            assert!(
                message.contains(expected),
                "missing daily plan text: {expected}"
            );
        }
        assert!(!message.contains("Retail sales"));
    }

    #[test]
    fn format_weekend_brief_has_news_and_assessment_without_entry_levels() {
        let message = TelegramNotifier::format_weekend_brief(
            &sample_live_view(),
            &sample_scenario_response(),
            &sample_events(),
            &sample_daily_report(),
        );

        assert!(message.contains("CUỐI TUẦN — XAU/USD WEEKEND BRIEF"));
        assert!(message.contains("Tin ảnh hưởng vàng tuần tới"));
        assert!(message.contains("CPI"));
        assert!(message.contains("Đánh giá tuần tới"));
        assert!(message.contains("BEARISH"));
        assert!(message.contains("không phải entry/SL/TP"));
        assert!(!message.contains("Entry "));
        assert!(!message.contains("TP1"));
        assert!(!message.contains("SL:"));
    }

    #[test]
    fn format_daily_plan_escapes_dynamic_fields_and_handles_no_primary() {
        let mut report = sample_daily_report();
        report.date = "2026<&>".to_string();

        let mut response = sample_scenario_response();
        response.market.as_mut().expect("market").d1_bias = "<D1>".to_string();
        response.scenarios[0].name = "Bear <breakdown>".to_string();
        for scenario in &mut response.scenarios {
            scenario.role = "WATCHLIST".to_string();
        }

        let mut events = sample_events();
        events[0].title = "CPI <&>".to_string();

        let message =
            TelegramNotifier::format_daily_plan(&sample_live_view(), &response, &events, &report);

        assert!(message.contains("KẾ HOẠCH NGÀY 2026&lt;&amp;&gt;"));
        assert!(message.contains("D1 &lt;D1&gt;"));
        assert!(message.contains("CPI &lt;&amp;&gt; 20:30"));
        assert!(message.contains("Bear &lt;breakdown&gt;"));
        assert!(message.contains("Action: NO_TRADE — chưa có kịch bản PRIMARY."));
        assert!(!message.contains("<D1>"));
        assert!(!message.contains("<breakdown>"));
    }

    #[test]
    fn format_daily_plan_caps_long_messages() {
        let mut response = sample_scenario_response();
        let mut scenarios = vec![response.scenarios[0].clone(), response.scenarios[1].clone()];
        scenarios[0].trigger = "x".repeat(300);
        scenarios[0].invalidation = "y".repeat(300);
        scenarios[1].trigger = "z".repeat(300);
        for index in 0..40 {
            let mut scenario = base_scenario(
                "long",
                &format!("Watchlist {index} {}", "w".repeat(80)),
                "BULLISH",
            );
            scenario.trigger = format!("{index} {}", "x".repeat(300));
            scenario.entry = Some(3997.0);
            scenario.stop_loss = Some(3990.0);
            scenario.take_profit_1 = Some(4005.0);
            scenario.take_profit_2 = Some(4010.0);
            scenario.risk_reward = Some(1.14);
            scenario.valid = true;
            scenarios.push(scenario);
        }
        response.scenarios = scenarios;

        let message = TelegramNotifier::format_daily_plan(
            &sample_live_view(),
            &response,
            &sample_events(),
            &sample_daily_report(),
        );

        assert!(message.chars().count() <= MAX_SCENARIO_MESSAGE_CHARS);
        assert!(message.contains("📅 <b>KẾ HOẠCH NGÀY 2026-11-12</b>"));
        assert!(message.contains("🎯 PRIMARY — Bearish breakdown"));
        assert!(message.contains("Đây là kế hoạch tham khảo, không phải trade signal đã xác nhận."));
    }

    #[tokio::test]
    async fn send_daily_plan_without_token_is_a_network_free_simulator() {
        let notifier = TelegramNotifier::new(String::new(), String::new());
        let message_id = notifier
            .send_daily_plan(
                &sample_live_view(),
                &sample_scenario_response(),
                &sample_events(),
                &sample_daily_report(),
            )
            .await
            .expect("simulator");
        assert_eq!(message_id, 1001);
    }

    #[tokio::test]
    async fn get_updates_without_token_is_a_network_free_noop() {
        let notifier = TelegramNotifier::new(String::new(), String::new());
        let updates = notifier
            .get_updates(0, 0)
            .await
            .expect("empty token must not call Telegram");
        assert!(updates.is_empty());
    }

    #[tokio::test]
    async fn send_html_message_without_token_is_a_simulator_success() {
        let notifier = TelegramNotifier::new(String::new(), String::new());
        assert_eq!(
            notifier
                .send_html_message("<b>test</b>")
                .await
                .expect("simulator"),
            1001
        );
    }

    fn sample_news_impact() -> NewsImpactRecord {
        NewsImpactRecord {
            event_id: "FF-20261125T1330-41".to_string(),
            title: "Core CPI m/m".to_string(),
            currency: "USD".to_string(),
            impact: ImpactLevel::High,
            scheduled_time: Utc
                .with_ymd_and_hms(2026, 11, 25, 13, 30, 0)
                .single()
                .expect("valid time"),
            actual: Some("0.4%".to_string()),
            forecast: Some("0.3%".to_string()),
            return_15m: Some(-32.087),
            return_15m_pct: Some(-0.9145),
            return_60m: Some(-37.932),
            return_60m_pct: Some(-1.0811),
            reaction: Reaction::Down,
            usd: Some(crate::news_impact::UsdReaction {
                symbol: "DX-Y.NYB".to_string(),
                source: "YAHOO:DX-Y.NYB".to_string(),
                return_15m_pct: Some(0.12),
                return_60m_pct: Some(0.31),
                reaction: Reaction::Up,
                ..crate::news_impact::UsdReaction::default()
            }),
            ..NewsImpactRecord::default()
        }
    }

    #[test]
    fn daily_signal_message_cites_source_and_shows_view_only_levels() {
        let mut signal = sample_signal();
        signal.signal_type = SignalType::Sell;
        signal.entry_price = 3489.45;
        signal.stop_loss = 3509.45;
        signal.take_profit_1 = 3469.45;
        signal.take_profit_2 = 3439.45;
        signal.risk_reward_ratio = 1.5;
        signal.confluence_score = 80;
        let citation = "Nguồn: Daily View 14:00 26/11/2026 (London brief) · PRIMARY · bearish_breakdown\nSlot: 14:00–20:30 VN · Trigger: M15 close 15:15 VN";
        let message = TelegramNotifier::format_daily_signal_message(&signal, citation);
        assert!(message.contains("DAILY VIEW SIGNAL — XAU/USD SELL"));
        assert!(message.contains("Daily View 14:00 26/11/2026 (London brief)"));
        assert!(message.contains("PRIMARY · bearish_breakdown"));
        assert!(message.contains("3489.45"));
        assert!(message.contains("3509.45"));
        assert!(message.contains("View-only"));
        assert!(message.contains("không auto-trade"));
        assert!(
            !message.contains("\n "),
            "message lines must not keep source indentation"
        );
    }

    #[test]
    fn news_impact_message_labels_gold_and_usd_without_trade_levels() {
        let record = sample_news_impact();
        let message = TelegramNotifier::format_news_impact_message(&record, "60m");
        assert!(message.contains("NEWS IMPACT"));
        assert!(message.contains("Core CPI m/m"));
        assert!(message.contains("CẬP NHẬT +60m"));
        assert!(message.contains("VÀNG:</b> BEARISH"));
        assert!(message.contains("USD/DXY:</b> BULLISH"));
        assert!(message.contains("-32.09"));
        assert!(message.contains("-0.91%"));
        assert!(message.contains("+60m"));
        assert!(message.contains("không phải Entry/SL/TP"));
        assert!(!message.contains("Entry <code>"));
        assert!(!message.contains("BUY / LONG"));
        assert!(!message.contains("SELL / SHORT"));
        assert!(
            !message.contains("\n "),
            "message lines must not keep source indentation"
        );
    }

    #[test]
    fn news_impact_message_escapes_event_title() {
        let mut record = sample_news_impact();
        record.title = "Core CPI <m/m> & revisions".to_string();
        let message = TelegramNotifier::format_news_impact_message(&record, "15m");
        assert!(message.contains("Core CPI &lt;m/m&gt; &amp; revisions"));
        assert!(message.contains("SƠ BỘ +15m"));
    }

    #[tokio::test]
    async fn dashboard_send_signal_fails_when_notification_store_cannot_persist() {
        let dir = tempfile::tempdir().unwrap();
        // A directory path cannot be opened as a JSONL file, so persistence fails.
        let store = Arc::new(NotificationStore::new(dir.path()));
        let notifier = TelegramNotifier::new("invalid-token".to_string(), "123".to_string())
            .with_notifications(store);
        let result = notifier.send_signal_alert(&sample_signal()).await;
        assert!(
            result.is_err(),
            "dashboard Telegram send must not report success when notification was not saved"
        );
    }

    #[tokio::test]
    async fn dashboard_test_ping_persists_internal_notification_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notifications.jsonl");
        let store = Arc::new(NotificationStore::new(&path));
        let notifier = TelegramNotifier::new("invalid-token".to_string(), "123".to_string())
            .with_notifications(store.clone());
        let result = notifier.send_test_ping().await;
        assert!(
            result.is_ok(),
            "dashboard test ping should persist internally, got: {result:?}"
        );
        let list = store.list(None, None, false, None, 10).await;
        assert_eq!(list.total, 1, "test ping must be stored internally");
        let reloaded = NotificationStore::new(&path);
        assert_eq!(reloaded.list(None, None, false, None, 10).await.total, 1);
    }

    #[tokio::test]
    async fn dashboard_test_ping_fails_when_notification_store_cannot_persist() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(NotificationStore::new(dir.path()));
        let notifier = TelegramNotifier::new("invalid-token".to_string(), "123".to_string())
            .with_notifications(store);
        let result = notifier.send_test_ping().await;
        match result {
            Ok(_) => panic!("test ping must not succeed when internal persistence fails"),
            Err(err) => assert!(
                err.to_lowercase().contains("không lưu"),
                "error should mention internal persistence failure, got: {err}"
            ),
        }
    }

    #[test]
    fn delivery_message_ids_treat_zero_as_unsent() {
        assert_eq!(positive_message_id(0), None);
        assert_eq!(positive_message_id(-1), None);
        assert_eq!(positive_message_id(42), Some(42));
        assert_eq!(first_positive_message_id(&[("scalp".to_string(), 0)]), None);
        assert_eq!(
            first_positive_message_id(&[("primary".to_string(), 0), ("scalp".to_string(), 42)]),
            Some(42)
        );
    }

    #[test]
    fn should_attempt_delivery_uses_dashboard_mode_without_chat_ids() {
        assert!(should_attempt_delivery(true, true, 0));
        assert!(should_attempt_delivery(true, true, 1));
        assert!(should_attempt_delivery(false, true, 1));
        assert!(!should_attempt_delivery(false, true, 0));
        assert!(!should_attempt_delivery(true, false, 1));
    }

    #[test]
    fn delivery_result_helpers_report_failed_instead_of_dashboard() {
        let (id, status, detail) =
            telegram_delivery_from_result(Ok(vec![("scalp".to_string(), 0)]));
        assert_eq!(id, None);
        assert_eq!(status, "skipped");
        assert!(detail.contains("dashboard-only"));

        let (id, status, _) = telegram_delivery_from_result(Ok(vec![("scalp".to_string(), 42)]));
        assert_eq!(id, Some(42));
        assert_eq!(status, "done");

        let (id, status, detail) = telegram_delivery_from_result(Err("boom".to_string()));
        assert_eq!(id, None);
        assert_eq!(status, "failed");
        assert!(detail.contains("boom"));

        let (id, status, _) = telegram_delivery_from_single(Ok(0));
        assert_eq!(id, None);
        assert_eq!(status, "skipped");

        let (id, status, detail) = telegram_delivery_from_single(Err("network".to_string()));
        assert_eq!(id, None);
        assert_eq!(status, "failed");
        assert!(detail.contains("network"));
    }

    #[tokio::test]
    async fn dashboard_signal_alert_records_with_empty_chat_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(NotificationStore::new(
            dir.path().join("notifications.jsonl"),
        ));
        let notifier =
            TelegramNotifier::new(String::new(), String::new()).with_notifications(store.clone());
        let signal = sample_signal();
        let sent = notifier
            .send_daily_signal_alert(&signal, "test citation", &[])
            .await
            .unwrap();
        assert_eq!(sent.first().map(|(_, id)| *id), Some(0));
        assert_eq!(store.list(None, None, false, None, 10).await.total, 1);
    }

    #[test]
    fn workflow_telegram_event_marks_dashboard_only_as_skipped() {
        let (status, detail) = telegram_workflow_event(None);
        assert_eq!(status, "skipped");
        assert!(detail.contains("dashboard-only"));
        let (status, detail) = telegram_workflow_event(Some(0));
        assert_eq!(status, "skipped");
        assert!(detail.contains("dashboard-only"));
        let (status, detail) = telegram_workflow_event(Some(42));
        assert_eq!(status, "done");
        assert_eq!(detail, "scalp message 42");
    }

    /// Local stand-in for the Telegram API: answers `status` and logs chat ids.
    async fn fake_telegram(status: u16) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let chats = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = chats.clone();
        let app = axum::Router::new().fallback(
            move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                log.lock()
                    .unwrap()
                    .push(body["chat_id"].as_str().unwrap_or_default().to_string());
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    axum::Json(json!({ "result": { "message_id": 77 } })),
                )
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, chats)
    }

    fn both_channels_notifier(
        dir: &tempfile::TempDir,
        api_base: &str,
        delivery: bool,
    ) -> (TelegramNotifier, Arc<NotificationStore>) {
        let store = Arc::new(
            NotificationStore::new(dir.path().join("notifications.jsonl"))
                .with_telegram_delivery(delivery),
        );
        let mut notifier = TelegramNotifier::new("token".to_string(), "main".to_string())
            .with_notifications(store.clone());
        notifier.api_base = api_base.to_string();
        (notifier, store)
    }

    #[tokio::test]
    async fn telegram_delivery_sends_and_records_each_alert_once() {
        let dir = tempfile::tempdir().unwrap();
        let (base, chats) = fake_telegram(200).await;
        let (notifier, store) = both_channels_notifier(&dir, &base, true);
        assert!(!notifier.dashboard_mode());

        let scalp = ["scalp-chat".to_string()];
        let sent = notifier
            .send_daily_signal_alert(&sample_signal(), "citation", &scalp)
            .await
            .unwrap();
        assert_eq!(sent, vec![("scalp-chat".to_string(), 77)]);
        assert_eq!(notifier.send_html_message("<b>plain</b>").await, Ok(77));
        assert_eq!(notifier.send_signal_alert(&sample_signal()).await, Ok(77));
        notifier
            .send_setup_alert_text("<b>setup</b>", &scalp)
            .await
            .unwrap();

        assert_eq!(
            *chats.lock().unwrap(),
            ["scalp-chat", "main", "main", "main", "scalp-chat"]
        );
        let list = store.list(None, None, false, None, 20).await;
        assert_eq!(list.total, 5);
        let signals = store.list(None, Some("signal"), false, None, 20).await;
        assert!(signals.items.iter().any(|item| item.channel == "scalp"));
    }

    #[tokio::test]
    async fn telegram_delivery_failure_is_an_error_without_duplicate_records() {
        let dir = tempfile::tempdir().unwrap();
        let (base, chats) = fake_telegram(500).await;
        let (notifier, store) = both_channels_notifier(&dir, &base, true);
        let scalp = ["scalp-chat".to_string()];
        for _ in 0..2 {
            assert!(notifier
                .send_daily_signal_alert(&sample_signal(), "citation", &scalp)
                .await
                .is_err());
        }
        assert_eq!(chats.lock().unwrap().len(), 2, "both attempts hit Telegram");
        assert_eq!(store.list(None, None, false, None, 10).await.total, 1);
    }

    #[tokio::test]
    async fn telegram_delivery_survives_dashboard_storage_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (base, chats) = fake_telegram(200).await;
        let store = Arc::new(NotificationStore::new(dir.path()).with_telegram_delivery(true));
        let mut notifier = TelegramNotifier::new("token".to_string(), "main".to_string())
            .with_notifications(store);
        notifier.api_base = base;
        assert_eq!(notifier.send_html_message("x").await, Ok(77));
        assert_eq!(chats.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dashboard_only_default_never_calls_telegram() {
        let dir = tempfile::tempdir().unwrap();
        let (base, chats) = fake_telegram(200).await;
        let (notifier, store) = both_channels_notifier(&dir, &base, false);
        assert!(notifier.dashboard_mode());
        notifier.send_html_message("x").await.unwrap();
        notifier.send_signal_alert(&sample_signal()).await.unwrap();
        assert!(chats.lock().unwrap().is_empty());
        assert_eq!(store.list(None, None, false, None, 10).await.total, 2);
        // Enabled without a token still means dashboard-only, never a fake id.
        let store = Arc::new(
            NotificationStore::new(dir.path().join("other.jsonl")).with_telegram_delivery(true),
        );
        assert!(TelegramNotifier::new(String::new(), "main".to_string())
            .with_notifications(store)
            .dashboard_mode());
    }
}
