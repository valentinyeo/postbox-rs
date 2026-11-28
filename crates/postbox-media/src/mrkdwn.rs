//! Slack mrkdwn parsing for timeline message bodies.
//!
//! Slack sends `*bold*`, `_italic_`, `> quotes`, `<@U123>` mentions, `<https://x|label>`
//! links and `:shortcode:` emoji. Rendering the raw text leaks tokens like
//! `<mailto:a@b|c>` onto the screen, so the body is parsed once into blocks and
//! styled spans before it reaches GPUI.

use crate::avatar::lookup_standard_slack_emoji;

/// Maximum bytes read for a single `:shortcode:` name.
pub const MAX_SHORTCODE_NAME_BYTES: usize = 64;

/// One styled run inside a line of Slack mrkdwn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MrkdwnSpan {
    Text(String),
    Bold(String),
    Italic(String),
    /// Display text for a mention, already carrying its `@` prefix (`@here`, `@Zülal`).
    Mention(String),
    Link {
        url: String,
        label: String,
    },
}

impl MrkdwnSpan {
    /// Plain text a reader sees, used for accessibility labels and tests.
    pub fn display_text(&self) -> &str {
        match self {
            Self::Text(t) | Self::Bold(t) | Self::Italic(t) | Self::Mention(t) => t,
            Self::Link { label, .. } => label,
        }
    }
}

/// Visual shape of a whole block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MrkdwnBlockKind {
    Paragraph,
    Quote,
    Bullet,
}

/// One paragraph, quote or bullet group. Quote and paragraph blocks keep their lines together
/// so a multi-line quote draws a single left border.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MrkdwnBlock {
    pub kind: MrkdwnBlockKind,
    pub lines: Vec<Vec<MrkdwnSpan>>,
}

impl MrkdwnBlock {
    /// Plain text with lines joined by newlines.
    pub fn plain_text(&self) -> String {
        self.lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(MrkdwnSpan::display_text)
                    .collect::<Vec<_>>()
                    .join("")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Parses Slack mrkdwn without resolving `<@U123>` user ids.
pub fn parse_mrkdwn(text: &str) -> Vec<MrkdwnBlock> {
    parse_mrkdwn_with(text, &|_| None)
}

/// Parses Slack mrkdwn, resolving `<@U123>` through `resolve_user` to a display name.
pub fn parse_mrkdwn_with(
    text: &str,
    resolve_user: &dyn Fn(&str) -> Option<String>,
) -> Vec<MrkdwnBlock> {
    let mut blocks: Vec<MrkdwnBlock> = Vec::new();
    for raw_line in text.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (kind, content) = if let Some(rest) = trimmed.strip_prefix('>') {
            (MrkdwnBlockKind::Quote, rest.trim_start())
        } else if let Some(rest) = strip_bullet_marker(trimmed) {
            (MrkdwnBlockKind::Bullet, rest)
        } else {
            (MrkdwnBlockKind::Paragraph, trimmed)
        };
        if content.is_empty() {
            continue;
        }
        let spans = parse_inline(content, resolve_user);
        match blocks.last_mut() {
            Some(last)
                if last.kind == kind
                    && matches!(kind, MrkdwnBlockKind::Quote | MrkdwnBlockKind::Paragraph) =>
            {
                last.lines.push(spans);
            }
            _ => blocks.push(MrkdwnBlock {
                kind,
                lines: vec![spans],
            }),
        }
    }
    blocks
}

/// Parses inline styling inside one logical line.
pub fn parse_inline(text: &str, resolve_user: &dyn Fn(&str) -> Option<String>) -> Vec<MrkdwnSpan> {
    parse_inline_inner(text, resolve_user)
}

/// Strips a leading bullet marker from an already-trimmed line.
///
/// `•` always marks a bullet. `-`, `*` and `1.` only do when a space follows, so a negative
/// number, a stray asterisk or a `-` used as a dash never turns into a list item.
fn strip_bullet_marker(line: &str) -> Option<&str> {
    if let Some(rest) = line.strip_prefix('\u{2022}') {
        return Some(rest.trim_start());
    }
    for marker in ['-', '*'] {
        if let Some(rest) = line.strip_prefix(marker)
            && rest.starts_with(' ')
        {
            return Some(rest.trim_start());
        }
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if (1..=3).contains(&digits) {
        let rest = &line[digits..];
        if let Some(rest) = rest.strip_prefix('.')
            && rest.starts_with(' ')
        {
            return Some(rest.trim_start());
        }
        if let Some(rest) = rest.strip_prefix(')')
            && rest.starts_with(' ')
        {
            return Some(rest.trim_start());
        }
    }
    None
}

/// True when a `*` or `_` at byte `index` may open an emphasis span.
///
/// Slack refuses emphasis glued to a word, so `snake_case_name` stays literal text.
fn opens_emphasis(text: &str, index: usize) -> bool {
    if index == 0 {
        return true;
    }
    text[..index]
        .chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || is_open_punctuation(c))
}

fn is_open_punctuation(c: char) -> bool {
    matches!(
        c,
        '(' | '[' | '{' | '<' | '"' | '\'' | '\u{201C}' | '\u{2018}'
    )
}

fn parse_inline_inner(
    text: &str,
    resolve_user: &dyn Fn(&str) -> Option<String>,
) -> Vec<MrkdwnSpan> {
    let mut spans: Vec<MrkdwnSpan> = Vec::new();
    let mut pending = String::new();
    let mut i = 0usize;

    let flush = |pending: &mut String, spans: &mut Vec<MrkdwnSpan>| {
        if !pending.is_empty() {
            spans.push(MrkdwnSpan::Text(std::mem::take(pending)));
        }
    };

    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with('<')
            && let Some(end) = find_angle_end(rest)
        {
            let inner = &rest[1..end];
            if let Some(span) = parse_angle_token(inner, resolve_user) {
                flush(&mut pending, &mut spans);
                spans.push(span);
                i += end + 1;
                continue;
            }
            // Unknown `<...>` shapes never leak their brackets.
            flush(&mut pending, &mut spans);
            if let Some(span) = plain_from_inner(inner) {
                spans.push(span);
            }
            i += end + 1;
            continue;
        }
        if rest.starts_with('*')
            && opens_emphasis(text, i)
            && let Some(inner_end) = find_closing_marker(text, i + 1, '*')
        {
            let inner = &text[i + 1..inner_end];
            if !inner.trim().is_empty() {
                flush(&mut pending, &mut spans);
                spans.push(MrkdwnSpan::Bold(inner.to_owned()));
                i = inner_end + 1;
                continue;
            }
        }
        if rest.starts_with('_')
            && opens_emphasis(text, i)
            && let Some(inner_end) = find_closing_marker(text, i + 1, '_')
        {
            let inner = &text[i + 1..inner_end];
            if !inner.trim().is_empty() {
                flush(&mut pending, &mut spans);
                spans.push(MrkdwnSpan::Italic(inner.to_owned()));
                i = inner_end + 1;
                continue;
            }
        }
        if rest.starts_with(':')
            && let Some((end, unicode)) = read_standard_shortcode(text, i)
        {
            pending.push_str(unicode);
            i = end;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        pending.push(ch);
        i += ch.len_utf8();
    }
    flush(&mut pending, &mut spans);
    spans
}

/// Reads a `:name:` shortcode at `start`, resolving standard Slack emoji (with optional
/// `::skin-tone-N` chaining). Returns the byte offset after the token and the Unicode emoji.
fn read_standard_shortcode(text: &str, start: usize) -> Option<(usize, &'static str)> {
    let (name_end, name) = read_shortcode_name(text, start)?;
    let mut best: Option<(usize, &'static str)> =
        lookup_standard_slack_emoji(name).map(|emoji| (name_end, emoji));
    if let Some((tone_end, tone)) = read_shortcode_name(text, name_end)
        && tone.starts_with("skin-tone-")
    {
        let combined = format!("{name}::{tone}");
        if let Some(emoji) = lookup_standard_slack_emoji(&combined) {
            best = Some((tone_end, emoji));
        }
    }
    best
}

/// Reads `:name:` starting at `start`; returns the offset after the closing colon and the name.
fn read_shortcode_name(text: &str, start: usize) -> Option<(usize, &str)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b':') {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && end - start <= MAX_SHORTCODE_NAME_BYTES {
        let b = bytes[end];
        if b == b':' {
            if end == start + 1 {
                return None;
            }
            return Some((end + 1, &text[start + 1..end]));
        }
        if !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+')) {
            return None;
        }
        end += 1;
    }
    None
}

/// Returns the index of the closing `>` for an angle token that starts at byte 0.
fn find_angle_end(rest: &str) -> Option<usize> {
    rest.find('>')
}

/// Finds a closing emphasis marker, refusing an empty or whitespace-terminated span.
fn find_closing_marker(text: &str, from: usize, marker: char) -> Option<usize> {
    let hay = text.get(from..)?;
    let mut offset = 0usize;
    for ch in hay.chars() {
        if ch == marker && offset > 0 {
            let end = from + offset;
            let before = text[from..end].chars().next_back();
            if before.is_some_and(|c| !c.is_whitespace()) {
                return Some(end);
            }
        }
        offset += ch.len_utf8();
    }
    None
}

fn plain_from_inner(inner: &str) -> Option<MrkdwnSpan> {
    let label = inner.split('|').nth(1).unwrap_or(inner).trim();
    let label = label.strip_prefix('@').unwrap_or(label);
    if label.is_empty() {
        None
    } else {
        Some(MrkdwnSpan::Text(label.to_owned()))
    }
}

fn parse_angle_token(
    inner: &str,
    resolve_user: &dyn Fn(&str) -> Option<String>,
) -> Option<MrkdwnSpan> {
    if inner.is_empty() {
        return None;
    }
    // `<https://example.com|label>` and `<mailto:me@example.com|label>`
    if let Some((url, label)) = inner.split_once('|')
        && (url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:"))
    {
        return Some(MrkdwnSpan::Link {
            url: url.to_owned(),
            label: link_label(url, label),
        });
    }
    if inner.starts_with("http://") || inner.starts_with("https://") || inner.starts_with("mailto:")
    {
        return Some(MrkdwnSpan::Link {
            url: inner.to_owned(),
            label: link_label(inner, inner),
        });
    }
    // `<@U123>` and `<@U123|name>`
    if let Some(rest) = inner.strip_prefix('@') {
        let (id, label) = match rest.split_once('|') {
            Some((id, label)) => (id, Some(label)),
            None => (rest, None),
        };
        let name = label
            .map(str::to_owned)
            .or_else(|| resolve_user(id))
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "member".to_owned());
        return Some(MrkdwnSpan::Mention(format!("@{}", name.trim())));
    }
    // `<!here>`, `<!channel>`, `<!subteam^S123|@office-team>`
    if let Some(rest) = inner.strip_prefix('!') {
        let (command, label) = match rest.split_once('|') {
            Some((command, label)) => (command, Some(label)),
            None => (rest, None),
        };
        if let Some(handle) = command.strip_prefix("subteam^") {
            let name = label
                .map(|l| l.trim().trim_start_matches('@').to_owned())
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| handle.to_owned());
            return Some(MrkdwnSpan::Mention(format!("@{name}")));
        }
        return match command {
            "here" | "channel" | "everyone" => Some(MrkdwnSpan::Mention(format!("@{command}"))),
            _ if command.starts_with("date^") => {
                let text = label.map(str::trim).filter(|l| !l.is_empty());
                text.map(|t| MrkdwnSpan::Text(t.to_owned()))
            }
            _ => None,
        };
    }
    plain_from_inner(inner)
}

fn link_label(url: &str, label: &str) -> String {
    let label = label.trim();
    if !label.is_empty() {
        return label.to_owned();
    }
    url.strip_prefix("mailto:").unwrap_or(url).to_owned()
}

/// Renders one reaction emoji for a chip: `:rocket:` becomes `🚀` and an emoji already in
/// Unicode is returned untouched. Custom workspace emoji keep their shortcode, because only the
/// caller knows whether a texture exists for them.
pub fn reaction_display_emoji(emoji: &str) -> String {
    let trimmed = emoji.trim();
    if !trimmed.starts_with(':') {
        return trimmed.to_owned();
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut cursor = 0usize;
    let mut resolved_any = false;
    while cursor < trimmed.len() {
        if let Some((end, unicode)) = read_standard_shortcode(trimmed, cursor) {
            out.push_str(unicode);
            resolved_any = true;
            cursor = end;
            continue;
        }
        let ch = trimmed[cursor..].chars().next().unwrap_or(' ');
        out.push(ch);
        cursor += ch.len_utf8();
    }
    if resolved_any {
        out
    } else {
        trimmed.to_owned()
    }
}

/// True when any `:name:` in `text` names a standard Slack emoji or an emoji the caller knows.
/// Used to decide whether a body needs the emoji render path at all.
pub fn contains_resolvable_shortcode(text: &str, is_known_custom: &dyn Fn(&str) -> bool) -> bool {
    let mut cursor = 0usize;
    while cursor < text.len() {
        let Some(offset) = text[cursor..].find(':') else {
            return false;
        };
        let start = cursor + offset;
        if read_standard_shortcode(text, start).is_some() {
            return true;
        }
        if let Some((_, name)) = read_shortcode_name(text, start)
            && is_known_custom(name)
        {
            return true;
        }
        cursor = start + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bold_italic_and_quote_parse_into_styled_spans() {
        let spans = parse_inline("Key points: *GATE Weekly* and _shifted_", &|_| None);
        assert_eq!(
            spans,
            vec![
                MrkdwnSpan::Text("Key points: ".into()),
                MrkdwnSpan::Bold("GATE Weekly".into()),
                MrkdwnSpan::Text(" and ".into()),
                MrkdwnSpan::Italic("shifted".into()),
            ]
        );

        let blocks = parse_mrkdwn("> TRAFFIC · 1,287 sessions\n> GA4 tracked\n\nBody line");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].kind, MrkdwnBlockKind::Quote);
        assert_eq!(blocks[0].lines.len(), 2);
        assert_eq!(
            blocks[0].plain_text(),
            "TRAFFIC · 1,287 sessions\nGA4 tracked"
        );
        assert_eq!(blocks[1].kind, MrkdwnBlockKind::Paragraph);
    }

    #[test]
    fn bullets_stay_separate_and_lose_their_uneven_indent() {
        let blocks = parse_mrkdwn("  •  first\n  -   second\nplain");
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].kind, MrkdwnBlockKind::Bullet);
        assert_eq!(blocks[0].plain_text(), "first");
        assert_eq!(blocks[1].kind, MrkdwnBlockKind::Bullet);
        assert_eq!(blocks[1].plain_text(), "second");
        assert_eq!(blocks[2].plain_text(), "plain");
    }

    #[test]
    fn mentions_render_as_display_handles() {
        let resolve = |id: &str| match id {
            "U1" => Some("Zülal Yalimkilinc".to_owned()),
            _ => None,
        };
        let spans = parse_inline(
            "<@U1> <@U9> <!here> <!channel> <!subteam^S42|@office-team> <!subteam^S43>",
            &resolve,
        );
        let mentions: Vec<String> = spans
            .iter()
            .filter_map(|s| match s {
                MrkdwnSpan::Mention(m) => Some(m.clone()),
                MrkdwnSpan::Text(t) if t.trim().is_empty() => None,
                other => Some(format!("unexpected:{other:?}")),
            })
            .collect();
        assert_eq!(
            mentions,
            vec![
                "@Zülal Yalimkilinc",
                "@member",
                "@here",
                "@channel",
                "@office-team",
                "@S43",
            ]
        );
    }

    #[test]
    fn links_drop_their_brackets_and_keep_the_visible_label() {
        let spans = parse_inline(
            "see <https://inne.io/report|report> and <mailto:eirini@inne.io|eirini@inne.io>",
            &|_| None,
        );
        assert_eq!(
            spans,
            vec![
                MrkdwnSpan::Text("see ".into()),
                MrkdwnSpan::Link {
                    url: "https://inne.io/report".into(),
                    label: "report".into()
                },
                MrkdwnSpan::Text(" and ".into()),
                MrkdwnSpan::Link {
                    url: "mailto:eirini@inne.io".into(),
                    label: "eirini@inne.io".into()
                },
            ]
        );
        let bare = parse_inline("<https://inne.io>", &|_| None);
        assert_eq!(
            bare,
            vec![MrkdwnSpan::Link {
                url: "https://inne.io".into(),
                label: "https://inne.io".into()
            }]
        );
    }

    #[test]
    fn standard_shortcodes_become_unicode_and_custom_names_survive() {
        let spans = parse_inline(
            ":rocket: :white_check_mark: :eyes: :bar_chart: :cookie: :businesscat: :ok_hand::skin-tone-3:",
            &|_| None,
        );
        let toned = crate::avatar::lookup_standard_slack_emoji("ok_hand::skin-tone-3").unwrap();
        let expected = format!("🚀 ✅ 👀 📊 🍪 :businesscat: {toned}");
        let text: String = spans.iter().map(MrkdwnSpan::display_text).collect();
        assert_eq!(text, expected);
        assert!(!text.contains(":rocket:"));
    }

    #[test]
    fn dash_star_and_numbered_lines_are_bullets_only_with_a_space() {
        let blocks = parse_mrkdwn("• one\n- two\n* three\n1. four\n2) five\n-14 degrees");
        let kinds: Vec<_> = blocks.iter().map(|b| (b.kind, b.plain_text())).collect();
        assert_eq!(kinds[0].0, MrkdwnBlockKind::Bullet);
        assert_eq!(kinds[1].1, "two");
        assert_eq!(kinds[2].1, "three");
        assert_eq!(kinds[3].0, MrkdwnBlockKind::Bullet);
        assert_eq!(kinds[3].1, "four");
        assert_eq!(kinds[4].1, "five");
        assert_eq!(kinds[5].0, MrkdwnBlockKind::Paragraph);
        assert_eq!(kinds[5].1, "-14 degrees");
    }

    #[test]
    fn emphasis_never_bites_into_the_middle_of_a_word() {
        let spans = parse_inline("snake_case_name and 2*3*4", &|_| None);
        let text: String = spans.iter().map(MrkdwnSpan::display_text).collect();
        assert_eq!(text, "snake_case_name and 2*3*4");
        assert!(spans.iter().all(|s| matches!(s, MrkdwnSpan::Text(_))));
    }

    #[test]
    fn reaction_emoji_chips_render_unicode_and_keep_custom_names() {
        assert_eq!(reaction_display_emoji(":rocket:"), "🚀");
        assert_eq!(reaction_display_emoji(":white_check_mark:"), "✅");
        assert_eq!(reaction_display_emoji("🚀"), "🚀");
        assert_eq!(reaction_display_emoji(":businesscat:"), ":businesscat:");
        assert_eq!(reaction_display_emoji("👍::skin-tone-3"), "👍::skin-tone-3");
    }

    #[test]
    fn resolvable_shortcode_detection_matches_the_render_path() {
        assert!(contains_resolvable_shortcode("ship it :rocket:", &|_| {
            false
        }));
        assert!(contains_resolvable_shortcode("hi :partyparrot:", &|n| {
            n == "partyparrot"
        }));
        assert!(!contains_resolvable_shortcode("hi :partyparrot:", &|_| {
            false
        }));
        assert!(!contains_resolvable_shortcode("no emoji here", &|_| false));
        assert!(!contains_resolvable_shortcode("12:30 ship", &|_| false));
    }

    #[test]
    fn raw_markers_never_leak_into_plain_text() {
        let blocks =
            parse_mrkdwn("*Daily* <@U1|inne> <https://x.invalid|stats> _posted_ 12:30\n> quoted");
        let plain = blocks[0].plain_text();
        assert_eq!(plain, "Daily @inne stats posted 12:30");
        assert!(!plain.contains('<'));
        assert!(!plain.contains('*'));
        assert_eq!(blocks[1].plain_text(), "quoted");
    }
}
