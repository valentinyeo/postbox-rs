//! Slack mrkdwn parsing for timeline message bodies.
//!
//! Slack sends `*bold*`, `_italic_`, `~strike~`, `` `code` ``, fenced code, `> quotes`,
//! `<@U123>` mentions, `<https://x|label>` links and `:shortcode:` emoji. Rendering the raw text
//! leaks tokens like `<mailto:a@b|c>` onto the screen, so the body is parsed once into blocks of
//! styled leaf spans before it reaches GPUI.
//!
//! A single newline keeps the next line in the same paragraph or quote block. A blank line starts
//! a new block, which the renderer draws with a paragraph gap.

use crate::avatar::lookup_standard_slack_emoji;

/// Maximum bytes read for a single `:shortcode:` name.
pub const MAX_SHORTCODE_NAME_BYTES: usize = 64;

/// Most words a plain `@Display Name` mention may span (`@Zülal Yalimkilinc`).
pub const MAX_MENTION_WORDS: usize = 3;

/// The marker that opens and closes a code fence.
const FENCE: &str = "```";

/// Plain `@handle` words Slack broadcasts to a whole channel.
const BROADCAST_HANDLES: [&str; 3] = ["here", "channel", "everyone"];

/// Emphasis that applies to a span. Markers nest, so `*_both_*` is bold and italic.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MrkdwnStyle {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
}

impl MrkdwnStyle {
    pub const PLAIN: Self = Self {
        bold: false,
        italic: false,
        strike: false,
        code: false,
    };
    pub const BOLD: Self = Self {
        bold: true,
        ..Self::PLAIN
    };
    pub const ITALIC: Self = Self {
        italic: true,
        ..Self::PLAIN
    };
    pub const STRIKE: Self = Self {
        strike: true,
        ..Self::PLAIN
    };
    pub const CODE: Self = Self {
        code: true,
        ..Self::PLAIN
    };

    /// This style with the emphasis a `*`, `_` or `~` marker adds.
    fn with_marker(mut self, marker: char) -> Self {
        match marker {
            '*' => self.bold = true,
            '_' => self.italic = true,
            _ => self.strike = true,
        }
        self
    }

    /// This style inside backticks.
    fn with_code(mut self) -> Self {
        self.code = true;
        self
    }
}

/// What a span is, apart from its emphasis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MrkdwnSpanKind {
    Text,
    /// A user, group or broadcast mention. The span text carries its `@` prefix.
    Mention,
    /// A link that opens `url`. The span text is the visible label.
    Link {
        url: String,
    },
}

/// One styled leaf run inside a line of Slack mrkdwn. Nested markers are flattened into the
/// style, so spans never overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MrkdwnSpan {
    pub kind: MrkdwnSpanKind,
    pub text: String,
    pub style: MrkdwnStyle,
}

impl MrkdwnSpan {
    pub fn text(text: impl Into<String>, style: MrkdwnStyle) -> Self {
        Self {
            kind: MrkdwnSpanKind::Text,
            text: text.into(),
            style,
        }
    }

    pub fn mention(handle: impl Into<String>, style: MrkdwnStyle) -> Self {
        Self {
            kind: MrkdwnSpanKind::Mention,
            text: handle.into(),
            style,
        }
    }

    pub fn link(url: impl Into<String>, label: impl Into<String>, style: MrkdwnStyle) -> Self {
        Self {
            kind: MrkdwnSpanKind::Link { url: url.into() },
            text: label.into(),
            style,
        }
    }

    /// Plain text a reader sees, used for accessibility labels and tests.
    pub fn display_text(&self) -> &str {
        &self.text
    }
}

/// Visual shape of a whole block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MrkdwnBlockKind {
    Paragraph,
    Quote,
    Bullet,
    /// A fenced code block. Each line is kept verbatim, indentation included.
    CodeBlock,
}

/// One paragraph, quote, bullet or code block. Quote and paragraph blocks keep the lines a
/// single newline joins, so a multi-line quote draws a single left border.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MrkdwnBlock {
    pub kind: MrkdwnBlockKind,
    pub lines: Vec<Vec<MrkdwnSpan>>,
    /// A blank line separated this block from the one before it.
    pub after_blank_line: bool,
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

/// Controls which syntax features the markdown parser recognizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MrkdwnOptions {
    /// Parse Slack-specific `<@U123>`, `<url|label>`, `:shortcode:` emoji and plain `@Name`
    /// mentions. Disable for WhatsApp, Telegram and Signal bodies so angle brackets, colons and
    /// `@handles` stay literal.
    pub slack_tokens: bool,
}

impl MrkdwnOptions {
    pub const CHAT: Self = Self {
        slack_tokens: false,
    };
}

impl Default for MrkdwnOptions {
    fn default() -> Self {
        Self { slack_tokens: true }
    }
}

/// Parses Slack mrkdwn without resolving `<@U123>` user ids.
pub fn parse_mrkdwn(text: &str) -> Vec<MrkdwnBlock> {
    parse_mrkdwn_with(text, &|_| None)
}

/// Parses WhatsApp, Telegram and Signal native rich formatting (`*bold*`, `_italic_`, `~strike~`,
/// `` `code` ``, fenced code, `> quotes`, bullets and paragraph breaks) without Slack-only tokens.
pub fn parse_chat_markdown(text: &str) -> Vec<MrkdwnBlock> {
    parse_mrkdwn_with_options(text, MrkdwnOptions::CHAT, &|_| None)
}

/// Parses Slack mrkdwn, resolving `<@U123>` through `resolve_user` to a display name.
pub fn parse_mrkdwn_with(
    text: &str,
    resolve_user: &dyn Fn(&str) -> Option<String>,
) -> Vec<MrkdwnBlock> {
    parse_mrkdwn_with_options(text, MrkdwnOptions::default(), resolve_user)
}

/// Parses message markdown with explicit [`MrkdwnOptions`].
pub fn parse_mrkdwn_with_options(
    text: &str,
    options: MrkdwnOptions,
    resolve_user: &dyn Fn(&str) -> Option<String>,
) -> Vec<MrkdwnBlock> {
    let mut blocks: Vec<MrkdwnBlock> = Vec::new();
    let mut saw_blank_line = false;
    let mut fence: Option<Vec<String>> = None;
    for raw_line in text.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if let Some(mut code) = fence.take() {
            match line.trim_end().strip_suffix(FENCE) {
                Some(before) => {
                    if !before.trim().is_empty() {
                        code.push(before.to_owned());
                    }
                    push_code_block(&mut blocks, code, &mut saw_blank_line);
                }
                None => {
                    code.push(line.to_owned());
                    fence = Some(code);
                }
            }
            continue;
        }
        let trimmed = line.trim();
        if let Some(after) = trimmed.strip_prefix(FENCE) {
            if !after.contains(FENCE) {
                // Blank edge lines are dropped when the block closes.
                fence = Some(vec![after.to_owned()]);
                continue;
            }
            if let Some(inner) = after.strip_suffix(FENCE)
                && !inner.contains(FENCE)
            {
                if !inner.trim().is_empty() {
                    push_code_block(&mut blocks, vec![inner.to_owned()], &mut saw_blank_line);
                }
                continue;
            }
        }
        if trimmed.is_empty() {
            saw_blank_line = true;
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
        let spans = parse_inline_with_options(content, options, resolve_user);
        let after_blank_line = std::mem::take(&mut saw_blank_line) && !blocks.is_empty();
        match blocks.last_mut() {
            Some(last)
                if !after_blank_line
                    && last.kind == kind
                    && matches!(kind, MrkdwnBlockKind::Quote | MrkdwnBlockKind::Paragraph) =>
            {
                last.lines.push(spans);
            }
            _ => blocks.push(MrkdwnBlock {
                kind,
                lines: vec![spans],
                after_blank_line,
            }),
        }
    }
    // An unclosed fence still shows its code rather than dropping it.
    if let Some(code) = fence {
        push_code_block(&mut blocks, code, &mut saw_blank_line);
    }
    blocks
}

/// Pushes a fenced code block, keeping each line verbatim and dropping blank edge lines.
fn push_code_block(blocks: &mut Vec<MrkdwnBlock>, code: Vec<String>, saw_blank_line: &mut bool) {
    let first = code.iter().position(|l| !l.trim().is_empty());
    let last = code.iter().rposition(|l| !l.trim().is_empty());
    let (Some(first), Some(last)) = (first, last) else {
        return;
    };
    let lines = code[first..=last]
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                Vec::new()
            } else {
                vec![MrkdwnSpan::text(line.trim_end(), MrkdwnStyle::CODE)]
            }
        })
        .collect();
    let after_blank_line = std::mem::take(saw_blank_line) && !blocks.is_empty();
    blocks.push(MrkdwnBlock {
        kind: MrkdwnBlockKind::CodeBlock,
        lines,
        after_blank_line,
    });
}

/// Parses inline styling inside one logical line into non-overlapping leaf spans.
pub fn parse_inline(text: &str, resolve_user: &dyn Fn(&str) -> Option<String>) -> Vec<MrkdwnSpan> {
    parse_inline_with_options(text, MrkdwnOptions::default(), resolve_user)
}

/// Parses inline styling for WhatsApp, Telegram and Signal (no Slack tokens).
pub fn parse_chat_inline(text: &str) -> Vec<MrkdwnSpan> {
    parse_inline_with_options(text, MrkdwnOptions::CHAT, &|_| None)
}

fn parse_inline_with_options(
    text: &str,
    options: MrkdwnOptions,
    resolve_user: &dyn Fn(&str) -> Option<String>,
) -> Vec<MrkdwnSpan> {
    let mut spans = Vec::new();
    parse_inline_into(text, MrkdwnStyle::PLAIN, options, resolve_user, &mut spans);
    spans
}

/// True when `handle` (`@Valentin`, `@Valentin Yeo`) names the app owner.
///
/// Matches the full owner name or its first word, ignoring case. Broadcasts never match.
pub fn is_self_mention(handle: &str, owner_name: &str) -> bool {
    let owner = owner_name.trim();
    let name = handle.trim().trim_start_matches('@').trim();
    if owner.is_empty() || name.is_empty() {
        return false;
    }
    let name = name.to_lowercase();
    let owner = owner.to_lowercase();
    let first = owner.split_whitespace().next().unwrap_or(owner.as_str());
    name == owner || name == first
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

/// True when a marker at byte `index` may open a span: at the start, or after whitespace or
/// opening punctuation.
///
/// Slack refuses emphasis glued to a word, so `snake_case_name` stays literal text, and an `@`
/// inside `eirini@inne.io` never opens a mention.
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

/// The emphasis marker `rest` starts with, if any.
fn emphasis_marker(rest: &str) -> Option<char> {
    let c = rest.chars().next()?;
    matches!(c, '*' | '_' | '~').then_some(c)
}

fn parse_inline_into(
    text: &str,
    style: MrkdwnStyle,
    options: MrkdwnOptions,
    resolve_user: &dyn Fn(&str) -> Option<String>,
    spans: &mut Vec<MrkdwnSpan>,
) {
    let mut pending = String::new();
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if let Some((end, code)) = read_code_span(text, i) {
            flush_text(&mut pending, style, spans);
            spans.push(MrkdwnSpan::text(code, style.with_code()));
            i = end;
            continue;
        }
        if !options.slack_tokens
            && let Some(end) = read_bare_url_end(text, i)
        {
            pending.push_str(&text[i..end]);
            i = end;
            continue;
        }
        if options.slack_tokens
            && rest.starts_with('<')
            && let Some(end) = rest.find('>')
        {
            // Unknown `<...>` shapes never leak their brackets.
            let inner = &rest[1..end];
            flush_text(&mut pending, style, spans);
            let token = parse_angle_token(inner, style, resolve_user);
            spans.extend(token.or_else(|| plain_from_inner(inner, style)));
            i += end + 1;
            continue;
        }
        if let Some(marker) = emphasis_marker(rest)
            && opens_emphasis(text, i)
            && let Some(close) = find_closing_marker(text, i + 1, marker, options.slack_tokens)
        {
            let inner = &text[i + 1..close];
            if !inner.trim().is_empty() {
                flush_text(&mut pending, style, spans);
                parse_inline_into(
                    inner,
                    style.with_marker(marker),
                    options,
                    resolve_user,
                    spans,
                );
                i = close + 1;
                continue;
            }
        }
        if options.slack_tokens
            && rest.starts_with(':')
            && let Some((end, unicode)) = read_standard_shortcode(text, i)
        {
            pending.push_str(unicode);
            i = end;
            continue;
        }
        if options.slack_tokens
            && rest.starts_with('@')
            && opens_emphasis(text, i)
            && let Some(end) = read_plain_mention(text, i)
        {
            flush_text(&mut pending, style, spans);
            spans.push(MrkdwnSpan::mention(&text[i..end], style));
            i = end;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        pending.push(ch);
        i += ch.len_utf8();
    }
    flush_text(&mut pending, style, spans);
}

/// Byte offset after a bare `http://`, `https://`, or `mailto:` URL starting at `start`.
fn read_bare_url_end(text: &str, start: usize) -> Option<usize> {
    if !opens_emphasis(text, start) {
        return None;
    }
    let rest = text.get(start..)?;
    if !is_link_url(rest) {
        return None;
    }
    let mut end = start;
    let mut paren_depth = 0usize;
    for (rel, ch) in rest.char_indices() {
        if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\u{201C}' | '\u{201D}' | '`') {
            break;
        }
        if ch == '(' {
            paren_depth += 1;
        } else if ch == ')' {
            if paren_depth == 0 {
                break;
            }
            paren_depth -= 1;
        }
        end = start + rel + ch.len_utf8();
    }
    while end > start && matches!(text.as_bytes()[end - 1], b'*' | b'_' | b'~') {
        end -= 1;
    }
    (end > start).then_some(end)
}

fn flush_text(pending: &mut String, style: MrkdwnStyle, spans: &mut Vec<MrkdwnSpan>) {
    if !pending.is_empty() {
        spans.push(MrkdwnSpan::text(std::mem::take(pending), style));
    }
}

/// Reads `` `code` `` or ```` ```code``` ```` at `start`. Returns the offset after the closing
/// backticks and the literal code, which no other marker is parsed inside.
fn read_code_span(text: &str, start: usize) -> Option<(usize, &str)> {
    let rest = text.get(start..)?;
    if let Some(after) = rest.strip_prefix(FENCE) {
        let close = after.find(FENCE)?;
        let code = after[..close].trim();
        return (!code.is_empty()).then_some((start + 2 * FENCE.len() + close, code));
    }
    let after = rest.strip_prefix('`')?;
    let close = after.find('`')?;
    let code = &after[..close];
    (!code.trim().is_empty()).then_some((start + close + 2, code))
}

/// Reads a plain `@Name` mention at `at`, returning the byte offset after it.
///
/// Triage Hub resolves `<@U123>` to `@Kiril` before Postbox sees the body, so a resolved mention
/// is plain text. `@here`, `@channel` and `@everyone` match, as does a name of up to
/// [`MAX_MENTION_WORDS`] words that each start with an uppercase letter. A lowercase word or
/// punctuation ends the name, so `@Kiril built:` yields `@Kiril`.
fn read_plain_mention(text: &str, at: usize) -> Option<usize> {
    let name_start = at + 1;
    let after = text.get(name_start..)?;
    for handle in BROADCAST_HANDLES {
        if let Some(rest) = after.strip_prefix(handle)
            && !rest.chars().next().is_some_and(char::is_alphanumeric)
        {
            return Some(name_start + handle.len());
        }
    }
    let first = name_word_len(after);
    if first == 0 {
        return None;
    }
    let mut end = name_start + first;
    for _ in 1..MAX_MENTION_WORDS {
        let Some(next) = text[end..].strip_prefix(' ') else {
            break;
        };
        // A one-letter capital (`@Pia I think`) is a pronoun or an initial, not a surname.
        let len = name_word_len(next);
        if next[..len].chars().count() < 2 {
            break;
        }
        end += 1 + len;
    }
    Some(end)
}

/// Length in bytes of a name word at the start of `s`: an uppercase letter, then letters and
/// digits, with single inner hyphens (`Jean-Luc`). Zero when `s` does not start one.
fn name_word_len(s: &str) -> usize {
    if !s.chars().next().is_some_and(char::is_uppercase) {
        return 0;
    }
    let mut len = 0usize;
    let mut after_hyphen = false;
    for (ix, c) in s.char_indices() {
        if c.is_alphanumeric() {
            len = ix + c.len_utf8();
            after_hyphen = false;
        } else if c == '-' && !after_hyphen {
            after_hyphen = true;
        } else {
            break;
        }
    }
    len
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

/// Finds the marker that closes a span opened just before `from`, refusing an empty or
/// whitespace-terminated span.
///
/// `<...>` tokens and backtick code are skipped whole, so `_see <https://x.io/a_b|x>_` closes
/// after the link instead of at the `_` inside its URL.
fn find_closing_marker(text: &str, from: usize, marker: char, slack: bool) -> Option<usize> {
    let mut i = from;
    while i < text.len() {
        let rest = &text[i..];
        if slack
            && rest.starts_with('<')
            && let Some(end) = rest.find('>')
        {
            i += end + 1;
            continue;
        }
        if let Some((end, _)) = read_code_span(text, i) {
            i = end;
            continue;
        }
        if let Some(end) = read_bare_url_end(text, i) {
            i = end;
            continue;
        }
        let ch = rest.chars().next()?;
        if ch == marker && i > from && !text[..i].ends_with(char::is_whitespace) {
            return Some(i);
        }
        i += ch.len_utf8();
    }
    None
}

fn plain_from_inner(inner: &str, style: MrkdwnStyle) -> Option<MrkdwnSpan> {
    let label = inner.split('|').nth(1).unwrap_or(inner).trim();
    let label = label.strip_prefix('@').unwrap_or(label);
    if label.is_empty() {
        None
    } else {
        Some(MrkdwnSpan::text(label, style))
    }
}

fn is_link_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:")
}

fn parse_angle_token(
    inner: &str,
    style: MrkdwnStyle,
    resolve_user: &dyn Fn(&str) -> Option<String>,
) -> Option<MrkdwnSpan> {
    if inner.is_empty() {
        return None;
    }
    // `<https://example.com|label>` and `<mailto:me@example.com|label>`
    if let Some((url, label)) = inner.split_once('|')
        && is_link_url(url)
    {
        return Some(MrkdwnSpan::link(url, link_label(url, label), style));
    }
    if is_link_url(inner) {
        return Some(MrkdwnSpan::link(inner, link_label(inner, inner), style));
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
        return Some(MrkdwnSpan::mention(format!("@{}", name.trim()), style));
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
            return Some(MrkdwnSpan::mention(format!("@{name}"), style));
        }
        return match command {
            "here" | "channel" | "everyone" => {
                Some(MrkdwnSpan::mention(format!("@{command}"), style))
            }
            _ if command.starts_with("date^") => {
                let text = label.map(str::trim).filter(|l| !l.is_empty());
                text.map(|t| MrkdwnSpan::text(t, style))
            }
            _ => None,
        };
    }
    plain_from_inner(inner, style)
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

    fn text(t: &str) -> MrkdwnSpan {
        MrkdwnSpan::text(t, MrkdwnStyle::PLAIN)
    }

    fn joined(spans: &[MrkdwnSpan]) -> String {
        spans.iter().map(MrkdwnSpan::display_text).collect()
    }

    fn mentions(spans: &[MrkdwnSpan]) -> Vec<&str> {
        spans
            .iter()
            .filter(|s| s.kind == MrkdwnSpanKind::Mention)
            .map(MrkdwnSpan::display_text)
            .collect()
    }

    #[test]
    fn bold_italic_and_quote_parse_into_styled_spans() {
        let spans = parse_inline("Key points: *GATE Weekly* and _shifted_", &|_| None);
        assert_eq!(
            spans,
            vec![
                text("Key points: "),
                MrkdwnSpan::text("GATE Weekly", MrkdwnStyle::BOLD),
                text(" and "),
                MrkdwnSpan::text("shifted", MrkdwnStyle::ITALIC),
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
        assert!(blocks[1].after_blank_line);
    }

    #[test]
    fn a_single_newline_stays_in_its_paragraph_and_a_blank_line_starts_a_new_one() {
        let tight = parse_mrkdwn("first line\nsecond line");
        assert_eq!(tight.len(), 1);
        assert_eq!(tight[0].kind, MrkdwnBlockKind::Paragraph);
        assert_eq!(tight[0].lines.len(), 2);
        assert!(!tight[0].after_blank_line);

        let spaced = parse_mrkdwn("first paragraph\n\nsecond paragraph");
        assert_eq!(spaced.len(), 2);
        assert_eq!(spaced[0].plain_text(), "first paragraph");
        assert_eq!(spaced[1].plain_text(), "second paragraph");
        assert!(!spaced[0].after_blank_line);
        assert!(spaced[1].after_blank_line);

        // Several blank lines still make one paragraph break, and edge blanks make none.
        let padded = parse_mrkdwn("\n\none\n\n\n\ntwo\n\n");
        assert_eq!(padded.len(), 2);
        assert!(!padded[0].after_blank_line);
        assert!(padded[1].after_blank_line);
    }

    #[test]
    fn a_multi_section_post_keeps_headings_with_their_body_and_breaks_between_sections() {
        let body = concat!(
            "Hi team, two things from the Meta personas @Kiril built:\n\n",
            "*1. Gate: what stops a visitor*\n",
            "Most drop at the price page.\n\n",
            "*2. Activation funnel*\n",
            "• 22 creators on TikTok\n",
            "• 9 on YouTube\n\n",
            "_Posted for <mailto:eirini@inne.io|eirini@inne.io> via the inne Super MCP_"
        );
        let blocks = parse_mrkdwn(body);
        let shape: Vec<_> = blocks
            .iter()
            .map(|b| (b.kind, b.lines.len(), b.after_blank_line))
            .collect();
        assert_eq!(
            shape,
            vec![
                (MrkdwnBlockKind::Paragraph, 1, false),
                (MrkdwnBlockKind::Paragraph, 2, true),
                (MrkdwnBlockKind::Paragraph, 1, true),
                (MrkdwnBlockKind::Bullet, 1, false),
                (MrkdwnBlockKind::Bullet, 1, false),
                (MrkdwnBlockKind::Paragraph, 1, true),
            ]
        );
        // A bold numbered heading is a paragraph line, never a bullet.
        let heading = MrkdwnSpan::text("1. Gate: what stops a visitor", MrkdwnStyle::BOLD);
        assert_eq!(blocks[1].lines[0], vec![heading]);
        assert_eq!(
            blocks[1].plain_text(),
            "1. Gate: what stops a visitor\nMost drop at the price page."
        );
        assert_eq!(mentions(&blocks[0].lines[0]), vec!["@Kiril"]);
    }

    #[test]
    fn links_inside_emphasis_become_styled_links_without_leaking_tokens() {
        let spans = parse_inline(
            "_Posted for <mailto:eirini@inne.io|eirini@inne.io> via the inne Super MCP_",
            &|_| None,
        );
        assert_eq!(
            spans,
            vec![
                MrkdwnSpan::text("Posted for ", MrkdwnStyle::ITALIC),
                MrkdwnSpan::link(
                    "mailto:eirini@inne.io",
                    "eirini@inne.io",
                    MrkdwnStyle::ITALIC
                ),
                MrkdwnSpan::text(" via the inne Super MCP", MrkdwnStyle::ITALIC),
            ]
        );

        let bold = parse_inline("*see <https://inne.io/r|the report> now*", &|_| None);
        assert_eq!(
            bold[1],
            MrkdwnSpan::link("https://inne.io/r", "the report", MrkdwnStyle::BOLD)
        );
        assert_eq!(joined(&bold), "see the report now");

        // An underscore inside a URL never closes the italic run around it.
        let url = parse_inline("_see <https://x.io/a_b_c|x> later_", &|_| None);
        assert_eq!(joined(&url), "see x later");
        assert!(url.iter().all(|s| s.style == MrkdwnStyle::ITALIC));
        assert!(!joined(&url).contains('<'));
    }

    #[test]
    fn nested_markers_combine_their_styles() {
        let spans = parse_inline("*bold _both_ and ~gone~*", &|_| None);
        let both = MrkdwnStyle {
            italic: true,
            ..MrkdwnStyle::BOLD
        };
        let struck = MrkdwnStyle {
            strike: true,
            ..MrkdwnStyle::BOLD
        };
        assert_eq!(
            spans,
            vec![
                MrkdwnSpan::text("bold ", MrkdwnStyle::BOLD),
                MrkdwnSpan::text("both", both),
                MrkdwnSpan::text(" and ", MrkdwnStyle::BOLD),
                MrkdwnSpan::text("gone", struck),
            ]
        );
    }

    #[test]
    fn inline_code_and_strikethrough_parse_cleanly() {
        let spans = parse_inline("run `cargo *test*` then ~old~ new", &|_| None);
        assert_eq!(
            spans,
            vec![
                text("run "),
                MrkdwnSpan::text("cargo *test*", MrkdwnStyle::CODE),
                text(" then "),
                MrkdwnSpan::text("old", MrkdwnStyle::STRIKE),
                text(" new"),
            ]
        );
        let triple = parse_inline("inline ```a_b``` done", &|_| None);
        assert_eq!(triple[1], MrkdwnSpan::text("a_b", MrkdwnStyle::CODE));
        // A lone backtick is just text.
        assert_eq!(joined(&parse_inline("it`s", &|_| None)), "it`s");
    }

    #[test]
    fn fenced_code_blocks_keep_their_lines_and_indentation() {
        let blocks = parse_mrkdwn("Before\n```\nfn main() {\n    run();\n\n}\n```\nAfter");
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[1].kind, MrkdwnBlockKind::CodeBlock);
        assert_eq!(blocks[1].plain_text(), "fn main() {\n    run();\n\n}");
        let code_line = &blocks[1].lines[1];
        assert!(code_line.iter().all(|s| s.style == MrkdwnStyle::CODE));
        // The blank line inside the fence is code, not a paragraph break.
        assert!(!blocks[2].after_blank_line);
        assert_eq!(blocks[2].plain_text(), "After");

        let single = parse_mrkdwn("```SELECT 1;```");
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].kind, MrkdwnBlockKind::CodeBlock);
        assert_eq!(single[0].plain_text(), "SELECT 1;");

        let unclosed = parse_mrkdwn("```first\n  second");
        assert_eq!(unclosed[0].kind, MrkdwnBlockKind::CodeBlock);
        assert_eq!(unclosed[0].plain_text(), "first\n  second");
    }

    #[test]
    fn plain_resolved_mentions_stop_at_lowercase_words_and_punctuation() {
        let spans = parse_inline(
            "from the Meta personas @Kiril built: @Franziska Kössler, @Valentin Yeo and @here",
            &|_| None,
        );
        assert_eq!(
            mentions(&spans),
            vec!["@Kiril", "@Franziska Kössler", "@Valentin Yeo", "@here"]
        );
        assert_eq!(
            joined(&spans),
            "from the Meta personas @Kiril built: @Franziska Kössler, @Valentin Yeo and @here"
        );

        let more = parse_inline(
            "(@Jacky) @Pia? @Zülal Yalimkilinc! @channel. @Pia I think",
            &|_| None,
        );
        assert_eq!(
            mentions(&more),
            vec!["@Jacky", "@Pia", "@Zülal Yalimkilinc", "@channel", "@Pia"]
        );
    }

    #[test]
    fn email_addresses_and_lowercase_words_are_never_mentions() {
        let spans = parse_inline(
            "mail eirini@inne.io or ping @someone at noon, then @",
            &|_| None,
        );
        assert!(mentions(&spans).is_empty());
        assert_eq!(
            joined(&spans),
            "mail eirini@inne.io or ping @someone at noon, then @"
        );
    }

    #[test]
    fn self_mentions_match_the_full_owner_name_or_first_name() {
        assert!(is_self_mention("@Valentin Yeo", "Valentin Yeo"));
        assert!(is_self_mention("@valentin", "Valentin Yeo"));
        assert!(is_self_mention("@Valentin", " Valentin "));
        assert!(!is_self_mention("@Valentina", "Valentin Yeo"));
        assert!(!is_self_mention("@here", "Valentin Yeo"));
        assert!(!is_self_mention("@Valentin", ""));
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
        let unexpected: Vec<_> = spans
            .iter()
            .filter(|s| s.kind != MrkdwnSpanKind::Mention && !s.text.trim().is_empty())
            .collect();
        assert!(unexpected.is_empty(), "{unexpected:?}");
        assert_eq!(
            mentions(&spans),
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
                text("see "),
                MrkdwnSpan::link("https://inne.io/report", "report", MrkdwnStyle::PLAIN),
                text(" and "),
                MrkdwnSpan::link(
                    "mailto:eirini@inne.io",
                    "eirini@inne.io",
                    MrkdwnStyle::PLAIN
                ),
            ]
        );
        let bare = parse_inline("<https://inne.io>", &|_| None);
        let expected = MrkdwnSpan::link("https://inne.io", "https://inne.io", MrkdwnStyle::PLAIN);
        assert_eq!(bare, vec![expected]);
    }

    #[test]
    fn standard_shortcodes_become_unicode_and_custom_names_survive() {
        let spans = parse_inline(
            ":rocket: :white_check_mark: :eyes: :bar_chart: :cookie: :businesscat: :ok_hand::skin-tone-3:",
            &|_| None,
        );
        let toned = crate::avatar::lookup_standard_slack_emoji("ok_hand::skin-tone-3").unwrap();
        let expected = format!("🚀 ✅ 👀 📊 🍪 :businesscat: {toned}");
        let shown = joined(&spans);
        assert_eq!(shown, expected);
        assert!(!shown.contains(":rocket:"));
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
        let spans = parse_inline("snake_case_name and 2*3*4 and a~b~c", &|_| None);
        assert_eq!(joined(&spans), "snake_case_name and 2*3*4 and a~b~c");
        assert!(spans.iter().all(|s| s.style == MrkdwnStyle::PLAIN));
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

    #[test]
    fn chat_markdown_parses_native_emphasis_bullets_and_paragraphs_without_slack_tokens() {
        let body = concat!(
            "*Five things* _italic_ ~old~ `clickshades`\n\n",
            "- *First* item with &amp; <foo> :smile: @user\n",
            "- Second line\n",
            "Tight follow-up\n",
            "> Quoted line"
        );
        let blocks = parse_chat_markdown(body);
        assert_eq!(blocks.len(), 5);
        assert_eq!(blocks[0].kind, MrkdwnBlockKind::Paragraph);
        assert_eq!(
            blocks[0].lines[0],
            vec![
                MrkdwnSpan::text("Five things", MrkdwnStyle::BOLD),
                text(" "),
                MrkdwnSpan::text("italic", MrkdwnStyle::ITALIC),
                text(" "),
                MrkdwnSpan::text("old", MrkdwnStyle::STRIKE),
                text(" "),
                MrkdwnSpan::text("clickshades", MrkdwnStyle::CODE),
            ]
        );

        assert_eq!(blocks[1].kind, MrkdwnBlockKind::Bullet);
        assert!(blocks[1].after_blank_line);
        assert_eq!(
            blocks[1].plain_text(),
            "First item with &amp; <foo> :smile: @user"
        );
        assert!(mentions(&blocks[1].lines[0]).is_empty());

        assert_eq!(blocks[2].kind, MrkdwnBlockKind::Bullet);
        assert!(!blocks[2].after_blank_line);
        assert_eq!(blocks[2].plain_text(), "Second line");

        assert_eq!(blocks[3].kind, MrkdwnBlockKind::Paragraph);
        assert_eq!(blocks[3].plain_text(), "Tight follow-up");

        assert_eq!(blocks[4].kind, MrkdwnBlockKind::Quote);
        assert_eq!(blocks[4].plain_text(), "Quoted line");
    }

    #[test]
    fn chat_markdown_keeps_underscores_inside_bare_urls_and_preserves_paragraph_breaks() {
        let spans = parse_chat_inline("_see https://example.com/a_b_c later_");
        assert_eq!(joined(&spans), "see https://example.com/a_b_c later");
        assert!(spans.iter().all(|s| s.style == MrkdwnStyle::ITALIC));

        let bold_link = parse_chat_inline("*Check Store (https://shop.example)*");
        assert_eq!(joined(&bold_link), "Check Store (https://shop.example)");
        assert!(bold_link.iter().all(|s| s.style == MrkdwnStyle::BOLD));

        let blocks = parse_chat_markdown("line one\nline two\n\npara two");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].lines.len(), 2);
        assert!(!blocks[0].after_blank_line);
        assert!(blocks[1].after_blank_line);
    }
}
