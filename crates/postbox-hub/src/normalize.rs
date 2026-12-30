use crate::error::HubError;
use crate::request::{MAX_ROWS, valid_id};
use crate::types::{HubChat, HubMessage, parse_hub_media_kind};
use postbox_core::views::compare_message_order;
use postbox_core::{ExtraMediaItem, MediaKind, Provider, Reaction, extra_media_id};
use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::collections::HashSet;

/// Extracts the prefix before the first `:` (or `""` if none) for `@lid` same-account check.
fn account_prefix(jid: &str) -> &str {
    jid.split_once(':').map(|(prefix, _)| prefix).unwrap_or("")
}

/// Exact port of `hub.zig:254-258`: allows `@lid -> @s.whatsapp.net` ONLY within the same account.
pub fn lid_alias(row_chat: &str, expected_chat: &str) -> bool {
    row_chat.ends_with("@lid")
        && expected_chat.ends_with("@s.whatsapp.net")
        && account_prefix(row_chat) == account_prefix(expected_chat)
}

/// Exact port of `hub.zig:318-334`: derives the UI view account for a Hub chat row.
pub fn view_account(
    row: &Map<String, Value>,
    provider: Provider,
    jid: &str,
    fallback: &str,
) -> String {
    if provider == Provider::Signal && jid.starts_with("signal:") {
        return "signal".to_owned();
    }
    if provider == Provider::Telegram && jid.starts_with("telegram:") {
        return "telegram".to_owned();
    }
    if provider == Provider::Sms && jid.starts_with("sms:") {
        return "sms".to_owned();
    }
    if let Some(acc) = row
        .get("account")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return acc.to_owned();
    }
    if provider == Provider::Whatsapp
        && let Some((prefix, rest)) = jid.split_once(':')
        && !prefix.is_empty()
        && rest.contains('@')
    {
        return prefix.to_owned();
    }
    if provider == Provider::Slack
        && let Some(rest) = jid.strip_prefix("slack:")
        && let Some((team, channel)) = rest.split_once(':')
        && !team.is_empty()
        && !channel.is_empty()
    {
        return team.to_owned();
    }
    fallback.to_owned()
}

pub fn source_account(row: &Map<String, Value>, fallback: &str) -> String {
    row.get("account")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

pub fn saved_messages(row: &Map<String, Value>, provider: Provider) -> bool {
    provider == Provider::Telegram && row.get("saved").and_then(Value::as_bool) == Some(true)
}

fn str_field(obj: &Map<String, Value>, keys: &[&str]) -> String {
    for &k in keys {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            return s.to_owned();
        }
    }
    String::new()
}

fn opt_nonempty_str(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(s) = obj.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()) {
            return Some(s.to_owned());
        }
    }
    None
}

fn bool_field(obj: &Map<String, Value>, keys: &[&str]) -> bool {
    for &k in keys {
        if let Some(b) = obj.get(k).and_then(Value::as_bool) {
            return b;
        }
    }
    false
}

fn i64_field(obj: &Map<String, Value>, keys: &[&str]) -> i64 {
    for &k in keys {
        if let Some(n) = obj.get(k).and_then(Value::as_i64) {
            return n;
        }
    }
    0
}

/// Self-destruct timer in seconds, clamped to ten years.
fn ttl_period_field(obj: &Map<String, Value>) -> u32 {
    i64_field(obj, &["TTLPeriod", "ttl_period"]).clamp(0, 315_360_000) as u32
}

fn parse_strict_provider(raw: &str) -> Result<Provider, HubError> {
    match raw {
        "whatsapp" => Ok(Provider::Whatsapp),
        "slack" => Ok(Provider::Slack),
        "telegram" => Ok(Provider::Telegram),
        "signal" => Ok(Provider::Signal),
        "sms" => Ok(Provider::Sms),
        _ => Err(HubError::BadProvider),
    }
}

/// Normalizes a Hub `/v1/wazig/chats` JSON array (`hub.zig:240-270`).
pub fn normalize_chats(raw: &str, fallback_account: &str) -> Result<Vec<HubChat>, HubError> {
    let val: Value = serde_json::from_str(raw).map_err(|_| HubError::BadResponse)?;
    let arr = val.as_array().ok_or(HubError::BadResponse)?;
    if arr.len() > MAX_ROWS {
        return Err(HubError::BadResponse);
    }

    let mut seen = HashSet::with_capacity(arr.len());
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object().ok_or(HubError::BadResponse)?;
        let jid = obj
            .get("jid")
            .and_then(Value::as_str)
            .ok_or(HubError::InvalidId)?;
        valid_id(jid)?;
        if !seen.insert(jid.to_owned()) {
            return Err(HubError::DuplicateId);
        }
        let provider_raw = obj
            .get("provider")
            .and_then(Value::as_str)
            .ok_or(HubError::BadProvider)?;
        let provider = parse_strict_provider(provider_raw)?;

        let view_acc = view_account(obj, provider, jid, fallback_account);
        let src_acc = source_account(obj, fallback_account);
        let team_name = str_field(obj, &["team_name", "TeamName", "workspace_name"]);
        let team_url = str_field(
            obj,
            &["team_url", "teamUrl", "workspace_url", "workspaceUrl"],
        );
        let name = str_field(obj, &["name", "Name", "title"]);
        let last_message_ts = str_field(
            obj,
            &["last_message_ts", "LastMessageTS", "last_msg_ts", "ts"],
        );
        let last_message_preview = str_field(
            obj,
            &["last_message_preview", "LastMessagePreview", "preview"],
        );
        let unread_count = i64_field(obj, &["unread_count", "UnreadCount"]).max(0) as u32;
        let unread = bool_field(obj, &["unread", "Unread"]) || unread_count > 0;
        let archived = bool_field(obj, &["archived", "Archived"]);
        let kind = str_field(obj, &["kind", "Kind"]);
        let kind_is_group = {
            let lower = kind.to_ascii_lowercase();
            lower.starts_with("group")
                || lower.starts_with("channel")
                || lower.starts_with("supergroup")
        };
        let is_group = bool_field(obj, &["is_group", "IsGroup", "group"])
            || kind_is_group
            || jid.ends_with("@g.us")
            || jid.starts_with("signal:group:")
            || jid.starts_with("telegram:group:")
            || jid.starts_with("telegram:channel:")
            || (provider == Provider::Slack && jid.contains(":C"));
        let saved = saved_messages(obj, provider);
        let avatar_hash = opt_nonempty_str(obj, &["avatar_hash", "AvatarHash"]);

        out.push(HubChat {
            jid: jid.to_owned(),
            provider,
            view_account: view_acc,
            source_account: src_acc,
            team_name,
            team_url,
            name,
            last_message_ts,
            last_message_preview,
            unread,
            unread_count,
            archived,
            is_group,
            saved,
            avatar_hash,
            ttl_period: ttl_period_field(obj),
            raw: item.clone(),
        });
    }
    Ok(out)
}

/// Merges `/v1/wazig/chats?archived=true` and `?archived=false` preserving archived rows first
/// without mutating provider `archived` flags (`hub.zig:272-297`).
pub fn merge_archived_chats(
    archived_raw: &str,
    inbox_raw: &str,
    fallback_account: &str,
) -> Result<Vec<HubChat>, HubError> {
    let mut out = normalize_chats(archived_raw, fallback_account)?;
    let inbox = normalize_chats(inbox_raw, fallback_account)?;
    let mut seen: HashSet<String> = out.iter().map(|c| c.jid.clone()).collect();
    for chat in inbox {
        if seen.insert(chat.jid.clone()) {
            out.push(chat);
        }
    }
    Ok(out)
}

/// Maps common standard Slack reaction shortcodes to Unicode emoji (`slack_emoji.tsv` subset for M2).
pub fn standard_slack_emoji(name: &str) -> Option<&'static str> {
    let base = name.split("::").next().unwrap_or(name);
    match base {
        "+1" | "thumbsup" => Some("👍"),
        "-1" | "thumbsdown" => Some("👎"),
        "heart" => Some("❤️"),
        "fire" => Some("🔥"),
        "tada" => Some("🎉"),
        "eyes" => Some("👀"),
        "white_check_mark" => Some("✅"),
        "rocket" => Some("🚀"),
        "smile" => Some("😄"),
        "joy" => Some("😂"),
        "100" => Some("💯"),
        "tea" => Some("🍵"),
        "coffee" => Some("☕"),
        "pray" => Some("🙏"),
        "clap" => Some("👏"),
        "thinking_face" => Some("🤔"),
        "wave" => Some("👋"),
        "ok_hand" => Some("👌"),
        "sparkles" => Some("✨"),
        "star" => Some("⭐"),
        "warning" => Some("⚠️"),
        "x" => Some("❌"),
        "check" | "heavy_check_mark" => Some("✔️"),
        "raised_hands" => Some("🙌"),
        "muscle" => Some("💪"),
        "sunglasses" => Some("😎"),
        "sob" => Some("😭"),
        "grinning" => Some("😀"),
        "wink" => Some("😉"),
        "cry" => Some("😢"),
        "party_popper" => Some("🎉"),
        _ => None,
    }
}

/// Strips the `"(message)"` placeholder stub (`message_filter.zig:11-16`).
pub fn strip_placeholder(text: &str) -> &str {
    if text == "(message)" { "" } else { text }
}

/// Generic placeholders bridges put in `DisplayText` on media messages even when a real caption
/// lives in `MediaCaption` or `Text` (e.g. `wacli` sending `"Sent image"` on captioned photos).
const MEDIA_DISPLAY_PLACEHOLDERS: &[&str] = &[
    "sent image",
    "received image",
    "sent photo",
    "received photo",
    "sent video",
    "received video",
    "sent audio",
    "received audio",
    "sent voice",
    "received voice",
    "sent voice note",
    "received voice note",
    "sent voice message",
    "received voice message",
    "sent document",
    "received document",
    "sent file",
    "received file",
    "sent sticker",
    "received sticker",
    "sent gif",
    "received gif",
    "sent media",
    "received media",
    "sent attachment",
    "received attachment",
    "[image]",
    "[photo]",
    "[video]",
    "[audio]",
    "[voice]",
    "[document]",
    "[file]",
    "[sticker]",
    "[gif]",
    "image",
    "photo",
    "video",
    "audio",
    "voice",
    "voice note",
    "voice message",
    "document",
    "file",
    "sticker",
    "gif",
    "attachment",
];

fn is_media_display_placeholder(text: &str) -> bool {
    let trimmed = text.trim();
    MEDIA_DISPLAY_PLACEHOLDERS
        .iter()
        .any(|placeholder| trimmed.eq_ignore_ascii_case(placeholder))
}

fn replace_quoted_media_placeholder(display: &str, caption: &str) -> Option<String> {
    if !display.starts_with("> ") {
        return None;
    }
    let (prefix, tail) = display.rsplit_once('\n')?;
    if !is_media_display_placeholder(tail) {
        return None;
    }
    Some(format!("{prefix}\n{caption}"))
}

/// Exact port of `message_filter.zig:28-31`: filters out empty protocol stubs.
pub fn is_real_message(msg: &HubMessage) -> bool {
    !msg.msg_id.is_empty()
        && (!msg.effective_text.is_empty()
            || !msg.media_type.is_empty()
            || msg.filename.as_deref().is_some_and(|s| !s.is_empty())
            || !msg.extra_files.is_empty()
            || !msg.reaction_to_id.is_empty()
            || msg.revoked)
}

fn parse_reaction_emoji_string(raw: &str) -> Vec<Reaction> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for chunk in raw.split("  ") {
        let trimmed = chunk.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if let Some(emoji) = parts.next() {
            let count = parts
                .next()
                .and_then(|c| c.parse::<u32>().ok())
                .unwrap_or(1)
                .max(1);
            out.push(Reaction {
                emoji: emoji.to_owned(),
                count,
                from_me: false,
                senders: Vec::new(),
            });
        }
    }
    out
}

/// Normalizes a Hub `/v1/wazig/messages` JSON array (`hub.zig:173-198, 254-264`):
/// - Enforces `<= 500` rows, `valid_id`, and unique `MsgID`s.
/// - Same-account `@lid <-> @s.whatsapp.net` aliasing (rejects cross-account or `@g.us`).
/// - Slack `reactions` & `attachments` synthesis when `expected_chat.starts_with("slack:")`.
/// - Always strips untrusted `SlackEmojiPaths`, `LocalPath`, `local_path`.
pub fn normalize_messages(raw: &str, expected_chat: &str) -> Result<Vec<HubMessage>, HubError> {
    valid_id(expected_chat)?;
    let val: Value = serde_json::from_str(raw).map_err(|_| HubError::BadResponse)?;
    let arr = val.as_array().ok_or(HubError::BadResponse)?;
    if arr.len() > MAX_ROWS {
        return Err(HubError::BadResponse);
    }

    let is_slack = expected_chat.starts_with("slack:");
    let mut seen = HashSet::with_capacity(arr.len());
    let mut out = Vec::with_capacity(arr.len());

    for item in arr {
        let mut obj = item.as_object().ok_or(HubError::BadResponse)?.clone();
        let msg_id = obj
            .get("MsgID")
            .and_then(Value::as_str)
            .ok_or(HubError::InvalidId)?
            .to_owned();
        valid_id(&msg_id)?;
        if !seen.insert(msg_id.clone()) {
            return Err(HubError::DuplicateId);
        }

        let row_chat = obj
            .get("ChatJID")
            .and_then(Value::as_str)
            .ok_or(HubError::WrongChat)?;
        if row_chat != expected_chat {
            if lid_alias(row_chat, expected_chat) || lid_alias(expected_chat, row_chat) {
                obj.insert(
                    "ChatJID".to_owned(),
                    Value::String(expected_chat.to_owned()),
                );
            } else {
                return Err(HubError::WrongChat);
            }
        }

        // Always strip untrusted local filesystem paths from server responses.
        obj.remove("SlackEmojiPaths");
        obj.remove("LocalPath");
        obj.remove("local_path");

        let mut reactions = Vec::new();
        if is_slack {
            // Synthesize Slack reactions into ReactionEmoji when ReactionEmoji is empty.
            let existing_reaction_emoji = obj
                .get("ReactionEmoji")
                .and_then(Value::as_str)
                .unwrap_or("");
            if existing_reaction_emoji.is_empty()
                && let Some(r_arr) = obj.get("reactions").and_then(Value::as_array)
            {
                let mut formatted = Vec::new();
                for r in r_arr.iter().take(24) {
                    let Some(r_obj) = r.as_object() else {
                        continue;
                    };
                    let name = r_obj.get("name").and_then(Value::as_str).unwrap_or("");
                    let count = r_obj.get("count").and_then(Value::as_i64).unwrap_or(0);
                    if name.is_empty() || count <= 0 {
                        continue;
                    }
                    let token = if let Some(u) = standard_slack_emoji(name) {
                        u.to_owned()
                    } else {
                        format!(":{name}:")
                    };
                    formatted.push(format!("{token} {count}"));
                    reactions.push(Reaction {
                        emoji: token,
                        count: count as u32,
                        from_me: r_obj
                            .get("from_me")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        senders: Vec::new(),
                    });
                }
                if !formatted.is_empty() {
                    obj.insert(
                        "ReactionEmoji".to_owned(),
                        Value::String(formatted.join("  ")),
                    );
                }
            }

            // Synthesize Slack image/GIF attachments when MediaType is empty, EXCEPT when
            // `attachments[].image_url` is an external (non-`files.slack.com`) URL that is
            // already in the message body and there are no uploaded Slack `files`. Triage Hub
            // only serves uploaded Slack files at `/v1/wazig/media`, so skipping synthesis lets
            // `postbox-media::unfurl` fetch and render the direct image inline without a 404.
            let existing_media = obj.get("MediaType").and_then(Value::as_str).unwrap_or("");
            let has_uploaded_files = obj
                .get("files")
                .and_then(Value::as_array)
                .is_some_and(|files| !files.is_empty());
            let body_display = str_field(&obj, &["DisplayText", "display_text"]);
            let body_text = str_field(&obj, &["Text", "text"]);
            let synthesized = if existing_media.is_empty() {
                obj.get("attachments")
                    .and_then(Value::as_array)
                    .and_then(|atts| {
                        atts.iter().find_map(|a| {
                            let o = a.as_object()?;
                            let url = o.get("image_url").and_then(Value::as_str)?;
                            if url.is_empty() { None } else { Some((o, url)) }
                        })
                    })
                    .and_then(|(att_obj, url)| {
                        let skip_external_body_url = !has_uploaded_files
                            && is_external_non_slack_file_url(url)
                            && (body_contains_url(&body_display, url)
                                || body_contains_url(&body_text, url));
                        if skip_external_body_url {
                            return None;
                        }
                        let service = att_obj
                            .get("service_name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let is_gif = url.contains(".gif") || service.eq_ignore_ascii_case("Giphy");
                        let mime = att_obj
                            .get("image_mimetype")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                if is_gif {
                                    "image/gif".to_owned()
                                } else {
                                    "image/png".to_owned()
                                }
                            });
                        let fname = if is_gif {
                            "attachment.gif".to_owned()
                        } else {
                            "attachment.png".to_owned()
                        };
                        Some((mime, fname))
                    })
            } else {
                None
            };
            if let Some((mime, fname)) = synthesized {
                obj.insert("MediaType".to_owned(), Value::String("image".to_owned()));
                obj.insert("MimeType".to_owned(), Value::String(mime));
                obj.insert("Filename".to_owned(), Value::String(fname));
            }
        }

        let reply_to_id = opt_nonempty_str(
            &obj,
            &["ReplyToID", "reply_to_id", "quoted_msg_id", "QuotedMsgID"],
        );
        let mut thread_ts = opt_nonempty_str(&obj, &["ThreadTS", "thread_ts"]);
        if is_slack && thread_ts.is_none() {
            thread_ts = reply_to_id.clone();
        }

        let media_type = str_field(&obj, &["MediaType", "media_type"]);
        let display_text = str_field(&obj, &["DisplayText", "display_text"]);
        let text = str_field(&obj, &["Text", "text"]);
        let media_caption = str_field(&obj, &["MediaCaption", "media_caption"]);
        let stripped_display = strip_placeholder(&display_text);
        let stripped_text = strip_placeholder(&text);
        let stripped_caption = strip_placeholder(&media_caption).trim();
        let real_media_caption = if !media_type.is_empty() {
            if !stripped_caption.is_empty() && !is_media_display_placeholder(stripped_caption) {
                Some(stripped_caption)
            } else if !stripped_text.is_empty() && !is_media_display_placeholder(stripped_text) {
                Some(stripped_text)
            } else {
                None
            }
        } else {
            None
        };
        let effective_text = if is_slack
            && thread_ts.as_deref().is_some_and(|t| t != msg_id)
            && !stripped_text.is_empty()
            && stripped_display.starts_with("> ")
        {
            stripped_text.to_owned()
        } else if let Some(caption) = real_media_caption
            && (stripped_display.is_empty() || is_media_display_placeholder(stripped_display))
        {
            caption.to_owned()
        } else if let Some(caption) = real_media_caption
            && let Some(replaced) = replace_quoted_media_placeholder(stripped_display, caption)
        {
            replaced
        } else if !stripped_display.is_empty() {
            stripped_display.to_owned()
        } else {
            stripped_text.to_owned()
        };

        let reaction_emoji = str_field(&obj, &["ReactionEmoji", "reaction_emoji"]);
        if reactions.is_empty() && !reaction_emoji.is_empty() {
            reactions = parse_reaction_emoji_string(&reaction_emoji);
        }

        let sender_id = str_field(&obj, &["SenderJID", "Sender", "sender_id"]);
        let sender_name = opt_nonempty_str(&obj, &["SenderName", "PushName", "sender_name"])
            .unwrap_or_else(|| sender_id.clone());

        let file_size = u64_size_field(
            &obj,
            &[
                "FileSize",
                "FileLength",
                "MediaSize",
                "Size",
                "file_size",
                "file_length",
                "media_size",
                "size",
            ],
        );

        let extra_files = parse_extra_files(&obj, &msg_id);

        out.push(HubMessage {
            msg_id,
            chat_jid: expected_chat.to_owned(),
            sender_id,
            sender_name,
            from_me: bool_field(&obj, &["FromMe", "from_me"]),
            ts: str_field(&obj, &["Timestamp", "ts"]),
            display_text,
            text,
            effective_text,
            reply_to_id,
            thread_ts,
            reply_broadcast: bool_field(&obj, &["ReplyBroadcast", "reply_broadcast"]),
            media_type,
            mime_type: opt_nonempty_str(&obj, &["MimeType", "mime_type"]),
            filename: opt_nonempty_str(&obj, &["Filename", "filename"]),
            file_size,
            extra_files,
            reaction_to_id: str_field(&obj, &["ReactionToID", "reaction_to_id"]),
            reaction_emoji,
            reactions,
            revoked: bool_field(&obj, &["Revoked", "revoked", "Deleted", "deleted"]),
            delivered_count: i64_field(
                &obj,
                &[
                    "DeliveredTo",
                    "Delivered",
                    "DeliveredCount",
                    "delivered_to",
                    "delivered",
                    "delivered_count",
                ],
            )
            .clamp(0, 1000),
            read_by_count: i64_field(&obj, &["ReadBy", "ReadByCount", "read_by", "read_by_count"])
                .clamp(0, 1000),
            played_by_count: i64_field(
                &obj,
                &["PlayedBy", "PlayedByCount", "played_by", "played_by_count"],
            )
            .clamp(0, 1000),
            ttl_period: ttl_period_field(&obj),
            raw: Value::Object(obj),
        });
    }

    Ok(out)
}

fn parse_extra_files(obj: &Map<String, Value>, msg_id: &str) -> Vec<ExtraMediaItem> {
    let Some(arr) = obj.get("files").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out: Vec<ExtraMediaItem> = Vec::new();
    for (pos, entry) in arr.iter().enumerate() {
        let Some(fobj) = entry.as_object() else {
            continue;
        };
        let file_index = fobj
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(pos);
        if file_index == 0 || out.iter().any(|item| item.file_index == file_index) {
            continue;
        }
        let raw_type = str_field(fobj, &["media_type", "MediaType", "type"]);
        let mime_type = opt_nonempty_str(fobj, &["mime_type", "MimeType", "mimetype"]);
        let filename = opt_nonempty_str(fobj, &["filename", "Filename", "name"]);
        let file_size = u64_size_field(
            fobj,
            &[
                "file_size",
                "FileSize",
                "file_length",
                "FileLength",
                "media_size",
                "MediaSize",
                "size",
                "Size",
            ],
        );
        let media_kind = parse_hub_media_kind(&raw_type, mime_type.as_deref())
            .or_else(|| infer_media_kind_from_mime(mime_type.as_deref()))
            .unwrap_or(MediaKind::Document);
        out.push(ExtraMediaItem {
            media_id: extra_media_id(msg_id, file_index),
            file_index,
            media_kind,
            mime_type,
            filename,
            file_size,
        });
    }
    out
}

fn infer_media_kind_from_mime(mime_type: Option<&str>) -> Option<MediaKind> {
    let lower = mime_type?.trim().to_ascii_lowercase();
    if lower == "image/gif" {
        Some(MediaKind::Gif)
    } else if lower.starts_with("image/") {
        Some(MediaKind::Image)
    } else if lower.starts_with("video/") {
        Some(MediaKind::Video)
    } else if lower.starts_with("audio/") {
        Some(MediaKind::Audio)
    } else {
        None
    }
}

fn u64_size_field(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u64> {
    for &key in keys {
        let Some(val) = obj.get(key) else {
            continue;
        };
        if let Some(n) = val.as_u64() {
            if n > 0 {
                return Some(n);
            }
        } else if let Some(s) = val.as_str()
            && let Ok(n) = s.trim().parse::<u64>()
            && n > 0
        {
            return Some(n);
        }
    }
    None
}

fn is_external_non_slack_file_url(url: &str) -> bool {
    let trimmed = url.trim();
    let bytes = trimmed.as_bytes();
    let rest = if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        &trimmed[8..]
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        &trimmed[7..]
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_no_port = match authority.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
        Some(_) => return false,
        None => authority,
    };
    let host = host_no_port
        .strip_suffix('.')
        .unwrap_or(host_no_port)
        .to_ascii_lowercase();
    !host.is_empty() && host != "files.slack.com" && !host.ends_with(".files.slack.com")
}

fn body_contains_url(body: &str, url: &str) -> bool {
    if body.is_empty() || url.is_empty() {
        return false;
    }
    body.contains(url) || body.replace("&amp;", "&").contains(url)
}

/// Exact port of `hub.zig:70-99`: merges `second` into `first` deduplicating by `msg_id`,
/// sorts descending (newest first via RFC3339 fractional-zero + `msg_id`), and returns the
/// count of newly added messages.
pub fn unite_messages(first: &mut Vec<HubMessage>, second: Vec<HubMessage>) -> usize {
    let mut seen: HashSet<String> = first.iter().map(|m| m.msg_id.clone()).collect();
    let mut added = 0usize;
    for msg in second {
        if !msg.msg_id.is_empty() && seen.insert(msg.msg_id.clone()) {
            first.push(msg);
            added += 1;
        }
    }
    first.sort_by(
        |a, b| match compare_message_order(&a.ts, &a.msg_id, &b.ts, &b.msg_id) {
            Ordering::Greater => Ordering::Less,
            Ordering::Less => Ordering::Greater,
            Ordering::Equal => Ordering::Equal,
        },
    );
    added
}

/// Exact port of `hub.zig:382-399`: selects the newest incoming non-reaction `MsgID` for
/// Signal/Telegram `/v1/wazig/mark-read` (expects newest-first order as returned by Hub).
pub fn read_message_id(messages: &[HubMessage]) -> Result<String, HubError> {
    for msg in messages {
        if !msg.reaction_to_id.is_empty() || msg.from_me {
            continue;
        }
        valid_id(&msg.msg_id)?;
        return Ok(msg.msg_id.clone());
    }
    Err(HubError::NoIncomingMessage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn whatsapp_lid_aliases_normalize_both_directions_only_within_the_same_account() {
        for (row_chat, expected_chat, allowed) in [
            ("business:1@lid", "business:2@s.whatsapp.net", true),
            ("business:2@s.whatsapp.net", "business:1@lid", true),
            ("business:1@lid", "personal:2@s.whatsapp.net", false),
            ("personal:2@s.whatsapp.net", "business:1@lid", false),
            ("business:1@lid", "business:2@g.us", false),
            ("business:2@g.us", "business:1@lid", false),
            (
                "business:1@s.whatsapp.net",
                "business:2@s.whatsapp.net",
                false,
            ),
        ] {
            let raw = json!([{
                "MsgID": "business:m1",
                "ChatJID": row_chat,
                "Text": "live message",
            }]);
            let result = normalize_messages(&raw.to_string(), expected_chat);
            if allowed {
                let messages = result.unwrap();
                assert_eq!(messages[0].chat_jid, expected_chat);
            } else {
                assert_eq!(result, Err(HubError::WrongChat));
            }
        }
    }

    #[test]
    fn slack_quoted_reply_normalizes_parent_thread_and_body() {
        for parent_key in ["ReplyToID", "reply_to_id", "quoted_msg_id", "QuotedMsgID"] {
            let mut raw = json!([{
                "MsgID": "1700.2",
                "ChatJID": "slack:T1:C1",
                "DisplayText": "> parent\nreply",
                "Text": "reply"
            }]);
            raw[0][parent_key] = json!("1700.1");
            let messages = normalize_messages(&raw.to_string(), "slack:T1:C1").unwrap();
            let reply = &messages[0];
            assert_eq!(reply.reply_to_id.as_deref(), Some("1700.1"), "{parent_key}");
            assert_eq!(reply.thread_ts.as_deref(), Some("1700.1"), "{parent_key}");
            assert_eq!(reply.effective_text, "reply", "{parent_key}");
            let chat = postbox_core::ChatKey::new(Provider::Slack, "T1", "slack:T1:C1");
            let message = reply.to_core_message(&chat, true);
            assert_eq!(message.reply_to_id.as_deref(), Some("1700.1"));
            assert_eq!(message.body, "reply");
        }
    }

    #[test]
    fn explicit_slack_thread_takes_precedence_over_quoted_parent() {
        let raw = json!([{
            "MsgID": "1700.3",
            "ChatJID": "slack:T1:C1",
            "quoted_msg_id": "1700.2",
            "ThreadTS": "1700.1",
            "DisplayText": "> parent\nreply",
            "Text": "reply"
        }]);
        let messages = normalize_messages(&raw.to_string(), "slack:T1:C1").unwrap();
        assert_eq!(messages[0].reply_to_id.as_deref(), Some("1700.2"));
        assert_eq!(messages[0].thread_ts.as_deref(), Some("1700.1"));
        assert_eq!(messages[0].effective_text, "reply");
    }

    #[test]
    fn display_text_is_preserved_outside_quoted_slack_replies() {
        for (chat, thread_ts, display_text, text) in [
            ("main:1@s.whatsapp.net", None, "> parent\nreply", "reply"),
            ("slack:T1:C1", Some("1700.2"), "> quoted root", "root"),
            ("slack:T1:C1", Some("1700.1"), "> attachment", ""),
            ("slack:T1:C1", Some("1700.1"), "formatted reply", "reply"),
        ] {
            let raw = json!([{
                "MsgID": "1700.2",
                "ChatJID": chat,
                "quoted_msg_id": "1700.1",
                "ThreadTS": thread_ts,
                "DisplayText": display_text,
                "Text": text
            }]);
            let messages = normalize_messages(&raw.to_string(), chat).unwrap();
            assert_eq!(messages[0].effective_text, display_text);
            if !chat.starts_with("slack:") {
                assert_eq!(messages[0].thread_ts, None);
                assert_eq!(messages[0].reply_to_id.as_deref(), Some("1700.1"));
            }
        }
    }

    #[test]
    fn slack_chat_normalization_parses_team_url_aliases() {
        for key in ["team_url", "teamUrl", "workspace_url", "workspaceUrl"] {
            let mut raw = json!([{
                "jid": "slack:T1:C1",
                "provider": "slack",
                "name": "general",
                "team_name": "Acme"
            }]);
            raw[0][key] = json!("https://acme.slack.com/");
            let chats = normalize_chats(&raw.to_string(), "T1").unwrap();
            assert_eq!(chats[0].team_url, "https://acme.slack.com/", "{key}");
        }
    }

    #[test]
    fn normalize_messages_parses_multi_file_attachments_skipping_index_zero() {
        let raw = json!([{
            "MsgID": "1700.10",
            "ChatJID": "slack:T1:C1",
            "SenderName": "Alice",
            "FromMe": false,
            "Timestamp": "2026-11-26T10:00:00Z",
            "Text": "Two screenshots and a doc",
            "MediaType": "image",
            "MimeType": "image/png",
            "Filename": "shot1.png",
            "MediaSize": 1024,
            "files": [
                {
                    "index": 0,
                    "media_type": "image",
                    "mime_type": "image/png",
                    "filename": "shot1.png",
                    "size": 1024
                },
                {
                    "index": 1,
                    "media_type": "image",
                    "mime_type": "image/png",
                    "filename": "shot2.png",
                    "size": 2048
                },
                {
                    "index": 2,
                    "media_type": "image",
                    "mime_type": "image/gif",
                    "filename": "demo.gif",
                    "size": 4096
                },
                {
                    "index": 3,
                    "type": "file",
                    "mimetype": "application/pdf",
                    "name": "report.pdf",
                    "file_size": 8192
                }
            ]
        }]);
        let msgs = normalize_messages(&raw.to_string(), "slack:T1:C1").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].extra_files.len(), 3);
        assert_eq!(
            msgs[0].extra_files[0],
            ExtraMediaItem {
                media_id: "1700.10:file:1".into(),
                file_index: 1,
                media_kind: MediaKind::Image,
                mime_type: Some("image/png".into()),
                filename: Some("shot2.png".into()),
                file_size: Some(2048),
            }
        );
        assert_eq!(
            msgs[0].extra_files[1],
            ExtraMediaItem {
                media_id: "1700.10:file:2".into(),
                file_index: 2,
                media_kind: MediaKind::Gif,
                mime_type: Some("image/gif".into()),
                filename: Some("demo.gif".into()),
                file_size: Some(4096),
            }
        );
        assert_eq!(
            msgs[0].extra_files[2],
            ExtraMediaItem {
                media_id: "1700.10:file:3".into(),
                file_index: 3,
                media_kind: MediaKind::Document,
                mime_type: Some("application/pdf".into()),
                filename: Some("report.pdf".into()),
                file_size: Some(8192),
            }
        );
    }

    #[test]
    fn slack_external_image_attachment_in_body_skips_hub_media_synthesis() {
        let raw = json!([{
            "MsgID": "1796383609.395659",
            "ChatJID": "slack:T41T937Q9:D081C01MQGK",
            "SenderName": "Valentin",
            "FromMe": false,
            "Timestamp": "2026-12-21T10:00:00Z",
            "DisplayText": "<https://screencast2.com/VXSby.png|screencast2.com/VXSby.png>",
            "MediaType": "",
            "files": null,
            "attachments": [{
                "image_url": "https://screencast2.com/VXSby.png",
                "image_mimetype": "image/png"
            }]
        }]);
        let msgs = normalize_messages(&raw.to_string(), "slack:T41T937Q9:D081C01MQGK").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].media_type, "");
        assert_eq!(msgs[0].filename, None);
        assert_eq!(
            msgs[0].effective_text,
            "<https://screencast2.com/VXSby.png|screencast2.com/VXSby.png>"
        );
        let chat =
            postbox_core::ChatKey::new(Provider::Slack, "T41T937Q9", "slack:T41T937Q9:D081C01MQGK");
        assert_eq!(msgs[0].to_core_message(&chat, true).media_kind, None);

        // Slack-hosted `files.slack.com` attachments still synthesize media as before.
        let slack_hosted = json!([{
            "MsgID": "1796383610.000100",
            "ChatJID": "slack:T41T937Q9:D081C01MQGK",
            "SenderName": "Valentin",
            "FromMe": false,
            "Timestamp": "2026-12-21T10:01:00Z",
            "DisplayText": "<https://files.slack.com/files-pri/T1-F1/pic.png|pic.png>",
            "MediaType": "",
            "attachments": [{
                "image_url": "https://files.slack.com/files-pri/T1-F1/pic.png",
                "image_mimetype": "image/png"
            }]
        }]);
        let hosted =
            normalize_messages(&slack_hosted.to_string(), "slack:T41T937Q9:D081C01MQGK").unwrap();
        assert_eq!(hosted[0].media_type, "image");
        assert_eq!(hosted[0].mime_type.as_deref(), Some("image/png"));
    }

    #[test]
    fn media_caption_overrides_generic_display_text_placeholders() {
        let caption = "These images here you made, can they be replaced by real wiper images?";
        let raw = json!([
            {
                "MsgID": "business:4AB3D40321F5E0475D37",
                "ChatJID": "business:61433067908@s.whatsapp.net",
                "SenderName": "Matt",
                "FromMe": false,
                "Timestamp": "2026-12-21T14:14:07Z",
                "DisplayText": "Sent image",
                "MediaCaption": caption,
                "Text": caption,
                "MediaType": "image",
                "MimeType": "image/jpeg"
            },
            {
                "MsgID": "business:vid1",
                "ChatJID": "business:61433067908@s.whatsapp.net",
                "SenderName": "Matt",
                "FromMe": false,
                "Timestamp": "2026-12-21T14:15:00Z",
                "DisplayText": "Sent video",
                "MediaCaption": "Check this clip",
                "Text": "",
                "MediaType": "video"
            },
            {
                "MsgID": "business:quoted1",
                "ChatJID": "business:61433067908@s.whatsapp.net",
                "SenderName": "Matt",
                "FromMe": false,
                "Timestamp": "2026-12-21T14:16:00Z",
                "DisplayText": "> Earlier message\nSent image",
                "MediaCaption": "See highlighted part",
                "Text": "",
                "MediaType": "image"
            },
            {
                "MsgID": "business:uncaptioned",
                "ChatJID": "business:61433067908@s.whatsapp.net",
                "SenderName": "Matt",
                "FromMe": false,
                "Timestamp": "2026-12-21T13:10:45Z",
                "DisplayText": "Sent image",
                "MediaCaption": "",
                "Text": "",
                "MediaType": "image"
            },
            {
                "MsgID": "business:audio1",
                "ChatJID": "business:61433067908@s.whatsapp.net",
                "SenderName": "Christian",
                "FromMe": false,
                "Timestamp": "2026-12-21T13:08:00Z",
                "DisplayText": "Sent audio",
                "MediaCaption": "",
                "Text": "[Audio]",
                "MediaType": "audio"
            }
        ]);
        let msgs =
            normalize_messages(&raw.to_string(), "business:61433067908@s.whatsapp.net").unwrap();
        assert_eq!(msgs[0].effective_text, caption);
        assert_eq!(msgs[1].effective_text, "Check this clip");
        assert_eq!(
            msgs[2].effective_text,
            "> Earlier message\nSee highlighted part"
        );
        assert_eq!(msgs[3].effective_text, "Sent image");
        assert_eq!(msgs[4].effective_text, "Sent audio");
    }

    #[test]
    fn telegram_ttl_periods_parse_and_clamp() {
        for (raw, expected) in [
            (json!(86_400), 86_400),
            (json!(0), 0),
            (json!(-5), 0),
            (json!(9_000_000_000_i64), 315_360_000),
            (json!("60"), 0),
            (Value::Null, 0),
        ] {
            for field in ["ttl_period", "TTLPeriod"] {
                let mut chat = json!({"jid": "telegram:user:1", "provider": "telegram"});
                chat[field] = raw.clone();
                let chats = normalize_chats(&json!([chat]).to_string(), "telegram").unwrap();
                assert_eq!(chats[0].ttl_period, expected, "chat {field} = {raw}");

                let mut msg = json!({"MsgID": "1", "ChatJID": "telegram:user:1", "Text": "hi"});
                msg[field] = raw.clone();
                let msgs = normalize_messages(&json!([msg]).to_string(), "telegram:user:1");
                assert_eq!(
                    msgs.unwrap()[0].ttl_period,
                    expected,
                    "message {field} = {raw}"
                );
            }
        }
    }

    #[test]
    fn missing_ttl_period_means_no_timer() {
        let chats = normalize_chats(
            r#"[{"jid":"telegram:user:1","provider":"telegram"}]"#,
            "telegram",
        )
        .unwrap();
        assert_eq!(chats[0].ttl_period, 0);
        let msgs = normalize_messages(
            r#"[{"MsgID":"1","ChatJID":"telegram:user:1","Text":"hi"}]"#,
            "telegram:user:1",
        )
        .unwrap();
        assert_eq!(msgs[0].ttl_period, 0);
    }
}
