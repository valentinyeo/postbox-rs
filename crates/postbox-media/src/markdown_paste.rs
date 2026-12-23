//! Pure CommonMark/GFM Markdown conversion for pasting into chat composers.
//!
//! Users often copy formatted replies from AI assistants or Markdown editors (`**bold**`,
//! `[Label](https://...)`, `~~strike~~`, `# Heading`) and paste them into WhatsApp, Slack,
//! Telegram or Signal. Each provider speaks its own lightweight syntax (`*bold*`, `_italic_`,
//! `~strike~`, `` `code` ``, plus `<url|Label>` in Slack or `Label (url)` elsewhere), so we
//! convert standard Markdown cleanly while leaving fenced code blocks, inline code spans, bare
//! URLs, intraword markers (`snake_case_name`, `2*3*4`), and already-native `*bold*` intact.

use postbox_core::Provider;

/// Converts standard CommonMark/GFM Markdown into native formatting for `provider`.
///
/// Always normalizes `\r\n` to `\n` and preserves single newlines and blank-line paragraph
/// breaks verbatim. Pasting already-native WhatsApp/Slack `*bold*` text is idempotent: single
/// `*italic*` converts to `_italic_` only when the document contains CommonMark bold (`**...**`
/// or `__...__`).
pub fn convert_markdown_for_provider(input: &str, provider: Provider) -> String {
    let normalized = normalize_line_endings(input);
    let convert_single_star_italic = document_has_commonmark_bold(&normalized);

    let mut out_lines: Vec<String> = Vec::new();
    let mut in_fence = false;

    for line in normalized.split('\n') {
        if in_fence {
            out_lines.push(line.to_owned());
            if is_closing_fence(line) {
                in_fence = false;
            }
            continue;
        }
        if is_opening_multiline_fence(line) {
            in_fence = true;
            out_lines.push(line.to_owned());
            continue;
        }
        out_lines.push(convert_line(line, provider, convert_single_star_italic));
    }

    out_lines.join("\n")
}

/// Returns `true` when `input` contains standard Markdown constructs that conversion rewrites.
pub fn looks_like_standard_markdown(input: &str) -> bool {
    let normalized = normalize_line_endings(input);
    convert_markdown_for_provider(&normalized, Provider::Whatsapp) != normalized
}

fn normalize_line_endings(input: &str) -> String {
    if input.contains("\r\n") {
        input.replace("\r\n", "\n")
    } else {
        input.to_owned()
    }
}

/// `true` when `line` opens a multi-line ```` ``` ```` code fence (not an inline single-line
/// ```` ```code``` ```` span).
fn is_opening_multiline_fence(line: &str) -> bool {
    let trimmed = line.trim_start();
    let Some(after) = trimmed.strip_prefix("```") else {
        return false;
    };
    !after.contains("```")
}

/// `true` when `line` closes a multi-line ```` ``` ```` code fence.
fn is_closing_fence(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 3 && trimmed.bytes().all(|b| b == b'`')
}

/// Returns `true` if the document contains at least one valid CommonMark `**...**` or `__...__`
/// bold span outside fenced code blocks, inline code spans, and bare URLs.
fn document_has_commonmark_bold(normalized: &str) -> bool {
    let mut in_fence = false;
    for line in normalized.split('\n') {
        if in_fence {
            if is_closing_fence(line) {
                in_fence = false;
            }
            continue;
        }
        if is_opening_multiline_fence(line) {
            in_fence = true;
            continue;
        }
        if line_has_commonmark_bold(line) {
            return true;
        }
    }
    false
}

fn line_has_commonmark_bold(line: &str) -> bool {
    let mut i = 0usize;
    while i < line.len() {
        let rest = &line[i..];
        if let Some(end) = read_inline_code_span(line, i) {
            i = end;
            continue;
        }
        if let Some(end) = read_bare_url(line, i) {
            i = end;
            continue;
        }
        if read_triple_star_span(line, i).is_some()
            || read_double_marker_span(line, i, "**").is_some()
            || read_double_marker_span(line, i, "__").is_some()
        {
            return true;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        i += ch.len_utf8();
    }
    false
}

fn convert_line(line: &str, provider: Provider, convert_single_star_italic: bool) -> String {
    // Preserve leading blockquote prefix (`> `) and convert what follows.
    let leading_ws_len = line.len() - line.trim_start().len();
    let trimmed_start = &line[leading_ws_len..];
    if let Some(after_gt) = trimmed_start.strip_prefix('>') {
        let (sep, body) = if let Some(rest) = after_gt.strip_prefix(' ') {
            ("> ", rest)
        } else {
            (">", after_gt)
        };
        let converted = convert_line(body, provider, convert_single_star_italic);
        return format!("{}{sep}{converted}", &line[..leading_ws_len]);
    }

    // Headings (`# Title` .. `###### Title`) become `*Title*`.
    if let Some(heading) = parse_atx_heading(trimmed_start) {
        let inner = convert_inline(heading, provider, convert_single_star_italic, true);
        if inner.trim().is_empty() {
            return line.to_owned();
        }
        return format!("{}*{inner}*", &line[..leading_ws_len]);
    }

    // Normalize `* item` bullets to `- item` so leading `* ` never collides with `*bold*`.
    if let Some(rest) = trimmed_start.strip_prefix('*')
        && (rest.starts_with(' ') || rest.starts_with('\t'))
    {
        let converted = convert_inline(rest, provider, convert_single_star_italic, false);
        return format!("{}-{converted}", &line[..leading_ws_len]);
    }

    convert_inline(line, provider, convert_single_star_italic, false)
}

/// Parses an ATX Markdown heading (`# Title` up to `###### Title`), stripping an optional
/// CommonMark closing ` ###` sequence.
fn parse_atx_heading(trimmed_start: &str) -> Option<&str> {
    let hashes = trimmed_start.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after_hashes = &trimmed_start[hashes..];
    if !after_hashes.starts_with(' ') && !after_hashes.starts_with('\t') {
        return None;
    }
    let mut content = after_hashes.trim();
    if content.is_empty() {
        return None;
    }
    // Strip optional trailing `#`s only when preceded by whitespace (CommonMark §4.2).
    let without_trailing_hashes = content.trim_end_matches('#');
    if without_trailing_hashes.len() < content.len()
        && (without_trailing_hashes.is_empty()
            || without_trailing_hashes.ends_with(' ')
            || without_trailing_hashes.ends_with('\t'))
    {
        content = without_trailing_hashes.trim_end();
    }
    (!content.is_empty()).then_some(content)
}

fn convert_inline(
    text: &str,
    provider: Provider,
    convert_single_star_italic: bool,
    inside_bold: bool,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;

    while i < text.len() {
        let rest = &text[i..];

        // 1. Inline code spans (`code`, ``code``, ```code```): preserve verbatim.
        if let Some(end) = read_inline_code_span(text, i) {
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }

        // 2. Bare URLs: preserve verbatim so underscores/asterisks inside URLs stay untouched.
        if let Some(end) = read_bare_url(text, i) {
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }

        // 3. Markdown links & images: `[Label](url)` and `![Alt](url)`.
        if let Some((label, url, end)) = read_markdown_link(text, i) {
            let formatted_label =
                convert_inline(label, provider, convert_single_star_italic, inside_bold);
            format_link(&mut out, &formatted_label, url, provider);
            i = end;
            continue;
        }

        // 4. Bold + italic: `***text***` -> `*_text_*` (or `_text_` when already inside bold).
        if let Some((inner, end)) = read_triple_star_span(text, i) {
            let converted = convert_inline(inner, provider, convert_single_star_italic, true);
            if inside_bold {
                out.push('_');
                out.push_str(&converted);
                out.push('_');
            } else {
                out.push_str("*_");
                out.push_str(&converted);
                out.push_str("_*");
            }
            i = end;
            continue;
        }

        // 5. Bold: `**text**` and `__text__` -> `*text*` (no double `*` if already inside bold).
        if let Some((inner, end)) = read_double_marker_span(text, i, "**")
            .or_else(|| read_double_marker_span(text, i, "__"))
        {
            let converted = convert_inline(inner, provider, convert_single_star_italic, true);
            if inside_bold {
                out.push_str(&converted);
            } else {
                out.push('*');
                out.push_str(&converted);
                out.push('*');
            }
            i = end;
            continue;
        }

        // 6. Strikethrough: `~~text~~` -> `~text~`.
        if let Some((inner, end)) = read_double_marker_span(text, i, "~~") {
            let converted =
                convert_inline(inner, provider, convert_single_star_italic, inside_bold);
            out.push('~');
            out.push_str(&converted);
            out.push('~');
            i = end;
            continue;
        }

        // 7. Single-star italic `*text*` -> `_text_` ONLY when the document has CommonMark bold.
        if convert_single_star_italic && let Some((inner, end)) = read_single_star_italic(text, i) {
            let converted =
                convert_inline(inner, provider, convert_single_star_italic, inside_bold);
            out.push('_');
            out.push_str(&converted);
            out.push('_');
            i = end;
            continue;
        }

        let ch = rest.chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn format_link(out: &mut String, label: &str, url: &str, provider: Provider) {
    let trimmed_label = label.trim();
    let redundant = trimmed_label.is_empty() || labels_match_url(trimmed_label, url);
    match provider {
        Provider::Slack => {
            out.push('<');
            out.push_str(url);
            if !redundant {
                out.push('|');
                out.push_str(trimmed_label);
            }
            out.push('>');
        }
        Provider::Whatsapp | Provider::Telegram | Provider::Signal | Provider::Sms => {
            if redundant {
                out.push_str(url);
            } else {
                out.push_str(trimmed_label);
                out.push_str(" (");
                out.push_str(url);
                out.push(')');
            }
        }
    }
}

fn labels_match_url(label: &str, url: &str) -> bool {
    let norm = |s: &str| s.trim().trim_end_matches('/').to_ascii_lowercase();
    fn strip_scheme(s: &str) -> &str {
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("https://") {
            &s[8..]
        } else if lower.starts_with("http://") {
            &s[7..]
        } else if lower.starts_with("mailto:") {
            &s[7..]
        } else {
            s
        }
    }
    let label_norm = norm(label);
    let url_norm = norm(url);
    let bare_norm = norm(strip_scheme(url));
    label_norm == url_norm || label_norm == bare_norm
}

/// Reads a CommonMark inline code span starting at `start` (any run of `n` backticks closed by
/// an exact run of `n` backticks). Returns the byte offset after the closing backticks.
fn read_inline_code_span(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'`') {
        return None;
    }
    let mut ticks = 0usize;
    while bytes.get(start + ticks) == Some(&b'`') {
        ticks += 1;
    }
    let mut i = start + ticks;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut close_ticks = 0usize;
            while bytes.get(i + close_ticks) == Some(&b'`') {
                close_ticks += 1;
            }
            if close_ticks == ticks {
                return Some(i + close_ticks);
            }
            i += close_ticks;
        } else {
            i += 1;
        }
    }
    None
}

/// Reads a bare `http://`, `https://`, or `mailto:` URL at `start` if it sits at a boundary.
fn read_bare_url(text: &str, start: usize) -> Option<usize> {
    if start > 0 {
        let prev = text[..start].chars().next_back()?;
        if !(prev.is_whitespace() || matches!(prev, '(' | '[' | '<' | '"' | '\'' | ',' | ';')) {
            return None;
        }
    }
    let rest = &text[start..];
    if !is_supported_url_scheme(rest) {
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

fn is_supported_url_scheme(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

/// Reads `[Label](url)` or `![Alt](url)` at `start`, returning `(label, url, end)`.
///
/// Only matches supported URL schemes (`http://`, `https://`, `mailto:`), so bracketed code or
/// prose like `[foo](bar)` stays literal.
fn read_markdown_link(text: &str, start: usize) -> Option<(&str, &str, usize)> {
    let rest = &text[start..];
    let bracket_start = if rest.starts_with("![") {
        start + 1
    } else if rest.starts_with('[') {
        start
    } else {
        return None;
    };

    // Find matching `]`, skipping inline code spans and balanced inner `[...]`.
    let mut i = bracket_start + 1;
    let mut bracket_depth = 0usize;
    let mut close_bracket = None;
    while i < text.len() {
        if let Some(end) = read_inline_code_span(text, i) {
            i = end;
            continue;
        }
        let b = text.as_bytes()[i];
        if b == b'\\' && i + 1 < text.len() {
            i += 2;
            continue;
        }
        if b == b'[' {
            bracket_depth += 1;
        } else if b == b']' {
            if bracket_depth == 0 {
                close_bracket = Some(i);
                break;
            }
            bracket_depth -= 1;
        }
        i += 1;
    }
    let close_bracket = close_bracket?;
    if text.as_bytes().get(close_bracket + 1) != Some(&b'(') {
        return None;
    }

    let paren_start = close_bracket + 2;
    let (url, end) = parse_link_destination(text, paren_start)?;
    if !is_supported_url_scheme(url) {
        return None;
    }
    let label = &text[bracket_start + 1..close_bracket];
    Some((label, url, end))
}

/// Parses the destination inside `(...)` starting right after `(`. Supports `<url>`, balanced
/// parentheses inside URLs, and an optional `"title"` / `'title'` after whitespace.
fn parse_link_destination(text: &str, start: usize) -> Option<(&str, usize)> {
    let mut i = start;
    while i < text.len() && matches!(text.as_bytes()[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= text.len() {
        return None;
    }

    if text.as_bytes()[i] == b'<' {
        let url_start = i + 1;
        let rel_end = text[url_start..].find('>')?;
        let url = &text[url_start..url_start + rel_end];
        let close_paren = find_link_closing_paren(text, url_start + rel_end + 1)?;
        return (!url.is_empty()).then_some((url, close_paren + 1));
    }

    let url_start = i;
    let mut paren_depth = 0usize;
    while i < text.len() {
        let b = text.as_bytes()[i];
        if b == b'(' {
            paren_depth += 1;
            i += 1;
        } else if b == b')' {
            if paren_depth == 0 {
                let url = &text[url_start..i];
                return (!url.is_empty()).then_some((url, i + 1));
            }
            paren_depth -= 1;
            i += 1;
        } else if b == b' ' || b == b'\t' {
            let url = &text[url_start..i];
            if url.is_empty() {
                return None;
            }
            let close_paren = find_link_closing_paren(text, i)?;
            return Some((url, close_paren + 1));
        } else {
            let ch = text[i..].chars().next()?;
            i += ch.len_utf8();
        }
    }
    None
}

/// Finds the `)` closing a Markdown link after optional whitespace and an optional quoted title.
fn find_link_closing_paren(text: &str, mut i: usize) -> Option<usize> {
    while i < text.len() && matches!(text.as_bytes()[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= text.len() {
        return None;
    }
    if text.as_bytes()[i] == b')' {
        return Some(i);
    }
    let quote = text.as_bytes()[i];
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    i += 1;
    while i < text.len() {
        let b = text.as_bytes()[i];
        if b == b'\\' && i + 1 < text.len() {
            i += 2;
            continue;
        }
        if b == quote {
            i += 1;
            while i < text.len() && matches!(text.as_bytes()[i], b' ' | b'\t') {
                i += 1;
            }
            return (text.as_bytes().get(i) == Some(&b')')).then_some(i);
        }
        i += 1;
    }
    None
}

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
    matches!(c, '(' | '[' | '{' | '<' | '"' | '\'' | '/' | '-')
        || matches!(c, '\u{201C}' | '\u{2018}' | '\u{2013}' | '\u{2014}')
}

fn closes_emphasis(text: &str, after_close: usize) -> bool {
    if after_close >= text.len() {
        return true;
    }
    text[after_close..]
        .chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || is_close_punctuation(c))
}

fn is_close_punctuation(c: char) -> bool {
    matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']' | '}' | '>')
        || matches!(
            c,
            '"' | '\'' | '-' | '/' | '\u{201D}' | '\u{2019}' | '\u{2013}' | '\u{2014}'
        )
}

fn read_triple_star_span(text: &str, start: usize) -> Option<(&str, usize)> {
    let rest = &text[start..];
    if !rest.starts_with("***") || rest.starts_with("****") {
        return None;
    }
    if start > 0 && text.as_bytes()[start - 1] == b'*' {
        return None;
    }
    let inner_start = start + 3;
    let first_inner = text[inner_start..].chars().next()?;
    if first_inner.is_whitespace() || first_inner == '*' {
        return None;
    }
    let mut i = inner_start;
    while i < text.len() {
        if let Some(end) = read_inline_code_span(text, i) {
            i = end;
            continue;
        }
        if let Some(end) = read_bare_url(text, i) {
            i = end;
            continue;
        }
        if let Some((_, _, end)) = read_markdown_link(text, i) {
            i = end;
            continue;
        }
        if text[i..].starts_with("***")
            && !text[i..].starts_with("****")
            && i > inner_start
            && !text[..i].ends_with(char::is_whitespace)
        {
            let inner = &text[inner_start..i];
            return Some((inner, i + 3));
        }
        let ch = text[i..].chars().next()?;
        i += ch.len_utf8();
    }
    None
}

/// Reads a `**...**`, `__...__`, or `~~...~~` span starting at `start`.
fn read_double_marker_span<'a>(
    text: &'a str,
    start: usize,
    marker: &str,
) -> Option<(&'a str, usize)> {
    let rest = &text[start..];
    if !rest.starts_with(marker) {
        return None;
    }
    let marker_byte = marker.as_bytes()[0];
    // Reject runs of 3+ identical markers (e.g., `***`, `~~~`, `___`).
    if start > 0 && text.as_bytes()[start - 1] == marker_byte {
        return None;
    }
    if text.as_bytes().get(start + 2) == Some(&marker_byte) {
        return None;
    }
    // `__` enforces intraword boundaries so `foo__bar__baz` stays literal.
    if marker == "__" && !opens_emphasis(text, start) {
        return None;
    }

    let inner_start = start + 2;
    let first_inner = text[inner_start..].chars().next()?;
    if first_inner.is_whitespace() {
        return None;
    }

    let mut i = inner_start;
    while i < text.len() {
        if let Some(end) = read_inline_code_span(text, i) {
            i = end;
            continue;
        }
        if let Some(end) = read_bare_url(text, i) {
            i = end;
            continue;
        }
        if let Some((_, _, end)) = read_markdown_link(text, i) {
            i = end;
            continue;
        }
        if text[i..].starts_with(marker)
            && text.as_bytes().get(i + 2) != Some(&marker_byte)
            && i > inner_start
            && !text[..i].ends_with(char::is_whitespace)
            && (marker != "__" || closes_emphasis(text, i + 2))
        {
            let inner = &text[inner_start..i];
            if !inner.trim().is_empty() {
                return Some((inner, i + 2));
            }
        }
        let ch = text[i..].chars().next()?;
        i += ch.len_utf8();
    }
    None
}

/// Reads a single-star `*italic*` span at `start`, enforcing word boundaries so math like `2*3*4`
/// never matches.
fn read_single_star_italic(text: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'*') || bytes.get(start + 1) == Some(&b'*') {
        return None;
    }
    if start > 0 && bytes[start - 1] == b'*' {
        return None;
    }
    if !opens_emphasis(text, start) {
        return None;
    }
    let inner_start = start + 1;
    let first_inner = text[inner_start..].chars().next()?;
    if first_inner.is_whitespace() || first_inner == '*' {
        return None;
    }

    let mut i = inner_start;
    while i < text.len() {
        if let Some(end) = read_inline_code_span(text, i) {
            i = end;
            continue;
        }
        if let Some(end) = read_bare_url(text, i) {
            i = end;
            continue;
        }
        if let Some((_, _, end)) = read_markdown_link(text, i) {
            i = end;
            continue;
        }
        if bytes[i] == b'*' {
            if bytes.get(i + 1) == Some(&b'*') {
                // Skip `**` inside a potential italic span.
                i += 2;
                continue;
            }
            if i > inner_start
                && !text[..i].ends_with(char::is_whitespace)
                && closes_emphasis(text, i + 1)
            {
                let inner = &text[inner_start..i];
                if !inner.trim().is_empty() {
                    return Some((inner, i + 1));
                }
            }
        }
        let ch = text[i..].chars().next()?;
        i += ch.len_utf8();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLICK_BLADES_MARKDOWN: &str = "\
**Five things left on Matt's side to finish and launch Click Blades.**

- **Rename the last 6 clip photos in Drive** Confirm which clip letters match #6, #8, #10, #11, #12, and #13 (the other seven are already live).
- **Send 2 remaining blade photos** Clean studio photos of the **Spray Wiper front** blade and **Standard rear** blade.
- **Spot-check live car pages** Test 3 to 5 cars on [Click Blades Storefront](https://click-blades-v0qnjz9h.myshopify.com) (password `clickshades`) to confirm prices, SKUs, and clip labels.";

    #[test]
    fn converts_click_blades_multibot_reply_for_whatsapp() {
        let converted = convert_markdown_for_provider(CLICK_BLADES_MARKDOWN, Provider::Whatsapp);
        let expected = "\
*Five things left on Matt's side to finish and launch Click Blades.*

- *Rename the last 6 clip photos in Drive* Confirm which clip letters match #6, #8, #10, #11, #12, and #13 (the other seven are already live).
- *Send 2 remaining blade photos* Clean studio photos of the *Spray Wiper front* blade and *Standard rear* blade.
- *Spot-check live car pages* Test 3 to 5 cars on Click Blades Storefront (https://click-blades-v0qnjz9h.myshopify.com) (password `clickshades`) to confirm prices, SKUs, and clip labels.";
        assert_eq!(converted, expected);
        assert!(looks_like_standard_markdown(CLICK_BLADES_MARKDOWN));
    }

    #[test]
    fn converts_click_blades_multibot_reply_for_slack() {
        let converted = convert_markdown_for_provider(CLICK_BLADES_MARKDOWN, Provider::Slack);
        let expected = "\
*Five things left on Matt's side to finish and launch Click Blades.*

- *Rename the last 6 clip photos in Drive* Confirm which clip letters match #6, #8, #10, #11, #12, and #13 (the other seven are already live).
- *Send 2 remaining blade photos* Clean studio photos of the *Spray Wiper front* blade and *Standard rear* blade.
- *Spot-check live car pages* Test 3 to 5 cars on <https://click-blades-v0qnjz9h.myshopify.com|Click Blades Storefront> (password `clickshades`) to confirm prices, SKUs, and clip labels.";
        assert_eq!(converted, expected);
    }

    #[test]
    fn headings_convert_to_bold_without_double_wrapping_stars() {
        let input = "# Launch Plan\n## **Five** things\n\
            ### Check [Store](https://shop.example)\n###### Final step";
        assert_eq!(
            convert_markdown_for_provider(input, Provider::Whatsapp),
            "*Launch Plan*\n*Five things*\n*Check Store (https://shop.example)*\n*Final step*"
        );
        assert_eq!(
            convert_markdown_for_provider(input, Provider::Slack),
            "*Launch Plan*\n*Five things*\n*Check <https://shop.example|Store>*\n*Final step*"
        );
    }

    #[test]
    fn strikethrough_and_underscore_bold_convert_cleanly() {
        let input = "~~old price~~ __new price__ and foo__bar__baz";
        assert_eq!(
            convert_markdown_for_provider(input, Provider::Whatsapp),
            "~old price~ *new price* and foo__bar__baz"
        );
    }

    #[test]
    fn single_star_italic_converts_only_when_commonmark_bold_is_present() {
        let md = "**Important:** check *carefully* and compute 2*3*4.";
        assert_eq!(
            convert_markdown_for_provider(md, Provider::Whatsapp),
            "*Important:* check _carefully_ and compute 2*3*4."
        );

        // Already-native WhatsApp / Slack bold MUST be 100% idempotent.
        let native = "*Important:* check _carefully_ and ~old~ `code`";
        assert_eq!(
            convert_markdown_for_provider(native, Provider::Whatsapp),
            native
        );
        assert_eq!(
            convert_markdown_for_provider(native, Provider::Slack),
            native
        );
        assert!(!looks_like_standard_markdown(native));
    }

    #[test]
    fn code_spans_fenced_blocks_and_bare_urls_are_untouched() {
        let input = concat!(
            "Run `**not bold** [x](https://a.io)` and see https://example.com/a_b_c?k=2*3*4\n\n",
            "```rust\n",
            "// **still literal** and [not a link](https://a.io)\n",
            "let snake_case_name = 2*3*4;\n",
            "```\n\n",
            "After **code** with snake_case_name."
        );
        let expected = concat!(
            "Run `**not bold** [x](https://a.io)` and see https://example.com/a_b_c?k=2*3*4\n\n",
            "```rust\n",
            "// **still literal** and [not a link](https://a.io)\n",
            "let snake_case_name = 2*3*4;\n",
            "```\n\n",
            "After *code* with snake_case_name."
        );
        assert_eq!(
            convert_markdown_for_provider(input, Provider::Whatsapp),
            expected
        );
    }

    #[test]
    fn links_collapse_redundant_labels_and_normalize_star_bullets_and_crlf() {
        let input = "* [https://example.com](https://example.com)\r\n\
            * [example.com](https://example.com)\r\n\
            1. **Numbered**\r\n\
            > **Quoted**";
        assert_eq!(
            convert_markdown_for_provider(input, Provider::Whatsapp),
            "- https://example.com\n- https://example.com\n1. *Numbered*\n> *Quoted*"
        );
        assert_eq!(
            convert_markdown_for_provider(input, Provider::Slack),
            "- <https://example.com>\n- <https://example.com>\n1. *Numbered*\n> *Quoted*"
        );
    }

    #[test]
    fn plain_text_and_crlf_only_do_not_look_like_standard_markdown() {
        assert!(!looks_like_standard_markdown(
            "Hello Matt,\r\n\r\nAll good!"
        ));
        assert!(!looks_like_standard_markdown("snake_case_name 2*3*4"));
    }
}
