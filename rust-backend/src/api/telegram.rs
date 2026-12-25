use super::AppState;
use crate::models::Signal;
use crate::signal_validation::validate_signal_levels;
use crate::telegram::TelegramNotifier;
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::Deserialize;
use serde_json::json;
use tracing::warn;

#[derive(Debug, Default, Deserialize)]
pub(super) struct TelegramTestPayload {
    #[serde(default)]
    token: Option<String>,
    #[serde(default, alias = "chatId")]
    chat_id: Option<String>,
}

/// Test gửi tin nhắn Telegram từ dashboard (dùng token/chatId gửi lên hoặc config).
pub(super) async fn trigger_test_telegram(
    State(state): State<AppState>,
    payload: Option<Json<TelegramTestPayload>>,
) -> impl IntoResponse {
    let config = state.config.read().await.clone();
    let request = payload.map(|Json(value)| value).unwrap_or_default();

    let token = request
        .token
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| config.telegram_bot_token.clone());
    let chat_id = request
        .chat_id
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| config.telegram_chat_id.clone());

    if token.trim().is_empty() || chat_id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "status": "error",
                "message": "Vui lòng cung cấp Telegram Bot Token và Chat ID trước khi test!"
            })),
        );
    }

    let notifier =
        TelegramNotifier::new(token, chat_id).with_notifications(state.notifications.clone());
    match notifier.send_test_ping().await {
        Ok(message) => (
            StatusCode::OK,
            Json(json!({ "status": "success", "message": message })),
        ),
        Err(err) => {
            warn!("⚠️ Telegram test gửi thất bại: {}", err);
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "status": "error",
                    "message": "Không gửi được Telegram. Kiểm tra token/chat ID và log server."
                })),
            )
        }
    }
}

/// Gửi một tín hiệu cụ thể lên Telegram (nút "View Telegram Alert" trên Dashboard).
/// Chấp nhận cả payload `{ signal, token, chatId }` và raw Signal JSON.
pub(super) async fn send_signal_telegram(
    State(state): State<AppState>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    let signal_value = payload
        .get("signal")
        .cloned()
        .unwrap_or_else(|| payload.clone());

    let signal: Signal = match serde_json::from_value(signal_value) {
        Ok(signal) => signal,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "status": "error",
                    "message": format!("Signal JSON không hợp lệ: {}", err)
                })),
            )
        }
    };

    let config = state.config.read().await.clone();

    // Endpoint này dùng để gửi tay: không bao giờ đẩy tín hiệu sai cấu trúc
    // entry/SL/TP lên Telegram.
    if let Err(reason) = validate_signal_levels(
        signal.signal_type,
        signal.entry_price,
        signal.stop_loss,
        signal.take_profit_1,
        signal.take_profit_2,
        config.min_risk_reward,
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "status": "error",
                "message": format!("Tín hiệu không hợp lệ, không gửi Telegram: {}", reason)
            })),
        );
    }

    let token = payload
        .get("token")
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&config.telegram_bot_token)
        .to_string();
    let chat_id = payload
        .get("chatId")
        .or_else(|| payload.get("chat_id"))
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&config.telegram_chat_id)
        .to_string();

    let notifier = if token == config.telegram_bot_token && chat_id == config.telegram_chat_id {
        state.telegram.read().await.clone()
    } else {
        TelegramNotifier::new(token, chat_id).with_notifications(state.notifications.clone())
    };

    match notifier.send_signal_alert(&signal).await {
        Ok(message_id) => (
            StatusCode::OK,
            Json(json!({
                "status": "success",
                "messageId": message_id
            })),
        ),
        Err(err) => {
            warn!("⚠️ Telegram send-signal thất bại: {}", err);
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "status": "error",
                    "message": "Không gửi được Telegram. Kiểm tra token/chat ID và log server."
                })),
            )
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionRequest {
    #[serde(default = "default_session")]
    session: crate::session_alerts::TradingSession,
}

fn default_session() -> crate::session_alerts::TradingSession {
    crate::session_alerts::TradingSession::NewYork
}

pub(super) async fn send_session_alert(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    use crate::session_alerts::{send_manual, DispatchError};
    let session = if body.is_empty() {
        default_session()
    } else {
        match serde_json::from_slice::<SessionRequest>(&body) {
            Ok(request) => request.session,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"Expected MORNING, LONDON or NEW_YORK"})),
                )
            }
        }
    };
    // Complete recording even if the HTTP caller disconnects during delivery.
    match tokio::spawn(async move { send_manual(&state, session).await }).await {
        Ok(Ok((key, id))) => (
            StatusCode::OK,
            Json(json!({"status":"sent","messageId":id,"session":session.code(),"key":key})),
        ),
        Ok(Err(DispatchError::Conflict(reason))) => {
            (StatusCode::CONFLICT, Json(json!({"error":reason})))
        }
        Ok(Err(DispatchError::Telegram)) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":"Telegram delivery failed"})),
        ),
        Ok(Err(DispatchError::Persistence(id))) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"Sent but state save failed. Do not resend.","messageId":id})),
        ),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"Delivery status unknown"})),
        ),
    }
}

#[cfg(test)]
mod session_request_tests {
    use super::SessionRequest;

    #[test]
    fn defaults_to_new_york_and_accepts_only_known_sessions() {
        let parse =
            |body: &str| serde_json::from_str::<SessionRequest>(body).map(|r| r.session.code());
        assert_eq!(parse("{}").unwrap(), "NEW_YORK");
        for code in ["MORNING", "LONDON", "NEW_YORK"] {
            assert_eq!(parse(&format!(r#"{{"session":"{code}"}}"#)).unwrap(), code);
        }
        assert!(parse(r#"{"session":"NYSE"}"#).is_err());
        assert!(parse(r#"{"sesion":"LONDON"}"#).is_err());
    }
}
