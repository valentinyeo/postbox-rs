use crate::{ChatKey, Provider};
use thiserror::Error;

pub const SCHEME_PREFIX: &str = "postbox://";
pub const LINK_PIPE_PREFIX: &str = r"\\.\pipe\postbox-link-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeepLinkTarget {
    pub chat: ChatKey,
    pub message: Option<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DeepLinkError {
    #[error("invalid_scheme")]
    InvalidScheme,
    #[error("unsupported_provider")]
    UnsupportedProvider,
    #[error("missing_account")]
    MissingAccount,
    #[error("missing_chat")]
    MissingChat,
    #[error("too_many_segments")]
    TooManySegments,
    #[error("invalid_encoding")]
    InvalidEncoding,
    #[error("control_character")]
    ControlCharacter,
}

pub fn is_postbox_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() >= SCHEME_PREFIX.len()
        && trimmed[..SCHEME_PREFIX.len()].eq_ignore_ascii_case(SCHEME_PREFIX)
}

pub fn missing_chat_note(provider: Provider) -> &'static str {
    match provider {
        Provider::Whatsapp => "Could not find that WhatsApp chat.",
        Provider::Slack => "Could not find that Slack channel.",
        Provider::Telegram => "Could not find that Telegram chat.",
        Provider::Signal => "Could not find that Signal chat.",
        Provider::Sms => "Could not find that SMS chat.",
    }
}

pub fn build(chat: &ChatKey, message: Option<&str>) -> String {
    let mut url = format!("{SCHEME_PREFIX}{}", chat.provider.as_str());
    for segment in [Some(chat.account.as_str()), Some(chat.id.as_str()), message]
        .into_iter()
        .flatten()
    {
        url.push('/');
        for byte in segment.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                url.push(char::from(byte));
            } else {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                url.push('%');
                url.push(char::from(HEX[(byte >> 4) as usize]));
                url.push(char::from(HEX[(byte & 15) as usize]));
            }
        }
    }
    url
}

pub fn parse(raw: &str) -> Result<DeepLinkTarget, DeepLinkError> {
    let trimmed = raw.trim();
    if !is_postbox_url(trimmed) {
        return Err(DeepLinkError::InvalidScheme);
    }
    let rest = &trimmed[SCHEME_PREFIX.len()..];
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let rest = rest.trim_end_matches('/');

    let mut segments = rest.split('/');
    let provider_seg = segments.next().unwrap_or("");
    let provider = Provider::parse(provider_seg).ok_or(DeepLinkError::UnsupportedProvider)?;

    let account = decode_segment(segments.next().ok_or(DeepLinkError::MissingAccount)?)?;
    if account.is_empty() {
        return Err(DeepLinkError::MissingAccount);
    }

    let chat_id = decode_segment(segments.next().ok_or(DeepLinkError::MissingChat)?)?;
    if chat_id.is_empty() {
        return Err(DeepLinkError::MissingChat);
    }

    let message = match segments.next() {
        Some(seg) if !seg.is_empty() => Some(normalize_message_id(provider, decode_segment(seg)?)),
        Some(_) | None => None,
    };

    if segments.next().is_some() {
        return Err(DeepLinkError::TooManySegments);
    }

    Ok(DeepLinkTarget {
        chat: ChatKey::new(provider, account, chat_id),
        message,
    })
}

fn normalize_message_id(provider: Provider, raw: String) -> String {
    if provider == Provider::Slack
        && raw.len() == 17
        && raw.starts_with('p')
        && raw[1..].bytes().all(|b| b.is_ascii_digit())
    {
        return format!("{}.{}", &raw[1..11], &raw[11..]);
    }
    raw
}

fn decode_segment(seg: &str) -> Result<String, DeepLinkError> {
    let bytes = seg.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let decoded = if b == b'%' {
            if i + 2 >= bytes.len() {
                return Err(DeepLinkError::InvalidEncoding);
            }
            let hi = hex_val(bytes[i + 1]).ok_or(DeepLinkError::InvalidEncoding)?;
            let lo = hex_val(bytes[i + 2]).ok_or(DeepLinkError::InvalidEncoding)?;
            i += 3;
            (hi << 4) | lo
        } else {
            i += 1;
            b
        };
        if decoded < 0x20 || decoded == 0x7F {
            return Err(DeepLinkError::ControlCharacter);
        }
        out.push(decoded);
    }
    String::from_utf8(out).map_err(|_| DeepLinkError::InvalidEncoding)
}

pub fn normalize_slack_workspace_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let host = trimmed.strip_prefix("https://")?;
    if host.is_empty()
        || host.contains(['/', '?', '#', '@', '\\'])
        || host.chars().any(char::is_whitespace)
        || host.bytes().any(|b| b <= 0x20 || b == 0x7F)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn slack_ts_digits(ts: &str) -> Option<String> {
    let (sec, frac) = ts.split_once('.')?;
    if sec.is_empty()
        || frac.len() != 6
        || !sec.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(format!("{sec}{frac}"))
}

pub fn build_slack_permalink(
    chat: &ChatKey,
    msg_id: &str,
    thread_root_id: Option<&str>,
    workspace_url: Option<&str>,
) -> Option<String> {
    if chat.provider != Provider::Slack {
        return None;
    }
    let rest = chat.id.strip_prefix("slack:")?;
    let (team_id, channel_id) = rest.split_once(':')?;
    let valid_segment = |seg: &str| {
        !seg.is_empty()
            && !seg.contains(['/', '?', '#', ':'])
            && !seg.chars().any(char::is_whitespace)
            && !seg.bytes().any(|b| b <= 0x20 || b == 0x7F)
    };
    if !valid_segment(team_id) || !valid_segment(channel_id) {
        return None;
    }
    let digits = slack_ts_digits(msg_id)?;
    let normalized = workspace_url.and_then(normalize_slack_workspace_url);
    let base = normalized.as_deref().unwrap_or("https://app.slack.com");
    let base_link = format!("{base}/archives/{channel_id}/p{digits}");
    if let Some(root) = thread_root_id
        && root != msg_id
        && slack_ts_digits(root).is_some()
    {
        return Some(format!("{base_link}?thread_ts={root}&cid={channel_id}"));
    }
    Some(base_link)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_encoded_links_that_round_trip() {
        for provider in [
            Provider::Whatsapp,
            Provider::Slack,
            Provider::Telegram,
            Provider::Signal,
            Provider::Sms,
        ] {
            let chat = ChatKey::new(provider, "account /?#%", "chat/é@host");
            let url = build(&chat, Some("message/?#% é"));
            assert!(!url.contains(' '));
            assert_eq!(
                parse(&url).unwrap(),
                DeepLinkTarget {
                    chat: chat.clone(),
                    message: Some("message/?#% é".into()),
                }
            );
            assert_eq!(parse(&build(&chat, None)).unwrap().message, None);
        }
    }

    #[test]
    fn parses_whatsapp_and_slack_permalink_deep_links() {
        let wa = parse("postbox://whatsapp/biz/491234%40s.whatsapp.net/MSG-1").unwrap();
        assert_eq!(wa.chat.provider, Provider::Whatsapp);
        assert_eq!(wa.chat.account, "biz");
        assert_eq!(wa.chat.id, "491234@s.whatsapp.net");
        assert_eq!(wa.message.as_deref(), Some("MSG-1"));

        let slack = parse("postbox://slack/T01/C02/p1700000000123456").unwrap();
        assert_eq!(slack.chat.provider, Provider::Slack);
        assert_eq!(slack.message.as_deref(), Some("1700000000.123456"));
    }

    #[test]
    fn rejects_control_characters_and_missing_segments() {
        assert_eq!(
            parse("postbox://whatsapp/acct/chat%0Aevil"),
            Err(DeepLinkError::ControlCharacter)
        );
        assert_eq!(
            parse("postbox://whatsapp/acct"),
            Err(DeepLinkError::MissingChat)
        );
    }

    #[test]
    fn normalizes_valid_slack_workspace_urls_and_rejects_invalid_ones() {
        assert_eq!(
            normalize_slack_workspace_url("  https://acme.slack.com///  ").as_deref(),
            Some("https://acme.slack.com")
        );
        assert_eq!(
            normalize_slack_workspace_url("https://acme.enterprise.slack.com").as_deref(),
            Some("https://acme.enterprise.slack.com")
        );
        for bad in [
            "",
            "http://acme.slack.com",
            "https://",
            "https:///",
            "https://acme.slack.com/path",
            "https://acme.slack.com?x=1",
            "https://acme.slack.com#frag",
            "https://user@acme.slack.com",
            "https://acme.slack.com\\bad",
            "https://acme slack.com",
            "https://acme.slack.com\x07",
        ] {
            assert_eq!(normalize_slack_workspace_url(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn builds_slack_permalinks_for_root_messages_and_thread_replies() {
        let chat = ChatKey::new(Provider::Slack, "T01ABC", "slack:T01ABC:C02XYZ");
        assert_eq!(
            build_slack_permalink(
                &chat,
                "1700000000.123456",
                None,
                Some("https://acme.slack.com/"),
            )
            .as_deref(),
            Some("https://acme.slack.com/archives/C02XYZ/p1700000000123456")
        );
        assert_eq!(
            build_slack_permalink(
                &chat,
                "1700000000.123456",
                Some("1700000000.123456"),
                Some("https://acme.slack.com"),
            )
            .as_deref(),
            Some("https://acme.slack.com/archives/C02XYZ/p1700000000123456")
        );
        let expected_reply = concat!(
            "https://acme.slack.com/archives/C02XYZ/p1700000005654321",
            "?thread_ts=1700000000.123456&cid=C02XYZ"
        );
        assert_eq!(
            build_slack_permalink(
                &chat,
                "1700000005.654321",
                Some("1700000000.123456"),
                Some("https://acme.slack.com/"),
            )
            .as_deref(),
            Some(expected_reply)
        );
        assert_eq!(
            build_slack_permalink(&chat, "1700000000.123456", None, None).as_deref(),
            Some("https://app.slack.com/archives/C02XYZ/p1700000000123456")
        );
        assert_eq!(
            build_slack_permalink(&chat, "1700000000.123456", None, Some("http://insecure"))
                .as_deref(),
            Some("https://app.slack.com/archives/C02XYZ/p1700000000123456")
        );
    }

    #[test]
    fn rejects_non_slack_local_or_malformed_ids_for_slack_permalinks() {
        let slack = ChatKey::new(Provider::Slack, "T01", "slack:T01:C02");
        let whatsapp = ChatKey::new(Provider::Whatsapp, "main", "slack:T01:C02");
        assert_eq!(
            build_slack_permalink(&whatsapp, "1700000000.123456", None, None),
            None
        );
        for bad_msg in [
            "",
            "local:1",
            "reaction:1700000000.123456",
            "1700000000",
            "1700000000.12345",
            "1700000000.1234567",
            ".123456",
            "170000000a.123456",
        ] {
            assert_eq!(
                build_slack_permalink(&slack, bad_msg, None, None),
                None,
                "{bad_msg:?}"
            );
        }
        for bad_chat_id in [
            "C02",
            "slack::C02",
            "slack:T01:",
            "slack:T01:C02/evil",
            "slack:T01:C02?x=1",
            "slack:T01:C02#frag",
            "slack:T01:C02 extra",
        ] {
            let bad_chat = ChatKey::new(Provider::Slack, "T01", bad_chat_id);
            assert_eq!(
                build_slack_permalink(&bad_chat, "1700000000.123456", None, None),
                None,
                "{bad_chat_id:?}"
            );
        }
    }
}
