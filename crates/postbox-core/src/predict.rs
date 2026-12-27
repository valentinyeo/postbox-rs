//! PORU-95: predicted reply drafts. The context an LLM needs to draft one short reply, and the
//! deterministic filter that keeps chatbot phrasing out of the composer.

use crate::Provider;

/// Longest predicted reply that may reach the composer.
pub const MAX_PREDICTED_REPLY_CHARS: usize = 600;

const MEDIA_PLACEHOLDERS: &[&str] = &[
    "sent image",
    "sent photo",
    "sent video",
    "sent audio",
    "sent voice message",
    "sent sticker",
    "sent gif",
    "sent file",
];

const DRAFT_LABELS: &[&str] = &["suggested reply:", "draft:", "reply:"];

const REFUSAL_PREFIXES: &[&str] = &[
    "i cannot",
    "i can't",
    "i'm sorry, i",
    "as an ai",
    "here is a",
    "here's a",
];

const CHATBOT_OPENERS: &[&str] = &[
    "sure! ",
    "of course! ",
    "certainly! ",
    "absolutely! ",
    "great question! ",
];

const CHATBOT_CLOSERS: &[&str] = &[
    "let me know if you need anything else!",
    "let me know if you have any questions!",
    "i hope this helps!",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyTurn {
    pub from_me: bool,
    pub sender_name: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyPredictContext {
    pub provider: Provider,
    pub chat_title: String,
    pub is_group: bool,
    pub owner_name: String,
    pub recent_turns: Vec<ReplyTurn>,
    pub style_samples: Vec<String>,
    pub avoid_previous: Option<String>,
}

/// True for the stand-in body of a media message, which says nothing about its content.
pub fn is_generic_media_placeholder(text: &str) -> bool {
    let trimmed = text.trim();
    MEDIA_PLACEHOLDERS
        .iter()
        .any(|placeholder| trimmed.eq_ignore_ascii_case(placeholder))
}

/// Cleans raw model output into text the user could have typed. `None` when nothing usable is
/// left, or when the model refused or talked about the task instead of replying.
pub fn sanitize_predicted_reply(raw: &str) -> Option<String> {
    let normalized = raw
        .replace("\r\n", "\n")
        .replace(['\u{201C}', '\u{201D}', '\u{201E}'], "\"")
        .replace(['\u{2018}', '\u{2019}'], "'");
    let mut text = strip_wrapping_quotes(normalized.trim());
    if let Some(rest) = strip_any_prefix(text, DRAFT_LABELS) {
        text = strip_wrapping_quotes(rest.trim());
    }
    if strip_any_prefix(text, REFUSAL_PREFIXES).is_some() {
        return None;
    }
    while let Some(rest) = strip_any_prefix(text, CHATBOT_OPENERS) {
        text = rest.trim_start();
    }
    while let Some(rest) = strip_any_suffix(text, CHATBOT_CLOSERS) {
        text = rest.trim_end();
    }
    let cleaned = collapse_whitespace(&replace_dashes(text));
    let capped: String = cleaned.chars().take(MAX_PREDICTED_REPLY_CHARS).collect();
    let capped = capped.trim();
    (!capped.is_empty()).then(|| capped.to_owned())
}

fn strip_any_prefix<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|prefix| {
        let head = text.get(..prefix.len())?;
        head.eq_ignore_ascii_case(prefix)
            .then(|| &text[prefix.len()..])
    })
}

fn strip_any_suffix<'a>(text: &'a str, suffixes: &[&str]) -> Option<&'a str> {
    suffixes.iter().find_map(|suffix| {
        let start = text.len().checked_sub(suffix.len())?;
        let tail = text.get(start..)?;
        tail.eq_ignore_ascii_case(suffix).then(|| &text[..start])
    })
}

/// Strips one pair of quotes around the whole text. `"Yes" or "no"` keeps its quotes.
fn strip_wrapping_quotes(text: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = text
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
            && (quote == '\'' || !inner.contains(quote))
        {
            return inner.trim();
        }
    }
    text
}

/// Turns em dashes, en dashes and spaced double hyphens into commas. An en dash between digits
/// is a range (`14–16 Uhr`) and becomes a plain hyphen, because a comma would change its meaning.
fn replace_dashes(text: &str) -> String {
    let text = text.replace(" -- ", "\u{2014}");
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if !matches!(c, '\u{2013}' | '\u{2014}') {
            out.push(c);
            continue;
        }
        let digit_before = out.trim_end().ends_with(|p: char| p.is_ascii_digit());
        let next_word = chars.clone().find(|n| *n != ' ');
        if c == '\u{2013}' && digit_before && next_word.is_some_and(|n| n.is_ascii_digit()) {
            out.truncate(out.trim_end().len());
            out.push('-');
            while chars.next_if_eq(&' ').is_some() {}
            continue;
        }
        while chars
            .peek()
            .is_some_and(|n| matches!(n, ' ' | ',' | '\u{2013}' | '\u{2014}'))
        {
            chars.next();
        }
        out.truncate(out.trim_end_matches([' ', ',']).len());
        let at_line_start = out.is_empty() || out.ends_with('\n');
        let at_line_end = chars.peek().is_none_or(|n| *n == '\n');
        if !at_line_start && !at_line_end {
            out.push_str(", ");
        }
    }
    out
}

/// Single spaces inside lines, and at most one blank line between paragraphs.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_pending = false;
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if words.is_empty() {
            blank_pending = !out.is_empty();
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank_pending { "\n\n" } else { "\n" });
        }
        blank_pending = false;
        out.push_str(&words.join(" "));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(raw: &str) -> String {
        sanitize_predicted_reply(raw).expect("usable reply")
    }

    #[test]
    fn media_placeholders_are_detected_trimmed_and_case_insensitive() {
        for text in ["Sent image", " sent PHOTO ", "Sent voice message"] {
            assert!(is_generic_media_placeholder(text), "{text}");
        }
        assert!(!is_generic_media_placeholder("Sent image of the invoice"));
        assert!(!is_generic_media_placeholder(""));
    }

    #[test]
    fn wrapping_quotes_and_labels_are_stripped_once() {
        assert_eq!(clean("\"See you at 3\""), "See you at 3");
        assert_eq!(clean("\u{201C}See you at 3\u{201D}"), "See you at 3");
        assert_eq!(clean("'See you at 3'"), "See you at 3");
        assert_eq!(clean("'I'm on it'"), "I'm on it");
        assert_eq!(clean("Draft: sounds good"), "sounds good");
        assert_eq!(clean("SUGGESTED REPLY: \"ok\""), "ok");
        assert_eq!(clean("\"Yes\" or \"no\""), "\"Yes\" or \"no\"");
    }

    #[test]
    fn curly_quotes_become_straight() {
        assert_eq!(
            clean("that\u{2019}s the \u{201C}new\u{201D} one"),
            "that's the \"new\" one"
        );
    }

    #[test]
    fn dashes_become_commas_and_ranges_keep_a_hyphen() {
        assert_eq!(clean("yes \u{2014} tomorrow"), "yes, tomorrow");
        assert_eq!(clean("yes\u{2014}tomorrow"), "yes, tomorrow");
        assert_eq!(clean("yes \u{2013} tomorrow"), "yes, tomorrow");
        assert_eq!(clean("yes -- tomorrow"), "yes, tomorrow");
        assert_eq!(clean("yes, \u{2014} tomorrow"), "yes, tomorrow");
        assert_eq!(clean("on it \u{2014}"), "on it");
        assert_eq!(clean("14\u{2013}16 Uhr passt"), "14-16 Uhr passt");
        assert_eq!(clean("14 \u{2013} 16 Uhr passt"), "14-16 Uhr passt");
    }

    #[test]
    fn chatbot_openers_and_closers_are_removed() {
        assert_eq!(clean("Sure! I'll send it"), "I'll send it");
        assert_eq!(clean("Great question! Sure! Friday"), "Friday");
        assert_eq!(clean("Friday works. I hope this helps!"), "Friday works.");
        assert_eq!(
            clean("Done. let me know if you have ANY questions!"),
            "Done."
        );
    }

    #[test]
    fn refusals_and_empty_output_are_rejected() {
        for raw in [
            "",
            "  \n ",
            "\"\"",
            "I cannot help with that",
            "I can\u{2019}t write this",
            "I'm sorry, I am unable to",
            "As an AI model",
            "Here is a reply you could send",
            "Here's a draft",
            "I hope this helps!",
        ] {
            assert_eq!(sanitize_predicted_reply(raw), None, "{raw}");
        }
    }

    #[test]
    fn german_text_survives_and_whitespace_collapses() {
        assert_eq!(
            clean("  Schöne Grüße,   bis später!\r\n\r\n\r\n\r\nÄndere ich gleich. "),
            "Schöne Grüße, bis später!\n\nÄndere ich gleich."
        );
        assert_eq!(clean("Üüüüüü"), "Üüüüüü");
    }

    #[test]
    fn long_replies_are_capped_on_a_character_boundary() {
        let capped = clean(&"ü".repeat(MAX_PREDICTED_REPLY_CHARS + 50));
        assert_eq!(capped.chars().count(), MAX_PREDICTED_REPLY_CHARS);
    }
}
