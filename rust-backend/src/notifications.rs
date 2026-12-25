//! Persistent dashboard notification center (replaces Telegram delivery unless
//! `TELEGRAM_DELIVERY_ENABLED=true`, which sends to both).
//!
//! Two logical channels mirror the old Telegram routing:
//! - `primary`: main channel (daily plan/view, briefs, legacy signals, divergence, ...)
//! - `scalp`: actionable scalp mirror (Daily signals + outcomes, RSI50/Swing signals,
//!   news impact alerts, mirrored actionable views)
//!
//! Storage is append-only JSONL at `data/notifications.jsonl` (bounded to the
//! latest 5000 records; compacted atomically above 4 MiB). Read state is stored
//! in the same records and rewritten atomically when marked read.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{broadcast, RwLock};
use tracing::warn;

pub const MAX_NOTIFICATIONS: usize = 5000;
const COMPACT_BYTES: u64 = 4 * 1024 * 1024;
/// Identical text on the same channel inside this window is a send retry.
const RETRY_DEDUP_MINUTES: i64 = 30;

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NotificationRecord {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub channel: String,
    pub category: String,
    pub severity: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub signal_id: Option<String>,
    #[serde(default)]
    pub read: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnreadCounts {
    pub primary: usize,
    pub scalp: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct NotificationList {
    pub items: Vec<NotificationRecord>,
    pub total: usize,
    pub unread: UnreadCounts,
    /// Alerts are also sent to Telegram (dashboard label).
    pub telegram_delivery: bool,
}

struct Inner {
    records: Vec<NotificationRecord>,
}

pub struct NotificationStore {
    path: PathBuf,
    inner: RwLock<Inner>,
    tx: broadcast::Sender<NotificationRecord>,
    telegram_delivery: bool,
}

/// `TELEGRAM_DELIVERY_ENABLED` flag value; anything but an explicit yes is off.
fn parse_flag(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

impl NotificationStore {
    pub fn from_env() -> Self {
        let path = std::env::var("NOTIFICATIONS_PATH")
            .unwrap_or_else(|_| "data/notifications.jsonl".to_string());
        let telegram_delivery = std::env::var("TELEGRAM_DELIVERY_ENABLED")
            .map(|value| parse_flag(&value))
            .unwrap_or(false);
        Self::new(path).with_telegram_delivery(telegram_delivery)
    }

    /// Also send alerts to Telegram. The flag lives on the shared store so every
    /// notifier built from it (config save, test ping, ...) behaves the same.
    pub fn with_telegram_delivery(mut self, enabled: bool) -> Self {
        self.telegram_delivery = enabled;
        self
    }

    pub fn telegram_delivery_enabled(&self) -> bool {
        self.telegram_delivery
    }

    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut records = load_records(&path);
        if records.len() > MAX_NOTIFICATIONS {
            let start = records.len() - MAX_NOTIFICATIONS;
            records.drain(0..start);
        }
        let (tx, _) = broadcast::channel(256);
        Self {
            path,
            inner: RwLock::new(Inner { records }),
            tx,
            telegram_delivery: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn subscribe(&self) -> broadcast::Receiver<NotificationRecord> {
        self.tx.subscribe()
    }

    /// Build a notification record without mutating/persisting it.
    fn build_record(
        &self,
        channel: &str,
        category_hint: Option<&str>,
        html: &str,
        signal_id: Option<&str>,
        title_override: Option<&str>,
    ) -> NotificationRecord {
        let channel = normalize_channel(channel);
        let (body, first_line) = html_to_plain(html);
        let category = category_hint
            .map(str::to_string)
            .unwrap_or_else(|| infer_category(&body));
        let severity = infer_severity(&category, &body);
        let title = title_override
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| truncate_chars(value, 120))
            .unwrap_or_else(|| {
                if first_line.is_empty() {
                    category_title(&category).to_string()
                } else {
                    truncate_chars(&first_line, 120)
                }
            });
        let now = Utc::now();
        let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        NotificationRecord {
            id: format!("NOTIF-{}-{}", now.timestamp_millis(), seq),
            created_at: now,
            channel,
            category,
            severity,
            title,
            body,
            signal_id: signal_id.map(str::to_string),
            read: false,
        }
    }

    /// Persist + store one record while holding the store's write lock across
    /// the file operation so concurrent mutations can never overwrite it.
    async fn persist_and_store(
        &self,
        record: NotificationRecord,
    ) -> Result<NotificationRecord, String> {
        let line =
            serde_json::to_string(&record).map_err(|e| format!("serialize notification: {e}"))?;
        let mut inner = self.inner.write().await;
        inner.records.push(record.clone());
        let mut compact_snapshot: Option<Vec<NotificationRecord>> = None;
        if inner.records.len() > MAX_NOTIFICATIONS + 200 {
            let start = inner.records.len() - MAX_NOTIFICATIONS;
            inner.records.drain(0..start);
            compact_snapshot = Some(inner.records.clone());
        }
        let persist_result = if let Some(snapshot) = compact_snapshot {
            let path = self.path.clone();
            tokio::task::spawn_blocking(move || rewrite_atomic(&path, &snapshot))
                .await
                .map_err(|e| format!("join rewrite: {e}"))?
        } else {
            let path = self.path.clone();
            let append_result =
                tokio::task::spawn_blocking(move || append_line_result(&path, &line))
                    .await
                    .map_err(|e| format!("join append: {e}"))?;
            match append_result {
                Ok(needs_compact) => {
                    if needs_compact {
                        let snapshot = inner.records.clone();
                        let path = self.path.clone();
                        tokio::task::spawn_blocking(move || rewrite_atomic(&path, &snapshot))
                            .await
                            .map_err(|e| format!("join compact: {e}"))?
                    } else {
                        Ok(())
                    }
                }
                Err(err) => Err(err),
            }
        };
        if let Err(err) = persist_result {
            if let Some(position) = inner.records.iter().rposition(|item| item.id == record.id) {
                inner.records.remove(position);
            }
            return Err(format!("Không lưu được thông báo nội bộ: {err}"));
        }
        drop(inner);
        let _ = self.tx.send(record.clone());
        Ok(record)
    }

    /// True when the same text was already recorded on `channel` recently.
    pub async fn has_recent(&self, channel: &str, html: &str) -> bool {
        let channel = normalize_channel(channel);
        let (body, _) = html_to_plain(html);
        let cutoff = Utc::now() - Duration::minutes(RETRY_DEDUP_MINUTES);
        self.inner
            .read()
            .await
            .records
            .iter()
            .rev()
            .take_while(|record| record.created_at >= cutoff)
            .any(|record| record.channel == channel && record.body == body)
    }

    /// Fallible push used by Telegram/dashboard paths that report delivery
    /// success to the user: an error means the message was NOT stored.
    pub async fn try_push(
        &self,
        channel: &str,
        category_hint: Option<&str>,
        html: &str,
        signal_id: Option<&str>,
    ) -> Result<NotificationRecord, String> {
        let record = self.build_record(channel, category_hint, html, signal_id, None);
        self.persist_and_store(record).await
    }

    /// Record one HTML/text alert on a channel. `channel` is normalized to
    /// `primary` or `scalp`; `category_hint` overrides keyword inference.
    /// Best-effort compatibility wrapper (logs persistence failure).
    pub async fn push(
        &self,
        channel: &str,
        category_hint: Option<&str>,
        html: &str,
        signal_id: Option<&str>,
    ) -> NotificationRecord {
        let record = self.build_record(channel, category_hint, html, signal_id, None);
        let fallback = record.clone();
        match self.persist_and_store(record).await {
            Ok(record) => record,
            Err(err) => {
                warn!("⚠️ [Notifications] {}", err);
                fallback
            }
        }
    }

    pub async fn list(
        &self,
        channel: Option<&str>,
        category: Option<&str>,
        unread_only: bool,
        query: Option<&str>,
        limit: usize,
    ) -> NotificationList {
        let inner = self.inner.read().await;
        let channel_filter = channel
            .map(str::trim)
            .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("all"))
            .map(normalize_channel);
        let category_filter = category
            .map(str::trim)
            .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("all"));
        let q = query
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| v.to_lowercase());

        let mut unread = UnreadCounts {
            primary: 0,
            scalp: 0,
            total: 0,
        };
        for record in &inner.records {
            if !record.read {
                if record.channel == "scalp" {
                    unread.scalp += 1;
                } else {
                    unread.primary += 1;
                }
                unread.total += 1;
            }
        }

        let mut items: Vec<NotificationRecord> = inner
            .records
            .iter()
            .rev()
            .filter(|record| {
                channel_filter
                    .as_ref()
                    .map(|ch| &record.channel == ch)
                    .unwrap_or(true)
                    && category_filter
                        .map(|cat| record.category == *cat)
                        .unwrap_or(true)
                    && (!unread_only || !record.read)
                    && q.as_ref()
                        .map(|needle| {
                            record.title.to_lowercase().contains(needle)
                                || record.body.to_lowercase().contains(needle)
                                || record.category.to_lowercase().contains(needle)
                        })
                        .unwrap_or(true)
            })
            .cloned()
            .collect();
        let total = items.len();
        let limit = limit.clamp(1, 500);
        items.truncate(limit);
        NotificationList {
            items,
            total,
            unread,
            telegram_delivery: self.telegram_delivery,
        }
    }

    /// Mark notifications read by explicit ids and/or by channel/all.
    ///
    /// The write lock is held across the file rewrite so a concurrent `push`
    /// cannot append a new record between snapshot creation and rename.
    pub async fn mark_read(
        &self,
        ids: Option<&[String]>,
        channel: Option<&str>,
        all: bool,
    ) -> Result<usize, String> {
        let channel_filter = channel
            .map(str::trim)
            .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("all"))
            .map(normalize_channel);
        let mut inner = self.inner.write().await;
        let mut next_records = inner.records.clone();
        let mut updated = 0usize;
        for record in next_records.iter_mut() {
            if record.read {
                continue;
            }
            let by_id = ids
                .map(|list| list.iter().any(|id| id == &record.id))
                .unwrap_or(false);
            let by_scope = all
                && channel_filter
                    .as_ref()
                    .map(|ch| &record.channel == ch)
                    .unwrap_or(true);
            if by_id || by_scope {
                record.read = true;
                updated += 1;
            }
        }
        if updated > 0 {
            let snapshot = next_records.clone();
            let path = self.path.clone();
            let result = tokio::task::spawn_blocking(move || rewrite_atomic(&path, &snapshot))
                .await
                .map_err(|e| format!("join mark-read rewrite: {e}"))?;
            if let Err(err) = result {
                return Err(format!("Không lưu được trạng thái đã đọc: {err}"));
            }
            inner.records = next_records;
        }
        Ok(updated)
    }

    /// Plain-text wrapper used by workers/notifiers. Keeps the legacy signature
    /// but persists the explicit title in a single locked write.
    pub async fn push_plain(
        &self,
        channel: &str,
        category: &str,
        title: &str,
        body: &str,
        signal_id: Option<&str>,
    ) -> NotificationRecord {
        let html = format!("<b>{}</b>\n{}", escape_plain(title), body);
        let record = self.build_record(channel, Some(category), &html, signal_id, Some(title));
        let fallback = record.clone();
        match self.persist_and_store(record).await {
            Ok(record) => record,
            Err(err) => {
                warn!("⚠️ [Notifications] {}", err);
                fallback
            }
        }
    }
}

pub fn normalize_channel(channel: &str) -> String {
    if channel.trim().eq_ignore_ascii_case("scalp") {
        "scalp".to_string()
    } else {
        "primary".to_string()
    }
}

fn load_records(path: &Path) -> Vec<NotificationRecord> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(
            |line| match serde_json::from_str::<NotificationRecord>(line) {
                Ok(record) => Some(record),
                Err(err) => {
                    warn!(
                        "⚠️ [Notifications] Bỏ qua dòng lỗi trong {}: {}",
                        path.display(),
                        err
                    );
                    None
                }
            },
        )
        .collect()
}

fn append_line_result(path: &Path, line: &str) -> Result<bool, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("create data dir: {err}"))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| format!("open {}: {err}", path.display()))?;
    file.write_all(line.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.flush())
        .map_err(|err| format!("append {}: {err}", path.display()))?;
    Ok(fs::metadata(path)
        .map(|meta| meta.len() > COMPACT_BYTES)
        .unwrap_or(false))
}

fn rewrite_atomic(path: &Path, records: &[NotificationRecord]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("create data dir: {err}"))?;
    }
    let mut payload = String::new();
    for record in records {
        let line = serde_json::to_string(record)
            .map_err(|err| format!("serialize notification record: {err}"))?;
        payload.push_str(&line);
        payload.push('\n');
    }
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("jsonl.tmp.{}.{}", std::process::id(), seq));
    fs::write(&tmp, payload.as_bytes())
        .map_err(|err| format!("write tmp {}: {err}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("rename {}: {err}", path.display()));
    }
    Ok(())
}

/// Convert Telegram-flavoured HTML into readable plain text; returns
/// `(body, first_non_empty_line)`.
pub fn html_to_plain(input: &str) -> (String, String) {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = out
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    let body = decoded.trim().to_string();
    let first_line = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string();
    (body, first_line)
}

fn escape_plain(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn infer_category(body: &str) -> String {
    let upper = body.to_uppercase();
    let has = |needle: &str| upper.contains(needle);
    if has("DAILY VIEW SIGNAL")
        || has("RSI50 SWING SIGNAL")
        || has("SWING VIEW")
        || has("GOLD SIGNAL")
        || has("ZONE ALERT")
    {
        return "signal".to_string();
    }
    if has("TP1") && (has("HIT") || has("CHẠM") || has("CHAM"))
        || has("TP2") && (has("HIT") || has("CHẠM") || has("CHAM"))
        || has("STOP LOSS")
        || has("CANCELLED")
        || has("ĐÃ HỦY")
    {
        return "outcome".to_string();
    }
    if has("DAILY VIEW") {
        return "daily_view".to_string();
    }
    if has("KẾ HOẠCH NGÀY") || has("KE HOACH NGAY") || has("DAILY PLAN") {
        return "daily_plan".to_string();
    }
    if has("WEEKEND BRIEF") {
        return "weekend_brief".to_string();
    }
    if has("NEWS IMPACT") {
        return "news_impact".to_string();
    }
    if has("PHÂN KỲ") || has("PHAN KY") || has("DIVERGENCE") {
        return "divergence".to_string();
    }
    if has("MORNING BRIEFING")
        || has("PRE-SESSION")
        || has("TRƯỚC NYSE")
        || has("TRƯỚC PHIÊN")
        || has("TRUOC PHIEN")
        || has("SESSION")
    {
        return "session".to_string();
    }
    if has("PRE_ALERT") || has("TRIGGERED") || has("INVALIDATED") || has("SETUP") {
        return "setup".to_string();
    }
    if has("KỊCH BẢN") || has("SCENARIO") {
        return "scenario".to_string();
    }
    if has("ENTRY CHECK") || has("START-ENTRY") || has("START ENTRY") {
        return "entry_check".to_string();
    }
    if has("AI BRIEF") || has("AI MARKET BRIEF") {
        return "ai_brief".to_string();
    }
    "message".to_string()
}

pub fn infer_severity(category: &str, body: &str) -> String {
    let upper = body.to_uppercase();
    let has = |needle: &str| upper.contains(needle);
    if category == "outcome" {
        if has("TP1") || has("TP2") {
            return "success".to_string();
        }
        if has("SL") || has("STOP LOSS") || has("CANCELLED") {
            return "danger".to_string();
        }
    }
    if category == "shadow_outcome" {
        let first_line = body.lines().next().unwrap_or("").to_uppercase();
        if first_line.contains("· TP1") || first_line.contains("· TP2") {
            return "success".to_string();
        }
        if first_line.contains("· SL") {
            return "danger".to_string();
        }
        return "info".to_string();
    }
    if category == "shadow" {
        let first_line = body.lines().next().unwrap_or("").to_uppercase();
        if first_line.contains("BLOCKED") {
            return "warning".to_string();
        }
        return "info".to_string();
    }
    match category {
        "signal" | "daily_plan" => "info".to_string(),
        "divergence" | "setup" | "news_impact" => "warning".to_string(),
        "entry_check" => "info".to_string(),
        _ => "info".to_string(),
    }
}

pub fn category_title(category: &str) -> &'static str {
    match category {
        "signal" => "Tín hiệu",
        "outcome" => "Kết quả lệnh",
        "daily_view" => "Daily View",
        "daily_plan" => "Kế hoạch ngày",
        "weekend_brief" => "Weekend Brief",
        "session" => "Session Brief",
        "news_impact" => "News Impact",
        "divergence" => "Phân kỳ RSI",
        "setup" => "Setup",
        "scenario" => "Kịch bản",
        "entry_check" => "Start Entry",
        "ai_brief" => "AI Brief",
        "shadow" => "Shadow",
        "shadow_outcome" => "Shadow outcome",
        _ => "Thông báo",
    }
}

fn truncate_chars(input: &str, max: usize) -> String {
    if input.chars().count() <= max {
        return input.to_string();
    }
    let mut out: String = input.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xauusd-notifications-{label}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::create_dir_all(&dir);
        dir.join("notifications.jsonl")
    }

    #[test]
    fn html_to_plain_strips_tags_and_escapes() {
        let (body, first) =
            html_to_plain("<b>DAILY VIEW SIGNAL — XAU/USD BUY</b>\nEntry &lt; 3670 &amp; SL 3650");
        assert_eq!(first, "DAILY VIEW SIGNAL — XAU/USD BUY");
        assert!(body.contains("Entry < 3670 & SL 3650"));
        assert!(!body.contains("<b>"));
    }

    #[test]
    fn infers_categories_from_titles() {
        assert_eq!(
            infer_category("DAILY VIEW SIGNAL — XAU/USD BUY\nEntry 1"),
            "signal"
        );
        assert_eq!(infer_category("📊 DAILY VIEW — 08:15 VN"), "daily_view");
        assert_eq!(infer_category("📅 KẾ HOẠCH NGÀY 08:00"), "daily_plan");
        assert_eq!(infer_category("⚠️ PHÂN KỲ BEARISH — H4"), "divergence");
        assert_eq!(infer_category("TP1 HIT — XAU/USD"), "outcome");
    }

    #[tokio::test]
    async fn push_persists_and_filters_by_channel() {
        let path = temp_path("push");
        let store = NotificationStore::new(&path);
        let a = store
            .push(
                "primary",
                Some("daily_view"),
                "<b>DAILY VIEW — 08:15 VN</b>\nBody",
                None,
            )
            .await;
        let b = store
            .push(
                "scalp",
                Some("signal"),
                "<b>DAILY VIEW SIGNAL — XAU/USD SELL</b>\nEntry 3670",
                Some("SIG-1"),
            )
            .await;
        assert_eq!(a.channel, "primary");
        assert_eq!(b.channel, "scalp");
        assert_eq!(b.signal_id.as_deref(), Some("SIG-1"));
        assert_eq!(b.title, "DAILY VIEW SIGNAL — XAU/USD SELL");

        let reloaded = NotificationStore::new(&path);
        let primary = reloaded.list(Some("primary"), None, false, None, 50).await;
        assert_eq!(primary.items.len(), 1);
        assert_eq!(primary.items[0].id, a.id);
        assert_eq!(primary.unread.primary, 1);
        assert_eq!(primary.unread.scalp, 1);
        assert_eq!(primary.unread.total, 2);

        let all = reloaded.list(None, None, true, Some("xau"), 50).await;
        assert_eq!(all.total, 1);
        assert_eq!(all.items[0].id, b.id);
    }

    #[tokio::test]
    async fn mark_read_updates_counts_and_persists() {
        let path = temp_path("read");
        let store = NotificationStore::new(&path);
        let a = store
            .push("primary", Some("signal"), "<b>Signal A</b>\nBody", None)
            .await;
        let b = store
            .push("scalp", Some("signal"), "<b>Signal B</b>\nBody", None)
            .await;
        assert_eq!(
            store
                .mark_read(Some(&[a.id.clone()]), None, false)
                .await
                .unwrap(),
            1
        );
        let list = store.list(None, None, false, None, 50).await;
        assert_eq!(list.unread.primary, 0);
        assert_eq!(list.unread.scalp, 1);
        assert_eq!(store.mark_read(None, Some("scalp"), true).await.unwrap(), 1);
        let list = store.list(None, None, false, None, 50).await;
        assert_eq!(list.unread.total, 0);
        assert!(list.items.iter().all(|record| record.read));
        let reloaded = NotificationStore::new(&path);
        let list = reloaded.list(None, None, false, None, 50).await;
        assert_eq!(list.unread.total, 0);
        assert_eq!(list.items.len(), 2);
        assert_ne!(a.id, b.id);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mark_read_does_not_drop_concurrent_pushes() {
        use std::sync::Arc;
        use tokio::sync::Barrier;

        let path = temp_path("mark-concurrent");
        let store = Arc::new(NotificationStore::new(&path));
        // A large snapshot makes the atomic rewrite slow enough for a push to
        // land between mark_read dropping its lock and renaming the file.
        let body = "x".repeat(3000);
        for i in 0..1200 {
            store
                .push(
                    "primary",
                    Some("signal"),
                    &format!("<b>Seed {i}</b>\n{body}"),
                    None,
                )
                .await;
        }

        let barrier = Arc::new(Barrier::new(2));
        let mark_store = store.clone();
        let mark_barrier = barrier.clone();
        let mark_task = tokio::spawn(async move {
            mark_barrier.wait().await;
            let _ = mark_store.mark_read(None, None, true).await;
        });
        let push_store = store.clone();
        let push_barrier = barrier.clone();
        let push_task = tokio::spawn(async move {
            push_barrier.wait().await;
            for i in 0..60 {
                push_store
                    .push(
                        "primary",
                        Some("signal"),
                        &format!("<b>Concurrent {i}</b>\nNew body {i}"),
                        Some(&format!("concurrent-{i}")),
                    )
                    .await;
            }
        });
        mark_task.await.unwrap();
        push_task.await.unwrap();

        let reloaded = NotificationStore::new(&path);
        let list = reloaded.list(None, None, false, None, 500).await;
        for i in 0..60 {
            let signal_id = format!("concurrent-{i}");
            assert!(
                list.items
                    .iter()
                    .any(|record| record.signal_id.as_deref() == Some(signal_id.as_str())),
                "notification {signal_id} was lost from disk after concurrent mark_read/push"
            );
        }
    }

    #[tokio::test]
    async fn try_push_reports_failure_and_does_not_keep_unsaved_record() {
        let dir = tempfile::tempdir().unwrap();
        // A directory cannot be appended as a JSONL file.
        let store = NotificationStore::new(dir.path());
        let err = store
            .try_push("primary", Some("signal"), "<b>Unsaved</b>\nBody", None)
            .await
            .expect_err("broken store must return an error");
        assert!(err.contains("Không lưu"), "unexpected error: {err}");
        assert_eq!(store.list(None, None, false, None, 10).await.total, 0);
    }

    #[tokio::test]
    async fn mark_read_failure_keeps_memory_unread_and_retries() {
        let path = temp_path("mark-read-failure");
        let store = NotificationStore::new(&path);
        let rec = store
            .push("primary", Some("signal"), "<b>One</b>\nBody", None)
            .await;
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let err = store
            .mark_read(Some(&[rec.id.clone()]), None, false)
            .await
            .expect_err("rewrite must fail when path is a directory");
        assert!(err.contains("Không lưu"), "unexpected error: {err}");
        assert_eq!(
            store.list(None, None, false, None, 10).await.unread.primary,
            1,
            "failed mark_read must not mutate in-memory read state"
        );
        fs::remove_dir(&path).unwrap();
        assert_eq!(
            store
                .mark_read(Some(&[rec.id.clone()]), None, false)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store.list(None, None, false, None, 10).await.unread.primary,
            0
        );
    }
}
