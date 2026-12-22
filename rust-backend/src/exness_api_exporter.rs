//! Read-only Exness Trading API sidecar exporter (REST candles + WebSocket ticks).

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use chrono::{TimeZone, Utc};
use ed25519_dalek::pkcs8::DecodePrivateKey;
use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch, RwLock};
use tokio::time::sleep;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tracing::{info, warn};

pub const EMPTY_BODY_SHA256_B64URL: &str = "47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU";
pub const DEFAULT_SYMBOL: &str = "XAUUSD";
const USER_AGENT: &str = "xauusd-exness-api-exporter-rust/1.0 (read-only)";
const CANDLE_MIN_INTERVAL_MS: i64 = 650;

pub struct ExporterCredentials {
    pub env_file: PathBuf,
    pub api_key: String,
    pub account_id: String,
    pub discovery_origin: String,
    pub signing_key: SigningKey,
    pub symbol: String,
}

pub struct SignedExnHeaders {
    pub exn_api_key: String,
    pub exn_idempotency_key: String,
    pub exn_timestamp: String,
    pub exn_sign_version: String,
    pub exn_data: String,
    pub exn_sign: String,
    pub body_hash: String,
}

/// Parse the simple KEY=VALUE credentials env file (BOM/CRLF/comments/quotes/multiline PEM).
pub fn parse_env_file(text: &str) -> HashMap<String, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.lines().collect();
    let mut env = HashMap::new();
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index].trim();
        index += 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((raw_key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }
        let trimmed_value = raw_value.trim();
        let value = if trimmed_value.len() >= 2
            && ((trimmed_value.starts_with('"') && trimmed_value.ends_with('"'))
                || (trimmed_value.starts_with('\'') && trimmed_value.ends_with('\'')))
        {
            trimmed_value[1..trimmed_value.len() - 1].to_string()
        } else if let Some(quote) = trimmed_value
            .chars()
            .next()
            .filter(|c| *c == '"' || *c == '\'')
        {
            // Quoted value spanning multiple lines (closing quote on a later line).
            let mut acc = trimmed_value[1..].to_string();
            while index < lines.len() {
                let next = lines[index].trim();
                index += 1;
                if let Some(stripped) = next.strip_suffix(quote) {
                    acc.push('\n');
                    acc.push_str(stripped);
                    break;
                }
                acc.push('\n');
                acc.push_str(next);
            }
            acc
        } else {
            let mut acc = trimmed_value.to_string();
            if acc.starts_with("-----BEGIN") && !acc.contains("-----END") {
                while index < lines.len() && !acc.contains("-----END") {
                    acc.push('\n');
                    acc.push_str(lines[index].trim());
                    index += 1;
                }
            }
            acc
        };
        env.insert(key.to_string(), value);
    }
    env
}

pub fn validate_https_origin(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("EXN_DISCOVERY_BASE_URL is missing".to_string());
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = reqwest::Url::parse(&candidate)
        .map_err(|_| "EXN_DISCOVERY_BASE_URL is not a valid URL".to_string())?;
    if url.scheme() != "https" {
        return Err("EXN_DISCOVERY_BASE_URL must use HTTPS".to_string());
    }
    if url.host_str().is_none() {
        return Err("EXN_DISCOVERY_BASE_URL must include a host".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("EXN_DISCOVERY_BASE_URL must not contain credentials".to_string());
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(
            "EXN_DISCOVERY_BASE_URL must be an HTTPS origin without path, query or fragment"
                .to_string(),
        );
    }
    Ok(url.origin().ascii_serialization())
}

/// Load an Ed25519 signing key from 128 hex chars (seed || public half) or PKCS#8 PEM.
pub fn parse_signing_key(text: &str) -> Result<SigningKey, String> {
    let input = text.trim().trim_start_matches('\u{feff}').trim();
    if input.starts_with("-----BEGIN PRIVATE KEY-----") {
        let base64_body: String = input
            .lines()
            .filter(|line| !line.trim().starts_with("-----"))
            .map(str::trim)
            .collect();
        let der = STANDARD
            .decode(base64_body)
            .map_err(|_| "Invalid PKCS#8 PEM Ed25519 private key".to_string())?;
        let key = SigningKey::from_pkcs8_der(&der)
            .map_err(|_| "Invalid PKCS#8 PEM Ed25519 private key".to_string())?;
        return Ok(key);
    }
    if input.len() != 128 || !input.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(
            "EXN_PRIVATE_KEY must be 128 hex characters or an unencrypted PKCS#8 PEM key"
                .to_string(),
        );
    }
    let raw = hex::decode(input).map_err(|_| "EXN_PRIVATE_KEY is not valid hex".to_string())?;
    if raw.len() != 64 {
        return Err("EXN_PRIVATE_KEY must decode to 64 bytes".to_string());
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&raw[..32]);
    let key = SigningKey::from_bytes(&seed);
    if key.verifying_key().to_bytes().as_slice() != &raw[32..] {
        return Err("Private key public half does not match its seed".to_string());
    }
    Ok(key)
}

pub fn load_credentials_from_text(
    text: &str,
    env_file: PathBuf,
) -> Result<ExporterCredentials, String> {
    let env = parse_env_file(text);
    let api_key = env.get("EXN_API_KEY").map(|v| v.trim()).unwrap_or("");
    if api_key.is_empty() {
        return Err("EXN_API_KEY is missing".to_string());
    }
    let account_id = env.get("EXN_ACCOUNT_ID").map(|v| v.trim()).unwrap_or("");
    if account_id.is_empty()
        || !account_id.bytes().all(|b| b.is_ascii_digit())
        || account_id.starts_with('0')
        || account_id.parse::<u64>().is_err()
    {
        return Err("EXN_ACCOUNT_ID must be a positive uint64 decimal string".to_string());
    }
    let discovery_raw = env
        .get("EXN_DISCOVERY_BASE_URL")
        .map(|v| v.trim())
        .unwrap_or("");
    let discovery_origin = validate_https_origin(discovery_raw)?;

    let mut private_key_text = env
        .get("EXN_PRIVATE_KEY")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    if private_key_text.is_empty() {
        if let Some(key_file) = env
            .get("EXN_PRIVATE_KEY_FILE")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            private_key_text = std::fs::read_to_string(key_file)
                .map_err(|_| "Could not read EXN_PRIVATE_KEY_FILE".to_string())?
                .trim_start_matches('\u{feff}')
                .trim()
                .to_string();
        }
    }
    if private_key_text.is_empty() {
        return Err("EXN_PRIVATE_KEY (or EXN_PRIVATE_KEY_FILE) is missing".to_string());
    }
    let signing_key = parse_signing_key(&private_key_text)?;
    let symbol = env
        .get("EXN_INSTRUMENT")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_SYMBOL)
        .to_string();

    Ok(ExporterCredentials {
        env_file,
        api_key: api_key.to_string(),
        account_id: account_id.to_string(),
        discovery_origin,
        signing_key,
        symbol,
    })
}

#[derive(Serialize)]
struct SignedPayload<'a> {
    api_key: &'a str,
    idempotency_key: &'a str,
    timestamp: i64,
    sign_version: u8,
    method: &'a str,
    path: &'a str,
    body_hash: &'a str,
}

pub fn build_signed_headers(
    api_key: &str,
    key: &SigningKey,
    method: &str,
    path_with_query: &str,
    body: &[u8],
    idempotency_key: &str,
    timestamp_ms: i64,
) -> SignedExnHeaders {
    let body_hash = URL_SAFE_NO_PAD.encode(Sha256::digest(body));
    let method_upper = method.to_ascii_uppercase();
    let payload = SignedPayload {
        api_key,
        idempotency_key,
        timestamp: timestamp_ms,
        sign_version: 1,
        method: &method_upper,
        path: path_with_query,
        body_hash: &body_hash,
    };
    let payload_bytes = serde_json::to_vec(&payload).expect("serialize signed payload");
    let signature = key.sign(&payload_bytes);
    SignedExnHeaders {
        exn_api_key: api_key.to_string(),
        exn_idempotency_key: idempotency_key.to_string(),
        exn_timestamp: timestamp_ms.to_string(),
        exn_sign_version: "1".to_string(),
        exn_data: URL_SAFE_NO_PAD.encode(&payload_bytes),
        exn_sign: URL_SAFE_NO_PAD.encode(signature.to_bytes()),
        body_hash,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TfSpec {
    pub tf: &'static str,
    pub secs: i64,
    pub want: usize,
    pub interval_secs: i64,
}

/// Fetch cadence: M15 15s, H1 30s, H4 5m, D1 15m, M1 60s.
pub const TF_SPECS: [TfSpec; 5] = [
    TfSpec {
        tf: "M15",
        secs: 15 * 60,
        want: 500,
        interval_secs: 15,
    },
    TfSpec {
        tf: "H1",
        secs: 60 * 60,
        want: 500,
        interval_secs: 30,
    },
    TfSpec {
        tf: "H4",
        secs: 4 * 60 * 60,
        want: 500,
        interval_secs: 300,
    },
    TfSpec {
        tf: "D1",
        secs: 24 * 60 * 60,
        want: 500,
        interval_secs: 900,
    },
    TfSpec {
        tf: "M1",
        secs: 60,
        want: 1000,
        interval_secs: 60,
    },
];

const QUERY_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

const SERVER_NAME: &str = "Exness-API";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExporterBar {
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    pub v: f64,
}

pub fn format_utc_timestamp(now_sec: i64) -> String {
    Utc.timestamp_opt(now_sec, 0)
        .single()
        .map(|dt| dt.format("%Y.%m.%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "1970.01.01 00:00:00".to_string())
}

fn iso_utc(sec: i64) -> String {
    Utc.timestamp_opt(sec, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S.000Z").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

pub fn last_closed_open(now_sec: i64, tf_secs: i64) -> i64 {
    now_sec.div_euclid(tf_secs.max(1)) * tf_secs.max(1) - tf_secs.max(1)
}

pub fn build_candles_path(
    account_id: &str,
    symbol: &str,
    tf: &str,
    want: usize,
    now_sec: i64,
    tf_secs: i64,
) -> String {
    let from = iso_utc(last_closed_open(now_sec, tf_secs));
    let symbol_enc = utf8_percent_encode(symbol, QUERY_ENCODE_SET);
    let tf_enc = utf8_percent_encode(tf, QUERY_ENCODE_SET);
    let from_enc = utf8_percent_encode(&from, QUERY_ENCODE_SET);
    let count = want.clamp(1, 1000);
    format!(
        "/v1/market-data/accounts/{account_id}/candles?instrument={symbol_enc}&price_type=bid&timeframe={tf_enc}&from={from_enc}&count=-{count}"
    )
}

pub fn parse_candles_response(
    json: &serde_json::Value,
    tf_secs: i64,
    want: usize,
    now_sec: i64,
) -> Vec<ExporterBar> {
    let Some(items) = json.get("candles").and_then(|value| value.as_array()) else {
        return Vec::new();
    };
    let round3 = |x: f64| (x * 1000.0).round() / 1000.0;
    let mut by_time: BTreeMap<i64, ExporterBar> = BTreeMap::new();
    for item in items {
        let Some(time_str) = item.get("time").and_then(|v| v.as_str()) else {
            continue;
        };
        let Ok(dt) = chrono::DateTime::parse_from_rfc3339(time_str) else {
            continue;
        };
        let t = dt.timestamp();
        if t <= 0 {
            continue;
        }
        let num = |key: &str| item.get(key).and_then(|v| v.as_f64());
        let (Some(o), Some(h), Some(l), Some(c)) =
            (num("open"), num("high"), num("low"), num("close"))
        else {
            continue;
        };
        if ![o, h, l, c].iter().all(|x| x.is_finite())
            || o <= 0.0
            || h <= 0.0
            || l <= 0.0
            || c <= 0.0
            || h < l
        {
            continue;
        }
        // Only closed bars: open time + timeframe must be <= now.
        if t + tf_secs > now_sec {
            continue;
        }
        let raw_volume = num("volume").unwrap_or(0.0);
        let volume = if raw_volume.is_finite() && raw_volume >= 0.0 {
            raw_volume.round()
        } else {
            0.0
        };
        by_time.insert(
            t,
            ExporterBar {
                t,
                o: round3(o),
                h: round3(h),
                l: round3(l),
                c: round3(c),
                v: volume,
            },
        );
    }
    let mut bars: Vec<ExporterBar> = by_time.into_values().collect();
    if want > 0 && bars.len() > want {
        let start = bars.len() - want;
        bars.drain(0..start);
    }
    bars
}

pub fn is_tf_due(last_success_sec: Option<i64>, interval_secs: i64, now_sec: i64) -> bool {
    last_success_sec
        .map(|last| now_sec - last >= interval_secs.max(1))
        .unwrap_or(true)
}

pub fn build_feed_payload(
    symbol: &str,
    now_sec: i64,
    tick: Option<(f64, f64, i64)>,
    bars: &BTreeMap<String, Vec<ExporterBar>>,
) -> serde_json::Value {
    let mut root = serde_json::Map::new();
    root.insert(
        "symbol".to_string(),
        serde_json::Value::String(symbol.to_string()),
    );
    root.insert(
        "server".to_string(),
        serde_json::Value::String(SERVER_NAME.to_string()),
    );
    root.insert(
        "updated_at".to_string(),
        serde_json::Value::String(format_utc_timestamp(now_sec)),
    );
    if let Some((bid, ask, time)) = tick {
        let mut tick_obj = serde_json::Map::new();
        tick_obj.insert("bid".to_string(), serde_json::json!(bid));
        tick_obj.insert("ask".to_string(), serde_json::json!(ask));
        tick_obj.insert("time".to_string(), serde_json::json!(time));
        root.insert("tick".to_string(), serde_json::Value::Object(tick_obj));
    }
    let mut timeframes = serde_json::Map::new();
    for name in ["M15", "H1", "H4", "D1"] {
        if let Some(tf_bars) = bars.get(name) {
            timeframes.insert(
                name.to_string(),
                serde_json::to_value(tf_bars).unwrap_or(serde_json::Value::Null),
            );
        }
    }
    root.insert(
        "timeframes".to_string(),
        serde_json::Value::Object(timeframes),
    );
    serde_json::Value::Object(root)
}

pub fn build_m1_payload(symbol: &str, now_sec: i64, bars: &[ExporterBar]) -> serde_json::Value {
    let mut root = serde_json::Map::new();
    root.insert(
        "symbol".to_string(),
        serde_json::Value::String(symbol.to_string()),
    );
    root.insert(
        "server".to_string(),
        serde_json::Value::String(SERVER_NAME.to_string()),
    );
    root.insert(
        "updated_at".to_string(),
        serde_json::Value::String(format_utc_timestamp(now_sec)),
    );
    root.insert(
        "bars".to_string(),
        serde_json::to_value(bars).unwrap_or(serde_json::Value::Null),
    );
    serde_json::Value::Object(root)
}

// ---------------------------------------------------------------------------
// HTTP client, Access Point cache, candles fetch
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ApiError {
    status: u16,
    message: String,
    retry_after_ms: u64,
}

impl ApiError {
    fn new(status: u16, message: impl Into<String>, retry_after_ms: u64) -> Self {
        Self {
            status,
            message: message.into(),
            retry_after_ms,
        }
    }

    fn retryable(&self) -> bool {
        self.status == 0 || self.status == 429 || self.status >= 500
    }
}

pub fn build_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|err| format!("Could not build HTTP client: {err}"))
}

fn truncate_for_log(text: &str, max: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(max).collect();
        out.push_str("...");
        out
    }
}

fn safe_error_detail(text: &str) -> String {
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(text) {
        let mut parts = Vec::new();
        for key in ["error_message", "code", "description"] {
            if let Some(value) = json.get(key) {
                let rendered = match value {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if !rendered.trim().is_empty() {
                    parts.push(rendered);
                }
            }
        }
        if !parts.is_empty() {
            return truncate_for_log(&parts.join(" "), 250);
        }
    }
    truncate_for_log(text, 200)
}

fn parse_retry_after_ms(headers: &reqwest::header::HeaderMap) -> u64 {
    let Some(raw) = headers.get("retry-after").and_then(|v| v.to_str().ok()) else {
        return 0;
    };
    let secs = raw.trim().parse::<f64>().unwrap_or(0.0);
    if secs.is_finite() && secs > 0.0 {
        ((secs * 1000.0).round() as u64).min(60_000)
    } else {
        0
    }
}

fn retry_delay_ms(err: &ApiError, attempt: u32) -> u64 {
    if err.retry_after_ms > 0 {
        err.retry_after_ms
    } else if err.status == 429 {
        1200
    } else {
        800 * u64::from(attempt.max(1))
    }
}

fn ensure_allowed_signed_host(host: &str, allowed_host: &str) -> Result<(), String> {
    if host != allowed_host {
        return Err("Refusing to send signed headers to an unexpected host".to_string());
    }
    match validate_https_origin(host) {
        Ok(normalized) if normalized == host => Ok(()),
        _ => Err("Refusing to send signed headers to an unexpected host".to_string()),
    }
}

fn is_exness_access_point_host(origin: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(origin) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "exness.com" || host.ends_with(".exness.com")
}

fn parse_candle_payload(
    json: &serde_json::Value,
    spec: &TfSpec,
    now_sec: i64,
) -> Result<Vec<ExporterBar>, String> {
    let bars = parse_candles_response(json, spec.secs, spec.want, now_sec);
    if bars.is_empty() {
        Err(format!("No closed {} bars returned", spec.tf))
    } else {
        Ok(bars)
    }
}

async fn signed_get_json(
    client: &reqwest::Client,
    host: &str,
    path_with_query: &str,
    creds: &ExporterCredentials,
    allowed_host: &str,
) -> Result<serde_json::Value, ApiError> {
    // Defence in depth: never attach signed headers to a host other than the expected
    // clean HTTPS origin (Gateway for discovery, current Access Point for account APIs).
    ensure_allowed_signed_host(host, allowed_host)
        .map_err(|message| ApiError::new(0, message, 0))?;
    let signed = build_signed_headers(
        &creds.api_key,
        &creds.signing_key,
        "GET",
        path_with_query,
        b"",
        "",
        Utc::now().timestamp_millis(),
    );
    let url = format!("{host}{path_with_query}");
    let response = client
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("EXN-API-KEY", &signed.exn_api_key)
        .header("EXN-IDEMPOTENCY-KEY", &signed.exn_idempotency_key)
        .header("EXN-TIMESTAMP", &signed.exn_timestamp)
        .header("EXN-SIGN-VERSION", &signed.exn_sign_version)
        .header("EXN-DATA", &signed.exn_data)
        .header("EXN-SIGN", &signed.exn_sign)
        .send()
        .await
        .map_err(|err| {
            let detail = if err.is_timeout() {
                "request timeout".to_string()
            } else {
                truncate_for_log(&err.to_string(), 180)
            };
            ApiError::new(0, format!("Network error: {detail}"), 0)
        })?;
    let status = response.status();
    let retry_after_ms = parse_retry_after_ms(response.headers());
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = safe_error_detail(&text);
        let message = if detail.is_empty() {
            format!("HTTP {}", status.as_u16())
        } else {
            format!("HTTP {} {}", status.as_u16(), detail)
        };
        return Err(ApiError::new(status.as_u16(), message, retry_after_ms));
    }
    serde_json::from_str(&text)
        .map_err(|_| ApiError::new(status.as_u16(), "Invalid JSON response", 0))
}

pub fn write_json_atomic(path: &Path, payload: &serde_json::Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("Could not create output dir: {err}"))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Invalid output path".to_string())?;
    let tmp = path.with_file_name(format!("{}.{}.tmp", file_name, std::process::id()));
    let bytes =
        serde_json::to_vec(payload).map_err(|err| format!("Could not serialize feed: {err}"))?;
    if let Err(err) = fs::write(&tmp, &bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not write temp feed file: {err}"));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not replace feed file: {err}"));
    }
    Ok(())
}

fn access_point_cache_path(cache_dir: &Path, account_id: &str) -> PathBuf {
    cache_dir.join(format!("access_point_{account_id}.json"))
}

pub fn load_cached_access_point(cache_dir: &Path, account_id: &str) -> Option<String> {
    let raw = fs::read_to_string(access_point_cache_path(cache_dir, account_id)).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if json.get("account_id").and_then(|v| v.as_str()) != Some(account_id) {
        return None;
    }
    let ap = json.get("access_point").and_then(|v| v.as_str())?;
    let normalized = validate_https_origin(ap).ok()?;
    if !ap.starts_with("https://") || !is_exness_access_point_host(&normalized) {
        return None;
    }
    Some(normalized)
}

pub fn save_access_point_cache(
    cache_dir: &Path,
    account_id: &str,
    access_point: &str,
) -> Result<(), String> {
    let normalized = validate_https_origin(access_point)?;
    if !is_exness_access_point_host(&normalized) {
        return Err("Access Point host must be an Exness domain".to_string());
    }
    let payload = serde_json::json!({
        "access_point": normalized,
        "account_id": account_id,
        "saved_at": Utc::now().to_rfc3339(),
    });
    write_json_atomic(&access_point_cache_path(cache_dir, account_id), &payload)
}

pub async fn resolve_access_point(
    client: &reqwest::Client,
    creds: &ExporterCredentials,
    cache_dir: &Path,
    force: bool,
) -> Result<String, String> {
    if !force {
        if let Some(cached) = load_cached_access_point(cache_dir, &creds.account_id) {
            return Ok(cached);
        }
    }
    let path = format!("/v1/trading/access-point?account_id={}", creds.account_id);
    let mut last_error = String::new();
    for attempt in 1..=3u32 {
        match signed_get_json(
            client,
            &creds.discovery_origin,
            &path,
            creds,
            &creds.discovery_origin,
        )
        .await
        {
            Ok(json) => {
                let ap_raw = json
                    .get("access_point")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "Discovery response missing access_point".to_string())?;
                let access_point = validate_https_origin(ap_raw)
                    .map_err(|err| format!("Invalid access_point in discovery response: {err}"))?;
                if !is_exness_access_point_host(&access_point) {
                    return Err(
                        "Invalid access_point in discovery response: host must be an Exness domain"
                            .to_string(),
                    );
                }
                if let Err(err) =
                    save_access_point_cache(cache_dir, &creds.account_id, &access_point)
                {
                    warn!("Could not write access point cache: {err}");
                }
                return Ok(access_point);
            }
            Err(err) => {
                let retryable = err.retryable();
                last_error = format!("Access Point discovery failed: {}", err.message);
                if !retryable || attempt == 3 {
                    break;
                }
                let delay = retry_delay_ms(&err, attempt).min(5000);
                warn!(
                    "Access Point discovery attempt {} failed; retrying in {}ms",
                    attempt, delay
                );
                sleep(Duration::from_millis(delay)).await;
            }
        }
    }
    Err(last_error)
}

async fn throttle_candle_request(last_candle_request_ms: &AtomicI64) {
    let now_ms = Utc::now().timestamp_millis();
    let last_ms = last_candle_request_ms.load(Ordering::Relaxed);
    let wait_ms = CANDLE_MIN_INTERVAL_MS - (now_ms - last_ms);
    if wait_ms > 0 {
        sleep(Duration::from_millis(wait_ms as u64)).await;
    }
    last_candle_request_ms.store(Utc::now().timestamp_millis(), Ordering::Relaxed);
}

pub async fn access_point_snapshot(access_point: &Arc<RwLock<String>>) -> String {
    access_point.read().await.clone()
}

pub async fn set_access_point(access_point: &Arc<RwLock<String>>, value: &str) {
    *access_point.write().await = value.to_string();
}

#[allow(clippy::too_many_arguments)]
pub async fn fetch_closed_bars(
    client: reqwest::Client,
    creds: Arc<ExporterCredentials>,
    access_point: Arc<RwLock<String>>,
    cache_dir: PathBuf,
    spec: TfSpec,
    now_sec: i64,
    last_candle_request_ms: Arc<AtomicI64>,
) -> Result<Vec<ExporterBar>, String> {
    let path = build_candles_path(
        &creds.account_id,
        &creds.symbol,
        spec.tf,
        spec.want,
        now_sec,
        spec.secs,
    );
    let mut current_ap = access_point_snapshot(&access_point).await;
    let mut rediscovered = false;
    let mut last_error: Option<String> = None;
    let mut attempts = 0u32;
    while attempts < 3 {
        attempts += 1;
        throttle_candle_request(&last_candle_request_ms).await;
        match signed_get_json(&client, &current_ap, &path, &creds, &current_ap).await {
            Ok(json) => match parse_candle_payload(&json, &spec, now_sec) {
                Ok(bars) => return Ok(bars),
                Err(message) => {
                    last_error = Some(message);
                    if attempts >= 3 {
                        break;
                    }
                    sleep(Duration::from_millis(800)).await;
                }
            },
            Err(err) => {
                if err.status == 403 && !rediscovered {
                    match resolve_access_point(&client, &creds, &cache_dir, true).await {
                        Ok(new_ap) => {
                            set_access_point(&access_point, &new_ap).await;
                            current_ap = new_ap;
                            rediscovered = true;
                            // Do not consume a request attempt; retry immediately with the new AP.
                            attempts = attempts.saturating_sub(1);
                            last_error = Some(err.message);
                            continue;
                        }
                        Err(rediscover_err) => {
                            last_error = Some(format!(
                                "{}; rediscovery failed: {}",
                                err.message, rediscover_err
                            ));
                            break;
                        }
                    }
                }
                let retryable = err.retryable();
                let delay_ms = retry_delay_ms(&err, attempts);
                last_error = Some(err.message);
                if !retryable || attempts >= 3 {
                    break;
                }
                sleep(Duration::from_millis(delay_ms)).await;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| format!("Failed to fetch {} candles", spec.tf)))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExporterTick {
    pub bid: f64,
    pub ask: f64,
    pub time: i64,
}

pub struct Exporter {
    pub creds: Arc<ExporterCredentials>,
    pub out_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub access_point: Arc<RwLock<String>>,
    pub bars: BTreeMap<String, Vec<ExporterBar>>,
    pub tick: Option<ExporterTick>,
    pub last_fetch: HashMap<&'static str, i64>,
    pub last_candle_request_ms: Arc<AtomicI64>,
}

impl Exporter {
    pub fn new(creds: ExporterCredentials, out_dir: PathBuf, cache_dir: PathBuf) -> Self {
        Self {
            creds: Arc::new(creds),
            out_dir,
            cache_dir,
            access_point: Arc::new(RwLock::new(String::new())),
            bars: BTreeMap::new(),
            tick: None,
            last_fetch: HashMap::new(),
            last_candle_request_ms: Arc::new(AtomicI64::new(0)),
        }
    }

    pub fn write_feed_files(&self, now_sec: i64) -> Result<(), String> {
        // Only publish the live bars feed once all four core timeframes are present,
        // so startup never exposes a partial (M15-only) feed to the backend.
        let has_full_feed = ["M15", "H1", "H4", "D1"]
            .iter()
            .all(|tf| self.bars.contains_key(*tf));
        if has_full_feed {
            let tick = self.tick.map(|t| (t.bid, t.ask, t.time));
            let payload = build_feed_payload(&self.creds.symbol, now_sec, tick, &self.bars);
            write_json_atomic(&self.out_dir.join("xauusd_bars.json"), &payload)?;
        }
        if let Some(m1_bars) = self.bars.get("M1") {
            let payload = build_m1_payload(&self.creds.symbol, now_sec, m1_bars);
            write_json_atomic(&self.out_dir.join("xauusd_m1.json"), &payload)?;
        }
        Ok(())
    }

    pub async fn refresh_due(&mut self, client: &reqwest::Client, now_sec: i64) -> usize {
        let mut updated = 0usize;
        for spec in TF_SPECS {
            let last = self.last_fetch.get(spec.tf).copied();
            if !is_tf_due(last, spec.interval_secs, now_sec) {
                continue;
            }
            let result = fetch_closed_bars(
                client.clone(),
                Arc::clone(&self.creds),
                Arc::clone(&self.access_point),
                self.cache_dir.clone(),
                spec,
                now_sec,
                Arc::clone(&self.last_candle_request_ms),
            )
            .await;
            match result {
                Ok(bars) => {
                    let count = bars.len();
                    let update = CandleUpdate {
                        spec,
                        bars,
                        fetched_at: now_sec,
                    };
                    if apply_candle_update(self, update) {
                        updated += 1;
                        info!("{} refreshed: {} closed bars", spec.tf, count);
                    } else {
                        self.last_fetch
                            .insert(spec.tf, now_sec - spec.interval_secs + 5);
                    }
                }
                Err(err) => {
                    warn!("{} refresh failed: {}", spec.tf, err);
                    // Retry a failed TF again after ~5 seconds without resetting the whole cadence.
                    self.last_fetch
                        .insert(spec.tf, now_sec - spec.interval_secs + 5);
                }
            }
        }
        if updated > 0 {
            let write_now = Utc::now().timestamp();
            if let Err(err) = self.write_feed_files(write_now) {
                warn!("Could not write feed files: {}", err);
            }
        }
        updated
    }
}

// ---------------------------------------------------------------------------
// WebSocket ticks, CLI options and daemon loop
// ---------------------------------------------------------------------------

type TickWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunOptions {
    pub env_file: Option<PathBuf>,
    pub out_dir: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub once: bool,
}

pub fn parse_run_options(args: &[String]) -> Result<RunOptions, String> {
    let mut opts = RunOptions::default();
    for arg in args {
        match arg.as_str() {
            "--once" => opts.once = true,
            _ if arg.starts_with("--env=") => {
                let value = &arg["--env=".len()..];
                if value.trim().is_empty() {
                    return Err("--env requires a path".to_string());
                }
                opts.env_file = Some(PathBuf::from(value));
            }
            _ if arg.starts_with("--out-dir=") => {
                let value = &arg["--out-dir=".len()..];
                if value.trim().is_empty() {
                    return Err("--out-dir requires a path".to_string());
                }
                opts.out_dir = Some(PathBuf::from(value));
            }
            _ if arg.starts_with("--cache-dir=") => {
                let value = &arg["--cache-dir=".len()..];
                if value.trim().is_empty() {
                    return Err("--cache-dir requires a path".to_string());
                }
                opts.cache_dir = Some(PathBuf::from(value));
            }
            other => return Err(format!("Unknown argument: {other}")),
        }
    }
    Ok(opts)
}

pub fn build_ws_url(access_point: &str, account_id: &str) -> Result<String, String> {
    let origin = validate_https_origin(access_point)?;
    let host = origin
        .strip_prefix("https://")
        .ok_or_else(|| "Access Point must use HTTPS".to_string())?;
    Ok(format!(
        "wss://{host}/v1/server-events/accounts/{account_id}/ws/ticks"
    ))
}

pub fn parse_tick_message(raw: &str, now_sec: i64) -> Option<ExporterTick> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let bid = value.get("bid").and_then(|v| v.as_f64())?;
    let ask = value.get("ask").and_then(|v| v.as_f64())?;
    if !bid.is_finite() || !ask.is_finite() || bid <= 0.0 || ask <= 0.0 {
        return None;
    }
    let time = value
        .get("timestamp")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp())
        .unwrap_or(now_sec);
    Some(ExporterTick { bid, ask, time })
}

fn sanitize_transport_error(err: impl std::fmt::Display) -> String {
    truncate_for_log(&err.to_string(), 200)
}

async fn connect_ticks(creds: &ExporterCredentials, access_point: &str) -> Result<TickWs, String> {
    let ws_path = format!("/v1/server-events/accounts/{}/ws/ticks", creds.account_id);
    let ws_url = build_ws_url(access_point, &creds.account_id)?;
    let signed = build_signed_headers(
        &creds.api_key,
        &creds.signing_key,
        "GET",
        &ws_path,
        b"",
        "",
        Utc::now().timestamp_millis(),
    );
    let mut request = ws_url
        .as_str()
        .into_client_request()
        .map_err(|err| format!("Invalid WebSocket URL: {}", sanitize_transport_error(err)))?;
    {
        let headers = request.headers_mut();
        let mut put = |name: &'static str, value: &str| -> Result<(), String> {
            let header_value = HeaderValue::from_str(value)
                .map_err(|_| "Invalid signed WebSocket header value".to_string())?;
            headers.insert(HeaderName::from_static(name), header_value);
            Ok(())
        };
        put("user-agent", USER_AGENT)?;
        put("exn-api-key", &signed.exn_api_key)?;
        put("exn-idempotency-key", &signed.exn_idempotency_key)?;
        put("exn-timestamp", &signed.exn_timestamp)?;
        put("exn-sign-version", &signed.exn_sign_version)?;
        put("exn-data", &signed.exn_data)?;
        put("exn-sign", &signed.exn_sign)?;
        headers.insert(
            HeaderName::from_static("sec-websocket-protocol"),
            HeaderValue::from_static("exness-ws-protocol"),
        );
    }
    connect_ws_with_timeout(request, Duration::from_secs(12)).await
}

async fn connect_ws_with_timeout(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
    timeout: Duration,
) -> Result<TickWs, String> {
    match tokio::time::timeout(timeout, connect_async(request)).await {
        Ok(Ok((ws, response))) => {
            if response.status()
                != tokio_tungstenite::tungstenite::http::StatusCode::SWITCHING_PROTOCOLS
            {
                return Err(format!(
                    "WebSocket handshake rejected: HTTP {}",
                    response.status().as_u16()
                ));
            }
            Ok(ws)
        }
        Ok(Err(err)) => Err(format!(
            "WebSocket handshake failed: {}",
            sanitize_transport_error(err)
        )),
        Err(_) => Err(format!(
            "WebSocket connect timed out after {}ms",
            timeout.as_millis()
        )),
    }
}

fn subscribe_message(symbol: &str) -> String {
    serde_json::json!({
        "id": format!("ticks-{}-{}", symbol, Utc::now().timestamp_millis()),
        "subscribe": {
            "event": "ticks",
            "instruments": [symbol],
            "send-last-ticks-on-subscribe": true
        }
    })
    .to_string()
}

async fn run_ws_session(
    mut ws: TickWs,
    creds: &ExporterCredentials,
    tx: &watch::Sender<Option<ExporterTick>>,
) {
    let subscribe = Message::Text(subscribe_message(&creds.symbol));
    match tokio::time::timeout(Duration::from_secs(12), ws.send(subscribe)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!("ticks subscribe failed: {}", sanitize_transport_error(err));
            return;
        }
        Err(_) => {
            warn!("ticks subscribe timed out");
            return;
        }
    }
    while let Some(message) = ws.next().await {
        match message {
            Ok(Message::Text(text)) => {
                if let Some(tick) = parse_tick_message(&text, Utc::now().timestamp()) {
                    if tx.send(Some(tick)).is_err() {
                        break;
                    }
                }
            }
            Ok(Message::Ping(payload)) => {
                let _ = ws.send(Message::Pong(payload)).await;
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(err) => {
                warn!(
                    "ticks WebSocket read error: {}",
                    sanitize_transport_error(err)
                );
                break;
            }
        }
    }
    let _ = ws.close(None).await;
}

fn spawn_tick_stream(
    creds: Arc<ExporterCredentials>,
    access_point: Arc<RwLock<String>>,
    tx: watch::Sender<Option<ExporterTick>>,
) {
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            if tx.receiver_count() == 0 {
                break;
            }
            // Re-read the shared Access Point on every reconnect so REST rediscovery propagates.
            let ap = access_point_snapshot(&access_point).await;
            let result = if ap.is_empty() {
                Err("Access Point not resolved yet".to_string())
            } else {
                connect_ticks(creds.as_ref(), &ap).await
            };
            match result {
                Ok(ws) => {
                    info!("ticks WebSocket connected");
                    backoff = Duration::from_secs(1);
                    run_ws_session(ws, creds.as_ref(), &tx).await;
                }
                Err(err) => {
                    warn!("ticks WebSocket connect failed: {}", err);
                }
            }
            if tx.receiver_count() == 0 {
                break;
            }
            info!("ticks WebSocket reconnecting in {}ms", backoff.as_millis());
            sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    });
}

async fn sample_tick(
    creds: &ExporterCredentials,
    access_point: &str,
    timeout: Duration,
) -> Option<ExporterTick> {
    let deadline = tokio::time::Instant::now() + timeout;
    let connect_remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if connect_remaining.is_zero() {
        return None;
    }
    let ws = match tokio::time::timeout(connect_remaining, connect_ticks(creds, access_point)).await
    {
        Ok(Ok(ws)) => ws,
        Ok(Err(err)) => {
            warn!("ticks sample connect failed: {}", err);
            return None;
        }
        Err(_) => {
            warn!("ticks sample connect timed out");
            return None;
        }
    };
    let (mut write, mut read) = ws.split();
    let subscribe_remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if subscribe_remaining.is_zero() {
        return None;
    }
    match tokio::time::timeout(
        subscribe_remaining,
        write.send(Message::Text(subscribe_message(&creds.symbol))),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!(
                "ticks sample subscribe failed: {}",
                sanitize_transport_error(err)
            );
            return None;
        }
        Err(_) => {
            warn!("ticks sample subscribe timed out");
            return None;
        }
    }
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, read.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Some(tick) = parse_tick_message(&text, Utc::now().timestamp()) {
                    let _ = write.send(Message::Close(None)).await;
                    return Some(tick);
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break,
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(err))) => {
                warn!("ticks sample read error: {}", sanitize_transport_error(err));
                break;
            }
            Err(_) => break,
        }
    }
    None
}

#[derive(Debug)]
pub struct TickCoalescer {
    debounce: Duration,
    latest: Option<ExporterTick>,
    deadline: Option<tokio::time::Instant>,
}

impl TickCoalescer {
    pub fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            latest: None,
            deadline: None,
        }
    }

    pub fn deadline(&self) -> Option<tokio::time::Instant> {
        self.deadline
    }

    pub fn on_tick(
        &mut self,
        tick: ExporterTick,
        now: tokio::time::Instant,
    ) -> Option<tokio::time::Instant> {
        self.latest = Some(tick);
        if self.deadline.is_none() {
            self.deadline = Some(now + self.debounce);
        }
        self.deadline
    }

    pub fn take_due(&mut self, now: tokio::time::Instant) -> Option<ExporterTick> {
        if self
            .deadline
            .map(|deadline| now >= deadline)
            .unwrap_or(false)
        {
            self.deadline = None;
            self.latest.take()
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct CandleUpdate {
    pub spec: TfSpec,
    pub bars: Vec<ExporterBar>,
    pub fetched_at: i64,
}

/// Apply a candle update, refusing a short partial response that would replace a longer history.
fn apply_candle_update(exporter: &mut Exporter, update: CandleUpdate) -> bool {
    let tf = update.spec.tf;
    let incoming_len = update.bars.len();
    if let Some(existing) = exporter.bars.get(tf) {
        if incoming_len < update.spec.want && existing.len() > incoming_len {
            warn!(
                "{} partial response ({} bars < want {}) — keeping previous {} bars",
                tf,
                incoming_len,
                update.spec.want,
                existing.len()
            );
            return false;
        }
    }
    exporter.bars.insert(tf.to_string(), update.bars);
    exporter.last_fetch.insert(tf, update.fetched_at);
    true
}

#[allow(clippy::too_many_arguments)]
fn spawn_candle_loop(
    client: reqwest::Client,
    creds: Arc<ExporterCredentials>,
    access_point: Arc<RwLock<String>>,
    cache_dir: PathBuf,
    last_candle_request_ms: Arc<AtomicI64>,
    tx: mpsc::Sender<CandleUpdate>,
) {
    tokio::spawn(async move {
        let mut last_fetch: HashMap<&'static str, i64> = HashMap::new();
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if tx.is_closed() {
                break;
            }
            let now = Utc::now().timestamp();
            for spec in TF_SPECS {
                if tx.is_closed() {
                    return;
                }
                let last = last_fetch.get(spec.tf).copied();
                if !is_tf_due(last, spec.interval_secs, now) {
                    continue;
                }
                let result = fetch_closed_bars(
                    client.clone(),
                    Arc::clone(&creds),
                    Arc::clone(&access_point),
                    cache_dir.clone(),
                    spec,
                    now,
                    Arc::clone(&last_candle_request_ms),
                )
                .await;
                match result {
                    Ok(bars) => {
                        let count = bars.len();
                        let fetched_at = Utc::now().timestamp();
                        if tx
                            .send(CandleUpdate {
                                spec,
                                bars,
                                fetched_at,
                            })
                            .await
                            .is_err()
                        {
                            return;
                        }
                        last_fetch.insert(spec.tf, now);
                        info!("{} refreshed: {} closed bars", spec.tf, count);
                    }
                    Err(err) => {
                        warn!("{} refresh failed: {}", spec.tf, err);
                        last_fetch.insert(spec.tf, now - spec.interval_secs + 5);
                    }
                }
            }
        }
    });
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

async fn run_daemon_loop(
    exporter: &mut Exporter,
    mut candle_rx: mpsc::Receiver<CandleUpdate>,
    mut tick_rx: watch::Receiver<Option<ExporterTick>>,
    heartbeat_period: Duration,
    tick_debounce: Duration,
    shutdown: impl std::future::Future<Output = ()>,
) {
    tokio::pin!(shutdown);
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + heartbeat_period,
        heartbeat_period,
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut coalescer = TickCoalescer::new(tick_debounce);
    let mut tick_channel_open = true;
    let mut candle_channel_open = true;
    loop {
        let next_deadline = coalescer.deadline();
        tokio::select! {
            maybe_update = candle_rx.recv(), if candle_channel_open => {
                match maybe_update {
                    Some(update) => {
                        if apply_candle_update(exporter, update) {
                            let now = Utc::now().timestamp();
                            if let Err(err) = exporter.write_feed_files(now) {
                                warn!("Could not write feed files: {}", err);
                            }
                        }
                    }
                    None => {
                        candle_channel_open = false;
                    }
                }
            }
            changed = tick_rx.changed(), if tick_channel_open => {
                if changed.is_ok() {
                    if let Some(tick) = *tick_rx.borrow_and_update() {
                        coalescer.on_tick(tick, tokio::time::Instant::now());
                    }
                } else {
                    tick_channel_open = false;
                }
            }
            _ = sleep_until_opt(next_deadline), if next_deadline.is_some() => {
                let now_i = tokio::time::Instant::now();
                if let Some(tick) = coalescer.take_due(now_i) {
                    exporter.tick = Some(tick);
                    let now = Utc::now().timestamp();
                    if let Err(err) = exporter.write_feed_files(now) {
                        warn!("Could not write feed files: {}", err);
                    }
                }
            }
            _ = heartbeat.tick() => {
                let now = Utc::now().timestamp();
                if let Err(err) = exporter.write_feed_files(now) {
                    warn!("Heartbeat write failed: {}", err);
                }
            }
            _ = &mut shutdown => {
                info!("shutdown signal received");
                break;
            }
        }
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn default_env_file() -> PathBuf {
    home_dir()
        .map(|home| home.join(".exness").join("api.env"))
        .unwrap_or_else(|| PathBuf::from(".exness/api.env"))
}

fn default_cache_dir() -> PathBuf {
    home_dir()
        .map(|home| home.join(".exness"))
        .unwrap_or_else(|| PathBuf::from(".exness"))
}

fn default_out_dir() -> PathBuf {
    if cfg!(target_os = "windows") {
        PathBuf::from(r"C:\mt5-jason\MQL5\Files")
    } else {
        PathBuf::from("/mnt/c/mt5-jason/MQL5/Files")
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

fn ensure_once_feed_complete(exporter: &Exporter) -> Result<(), String> {
    let missing: Vec<&str> = ["M15", "H1", "H4", "D1"]
        .into_iter()
        .filter(|tf| exporter.bars.get(*tf).map(Vec::is_empty).unwrap_or(true))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Incomplete candle feed; missing: {}",
            missing.join(", ")
        ))
    }
}

pub async fn run(options: RunOptions) -> Result<(), String> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .compact()
        .with_target(false)
        .try_init();

    let env_file = options
        .env_file
        .or_else(|| std::env::var_os("EXNESS_API_ENV_FILE").map(PathBuf::from))
        .unwrap_or_else(default_env_file);
    let env_text = fs::read_to_string(&env_file).map_err(|_| {
        format!(
            "Credentials file not found or unreadable: {}",
            env_file.display()
        )
    })?;
    let creds = load_credentials_from_text(&env_text, env_file)?;
    let out_dir = options
        .out_dir
        .or_else(|| std::env::var_os("EXNESS_API_OUT_DIR").map(PathBuf::from))
        .unwrap_or_else(default_out_dir);
    let cache_dir = options
        .cache_dir
        .or_else(|| std::env::var_os("EXNESS_API_CACHE_DIR").map(PathBuf::from))
        .unwrap_or_else(default_cache_dir);
    let client = build_http_client()?;
    let mut exporter = Exporter::new(creds, out_dir, cache_dir);
    let access_point =
        resolve_access_point(&client, exporter.creds.as_ref(), &exporter.cache_dir, false).await?;
    set_access_point(&exporter.access_point, &access_point).await;
    info!(
        "started: account={} symbol={} out={} once={}",
        exporter.creds.account_id,
        exporter.creds.symbol,
        exporter.out_dir.display(),
        options.once
    );

    if options.once {
        let now = Utc::now().timestamp();
        let _ = exporter.refresh_due(&client, now).await;
        ensure_once_feed_complete(&exporter)?;
        let current_ap = access_point_snapshot(&exporter.access_point).await;
        if let Some(tick) =
            sample_tick(exporter.creds.as_ref(), &current_ap, Duration::from_secs(6)).await
        {
            exporter.tick = Some(tick);
        }
        let now2 = Utc::now().timestamp();
        exporter.write_feed_files(now2)?;
        let counts = ["M15", "H1", "H4", "D1", "M1"]
            .iter()
            .map(|tf| {
                format!(
                    "{}={}",
                    tf,
                    exporter.bars.get(*tf).map(Vec::len).unwrap_or(0)
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        info!(
            "once complete: {} (tick={})",
            counts,
            exporter.tick.is_some()
        );
        return Ok(());
    }

    let (tick_tx, tick_rx) = watch::channel::<Option<ExporterTick>>(None);
    spawn_tick_stream(
        Arc::clone(&exporter.creds),
        Arc::clone(&exporter.access_point),
        tick_tx,
    );
    let (candle_tx, candle_rx) = mpsc::channel::<CandleUpdate>(32);
    spawn_candle_loop(
        client.clone(),
        Arc::clone(&exporter.creds),
        Arc::clone(&exporter.access_point),
        exporter.cache_dir.clone(),
        Arc::clone(&exporter.last_candle_request_ms),
        candle_tx,
    );
    run_daemon_loop(
        &mut exporter,
        candle_rx,
        tick_rx,
        Duration::from_secs(10),
        Duration::from_millis(200),
        shutdown_signal(),
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use ed25519_dalek::SigningKey;
    use std::collections::{BTreeMap, HashMap};
    use std::path::PathBuf;

    const TEST_PRIVATE_KEY_HEX: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const TEST_PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIJ1hsZ3v/VpguoRK9JLsLMREScVpezJpGXA7rAMcrn9g\n-----END PRIVATE KEY-----";
    const EXPECTED_EXN_DATA: &str = "eyJhcGlfa2V5IjoiZXhuc2stc3ludGhldGljLWV4YW1wbGUiLCJpZGVtcG90ZW5jeV9rZXkiOiIiLCJ0aW1lc3RhbXAiOjE3NzM2NTYwNzAxMjMsInNpZ25fdmVyc2lvbiI6MSwibWV0aG9kIjoiR0VUIiwicGF0aCI6Ii92MS90cmFkaW5nL2FjY2Vzcy1wb2ludD9hY2NvdW50X2lkPTEyMzQ1NiIsImJvZHlfaGFzaCI6IjQ3REVRcGo4SEJTYS1fVEltVy01SkNldVFlUmttNU5NcEpXWkczaFN1RlUifQ";
    const EXPECTED_EXN_SIGN: &str =
        "l-H_Acia8YoTjKFMg-3fon3NOEX8TalNVA7c01DQ9dHb7pVBJC4y06qC-DbpETzh1KToiOprqEV6uzN3t69ICQ";
    const EMPTY_BODY_HASH: &str = "47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU";

    #[test]
    fn test_signing_matches_official_vector_hex_and_pem() {
        let path = "/v1/trading/access-point?account_id=123456";
        for key_text in [TEST_PRIVATE_KEY_HEX, TEST_PRIVATE_KEY_PEM] {
            let key: SigningKey = parse_signing_key(key_text).expect("valid Ed25519 key");
            let headers: SignedExnHeaders = build_signed_headers(
                "exnsk-synthetic-example",
                &key,
                "GET",
                path,
                b"",
                "",
                1773656070123,
            );
            assert_eq!(headers.exn_api_key, "exnsk-synthetic-example");
            assert_eq!(headers.exn_idempotency_key, "");
            assert_eq!(headers.exn_timestamp, "1773656070123");
            assert_eq!(headers.exn_sign_version, "1");
            assert_eq!(headers.exn_data, EXPECTED_EXN_DATA);
            assert_eq!(headers.exn_sign, EXPECTED_EXN_SIGN);
            assert_eq!(headers.body_hash, EMPTY_BODY_HASH);
        }
    }

    #[test]
    fn test_parse_env_file_handles_bom_crlf_comments_quotes_and_multiline_pem() {
        let text = "\u{feff}# comment\r\nEXN_API_KEY=\"exnsk-test-value\"\r\nEXN_ACCOUNT_ID=28000184816\r\nEXN_DISCOVERY_BASE_URL=api.exness.com\r\nEXN_PRIVATE_KEY=-----BEGIN PRIVATE KEY-----\r\nMC4CAQAwBQYDK2VwBCIEIJ1hsZ3v/VpguoRK9JLsLMREScVpezJpGXA7rAMcrn9g\r\n-----END PRIVATE KEY-----\r\nEXN_INSTRUMENT='XAUUSD'\r\n";
        let env: HashMap<String, String> = parse_env_file(text);
        assert_eq!(
            env.get("EXN_API_KEY").map(String::as_str),
            Some("exnsk-test-value")
        );
        assert_eq!(
            env.get("EXN_ACCOUNT_ID").map(String::as_str),
            Some("28000184816")
        );
        assert_eq!(
            env.get("EXN_DISCOVERY_BASE_URL").map(String::as_str),
            Some("api.exness.com")
        );
        assert_eq!(
            env.get("EXN_INSTRUMENT").map(String::as_str),
            Some("XAUUSD")
        );
        let pem = env.get("EXN_PRIVATE_KEY").expect("pem value");
        assert!(pem.starts_with("-----BEGIN PRIVATE KEY-----\n"));
        assert!(pem.ends_with("\n-----END PRIVATE KEY-----"));
        assert!(pem.contains("MC4CAQAwBQYDK2VwBCIEIJ1hsZ3v"));
    }

    #[test]
    fn test_load_credentials_from_text_normalizes_bare_host_and_supports_key_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key_file = dir.path().join("private.pem");
        std::fs::write(&key_file, TEST_PRIVATE_KEY_PEM).expect("write key file");
        let text = format!(
            "EXN_API_KEY=exnsk-test-value\nEXN_ACCOUNT_ID=28000184816\nEXN_DISCOVERY_BASE_URL=api.exness.com/\nEXN_PRIVATE_KEY_FILE={}\n",
            key_file.display()
        );
        let creds =
            load_credentials_from_text(&text, PathBuf::from("api.env")).expect("valid creds");
        assert_eq!(creds.account_id, "28000184816");
        assert_eq!(creds.discovery_origin, "https://api.exness.com");
        assert_eq!(creds.symbol, "XAUUSD");
        assert_eq!(creds.api_key, "exnsk-test-value");
        // Key file loaded and usable for signing the official vector.
        let headers = build_signed_headers(
            "exnsk-synthetic-example",
            &creds.signing_key,
            "GET",
            "/v1/trading/access-point?account_id=123456",
            b"",
            "",
            1773656070123,
        );
        assert_eq!(headers.exn_data, EXPECTED_EXN_DATA);
        assert_eq!(headers.exn_sign, EXPECTED_EXN_SIGN);
    }

    #[test]
    fn test_load_credentials_errors_are_clear_and_do_not_leak_secrets() {
        let secret = "exnsk-super-secret-value-123";
        let base = format!(
            "EXN_API_KEY={secret}\nEXN_ACCOUNT_ID=28000184816\nEXN_DISCOVERY_BASE_URL=https://api.exness.com\n"
        );
        // Missing private key.
        let err = load_credentials_from_text(&base, PathBuf::from("api.env"))
            .err()
            .expect("missing key");
        assert!(err.contains("EXN_PRIVATE_KEY"), "err={err}");
        assert!(!err.contains(secret), "secret leaked in error: {err}");

        // Invalid account id.
        let bad_account = format!("{base}EXN_PRIVATE_KEY={TEST_PRIVATE_KEY_HEX}\n")
            .replace("EXN_ACCOUNT_ID=28000184816", "EXN_ACCOUNT_ID=not-a-number");
        let err = load_credentials_from_text(&bad_account, PathBuf::from("api.env"))
            .err()
            .expect("bad account");
        assert!(err.contains("EXN_ACCOUNT_ID"), "err={err}");
        assert!(!err.contains(secret), "secret leaked in error: {err}");
        assert!(
            !err.contains(TEST_PRIVATE_KEY_HEX),
            "private key leaked in error: {err}"
        );

        // Non-HTTPS discovery origin rejected.
        let bad_scheme = format!(
            "EXN_API_KEY={secret}\nEXN_ACCOUNT_ID=28000184816\nEXN_DISCOVERY_BASE_URL=http://api.exness.com\nEXN_PRIVATE_KEY={TEST_PRIVATE_KEY_HEX}\n"
        );
        let err = load_credentials_from_text(&bad_scheme, PathBuf::from("api.env"))
            .err()
            .expect("http rejected");
        assert!(err.contains("HTTPS") || err.contains("https"), "err={err}");
        assert!(!err.contains(secret) && !err.contains(TEST_PRIVATE_KEY_HEX));

        // Discovery URL with path/query rejected.
        let bad_path = format!(
            "EXN_API_KEY={secret}\nEXN_ACCOUNT_ID=28000184816\nEXN_DISCOVERY_BASE_URL=https://api.exness.com/foo\nEXN_PRIVATE_KEY={TEST_PRIVATE_KEY_HEX}\n"
        );
        assert!(load_credentials_from_text(&bad_path, PathBuf::from("api.env")).is_err());
    }

    #[test]
    fn test_parse_signing_key_rejects_public_half_mismatch_and_bad_formats() {
        let mut bad = TEST_PRIVATE_KEY_HEX.as_bytes().to_vec();
        // The last hex character is part of the 32-byte public half; flip it.
        let last = bad.len() - 1;
        bad[last] = if bad[last] == b'a' { b'b' } else { b'a' };
        let bad = String::from_utf8(bad).unwrap();
        let err = parse_signing_key(&bad)
            .err()
            .expect("mismatched public half");
        assert!(
            err.contains("public half") || err.contains("khóa"),
            "err={err}"
        );

        assert!(parse_signing_key("short").is_err());
        assert!(parse_signing_key("zzzz").is_err());
    }

    #[test]
    fn test_last_closed_open_and_candles_path() {
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let expected_last = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 15, 0)
            .unwrap()
            .timestamp();
        assert_eq!(last_closed_open(now, 15 * 60), expected_last);
        let path = build_candles_path("28000184816", "XAUUSD", "M15", 500, now, 15 * 60);
        assert_eq!(
            path,
            "/v1/market-data/accounts/28000184816/candles?instrument=XAUUSD&price_type=bid&timeframe=M15&from=2026-12-18T17%3A15%3A00.000Z&count=-500"
        );
        let m1_path = build_candles_path("28000184816", "XAUUSD", "M1", 1000, now, 60);
        assert!(
            m1_path.contains("timeframe=M1&from=2026-12-18T17%3A37%3A00.000Z&count=-1000"),
            "{m1_path}"
        );
        // count abs is capped at 1000
        let capped = build_candles_path("28000184816", "XAUUSD", "M1", 1500, now, 60);
        assert!(capped.ends_with("&count=-1000"), "{capped}");
        // D1 boundary: last closed daily bar opens 00:00 UTC of previous day.
        let d1_last = last_closed_open(now, 24 * 60 * 60);
        assert_eq!(
            d1_last,
            Utc.with_ymd_and_hms(2026, 12, 17, 0, 0, 0)
                .unwrap()
                .timestamp()
        );
    }

    #[test]
    fn test_parse_candles_response_filters_invalid_forming_duplicates_and_rounds() {
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let json = serde_json::json!({
            "candles": [
                // out of order (17:15 before 17:00)
                {"time":"2026-12-18T17:15:00+00:00","open":3645.7912,"high":3647.7229,"low":3644.2851,"close":3645.868123,"volume":2300.4},
                // duplicate timestamp (should collapse to one bar)
                {"time":"2026-12-18T17:15:00+00:00","open":3645.7912,"high":3647.7229,"low":3644.2851,"close":3645.868123,"volume":2300.4},
                // forming bar at 17:30 for M15 -> not closed at 17:38:37
                {"time":"2026-12-18T17:30:00+00:00","open":3646.0,"high":3648.0,"low":3645.0,"close":3647.0,"volume":999},
                // invalid high < low
                {"time":"2026-12-18T17:00:00+00:00","open":3644.0,"high":3640.0,"low":3645.0,"close":3644.0,"volume":10},
                // valid older bar
                {"time":"2026-12-18T17:00:00+00:00","open":3644.1234,"high":3645.0,"low":3643.0,"close":3644.5678,"volume":100.6},
                // invalid price
                {"time":"2026-12-18T16:45:00+00:00","open":0,"high":3640.0,"low":3639.0,"close":3640.0,"volume":1}
            ]
        });
        let all = parse_candles_response(&json, 15 * 60, 500, now);
        assert_eq!(all.len(), 2, "{all:?}");
        assert!(all[0].t < all[1].t, "bars must be sorted ascending");
        assert_eq!(
            all[0].t,
            Utc.with_ymd_and_hms(2026, 12, 18, 17, 0, 0)
                .unwrap()
                .timestamp()
        );
        assert!((all[0].o - 3644.123).abs() < 1e-9);
        assert!((all[0].h - 3645.0).abs() < 1e-9);
        assert!((all[0].l - 3643.0).abs() < 1e-9);
        assert!((all[0].c - 3644.568).abs() < 1e-9);
        assert_eq!(all[0].v, 101.0);
        assert_eq!(
            all[1].t,
            Utc.with_ymd_and_hms(2026, 12, 18, 17, 15, 0)
                .unwrap()
                .timestamp()
        );
        assert!((all[1].c - 3645.868).abs() < 1e-9);
        assert_eq!(all[1].v, 2300.0);

        let last_one = parse_candles_response(&json, 15 * 60, 1, now);
        assert_eq!(last_one.len(), 1);
        assert_eq!(last_one[0].t, all[1].t);

        // Invalid payload returns empty rather than panicking.
        let empty = parse_candles_response(&serde_json::json!({}), 900, 500, now);
        assert!(empty.is_empty());
    }

    #[test]
    fn test_is_tf_due_intervals() {
        assert!(is_tf_due(None, 15, 1_000));
        assert!(!is_tf_due(Some(1_000), 15, 1_014));
        assert!(is_tf_due(Some(1_000), 15, 1_015));
        assert!(is_tf_due(Some(1_000), 15, 1_100));
        assert!(!is_tf_due(Some(1_000), 60, 1_059));
        assert!(is_tf_due(Some(1_000), 60, 1_060));
    }

    #[test]
    fn test_feed_payload_matches_backend_contract() {
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let bar = ExporterBar {
            t: Utc
                .with_ymd_and_hms(2026, 12, 18, 17, 15, 0)
                .unwrap()
                .timestamp(),
            o: 3645.79,
            h: 3647.72,
            l: 3644.29,
            c: 3645.87,
            v: 2300.0,
        };
        let mut bars = BTreeMap::new();
        bars.insert("M15".to_string(), vec![bar.clone(), bar.clone()]);
        bars.insert("H1".to_string(), vec![bar.clone()]);
        bars.insert("H4".to_string(), vec![bar.clone()]);
        bars.insert("D1".to_string(), vec![bar.clone()]);
        bars.insert("M1".to_string(), vec![bar.clone()]);

        let payload = build_feed_payload("XAUUSD", now, Some((3650.1, 3650.3, now)), &bars);
        assert_eq!(payload["symbol"], "XAUUSD");
        assert_eq!(payload["server"], "Exness-API");
        assert_eq!(payload["updated_at"], "2026.12.18 17:38:37");
        assert_eq!(payload["tick"]["bid"], 3650.1);
        assert_eq!(payload["tick"]["ask"], 3650.3);
        assert_eq!(payload["tick"]["time"], now);
        assert!(
            payload["timeframes"].get("M1").is_none(),
            "M1 belongs in xauusd_m1.json"
        );
        let serialized = serde_json::to_string(&payload).unwrap();
        let parsed: crate::exness_feed::ExnessFile =
            serde_json::from_str(&serialized).expect("backend ExnessFile must parse payload");
        assert_eq!(parsed.symbol, "XAUUSD");
        assert_eq!(parsed.server, "Exness-API");
        assert_eq!(
            parsed.updated_at_utc().unwrap().to_rfc3339(),
            "2026-12-18T17:38:37+00:00"
        );
        assert_eq!(parsed.timeframes.get("M15").map(Vec::len), Some(2));
        assert_eq!(parsed.timeframes.get("H1").map(Vec::len), Some(1));
        assert_eq!(parsed.timeframes.get("H4").map(Vec::len), Some(1));
        assert_eq!(parsed.timeframes.get("D1").map(Vec::len), Some(1));
        assert_eq!(parsed.tick.as_ref().and_then(|t| t.mid()), Some(3650.2));

        let no_tick = build_feed_payload("XAUUSD", now, None, &bars);
        assert!(no_tick.get("tick").is_none());
    }

    #[test]
    fn test_build_m1_payload() {
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let bar = ExporterBar {
            t: now - 60,
            o: 1.0,
            h: 2.0,
            l: 0.5,
            c: 1.5,
            v: 10.0,
        };
        let payload = build_m1_payload("XAUUSD", now, std::slice::from_ref(&bar));
        assert_eq!(payload["symbol"], "XAUUSD");
        assert_eq!(payload["server"], "Exness-API");
        assert_eq!(payload["updated_at"], "2026.12.18 17:38:37");
        let bars_arr = payload["bars"].as_array().expect("bars array");
        assert_eq!(bars_arr.len(), 1);
        assert_eq!(bars_arr[0]["t"], now - 60);
        assert_eq!(bars_arr[0]["c"], 1.5);
    }

    #[test]
    fn test_validate_https_origin_and_access_point_rules() {
        assert_eq!(
            validate_https_origin("api.exness.com").unwrap(),
            "https://api.exness.com"
        );
        assert_eq!(
            validate_https_origin("https://api.exness.com/").unwrap(),
            "https://api.exness.com"
        );
        assert_eq!(
            validate_https_origin("https://ap-526243ef.exness.com").unwrap(),
            "https://ap-526243ef.exness.com"
        );
        for bad in [
            "",
            "http://api.exness.com",
            "https://api.exness.com/path",
            "https://api.exness.com?x=1",
            "https://user:pass@api.exness.com",
            "ftp://api.exness.com",
            "not a url",
        ] {
            assert!(validate_https_origin(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn test_access_point_cache_roundtrip_and_reject_bad_cache() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_cached_access_point(dir.path(), "28000184816").is_none());
        save_access_point_cache(dir.path(), "28000184816", "https://ap-526243ef.exness.com")
            .unwrap();
        assert_eq!(
            load_cached_access_point(dir.path(), "28000184816").as_deref(),
            Some("https://ap-526243ef.exness.com")
        );
        // Wrong account is rejected.
        assert!(load_cached_access_point(dir.path(), "999999").is_none());

        // Invalid cached URL (http or extra path) is rejected.
        std::fs::write(
            dir.path().join("access_point_28000184816.json"),
            r#"{"access_point":"http://ap-526243ef.exness.com","account_id":"28000184816"}"#,
        )
        .unwrap();
        assert!(load_cached_access_point(dir.path(), "28000184816").is_none());
        std::fs::write(
            dir.path().join("access_point_28000184816.json"),
            r#"{"access_point":"https://ap-526243ef.exness.com/evil","account_id":"28000184816"}"#,
        )
        .unwrap();
        assert!(load_cached_access_point(dir.path(), "28000184816").is_none());
        std::fs::write(
            dir.path().join("access_point_28000184816.json"),
            r#"{"access_point":"https://evil.example","account_id":"28000184816"}"#,
        )
        .unwrap();
        assert!(load_cached_access_point(dir.path(), "28000184816").is_none());
        std::fs::write(dir.path().join("access_point_28000184816.json"), "not-json").unwrap();
        assert!(load_cached_access_point(dir.path(), "28000184816").is_none());
    }

    #[test]
    fn test_write_json_atomic_leaves_no_tmp_and_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("sub").join("xauusd_bars.json");
        let first = serde_json::json!({"a": 1});
        write_json_atomic(&target, &first).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), r#"{"a":1}"#);
        let second = serde_json::json!({"a": 2, "b": [1, 2]});
        write_json_atomic(&target, &second).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(parsed, second);
        let leftovers: Vec<_> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    fn test_exporter(dir: &std::path::Path) -> Exporter {
        let creds_text = format!(
            "EXN_API_KEY=exnsk-test\nEXN_ACCOUNT_ID=28000184816\nEXN_DISCOVERY_BASE_URL=https://api.exness.com\nEXN_PRIVATE_KEY={TEST_PRIVATE_KEY_HEX}\n"
        );
        let creds = load_credentials_from_text(&creds_text, PathBuf::from("api.env")).unwrap();
        let mut exporter = Exporter::new(creds, dir.join("out"), dir.join("cache"));
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let bar = ExporterBar {
            t: now - 900,
            o: 1.0,
            h: 2.0,
            l: 0.5,
            c: 1.5,
            v: 10.0,
        };
        for name in ["M15", "H1", "H4", "D1", "M1"] {
            exporter.bars.insert(name.to_string(), vec![bar.clone()]);
        }
        exporter.tick = Some(ExporterTick {
            bid: 3650.1,
            ask: 3650.3,
            time: now,
        });
        exporter
    }

    #[test]
    fn test_exporter_write_feed_files_writes_bars_and_m1() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let exporter = test_exporter(dir.path());
        exporter.write_feed_files(now).unwrap();
        let bars_raw =
            std::fs::read_to_string(dir.path().join("out").join("xauusd_bars.json")).unwrap();
        let parsed: crate::exness_feed::ExnessFile = serde_json::from_str(&bars_raw).unwrap();
        assert_eq!(parsed.symbol, "XAUUSD");
        assert_eq!(parsed.server, "Exness-API");
        assert_eq!(parsed.timeframes.len(), 4);
        assert_eq!(parsed.tick.as_ref().and_then(|t| t.mid()), Some(3650.2));
        let m1_raw =
            std::fs::read_to_string(dir.path().join("out").join("xauusd_m1.json")).unwrap();
        let m1: serde_json::Value = serde_json::from_str(&m1_raw).unwrap();
        assert_eq!(m1["symbol"], "XAUUSD");
        assert_eq!(m1["bars"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_refresh_due_skips_all_when_not_due() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let mut exporter = test_exporter(dir.path());
        for spec in TF_SPECS {
            exporter.last_fetch.insert(spec.tf, now);
        }
        let client = build_http_client().unwrap();
        let updated = exporter.refresh_due(&client, now).await;
        assert_eq!(updated, 0);
        assert!(!dir.path().join("out").join("xauusd_bars.json").exists());
    }

    #[test]
    fn test_parse_run_options() {
        let defaults = parse_run_options(&[]).expect("defaults");
        assert!(!defaults.once);
        assert_eq!(defaults.env_file, None);
        assert_eq!(defaults.out_dir, None);
        assert_eq!(defaults.cache_dir, None);

        let args = vec![
            "--once".to_string(),
            "--env=/tmp/api.env".to_string(),
            "--out-dir=/tmp/out".to_string(),
            "--cache-dir=/tmp/cache".to_string(),
        ];
        let opts = parse_run_options(&args).expect("parsed");
        assert!(opts.once);
        assert_eq!(opts.env_file, Some(PathBuf::from("/tmp/api.env")));
        assert_eq!(opts.out_dir, Some(PathBuf::from("/tmp/out")));
        assert_eq!(opts.cache_dir, Some(PathBuf::from("/tmp/cache")));

        assert!(parse_run_options(&["--env=".to_string()]).is_err());
        assert!(parse_run_options(&["--out-dir=".to_string()]).is_err());
        assert!(parse_run_options(&["--wat".to_string()]).is_err());
    }

    #[test]
    fn test_build_ws_url_validates_origin() {
        assert_eq!(
            build_ws_url("https://ap-526243ef.exness.com", "28000184816").unwrap(),
            "wss://ap-526243ef.exness.com/v1/server-events/accounts/28000184816/ws/ticks"
        );
        assert!(build_ws_url("http://ap-526243ef.exness.com", "28000184816").is_err());
        assert!(build_ws_url("https://ap-526243ef.exness.com/extra", "28000184816").is_err());
        assert!(build_ws_url("https://ap-526243ef.exness.com?x=1", "28000184816").is_err());
    }

    #[test]
    fn test_tick_message_parse() {
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        assert!(parse_tick_message(r#"{"id":"probe-ticks-1","code":200}"#, now).is_none());
        assert!(parse_tick_message("not-json", now).is_none());
        assert!(parse_tick_message(
            r#"{"instrument":"XAUUSD","bid":0,"ask":3650.1,"timestamp":"2026-12-18T17:38:37Z"}"#,
            now
        )
        .is_none());
        assert!(parse_tick_message(
            r#"{"instrument":"XAUUSD","bid":3650.1,"ask":0,"timestamp":"2026-12-18T17:38:37Z"}"#,
            now
        )
        .is_none());
        assert!(parse_tick_message(r#"{"instrument":"XAUUSD","bid":3650.1}"#, now).is_none());

        let tick = parse_tick_message(
            r#"{"instrument":"XAUUSD","bid":3646.967,"ask":3647.167,"timestamp":"2026-12-18T17:34:57.192Z"}"#,
            now,
        )
        .expect("valid tick");
        assert!((tick.bid - 3646.967).abs() < 1e-9);
        assert!((tick.ask - 3647.167).abs() < 1e-9);
        assert_eq!(
            tick.time,
            Utc.with_ymd_and_hms(2026, 12, 18, 17, 34, 57)
                .unwrap()
                .timestamp()
        );

        // Missing/invalid timestamp falls back to provided now.
        let fallback = parse_tick_message(
            r#"{"instrument":"XAUUSD","bid":3646.0,"ask":3646.2,"timestamp":"bad"}"#,
            now,
        )
        .expect("fallback tick");
        assert_eq!(fallback.time, now);
    }

    #[tokio::test]
    async fn test_access_point_rotation_shared_with_tick_view() {
        let dir = tempfile::tempdir().unwrap();
        let exporter = test_exporter(dir.path());
        let tick_view = Arc::clone(&exporter.access_point);
        set_access_point(&exporter.access_point, "https://ap-old.exness.com").await;
        assert_eq!(
            access_point_snapshot(&tick_view).await,
            "https://ap-old.exness.com"
        );
        // REST rediscovery updates the same shared lock; a reconnect reading tick_view sees it.
        set_access_point(&exporter.access_point, "https://ap-new.exness.com").await;
        assert_eq!(
            access_point_snapshot(&tick_view).await,
            "https://ap-new.exness.com"
        );
    }

    #[test]
    fn test_tick_coalescer_debounces_and_keeps_latest() {
        let now = tokio::time::Instant::now();
        let mut coalescer = TickCoalescer::new(Duration::from_millis(200));
        assert!(coalescer.deadline().is_none());
        let t1 = ExporterTick {
            bid: 1.0,
            ask: 1.1,
            time: 1,
        };
        let t2 = ExporterTick {
            bid: 2.0,
            ask: 2.1,
            time: 2,
        };
        let deadline = coalescer.on_tick(t1, now).expect("deadline set");
        assert_eq!(deadline, now + Duration::from_millis(200));
        // A second tick within the window does not move the deadline, but replaces latest.
        let same_deadline = coalescer
            .on_tick(t2, now + Duration::from_millis(50))
            .unwrap();
        assert_eq!(same_deadline, deadline);
        assert!(coalescer
            .take_due(now + Duration::from_millis(199))
            .is_none());
        assert_eq!(
            coalescer.take_due(now + Duration::from_millis(200)),
            Some(t2)
        );
        assert!(coalescer.deadline().is_none());
        assert!(coalescer
            .take_due(now + Duration::from_millis(300))
            .is_none());
    }

    #[tokio::test]
    async fn test_watch_channel_keeps_latest_tick() {
        let (tx, mut rx) = tokio::sync::watch::channel::<Option<ExporterTick>>(None);
        let t1 = ExporterTick {
            bid: 1.0,
            ask: 1.1,
            time: 1,
        };
        let t2 = ExporterTick {
            bid: 2.0,
            ask: 2.1,
            time: 2,
        };
        tx.send(Some(t1)).unwrap();
        tx.send(Some(t2)).unwrap();
        assert!(rx.changed().await.is_ok());
        assert_eq!(*rx.borrow_and_update(), Some(t2));
    }

    #[tokio::test]
    async fn test_connect_ws_times_out_on_stalled_handshake() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move {
            let _socket = listener.accept().await;
            // Hold the TCP socket open without answering the HTTP upgrade.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let url = format!("ws://{addr}/v1/server-events/accounts/1/ws/ticks");
        let request = url.as_str().into_client_request().unwrap();
        let started = tokio::time::Instant::now();
        let err = connect_ws_with_timeout(request, Duration::from_millis(150))
            .await
            .err()
            .expect("stalled handshake must time out");
        assert!(err.contains("timed out"), "err={err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout took too long: {:?}",
            started.elapsed()
        );
        accept_task.abort();
    }

    #[tokio::test]
    async fn test_daemon_loop_handles_ticks_candles_and_heartbeat_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let mut exporter = test_exporter(dir.path());
        exporter.tick = None;
        exporter.bars.clear();
        let (candle_tx, candle_rx) = tokio::sync::mpsc::channel::<CandleUpdate>(8);
        let (tick_tx, tick_rx) = tokio::sync::watch::channel::<Option<ExporterTick>>(None);

        // Seed closed M15/H1/H4/D1 + M1 updates so the full feed can be written.
        let bar = ExporterBar {
            t: now - 900,
            o: 1.0,
            h: 2.0,
            l: 0.5,
            c: 1.5,
            v: 10.0,
        };
        let m1_bar = ExporterBar {
            t: now - 60,
            o: 1.0,
            h: 2.0,
            l: 0.5,
            c: 1.6,
            v: 11.0,
        };
        for spec in TF_SPECS.iter().take(4) {
            candle_tx
                .send(CandleUpdate {
                    spec: *spec,
                    bars: vec![bar.clone()],
                    fetched_at: now,
                })
                .await
                .unwrap();
        }
        candle_tx
            .send(CandleUpdate {
                spec: TF_SPECS[4],
                bars: vec![m1_bar],
                fetched_at: now,
            })
            .await
            .unwrap();
        // Queue two rapid ticks before the loop starts: only the latest should be written.
        tick_tx
            .send(Some(ExporterTick {
                bid: 1.0,
                ask: 1.1,
                time: now,
            }))
            .unwrap();
        tick_tx
            .send(Some(ExporterTick {
                bid: 2.0,
                ask: 2.1,
                time: now,
            }))
            .unwrap();

        let started = std::time::Instant::now();
        run_daemon_loop(
            &mut exporter,
            candle_rx,
            tick_rx,
            Duration::from_millis(60),
            Duration::from_millis(20),
            async {
                tokio::time::sleep(Duration::from_millis(180)).await;
            },
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(candle_tx);
        drop(tick_tx);

        let bars_raw =
            std::fs::read_to_string(dir.path().join("out").join("xauusd_bars.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&bars_raw).unwrap();
        assert_eq!(parsed["timeframes"]["M15"].as_array().unwrap().len(), 1);
        for tf in ["M15", "H1", "H4", "D1"] {
            assert_eq!(
                parsed["timeframes"][tf].as_array().unwrap().len(),
                1,
                "missing {tf}"
            );
        }
        assert_eq!(parsed["tick"]["bid"], 2.0);
        assert_eq!(parsed["tick"]["ask"], 2.1);
        let m1_raw =
            std::fs::read_to_string(dir.path().join("out").join("xauusd_m1.json")).unwrap();
        let m1: serde_json::Value = serde_json::from_str(&m1_raw).unwrap();
        assert_eq!(m1["bars"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_write_feed_files_requires_all_four_core_timeframes() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let mut exporter = test_exporter(dir.path());
        exporter.bars.clear();
        let bar = ExporterBar {
            t: now - 900,
            o: 1.0,
            h: 2.0,
            l: 0.5,
            c: 1.5,
            v: 10.0,
        };
        exporter.bars.insert("M15".to_string(), vec![bar.clone()]);
        exporter.write_feed_files(now).unwrap();
        assert!(
            !dir.path().join("out").join("xauusd_bars.json").exists(),
            "must not write partial bars file before all 4 core TFs exist"
        );
        for tf in ["H1", "H4"] {
            exporter.bars.insert(tf.to_string(), vec![bar.clone()]);
        }
        exporter.write_feed_files(now).unwrap();
        assert!(!dir.path().join("out").join("xauusd_bars.json").exists());
        exporter.bars.insert("D1".to_string(), vec![bar]);
        exporter.write_feed_files(now).unwrap();
        assert!(dir.path().join("out").join("xauusd_bars.json").exists());
    }

    #[test]
    fn test_parse_env_file_handles_quoted_multiline_pem() {
        let text = "EXN_PRIVATE_KEY=\"-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIJ1hsZ3v/VpguoRK9JLsLMREScVpezJpGXA7rAMcrn9g\n-----END PRIVATE KEY-----\"\n";
        let env = parse_env_file(text);
        assert_eq!(
            env.get("EXN_PRIVATE_KEY").map(String::as_str),
            Some(TEST_PRIVATE_KEY_PEM)
        );
    }

    #[test]
    fn test_load_credentials_key_file_strips_bom() {
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("private.pem");
        std::fs::write(&key_file, format!("\u{feff}{TEST_PRIVATE_KEY_PEM}")).unwrap();
        let text = format!(
            "EXN_API_KEY=exnsk-test\nEXN_ACCOUNT_ID=28000184816\nEXN_DISCOVERY_BASE_URL=api.exness.com\nEXN_PRIVATE_KEY_FILE={}\n",
            key_file.display()
        );
        let creds = load_credentials_from_text(&text, PathBuf::from("api.env")).unwrap();
        let headers = build_signed_headers(
            "exnsk-synthetic-example",
            &creds.signing_key,
            "GET",
            "/v1/trading/access-point?account_id=123456",
            b"",
            "",
            1773656070123,
        );
        assert_eq!(headers.exn_data, EXPECTED_EXN_DATA);
        assert_eq!(headers.exn_sign, EXPECTED_EXN_SIGN);
    }

    #[test]
    fn test_safe_error_detail_and_retry_after() {
        let detail = safe_error_detail(
            r#"{"error_message":"REQUEST_RATE_LIMIT","code":3015,"description":"Stop immediate retries","secret":"do-not-print"}"#,
        );
        assert!(detail.contains("REQUEST_RATE_LIMIT"), "{detail}");
        assert!(detail.contains("3015"), "{detail}");
        assert!(detail.contains("Stop immediate retries"), "{detail}");
        assert!(!detail.contains("do-not-print"), "{detail}");
        assert_eq!(
            safe_error_detail("<html>\n  bad   gateway </html>"),
            "<html> bad gateway </html>"
        );
        let long = safe_error_detail(&"x".repeat(500));
        assert!(long.ends_with("..."));
        assert!(long.len() <= 203);

        use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
        let mut headers = HeaderMap::new();
        assert_eq!(parse_retry_after_ms(&headers), 0);
        headers.insert(RETRY_AFTER, HeaderValue::from_static("2"));
        assert_eq!(parse_retry_after_ms(&headers), 2000);
        headers.insert(RETRY_AFTER, HeaderValue::from_static("0.5"));
        assert_eq!(parse_retry_after_ms(&headers), 500);
        headers.insert(RETRY_AFTER, HeaderValue::from_static("999"));
        assert_eq!(parse_retry_after_ms(&headers), 60000);
        headers.insert(RETRY_AFTER, HeaderValue::from_static("abc"));
        assert_eq!(parse_retry_after_ms(&headers), 0);
    }

    #[test]
    fn test_ensure_allowed_signed_host_and_exness_ap_domain() {
        assert!(
            ensure_allowed_signed_host("https://api.exness.com", "https://api.exness.com").is_ok()
        );
        assert!(
            ensure_allowed_signed_host("https://evil.example", "https://api.exness.com").is_err()
        );
        assert!(
            ensure_allowed_signed_host("http://api.exness.com", "http://api.exness.com").is_err()
        );
        assert!(ensure_allowed_signed_host(
            "https://api.exness.com/path",
            "https://api.exness.com/path"
        )
        .is_err());

        assert!(is_exness_access_point_host(
            "https://ap-526243ef.exness.com"
        ));
        assert!(is_exness_access_point_host("https://exness.com"));
        assert!(!is_exness_access_point_host("https://evil.example"));
        assert!(!is_exness_access_point_host(
            "https://exness.com.evil.example"
        ));
        assert!(!is_exness_access_point_host("not a url"));
    }

    #[test]
    fn test_parse_candle_payload_empty_is_error() {
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let err = parse_candle_payload(&serde_json::json!({"candles": []}), &TF_SPECS[0], now)
            .err()
            .expect("empty payload must be error");
        assert!(err.contains("No closed M15"), "{err}");
        let ok = parse_candle_payload(
            &serde_json::json!({
                "candles": [{"time":"2026-12-18T17:15:00+00:00","open":3645.0,"high":3646.0,"low":3644.0,"close":3645.5,"volume":10}]
            }),
            &TF_SPECS[0],
            now,
        )
        .expect("valid payload");
        assert_eq!(ok.len(), 1);
    }

    #[test]
    fn test_retry_delay_ms_rules() {
        let rate = ApiError::new(429, "rate", 2500);
        assert_eq!(retry_delay_ms(&rate, 1), 2500);
        let rate_no_header = ApiError::new(429, "rate", 0);
        assert_eq!(retry_delay_ms(&rate_no_header, 1), 1200);
        let server_attempt2 = ApiError::new(500, "server", 0);
        assert_eq!(retry_delay_ms(&server_attempt2, 2), 1600);
        let network_attempt1 = ApiError::new(0, "network", 0);
        assert_eq!(retry_delay_ms(&network_attempt1, 1), 800);
    }

    #[test]
    fn test_apply_candle_update_rejects_partial_shorter_history() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 17, 38, 37)
            .unwrap()
            .timestamp();
        let mut exporter = test_exporter(dir.path());
        let make_bar = |i: i64, c: f64| ExporterBar {
            t: 1_700_000_000 + i * 900,
            o: 1.0,
            h: 2.0,
            l: 0.5,
            c,
            v: 1.0,
        };
        exporter.bars.insert(
            "M15".to_string(),
            (0..500).map(|i| make_bar(i, 10.0)).collect(),
        );
        let partial = CandleUpdate {
            spec: TF_SPECS[0],
            bars: (0..10).map(|i| make_bar(i, 99.0)).collect(),
            fetched_at: now,
        };
        assert!(!apply_candle_update(&mut exporter, partial));
        assert_eq!(exporter.bars["M15"].len(), 500);
        assert_eq!(exporter.bars["M15"][499].c, 10.0);

        let full = CandleUpdate {
            spec: TF_SPECS[0],
            bars: (0..500).map(|i| make_bar(i, 20.0)).collect(),
            fetched_at: now + 1,
        };
        assert!(apply_candle_update(&mut exporter, full));
        assert_eq!(exporter.bars["M15"].len(), 500);
        assert_eq!(exporter.bars["M15"][499].c, 20.0);

        // Initial partial data is accepted when there is no longer history to protect.
        exporter.bars.remove("H1");
        let initial_partial = CandleUpdate {
            spec: TF_SPECS[1],
            bars: vec![make_bar(0, 30.0)],
            fetched_at: now,
        };
        assert!(apply_candle_update(&mut exporter, initial_partial));
        assert_eq!(exporter.bars["H1"].len(), 1);
    }

    #[test]
    fn test_ensure_once_feed_complete_requires_core_tfs() {
        let dir = tempfile::tempdir().unwrap();
        let mut exporter = test_exporter(dir.path());
        exporter.bars.clear();
        let err = ensure_once_feed_complete(&exporter)
            .err()
            .expect("empty feed must fail");
        assert!(err.contains("M15"), "{err}");
        assert!(err.contains("D1"), "{err}");
        let bar = ExporterBar {
            t: 1,
            o: 1.0,
            h: 2.0,
            l: 0.5,
            c: 1.5,
            v: 1.0,
        };
        exporter.bars.insert("M15".to_string(), vec![bar.clone()]);
        exporter.bars.insert("H1".to_string(), vec![bar.clone()]);
        exporter.bars.insert("H4".to_string(), vec![bar.clone()]);
        let err = ensure_once_feed_complete(&exporter)
            .err()
            .expect("missing D1 must fail");
        assert!(err.contains("D1"), "{err}");
        exporter.bars.insert("D1".to_string(), vec![bar]);
        assert!(ensure_once_feed_complete(&exporter).is_ok());
    }
}
