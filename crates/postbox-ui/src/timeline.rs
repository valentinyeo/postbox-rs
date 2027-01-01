use crate::viewmodel::{position_by_msg_id, timeline_row_ix};
use postbox_core::outbox::{OutboxPhase, OutboxRecord};
use postbox_core::read::ReceiptCapability;
use postbox_core::threads::{channel_message_visible, thread_reply_count};
use postbox_core::{Message, Provider, ReadStatus, StagedReplyDraft};
use postbox_media::date_label::format_date_label;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxBadge {
    Sending,
    Failed { reason: String, ambiguous: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadTickDisplay {
    None,
    SingleMuted,
    DoubleMuted,
    DoubleRead,
    DoublePlayed,
}

impl ReadTickDisplay {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::None => "",
            Self::SingleMuted => "✓",
            Self::DoubleMuted | Self::DoubleRead | Self::DoublePlayed => "✓✓",
        }
    }
}

/// A single virtualized row inside the variable-height message timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineItem {
    DateDivider {
        date_label: String,
    },
    MessageRow {
        index: usize,
        message: Box<Message>,
        grouped_with_prev: bool,
        grouped_with_next: bool,
        selected: bool,
        marked: bool,
        thread_reply_count: usize,
        outbox_status: Option<OutboxBadge>,
        read_ticks: ReadTickDisplay,
    },
    /// A reply an external agent staged, shown under the message it answers.
    StagedReplyDraft {
        draft: Box<StagedReplyDraft>,
        target_sender: Option<String>,
        target_snippet: Option<String>,
    },
}

pub struct TimelineOptions<'a> {
    pub provider: Provider,
    pub is_group: bool,
    pub fold_replies: bool,
    pub outbox_by_client_id: &'a BTreeMap<String, &'a OutboxRecord>,
    /// Unix seconds used to turn a raw ISO day into `Today · Nov 28`, `Yesterday · Nov 27` or
    /// `Nov 26`. Tests pin it so a divider label never depends on the wall clock.
    pub now_unix: i64,
}

/// A reply quote resolved for display, never the raw replied-to message id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedReplyQuote {
    pub sender: Option<String>,
    pub snippet: String,
    pub broadcast: bool,
}

/// Longest quoted snippet a quote card shows, in chars.
const REPLY_QUOTE_MAX_CHARS: usize = 160;

fn reply_quote_line_text(line: &str) -> Option<&str> {
    let trimmed_start = line.trim_start();
    if trimmed_start == ">" {
        Some("")
    } else if let Some(rest) = line.strip_prefix("> ") {
        Some(rest)
    } else {
        None
    }
}

/// Splits a WhatsApp-style leading `> quoted` block off a reply body, returning the quote
/// text and the reply that follows it. A body that does not start with a quote line comes
/// back untouched.
pub fn split_leading_reply_quote(body: &str) -> (Option<String>, String) {
    let lines: Vec<&str> = body
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    if lines
        .first()
        .copied()
        .and_then(reply_quote_line_text)
        .is_none()
    {
        return (None, body.to_owned());
    }
    let mut quote_parts = Vec::new();
    let mut idx = 0;
    while idx < lines.len() {
        let Some(text) = reply_quote_line_text(lines[idx]) else {
            break;
        };
        let text = text.trim();
        if !text.is_empty() {
            quote_parts.push(text.to_owned());
        }
        idx += 1;
    }
    if idx < lines.len() && lines[idx].trim().is_empty() {
        idx += 1;
    }
    let remaining = lines[idx..].join("\n");
    (Some(quote_parts.join(" ")), remaining)
}

fn truncate_reply_quote(snippet: &str) -> String {
    if snippet.chars().count() <= REPLY_QUOTE_MAX_CHARS {
        return snippet.to_owned();
    }
    let cut = snippet
        .char_indices()
        .nth(REPLY_QUOTE_MAX_CHARS - 1)
        .map(|(ix, _)| ix)
        .unwrap_or(snippet.len());
    format!("{}…", snippet[..cut].trim_end())
}

/// Inline quote text bridges write when the quoted message is media without its caption.
const MEDIA_QUOTE_PLACEHOLDERS: &[&str] = &[
    "sent image",
    "sent photo",
    "sent video",
    "sent gif",
    "sent sticker",
];

fn is_media_quote_placeholder(text: &str) -> bool {
    MEDIA_QUOTE_PLACEHOLDERS
        .iter()
        .any(|placeholder| text.eq_ignore_ascii_case(placeholder))
}

/// True for a parent snippet that carries a caption, not a placeholder or a bare media filename.
fn is_real_caption(snippet: &str) -> bool {
    const MEDIA_EXTENSIONS: &[&str] = &[
        "jpg", "jpeg", "png", "gif", "webp", "heic", "mp4", "mov", "webm",
    ];
    let is_filename = snippet.rsplit_once('.').is_some_and(|(_, ext)| {
        MEDIA_EXTENSIONS
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
    });
    let is_generic = snippet.eq_ignore_ascii_case("[media]") || is_media_quote_placeholder(snippet);
    !is_filename && !is_generic
}

/// Resolves the sender and snippet a reply quote card shows. Prefers the inline `> quote`
/// text unless it only says `Sent image` and the parent has a real caption, and never falls
/// back to a raw message id.
pub fn resolve_reply_quote(
    parent: Option<(String, String)>,
    inline_quote: Option<String>,
    broadcast: bool,
) -> ResolvedReplyQuote {
    let sender = parent
        .as_ref()
        .map(|(sender, _)| sender.clone())
        .filter(|sender| !sender.trim().is_empty() && sender != "message");
    let inline = inline_quote
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    let parent_snippet = parent
        .map(|(_, snippet)| snippet.trim().to_owned())
        .filter(|text| !text.is_empty());
    let caption_hidden = inline.as_deref().is_some_and(is_media_quote_placeholder)
        && parent_snippet.as_deref().is_some_and(is_real_caption);
    let snippet = inline
        .filter(|_| !caption_hidden)
        .or(parent_snippet)
        .unwrap_or_else(|| "Original message".to_owned());
    ResolvedReplyQuote {
        sender,
        snippet: truncate_reply_quote(&snippet),
        broadcast,
    }
}

/// Extracts the `YYYY-MM-DD` date prefix from an ISO-8601/RFC3339 timestamp string.
pub fn date_prefix(ts: &str) -> &str {
    if ts.len() >= 10 && ts.is_char_boundary(10) {
        &ts[..10]
    } else if !ts.is_empty() {
        ts
    } else {
        "Unknown date"
    }
}

/// Whole seconds of a Slack epoch timestamp (`1700000000.123456`).
///
/// Slack sends `ts` as seconds-since-epoch plus a microsecond suffix, so a thread reply can
/// carry `1700000000.123456` while WhatsApp carries an ISO day. Ten digits is 2001 onward,
/// which keeps a short numeric id from being read as a clock.
fn slack_epoch_seconds(ts: &str) -> Option<i64> {
    let (whole, fraction) = match ts.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (ts, None),
    };
    if !(10..=19).contains(&whole.len()) || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(fraction) = fraction
        && (fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    whole.parse::<i64>().ok()
}

/// Extracts `HH:MM` from an RFC3339 timestamp (`YYYY-MM-DDTHH:MM:...`), falling back cleanly.
///
/// A raw Slack epoch is turned into its UTC clock first, so a visible timestamp is never a
/// run of digits.
pub fn format_time_hm(ts: &str) -> String {
    if let Some(secs) = slack_epoch_seconds(ts) {
        let utc = postbox_media::age::format_utc_rfc3339(secs);
        if let Some(time_part) = utc.split_once('T').map(|(_, time)| time)
            && time_part.len() >= 5
        {
            return time_part[..5].to_owned();
        }
    }
    if let Some((_, time_part)) = ts.split_once('T')
        && time_part.len() >= 5
        && time_part.is_char_boundary(5)
    {
        return time_part[..5].to_owned();
    }
    if ts.len() >= 5 && ts.is_char_boundary(5) {
        return ts[..5].to_owned();
    }
    ts.to_owned()
}

/// The `YYYY-MM-DD` day one message belongs to, with a Slack epoch resolved to its UTC day.
///
/// Grouping and date dividers both read this, so an epoch `ts` never paints ten digits where a
/// calendar label belongs.
pub fn message_day(ts: &str) -> String {
    if let Some(secs) = slack_epoch_seconds(ts) {
        let utc = postbox_media::age::format_utc_rfc3339(secs);
        if let Some(day) = utc.get(..10) {
            return day.to_owned();
        }
    }
    date_prefix(ts).to_owned()
}

/// Generic captions bridges put on audio messages, which repeat what the voice pill already shows.
const MEDIA_PLACEHOLDER_BODIES: &[&str] = &[
    "audio",
    "[audio]",
    "sent audio",
    "received audio",
    "voice message",
    "sent voice message",
    "received voice message",
    "voice note",
    "sent voice note",
    "received voice note",
];

/// True when `body_text` only repeats a generic placeholder such as `Sent audio` under a message
/// that already renders as an inline voice note, so the bubble drops it. Real captions stay.
pub fn should_hide_media_placeholder_body(msg: &Message, body_text: &str) -> bool {
    let body = body_text.trim();
    msg.media_kind.is_some_and(|kind| kind.is_voice_or_audio())
        && MEDIA_PLACEHOLDER_BODIES
            .iter()
            .any(|placeholder| body.eq_ignore_ascii_case(placeholder))
}

fn can_group(a: &Message, b: &Message) -> bool {
    !a.deleted
        && !b.deleted
        && a.from_me == b.from_me
        && a.sender_id == b.sender_id
        && message_day(&a.ts) == message_day(&b.ts)
        && a.reply_to_id.is_none()
        && b.reply_to_id.is_none()
}

/// One-line failure text on a failed bubble. An ambiguous send keeps its server reason.
pub fn failed_send_label(reason: &str, ambiguous: bool) -> String {
    let reason = reason.trim();
    if !ambiguous {
        return format!("Failed: {reason} — click or press Enter to retry");
    }
    let generic = reason.is_empty() || reason == "delivery unconfirmed" || reason == "send failed";
    if !generic {
        format!("Delivery unconfirmed ({reason}) — click or press Enter to retry")
    } else {
        "Delivery unconfirmed — click or press Enter to retry".to_owned()
    }
}

fn compute_read_tick_display(msg: &Message, provider: Provider, is_group: bool) -> ReadTickDisplay {
    if !msg.from_me || msg.deleted {
        return ReadTickDisplay::None;
    }
    let cap = ReceiptCapability::for_chat(provider, is_group);
    if matches!(
        cap,
        ReceiptCapability::Slack | ReceiptCapability::Telegram | ReceiptCapability::Signal
    ) {
        return ReadTickDisplay::None;
    }
    match msg.read_status {
        ReadStatus::Sent => ReadTickDisplay::SingleMuted,
        ReadStatus::Delivered => ReadTickDisplay::DoubleMuted,
        ReadStatus::Read => ReadTickDisplay::DoubleRead,
        ReadStatus::Played => ReadTickDisplay::DoublePlayed,
        ReadStatus::None | ReadStatus::Sending | ReadStatus::Failed => ReadTickDisplay::None,
    }
}

fn compute_outbox_badge(
    msg: &Message,
    outbox_by_client_id: &BTreeMap<String, &OutboxRecord>,
) -> Option<OutboxBadge> {
    if let Some(rec) = outbox_by_client_id.get(&msg.msg_id) {
        return match rec.phase {
            OutboxPhase::Ready | OutboxPhase::Uncertain => Some(OutboxBadge::Sending),
            OutboxPhase::Held => Some(OutboxBadge::Failed {
                reason: rec
                    .failure_reason
                    .clone()
                    .unwrap_or_else(|| "send failed".to_owned()),
                ambiguous: rec.ambiguous,
            }),
        };
    }
    match msg.read_status {
        ReadStatus::Sending => Some(OutboxBadge::Sending),
        ReadStatus::Failed => Some(OutboxBadge::Failed {
            reason: "send failed".to_owned(),
            ambiguous: false,
        }),
        _ => None,
    }
}

/// Builds chronological timeline items (date dividers + grouped message rows) with default options.
pub fn build_timeline_items(
    messages: &[Message],
    selected_idx: Option<usize>,
    marked_ids: &BTreeSet<String>,
) -> Vec<TimelineItem> {
    let empty_outbox = BTreeMap::new();
    let provider = messages
        .first()
        .map(|m| m.chat.provider)
        .unwrap_or(Provider::Whatsapp);
    build_timeline_items_with_options(
        messages,
        selected_idx,
        marked_ids,
        &TimelineOptions {
            provider,
            is_group: false,
            fold_replies: false,
            outbox_by_client_id: &empty_outbox,
            now_unix: 0,
        },
    )
}

/// Builds chronological timeline items honoring Slack folded threads, outbox badges, and read ticks.
pub fn build_timeline_items_with_options(
    messages: &[Message],
    selected_idx: Option<usize>,
    marked_ids: &BTreeSet<String>,
    opts: &TimelineOptions<'_>,
) -> Vec<TimelineItem> {
    let visible: Vec<(usize, &Message)> = messages
        .iter()
        .enumerate()
        .filter(|(_, msg)| channel_message_visible(msg, messages, opts.fold_replies, opts.provider))
        .collect();

    let mut items = Vec::with_capacity(visible.len() + 4);
    let mut last_date: Option<String> = None;

    for (vis_pos, &(orig_idx, msg)) in visible.iter().enumerate() {
        let day = message_day(&msg.ts);
        if last_date.as_deref() != Some(day.as_str()) {
            items.push(TimelineItem::DateDivider {
                date_label: format_date_label(&day, opts.now_unix),
            });
            last_date = Some(day);
        }
        let grouped_with_prev = vis_pos > 0 && can_group(visible[vis_pos - 1].1, msg);
        let grouped_with_next =
            vis_pos + 1 < visible.len() && can_group(msg, visible[vis_pos + 1].1);

        let reply_count = if opts.fold_replies {
            thread_reply_count(messages, &msg.msg_id, opts.provider, true, 0)
        } else {
            0
        };
        let outbox_status = compute_outbox_badge(msg, opts.outbox_by_client_id);
        let read_ticks = if outbox_status.is_some() {
            ReadTickDisplay::None
        } else {
            compute_read_tick_display(msg, opts.provider, opts.is_group)
        };

        items.push(TimelineItem::MessageRow {
            index: orig_idx,
            message: Box::new(msg.clone()),
            grouped_with_prev,
            grouped_with_next,
            selected: selected_idx == Some(orig_idx),
            marked: marked_ids.contains(&msg.msg_id),
            thread_reply_count: reply_count,
            outbox_status,
            read_ticks,
        });
    }

    items
}

/// Places each staged reply directly under the message it answers. A draft with no target, or
/// whose target has no row, goes to the end so no staged reply is ever invisible.
pub fn interleave_staged_reply_drafts(
    items: &mut Vec<TimelineItem>,
    drafts: &[StagedReplyDraft],
    messages: &[Message],
) {
    let mut trailing = Vec::new();
    for draft in drafts {
        let target_ix = draft
            .reply_to_id
            .as_deref()
            .and_then(|id| position_by_msg_id(messages, id));
        let target = target_ix.and_then(|ix| messages.get(ix));
        let card = TimelineItem::StagedReplyDraft {
            draft: Box::new(draft.clone()),
            target_sender: target.map(|msg| msg.sender_name.clone()),
            target_snippet: target.map(|msg| truncate_reply_quote(&msg.body)),
        };
        let Some(row) = target_ix.and_then(|ix| timeline_row_ix(items, ix)) else {
            trailing.push(card);
            continue;
        };
        if let Some(TimelineItem::MessageRow {
            grouped_with_next, ..
        }) = items.get_mut(row)
        {
            *grouped_with_next = false;
        }
        let mut at = row + 1;
        while matches!(items.get(at), Some(TimelineItem::StagedReplyDraft { .. })) {
            at += 1;
        }
        // The card splits a sender's run of messages, so the next one starts a new group.
        if let Some(TimelineItem::MessageRow {
            grouped_with_prev, ..
        }) = items.get_mut(at)
        {
            *grouped_with_prev = false;
        }
        items.insert(at, card);
    }
    items.append(&mut trailing);
}

/// One run of a message body: either plain text or a link the user can click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextSegment {
    /// Text that is not a link, exactly as it appears in the body.
    Text(String),
    /// A link. `display` is what the bubble shows, `target` is what opens.
    Link { display: String, target: String },
}

impl TextSegment {
    /// The canonical openable target, for de-duplicating link lists.
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::Text(_) => None,
            Self::Link { target, .. } => Some(target),
        }
    }
}

/// The schemes a link may carry. Anything else (`javascript:`, `file:`, `data:`, ...)
/// is refused everywhere, so a message body can never steer the shell.
const SAFE_URL_SCHEMES: [&str; 3] = ["http://", "https://", "mailto:"];

/// `true` when `url` is a link this app is willing to hand to the browser or mail client.
pub fn is_safe_link_target(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let Some(scheme) = SAFE_URL_SCHEMES
        .iter()
        .find(|scheme| lower.starts_with(*scheme))
    else {
        return false;
    };
    // `https://` on its own is not a link; a host or payload must follow the slashes.
    trimmed[scheme.len()..].chars().any(|c| c != '/')
}

/// Trailing punctuation that ends a sentence rather than the URL itself.
const TRAILING_PUNCTUATION: [char; 10] = ['.', ',', ';', '!', '?', ')', ']', '>', '"', '\''];

/// Strips sentence punctuation from the end of `url`.
///
/// A closing `)` or `]` that balances an opening one inside the URL stays, so
/// `https://en.wikipedia.org/wiki/Rust_(programming_language)` survives, and a query
/// string such as `?knvt=MWdqcz...==` keeps its tail.
fn trim_trailing_punctuation(url: &str) -> &str {
    let mut end = url.len();
    while end > 0 {
        let last = url[..end].chars().next_back();
        let Some(last) = last else { break };
        if !TRAILING_PUNCTUATION.contains(&last) {
            break;
        }
        if matches!(last, ')' | ']') {
            let opened = if last == ')' { '(' } else { '[' };
            let body = &url[..end];
            // `Rust_(programming_language)` closes a bracket it opened, so keep it.
            // A sentence-final `(see https://x)` does not, so drop it.
            if body.matches(opened).count() >= body.matches(last).count() {
                break;
            }
        }
        end -= last.len_utf8();
    }
    &url[..end]
}

/// Canonical form of a detected link: `www.` grows an `https://` scheme, Slack mail
/// links keep `mailto:`.
fn canonical_target(raw: &str) -> Option<String> {
    let candidate = if raw.to_ascii_lowercase().starts_with("www.") {
        format!("https://{raw}")
    } else {
        raw.to_owned()
    };
    if is_safe_link_target(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

/// `true` when `candidate` starts the visible shape of a link.
fn looks_like_link(candidate: &str) -> bool {
    let lower = candidate.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("www.")
}

/// A link found in a body: where it starts, where it ends, what it shows, what it opens.
struct FoundLink {
    start: usize,
    end: usize,
    display: String,
    target: String,
}

/// Finds the next link in `text` at or after `from`.
fn find_link(text: &str, from: usize) -> Option<FoundLink> {
    let bytes = text.as_bytes();
    let mut search = from;
    while search < text.len() {
        if !text.is_char_boundary(search) {
            search += 1;
            continue;
        }
        // A Slack link wraps the target in angle brackets: `<https://x|label>` / `<mailto:a|b>`.
        let slack_open = text.as_bytes()[search] == b'<';
        let candidate_start = search + usize::from(slack_open);
        if !starts_at_word_boundary(bytes, candidate_start) {
            search += 1;
            continue;
        }
        if slack_open {
            if let Some(found) = find_slack_link(text, search, candidate_start) {
                return Some(found);
            }
            search += 1;
            continue;
        }
        let candidate = &text[candidate_start..];
        if !looks_like_link(candidate) {
            search += 1;
            continue;
        }
        let raw = scan_link_body(candidate);
        if raw.is_empty() {
            search += 1;
            continue;
        }
        let cleaned = trim_trailing_punctuation(raw);
        if let Some(target) = canonical_target(cleaned) {
            return Some(FoundLink {
                start: search,
                end: candidate_start + cleaned.len(),
                display: cleaned.to_owned(),
                target,
            });
        }
        search = candidate_start + 1;
    }
    None
}

/// Unescapes the three HTML entities Slack encodes in message bodies (`&amp;`, `&lt;`, `&gt;`).
pub fn unescape_slack_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// A Slack `<target|label>` / `<target>` link closing at the next `>`, if it is safe.
fn find_slack_link(text: &str, start: usize, candidate_start: usize) -> Option<FoundLink> {
    let inner_len = text[candidate_start..].find('>')?;
    let inner = &text[candidate_start..candidate_start + inner_len];
    let (raw, label) = match inner.split_once('|') {
        Some((raw, label)) => (raw, Some(label.trim()).filter(|l| !l.is_empty())),
        None => (inner, None),
    };
    let raw_unescaped = unescape_slack_entities(raw);
    if !looks_like_link(&raw_unescaped) {
        return None;
    }
    let target = canonical_target(trim_trailing_punctuation(&raw_unescaped))?;
    let display = label.map(unescape_slack_entities).unwrap_or(raw_unescaped);
    Some(FoundLink {
        start,
        end: candidate_start + inner_len + 1,
        display,
        target,
    })
}

/// `true` when `ix` does not sit inside a word, so `xhttps://` is not a link.
fn starts_at_word_boundary(bytes: &[u8], ix: usize) -> bool {
    if ix == 0 {
        return true;
    }
    let prev = bytes[ix - 1];
    matches!(
        prev,
        b' ' | b'\n' | b'\t' | b'(' | b'[' | b'<' | b'"' | b'\'' | b',' | b';' | b':'
    )
}

/// Characters that end a link. Whitespace and the Slack closing bracket stop it.
fn is_link_terminator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\u{201C}' | '\u{201D}' | '`')
}

/// The run of characters that can belong to a link, before punctuation trimming.
fn scan_link_body(candidate: &str) -> &str {
    let end = candidate
        .char_indices()
        .find(|(_, c)| is_link_terminator(*c))
        .map(|(ix, _)| ix)
        .unwrap_or(candidate.len());
    &candidate[..end]
}

/// Splits a rendered message body into plain text and links.
///
/// Inline rendering and `Ctrl+O` both read this, so a URL looks the same in the bubble
/// as it does in the `Open` palette.
pub fn split_text_and_links(text: &str) -> Vec<TextSegment> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(found) = find_link(text, cursor) {
        if found.start > cursor {
            out.push(TextSegment::Text(text[cursor..found.start].to_owned()));
        }
        out.push(TextSegment::Link {
            display: found.display,
            target: found.target,
        });
        cursor = found.end;
    }
    if cursor < text.len() {
        out.push(TextSegment::Text(text[cursor..].to_owned()));
    }
    out
}

/// Extracts every link target in `text`, in the order they appear, de-duplicated.
pub fn extract_links(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for segment in split_text_and_links(text) {
        if let Some(target) = segment.target()
            && !out.iter().any(|existing| existing == target)
        {
            out.push(target.to_owned());
        }
    }
    out
}

/// Extracts links and any media attachment filename from a message.
///
/// This feeds `Ctrl+O` (`"Open links and attachments in chat"`).
pub fn extract_links_and_media(message: &Message) -> Vec<String> {
    let mut out = extract_links(&message.body);
    if let Some(filename) = message.filename.as_deref().filter(|f| !f.is_empty())
        && !out.iter().any(|existing| existing == filename)
    {
        out.push(filename.to_owned());
    }
    out
}

fn url_host_without_www(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.strip_prefix("www.").unwrap_or(host);
    (!host.is_empty()).then_some(host)
}

fn is_slack_url_preview_label(url: &str, label: &str) -> bool {
    let label = label.trim();
    if label.is_empty() || label.eq_ignore_ascii_case(url) {
        return true;
    }
    if let Some(addr) = url.strip_prefix("mailto:")
        && label.eq_ignore_ascii_case(addr)
    {
        return true;
    }
    let Some(host) = url_host_without_www(url) else {
        return false;
    };
    let label_lower = label.to_ascii_lowercase();
    let label_stripped = label_lower
        .strip_prefix("https://")
        .or_else(|| label_lower.strip_prefix("http://"))
        .unwrap_or(&label_lower);
    let label_stripped = label_stripped
        .strip_prefix("www.")
        .unwrap_or(label_stripped);
    let host_lower = host.to_ascii_lowercase();
    if let Some(after_host) = label_stripped.strip_prefix(&host_lower) {
        return after_host.is_empty()
            || after_host.starts_with(['/', '?', '#', '\u{2026}'])
            || after_host.starts_with("...");
    }
    false
}

/// Cleans one line of Slack text for clipboard copy, returning the cleaned line, every link
/// target found on it, and the URL if the whole trimmed line was a single Slack `<url|...>` link.
fn clean_slack_line_for_copy(line: &str) -> (String, Vec<String>, Option<String>) {
    let mut out = String::with_capacity(line.len());
    let mut urls = Vec::new();
    let mut cursor = 0usize;
    let mut link_count = 0usize;
    let mut has_non_ws_text = false;
    let mut sole_slack_link_target: Option<String> = None;

    while let Some(found) = find_link(line, cursor) {
        if found.start > cursor {
            let prefix = &line[cursor..found.start];
            if !prefix.trim().is_empty() {
                has_non_ws_text = true;
            }
            out.push_str(&unescape_slack_entities(prefix));
        }
        let is_slack_token = line.as_bytes().get(found.start) == Some(&b'<');
        let clean_url = unescape_slack_entities(&found.target);
        if is_slack_token {
            if is_slack_url_preview_label(&clean_url, &found.display) {
                out.push_str(&clean_url);
            } else {
                out.push_str(&found.display);
                out.push_str(" (");
                out.push_str(&clean_url);
                out.push(')');
            }
        } else {
            out.push_str(&clean_url);
        }
        urls.push(clean_url.clone());
        link_count += 1;
        if is_slack_token && link_count == 1 {
            sole_slack_link_target = Some(clean_url);
        } else {
            sole_slack_link_target = None;
        }
        cursor = found.end;
    }
    if cursor < line.len() {
        let tail = &line[cursor..];
        if !tail.trim().is_empty() {
            has_non_ws_text = true;
        }
        out.push_str(&unescape_slack_entities(tail));
    }
    let sole = if !has_non_ws_text && link_count == 1 {
        sole_slack_link_target
    } else {
        None
    };
    (out, urls, sole)
}

/// Turns raw Slack mrkdwn into clean clipboard text: unescapes HTML entities, rewrites
/// `<url|label>` tokens to the bare URL or `label (url)`, and drops redundant link-only
/// unfurl lines that repeat an earlier URL.
pub fn clean_slack_text_for_copy(text: &str) -> String {
    let mut out_lines: Vec<String> = Vec::new();
    let mut emitted_urls: BTreeSet<String> = BTreeSet::new();
    let mut omitted_any = false;

    for raw_line in text.split('\n') {
        let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if raw_line.trim().is_empty() {
            if !omitted_any || !out_lines.last().is_some_and(String::is_empty) {
                out_lines.push(String::new());
            }
            continue;
        }
        let (cleaned, urls, sole_slack_url) = clean_slack_line_for_copy(raw_line);
        if let Some(url) = sole_slack_url
            && emitted_urls.contains(&url)
        {
            while out_lines.last().is_some_and(String::is_empty) {
                out_lines.pop();
            }
            omitted_any = true;
            continue;
        }
        emitted_urls.extend(urls);
        out_lines.push(cleaned);
    }
    if omitted_any {
        while out_lines.last().is_some_and(String::is_empty) {
            out_lines.pop();
        }
    }
    out_lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use postbox_core::{ChatKey, MediaKind};

    fn msg(id: &str, sender: &str, from_me: bool, ts: &str, body: &str) -> Message {
        Message {
            chat: ChatKey::new(Provider::Slack, "T1", "C1"),
            msg_id: id.into(),
            sender_id: sender.into(),
            sender_name: sender.into(),
            from_me,
            ts: ts.into(),
            body: body.into(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind: None,
            mime_type: None,
            filename: None,
            file_size: None,
            reactions: vec![],
            read_status: ReadStatus::Read,
            deleted: false,
        }
    }

    fn staged(id: &str, reply_to: Option<&str>) -> StagedReplyDraft {
        StagedReplyDraft {
            draft_id: id.into(),
            chat: msg("1", "u1", false, "2026-11-25T10:00:00Z", "").chat,
            reply_to_id: reply_to.map(str::to_owned),
            source: String::new(),
            text_body: "Draft".into(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn staged_replies_sit_under_their_message_and_orphans_go_last() {
        let messages = [
            msg("main:1", "u1", false, "2026-11-25T10:00:00Z", "Question"),
            msg("main:2", "u1", false, "2026-11-25T10:01:00Z", "Still me"),
        ];
        let mut items = build_timeline_items(&messages, None, &BTreeSet::new());
        let drafts = [
            staged("x", Some("not-loaded")),
            staged("a", Some("1")),
            staged("loose", None),
            staged("b", Some("main:1")),
            staged("c", Some("main:2")),
        ];
        interleave_staged_reply_drafts(&mut items, &drafts, &messages);

        let layout: Vec<&str> = items
            .iter()
            .map(|item| match item {
                TimelineItem::DateDivider { .. } => "date",
                TimelineItem::MessageRow { message, .. } => message.msg_id.as_str(),
                TimelineItem::StagedReplyDraft { draft, .. } => draft.draft_id.as_str(),
            })
            .collect();
        assert_eq!(
            layout,
            ["date", "main:1", "a", "b", "main:2", "c", "x", "loose"]
        );
        for item in &items {
            if let TimelineItem::MessageRow {
                grouped_with_prev,
                grouped_with_next,
                ..
            } = item
            {
                assert!(!grouped_with_prev && !grouped_with_next);
            }
        }
        assert!(matches!(
            &items[2],
            TimelineItem::StagedReplyDraft { target_snippet: Some(text), .. } if text == "Question"
        ));
    }

    #[test]
    fn timeline_inserts_date_dividers_and_groups_consecutive_messages() {
        let m1 = msg("1", "u1", false, "2026-11-25T10:00:00Z", "Hello");
        let m2 = msg("2", "u1", false, "2026-11-25T10:01:00Z", "Still me");
        let mut m3 = msg("3", "u1", false, "2026-11-25T10:02:00Z", "Replying");
        m3.reply_to_id = Some("1".into());
        let m4 = msg("4", "u1", false, "2026-11-26T09:00:00Z", "Next day");

        let mut marked = BTreeSet::new();
        marked.insert("2".to_owned());

        let items = build_timeline_items(&[m1, m2, m3, m4], Some(1), &marked);
        assert_eq!(items.len(), 6);
        // An unset clock still never shows the raw ISO day.
        match &items[0] {
            TimelineItem::DateDivider { date_label } => {
                assert!(!date_label.contains('-'), "{date_label} is still ISO");
                assert!(date_label.starts_with("Nov 25"), "{date_label}");
            }
            _ => panic!("expected a date divider"),
        }
        match &items[1] {
            TimelineItem::MessageRow {
                grouped_with_prev,
                grouped_with_next,
                selected,
                marked,
                ..
            } => {
                assert!(!grouped_with_prev);
                assert!(grouped_with_next);
                assert!(!selected);
                assert!(!marked);
            }
            _ => panic!("expected message row"),
        }
        match &items[2] {
            TimelineItem::MessageRow {
                grouped_with_prev,
                grouped_with_next,
                selected,
                marked,
                ..
            } => {
                assert!(grouped_with_prev);
                assert!(!grouped_with_next);
                assert!(selected);
                assert!(marked);
            }
            _ => panic!("expected message row"),
        }
    }

    #[test]
    fn folded_slack_threads_hide_replies_and_count_on_root() {
        let root = msg("1700.1", "U1", false, "2026-11-26T10:00:00Z", "Root");
        let mut r1 = msg("1700.2", "U2", false, "2026-11-26T10:01:00Z", "Reply 1");
        r1.reply_to_id = Some("1700.1".into());
        let mut r2 = msg("1700.3", "U1", true, "2026-11-26T10:02:00Z", "Broadcast");
        r2.reply_to_id = Some("1700.1".into());
        r2.reply_broadcast = true;

        let empty = BTreeMap::new();
        let items = build_timeline_items_with_options(
            &[root, r1, r2],
            None,
            &BTreeSet::new(),
            &TimelineOptions {
                provider: Provider::Slack,
                is_group: true,
                fold_replies: true,
                outbox_by_client_id: &empty,
                now_unix: 0,
            },
        );
        // Divider + root + broadcast (r1 folded away!)
        assert_eq!(items.len(), 3);
        match &items[1] {
            TimelineItem::MessageRow {
                thread_reply_count,
                read_ticks,
                ..
            } => {
                assert_eq!(*thread_reply_count, 2);
                assert_eq!(*read_ticks, ReadTickDisplay::None);
            }
            _ => panic!("expected root row"),
        }
    }

    #[test]
    fn played_status_shows_the_double_played_tick_on_own_messages_only() {
        let mut mine = msg("1", "me", true, "2026-11-26T10:00:00Z", "");
        mine.read_status = ReadStatus::Played;
        let tick = compute_read_tick_display(&mine, Provider::Whatsapp, false);
        assert_eq!(tick, ReadTickDisplay::DoublePlayed);
        assert_eq!(tick.symbol(), "✓✓");

        mine.from_me = false;
        let tick = compute_read_tick_display(&mine, Provider::Whatsapp, false);
        assert_eq!(tick, ReadTickDisplay::None);
    }

    #[test]
    fn dividers_read_as_today_yesterday_and_calendar_days() {
        // 2026-11-28T12:00:00Z
        let now = 1_795_867_200;
        let yesterday = msg("1", "u1", false, "2026-11-27T09:00:00Z", "Yesterday");
        let today = msg("2", "u1", false, "2026-11-28T09:00:00Z", "Today");
        let items = build_timeline_items_with_options(
            &[yesterday, today],
            None,
            &BTreeSet::new(),
            &TimelineOptions {
                provider: Provider::Slack,
                is_group: false,
                fold_replies: false,
                outbox_by_client_id: &BTreeMap::new(),
                now_unix: now,
            },
        );
        let labels: Vec<String> = items
            .iter()
            .filter_map(|item| match item {
                TimelineItem::DateDivider { date_label } => Some(date_label.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "Yesterday \u{00B7} Nov 27".to_owned(),
                "Today \u{00B7} Nov 28".to_owned(),
            ]
        );
        for label in &labels {
            assert!(!label.contains('-'), "{label} still shows an ISO day");
        }
    }

    #[test]
    fn extract_links_and_media_finds_urls_and_attachment() {
        let mut m = msg(
            "1",
            "u1",
            false,
            "2026-11-26T12:34:00Z",
            "Check https://example.com/docs, and (http://127.0.0.1:8080/test).",
        );
        m.media_kind = Some(MediaKind::Document);
        m.filename = Some("spec.pdf".into());

        let links = extract_links_and_media(&m);
        assert_eq!(
            links,
            vec![
                "https://example.com/docs",
                "http://127.0.0.1:8080/test",
                "spec.pdf",
            ]
        );
        assert_eq!(format_time_hm(&m.ts), "12:34");
    }

    #[test]
    fn a_slack_epoch_timestamp_becomes_a_clock_and_a_day() {
        // 2023-11-14T22:13:20Z, the shape a Slack `ts` arrives in.
        assert_eq!(format_time_hm("1700000000.123456"), "22:13");
        assert_eq!(format_time_hm("1700000000"), "22:13");
        assert_eq!(message_day("1700000000.123456"), "2023-11-14");
        // Two replies in the same second share a day and therefore a group.
        assert_eq!(
            message_day("1700000000.111111"),
            message_day("1700000000.222222")
        );
        // A plain short id is not a clock reading.
        assert_eq!(format_time_hm("1700"), "1700");
    }

    #[test]
    fn a_raw_slack_epoch_never_reaches_a_date_divider() {
        let root = msg(
            "1700000000.123456",
            "u1",
            false,
            "1700000000.123456",
            "Root",
        );
        let reply = msg(
            "1700000060.123456",
            "u2",
            false,
            "1700000060.123456",
            "Reply",
        );
        let items = build_timeline_items_with_options(
            &[root, reply],
            None,
            &BTreeSet::new(),
            &TimelineOptions {
                provider: Provider::Slack,
                is_group: false,
                fold_replies: false,
                outbox_by_client_id: &BTreeMap::new(),
                now_unix: 1_795_867_200,
            },
        );
        let labels: Vec<String> = items
            .iter()
            .filter_map(|item| match item {
                TimelineItem::DateDivider { date_label } => Some(date_label.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, vec!["Nov 14, 2023".to_owned()]);
    }

    #[test]
    fn split_text_and_links_handles_plain_mail_www_and_slack_links() {
        let segments = split_text_and_links(
            "see https://www.instagram.com/reel/abc123/ and mailto:hi@example.com or www.hetzner.com/support",
        );
        let links: Vec<(&str, &str)> = segments
            .iter()
            .filter_map(|s| match s {
                TextSegment::Link { display, target } => Some((display.as_str(), target.as_str())),
                TextSegment::Text(_) => None,
            })
            .collect();
        assert_eq!(
            links,
            vec![
                (
                    "https://www.instagram.com/reel/abc123/",
                    "https://www.instagram.com/reel/abc123/"
                ),
                ("mailto:hi@example.com", "mailto:hi@example.com"),
                ("www.hetzner.com/support", "https://www.hetzner.com/support"),
            ]
        );
    }

    #[test]
    fn split_text_and_links_wraps_slack_formatted_links() {
        let body = "<https://example.com/a?b=1|Example A> and <https://example.com/plain> and <mailto:x@y.z|Mail>";
        let segments = split_text_and_links(body);
        let links: Vec<(&str, &str)> = segments
            .iter()
            .filter_map(|s| match s {
                TextSegment::Link { display, target } => Some((display.as_str(), target.as_str())),
                TextSegment::Text(_) => None,
            })
            .collect();
        assert_eq!(
            links,
            vec![
                ("Example A", "https://example.com/a?b=1"),
                ("https://example.com/plain", "https://example.com/plain"),
                ("Mail", "mailto:x@y.z"),
            ]
        );
    }

    #[test]
    fn split_text_and_links_trims_punctuation_without_eating_query_or_parens() {
        assert_eq!(
            extract_links("look https://x.dev/t?knvt=MWdqcz==."),
            vec!["https://x.dev/t?knvt=MWdqcz=="]
        );
        assert_eq!(
            extract_links("see https://en.wikipedia.org/wiki/Rust_(programming_language)"),
            vec!["https://en.wikipedia.org/wiki/Rust_(programming_language)"]
        );
        assert_eq!(
            extract_links("(see https://x.dev/page)"),
            vec!["https://x.dev/page"]
        );
        assert_eq!(
            extract_links("trailing https://x.dev/!"),
            vec!["https://x.dev/"]
        );
    }

    #[test]
    fn unsafe_schemes_are_never_links() {
        assert!(extract_links("javascript:alert(1)").is_empty());
        assert!(extract_links("file:///etc/passwd").is_empty());
        assert!(extract_links("data:text/html,<b>x</b>").is_empty());
        assert!(extract_links("<javascript:alert(1)|click>").is_empty());
        assert!(!is_safe_link_target("javascript:alert(1)"));
        assert!(!is_safe_link_target("file:///etc/passwd"));
        assert!(!is_safe_link_target("data:text/plain,hi"));
        assert!(is_safe_link_target("mailto:hi@example.com"));
        assert!(!is_safe_link_target("mailto:"));
        assert!(is_safe_link_target("https://example.com"));
        assert!(!is_safe_link_target("https://"));
    }

    #[test]
    fn a_url_glued_to_a_word_is_not_a_link() {
        assert!(extract_links("xhttps://nope.dev").is_empty());
    }

    #[test]
    fn ambiguous_failed_badge_names_the_server_reason() {
        let label = failed_send_label("failed to get group members", true);
        let head = "Delivery unconfirmed (failed to get group members)";
        assert!(label.starts_with(head));
        assert!(label.ends_with("click or press Enter to retry"));
        assert_eq!(
            failed_send_label("delivery unconfirmed", true),
            "Delivery unconfirmed \u{2014} click or press Enter to retry"
        );
        assert_eq!(
            failed_send_label("  ", true),
            "Delivery unconfirmed \u{2014} click or press Enter to retry"
        );
        assert_eq!(
            failed_send_label("boom", false),
            "Failed: boom \u{2014} click or press Enter to retry"
        );
    }

    #[test]
    fn slack_figma_links_unescape_entities_and_deduplicate_unfurl_on_copy() {
        let raw = concat!(
            "<https://www.figma.com/design/mx7pQHZcdFbkbd6vNAorIK/",
            "shop_PricingTest_12_26?node-id=0-1&amp;p=f&amp;t=U8wHbAyOvIbz3Skw-0|",
            "figma.com/design/\u{2026}/shop_PricingTest_12_26",
            "?t=\u{2026}&amp;node-id=0-1&amp;\u{2026}>",
            "\n\n",
            "<https://www.figma.com/design/mx7pQHZcdFbkbd6vNAorIK/",
            "shop_PricingTest_12_26?node-id=0-1&amp;p=f&amp;t=U8wHbAyOvIbz3Skw-0|",
            "*shop\u{FF3F}PricingTest\u{FF3F}12\u{FF3F}26*>"
        );
        let expected_url = concat!(
            "https://www.figma.com/design/mx7pQHZcdFbkbd6vNAorIK/",
            "shop_PricingTest_12_26?node-id=0-1&p=f&t=U8wHbAyOvIbz3Skw-0"
        );
        let expected_display =
            "figma.com/design/\u{2026}/shop_PricingTest_12_26?t=\u{2026}&node-id=0-1&\u{2026}";

        let segments = split_text_and_links(raw);
        let first_link = segments.iter().find_map(|seg| match seg {
            TextSegment::Link { display, target } => Some((display.as_str(), target.as_str())),
            TextSegment::Text(_) => None,
        });
        assert_eq!(first_link, Some((expected_display, expected_url)));
        assert_eq!(extract_links(raw), vec![expected_url]);
        assert_eq!(clean_slack_text_for_copy(raw), expected_url);
    }

    #[test]
    fn clean_slack_text_for_copy_keeps_human_labels_and_unescapes_prose() {
        assert_eq!(
            clean_slack_text_for_copy("<https://example.com/a?x=1&amp;y=2|Checkout copy>"),
            "Checkout copy (https://example.com/a?x=1&y=2)"
        );
        assert_eq!(
            clean_slack_text_for_copy("<https://example.com/a?x=1&amp;y=2>"),
            "https://example.com/a?x=1&y=2"
        );
        assert_eq!(
            clean_slack_text_for_copy("A &amp; B &lt;3 &gt; C"),
            "A & B <3 > C"
        );
        assert_eq!(
            unescape_slack_entities("&amp;lt;stay&amp;gt;"),
            "&lt;stay&gt;"
        );
    }

    #[test]
    fn split_leading_reply_quote_strips_whatsapp_quote_block() {
        let (quote, body) = split_leading_reply_quote("> Is it easy to push?\nyeah not hard");
        assert_eq!(quote.as_deref(), Some("Is it easy to push?"));
        assert_eq!(body, "yeah not hard");

        let (quote, body) = split_leading_reply_quote("> line one\n> line two\n\nyeah not hard");
        assert_eq!(quote.as_deref(), Some("line one line two"));
        assert_eq!(body, "yeah not hard");

        assert_eq!(
            split_leading_reply_quote("> Is it easy?\n"),
            (Some("Is it easy?".to_owned()), String::new())
        );
        assert_eq!(
            split_leading_reply_quote("plain body\n> late quote"),
            (None, "plain body\n> late quote".to_owned())
        );
    }

    #[test]
    fn resolve_reply_quote_prefers_inline_quote_and_never_shows_raw_ids() {
        let (inline, body) = split_leading_reply_quote("> Is it easy to push...\nyeah not hard");
        assert_eq!(body, "yeah not hard");
        let quote = resolve_reply_quote(None, inline, false);
        assert_eq!(quote.sender, None);
        assert_eq!(quote.snippet, "Is it easy to push...");
        assert!(!quote.snippet.contains("3AD2CF1727C2C4290799"));
        assert!(!quote.broadcast);

        let (inline, body) = split_leading_reply_quote("> Is it easy...\nyeah not hard");
        assert_eq!(body, "yeah not hard");
        let quote = resolve_reply_quote(
            Some(("Matt".to_owned(), "Parent text".to_owned())),
            inline,
            false,
        );
        assert_eq!(quote.sender.as_deref(), Some("Matt"));
        assert_eq!(quote.snippet, "Is it easy...");

        let quote = resolve_reply_quote(
            Some(("message".to_owned(), "Parent text".to_owned())),
            None,
            false,
        );
        assert_eq!(quote.sender, None);
        assert_eq!(quote.snippet, "Parent text");

        let quote = resolve_reply_quote(None, None, false);
        assert_eq!(quote.sender, None);
        assert_eq!(quote.snippet, "Original message");

        let long = "x".repeat(200);
        let quote = resolve_reply_quote(Some(("Matt".to_owned(), long)), None, true);
        assert_eq!(quote.snippet.chars().count(), 160);
        assert!(quote.snippet.ends_with('…'));
        assert!(quote.broadcast);
    }

    #[test]
    fn resolve_reply_quote_shows_the_real_caption_over_a_media_placeholder() {
        let snippet = |inline: &str, parent: &str| {
            let parent = Some(("Matt".to_owned(), parent.to_owned()));
            resolve_reply_quote(parent, Some(inline.to_owned()), false).snippet
        };
        assert_eq!(snippet("Sent image", "Kitchen plan"), "Kitchen plan");
        assert_eq!(snippet("sent GIF", "Kitchen plan"), "Kitchen plan");
        assert_eq!(snippet("Sent image", "[Media]"), "Sent image");
        assert_eq!(snippet("Sent image", "IMG_0042.JPG"), "Sent image");
        assert_eq!(snippet("Sent photo", "Sent image"), "Sent photo");
        assert_eq!(snippet("Look at this", "Kitchen plan"), "Look at this");
    }
}
