use postbox_core::Provider;
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum HubError {
    #[error("invalid_url")]
    InvalidUrl,
    #[error("insecure_url")]
    InsecureUrl,
    #[error("invalid_token")]
    InvalidToken,
    #[error("invalid_id")]
    InvalidId,
    #[error("invalid_team")]
    InvalidTeam,
    #[error("invalid_client_id")]
    InvalidClientId,
    #[error("invalid_send")]
    InvalidSend,
    #[error("invalid_boundary")]
    InvalidBoundary,
    #[error("file_too_large")]
    FileTooLarge,
    #[error("bad_response")]
    BadResponse,
    #[error("duplicate_id")]
    DuplicateId,
    #[error("bad_provider")]
    BadProvider,
    #[error("wrong_chat")]
    WrongChat,
    #[error("no_incoming_message")]
    NoIncomingMessage,
    #[error("event_too_large")]
    EventTooLarge,
    #[error("bad_event_id")]
    BadEventId,
    #[error("response_too_large")]
    ResponseTooLarge,
    #[error("partial_media")]
    PartialMedia,
    #[error("send_not_confirmed")]
    SendNotConfirmed,
    #[error("http_status_{status}")]
    HttpStatus { status: u16, body: String },
    #[error("transport_error: {0}")]
    Transport(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalSendFailure {
    RateLimited { retry_after: Option<u64> },
    CaptchaRequired,
}

impl SignalSendFailure {
    pub fn reason(self) -> &'static str {
        match self {
            Self::RateLimited { .. } => "signal rate limited",
            Self::CaptchaRequired => "signal captcha required",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelegramSendFailure {
    RateLimited { retry_after: Option<u64> },
}

impl TelegramSendFailure {
    pub fn reason(self) -> &'static str {
        match self {
            Self::RateLimited { .. } => "telegram rate limited",
        }
    }
}

/// Pulls the human-readable failure text out of a hub error body.
///
/// The hub reports failures as `{"error":"..."}` (some routes use `message`). Multi-line
/// reasons collapse to one line so the bubble's badge stays a single row. Returns `None`
/// when the body carries no text.
pub fn extract_hub_error_detail(body: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = parsed.as_object()?;
    let error = obj.get("error").and_then(serde_json::Value::as_str);
    let message = obj.get("message").and_then(serde_json::Value::as_str);
    let detail = error.and_then(single_line);
    detail.or_else(|| message.and_then(single_line))
}

fn single_line(raw: &str) -> Option<String> {
    let flattened = raw.replace(char::is_control, " ");
    let words: Vec<&str> = flattened.split_whitespace().collect();
    let text = words.join(" ");
    (!text.is_empty()).then_some(text)
}

/// Failure text for a rejected send. The provider classifiers win so Signal rate limits and
/// captchas keep their exact wording, then the hub's JSON error, then the bare HTTP status.
pub fn send_failure_reason(provider: Provider, status: u16, body: &str) -> String {
    let classified = match provider {
        Provider::Signal => {
            classify_signal_send_failure(status, body).map(|f| f.reason().to_owned())
        }
        Provider::Telegram => {
            classify_telegram_send_failure(status, body).map(|f| f.reason().to_owned())
        }
        Provider::Whatsapp | Provider::Slack | Provider::Sms => None,
    };
    classified
        .or_else(|| extract_hub_error_detail(body))
        .unwrap_or_else(|| format!("HTTP {status}"))
}

/// Exact port of `hub.zig:371-380`: classifies Signal `429` (`signal rate limited`) and
/// `403` (`signal captcha required`) JSON responses.
pub fn classify_signal_send_failure(status: u16, body: &str) -> Option<SignalSendFailure> {
    if status != 429 && status != 403 {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = val.as_object()?;
    let err = obj.get("error")?.as_str()?;
    let retry_after = obj.get("retry_after").and_then(|v| v.as_u64());
    match (status, err) {
        (429, "signal rate limited") => Some(SignalSendFailure::RateLimited { retry_after }),
        (403, "signal captcha required") => Some(SignalSendFailure::CaptchaRequired),
        _ => None,
    }
}

/// Exact port of `hub.zig:400-408`: classifies Telegram `429` (`telegram rate limited`) responses.
pub fn classify_telegram_send_failure(status: u16, body: &str) -> Option<TelegramSendFailure> {
    if status != 429 {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = val.as_object()?;
    let err = obj.get("error")?.as_str()?;
    if err == "telegram rate limited" {
        let retry_after = obj.get("retry_after").and_then(|v| v.as_u64());
        Some(TelegramSendFailure::RateLimited { retry_after })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_the_hub_error_string_for_every_provider() {
        let body = r#"{"success":false,"error":"not participating in that group"}"#;
        assert_eq!(
            extract_hub_error_detail(body).as_deref(),
            Some("not participating in that group")
        );
        assert_eq!(
            send_failure_reason(Provider::Whatsapp, 409, body),
            "not participating in that group"
        );
        assert_eq!(
            send_failure_reason(Provider::Slack, 500, r#"{"error":"internal error"}"#),
            "internal error"
        );
    }

    #[test]
    fn collapses_whitespace_and_falls_back_to_message() {
        assert_eq!(
            extract_hub_error_detail(r#"{"error":"  line one\n\tline two  "}"#).as_deref(),
            Some("line one line two")
        );
        assert_eq!(
            extract_hub_error_detail(r#"{"error":"  ","message":"fallback text"}"#).as_deref(),
            Some("fallback text")
        );
        assert_eq!(
            extract_hub_error_detail(r#"{"error":7,"message":"typed message"}"#).as_deref(),
            Some("typed message")
        );
    }

    #[test]
    fn falls_back_to_the_http_status_without_a_json_error_string() {
        assert_eq!(extract_hub_error_detail(""), None);
        assert_eq!(extract_hub_error_detail("<html>bad gateway</html>"), None);
        assert_eq!(extract_hub_error_detail(r#"{"error":""}"#), None);
        assert_eq!(
            send_failure_reason(Provider::Whatsapp, 502, "<html>bad gateway</html>"),
            "HTTP 502"
        );
    }

    #[test]
    fn provider_classifiers_still_take_precedence() {
        let signal = r#"{"error":"signal rate limited","retry_after":60}"#;
        assert_eq!(
            send_failure_reason(Provider::Signal, 429, signal),
            "signal rate limited"
        );
        let captcha = r#"{"error":"signal captcha required"}"#;
        assert_eq!(
            send_failure_reason(Provider::Signal, 403, captcha),
            "signal captcha required"
        );
        let telegram = r#"{"error":"telegram rate limited","retry_after":30}"#;
        assert_eq!(
            send_failure_reason(Provider::Telegram, 429, telegram),
            "telegram rate limited"
        );
    }
}
