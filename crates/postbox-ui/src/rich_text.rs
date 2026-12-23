//! Flattens parsed Slack mrkdwn into what one text element paints.
//!
//! A line becomes one string with sorted, non-overlapping style ranges and link ranges, so GPUI
//! wraps it as a single paragraph. One element per span let every piece wrap on its own, which
//! tore `@here` or an italic word onto a line of its own.

use std::ops::Range;

use postbox_core::ThemeChoice;
use postbox_media::mrkdwn::{
    MrkdwnBlock, MrkdwnBlockKind, MrkdwnSpan, MrkdwnSpanKind, MrkdwnStyle, is_self_mention,
};

use crate::theme::{ShadcnPalette, relative_luminance};
use crate::timeline::{TextSegment, split_text_and_links, unescape_slack_entities};

/// Line height of a Slack body, relative to its font size.
pub const SLACK_BODY_LINE_HEIGHT: f32 = 1.52;
/// Widest a Slack body runs, so a long paragraph keeps a readable measure.
pub const SLACK_BODY_MAX_WIDTH_PX: f32 = 680.0;
/// Gap a blank line opens between blocks, also kept around a bullet list.
pub const PARAGRAPH_GAP_PX: f32 = 11.0;
/// Gap between sibling bullets, or above a quote or code block right under a line.
pub const TIGHT_BLOCK_GAP_PX: f32 = 4.0;
/// Left indent of a bullet item. Wrapped lines hang at the same edge.
pub const BULLET_INDENT_PX: f32 = 20.0;

/// What a styled range is, beyond its emphasis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunRole {
    #[default]
    Plain,
    Mention,
    /// A mention of the app owner.
    SelfMention,
    Link,
}

/// Style of one range in a flattened line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunStyle {
    pub emphasis: MrkdwnStyle,
    pub role: RunRole,
}

/// One mrkdwn line as a single string, with its styled and clickable byte ranges in order and
/// without overlap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RichLine {
    pub text: String,
    pub runs: Vec<(Range<usize>, RunStyle)>,
    pub links: Vec<(Range<usize>, String)>,
}

impl RichLine {
    /// Flattens parsed spans, unescaping Slack entities before any range is measured.
    /// `owner_name` marks mentions of the app owner.
    pub fn from_spans(spans: &[MrkdwnSpan], owner_name: &str) -> Self {
        Self::from_spans_with(spans, owner_name, true)
    }

    /// Flattens parsed WhatsApp, Telegram or Signal spans without unescaping Slack HTML entities
    /// or styling `@mentions`. Bare URLs still become clickable links.
    pub fn from_chat_spans(spans: &[MrkdwnSpan]) -> Self {
        Self::from_spans_with(spans, "", false)
    }

    fn from_spans_with(spans: &[MrkdwnSpan], owner_name: &str, slack_entities: bool) -> Self {
        let mut line = Self::default();
        for span in spans {
            let emphasis = span.style;
            match &span.kind {
                // Code is literal, so a URL inside it stays code.
                MrkdwnSpanKind::Text if emphasis.code => {
                    if slack_entities {
                        let code = unescape_slack_entities(&span.text);
                        line.push(&code, emphasis, RunRole::Plain);
                    } else {
                        line.push(&span.text, emphasis, RunRole::Plain);
                    }
                }
                MrkdwnSpanKind::Text => line.push_text(&span.text, emphasis, slack_entities),
                MrkdwnSpanKind::Mention => {
                    let handle = if slack_entities {
                        unescape_slack_entities(&span.text)
                    } else {
                        span.text.clone()
                    };
                    let role = if is_self_mention(&handle, owner_name) {
                        RunRole::SelfMention
                    } else {
                        RunRole::Mention
                    };
                    line.push(&handle, emphasis, role);
                }
                MrkdwnSpanKind::Link { url } => {
                    line.push_link(&span.text, url, emphasis, slack_entities);
                }
            }
        }
        line
    }

    /// The part of this line in `range`, with runs and links clipped to it and moved to start
    /// at zero. `range` must fall on character boundaries.
    pub fn slice(&self, range: Range<usize>) -> Self {
        let mut out = Self {
            text: self.text[range.clone()].to_owned(),
            ..Self::default()
        };
        for (run, style) in &self.runs {
            if let Some(run) = clip_range(run, &range) {
                out.runs.push((run, *style));
            }
        }
        for (link, url) in &self.links {
            if let Some(link) = clip_range(link, &range) {
                out.links.push((link, url.clone()));
            }
        }
        out
    }

    /// Appends plain text, turning a bare URL in it into a link exactly as `Ctrl+O` sees it.
    fn push_text(&mut self, raw: &str, emphasis: MrkdwnStyle, slack_entities: bool) {
        for segment in split_text_and_links(raw) {
            match segment {
                TextSegment::Text(chunk) => {
                    let chunk = if slack_entities {
                        unescape_slack_entities(&chunk)
                    } else {
                        chunk
                    };
                    self.push(&chunk, emphasis, RunRole::Plain);
                }
                TextSegment::Link { display, target } => {
                    self.push_link(&display, &target, emphasis, slack_entities);
                }
            }
        }
    }

    /// Appends a link label, with break opportunities in a long one, and records its target.
    fn push_link(&mut self, label: &str, url: &str, emphasis: MrkdwnStyle, slack_entities: bool) {
        let label = if slack_entities {
            wrappable_link_label(&unescape_slack_entities(label))
        } else {
            wrappable_link_label(label)
        };
        let range = self.push(&label, emphasis, RunRole::Link);
        if !range.is_empty() {
            let target = if slack_entities {
                unescape_slack_entities(url)
            } else {
                url.to_owned()
            };
            self.links.push((range, target));
        }
    }

    /// Appends `text`, records its style unless it is plain, and returns its byte range.
    fn push(&mut self, text: &str, emphasis: MrkdwnStyle, role: RunRole) -> Range<usize> {
        let start = self.text.len();
        self.text.push_str(text);
        let range = start..self.text.len();
        let style = RunStyle { emphasis, role };
        if range.is_empty() || style == RunStyle::default() {
            return range;
        }
        match self.runs.last_mut() {
            Some((last, last_style)) if last.end == start && *last_style == style => {
                last.end = range.end;
            }
            _ => self.runs.push((range.clone(), style)),
        }
        range
    }
}

/// `inner` clipped to `outer` and moved so `outer` starts at zero, or `None` when they miss.
fn clip_range(inner: &Range<usize>, outer: &Range<usize>) -> Option<Range<usize>> {
    let start = inner.start.max(outer.start);
    let end = inner.end.min(outer.end);
    if start < end {
        Some(start - outer.start..end - outer.start)
    } else {
        None
    }
}

/// A link label with a break opportunity after every `/`, `?`, `&` and `-`.
///
/// GPUI wraps on ICU line breaks only, and a URL is one unbreakable word, so a long one would run
/// past the right edge of a narrow thread column. A zero-width space after each separator lets the
/// label wrap there while the visible text and the click target stay the same.
pub fn wrappable_link_label(label: &str) -> String {
    if label.chars().count() < 32 {
        return label.to_owned();
    }
    let mut out = String::with_capacity(label.len() + 8);
    for ch in label.chars() {
        out.push(ch);
        if matches!(ch, '/' | '?' | '&' | '=' | '-' | '_' | '.') {
            out.push('\u{200B}');
        }
    }
    out
}

/// Space above `next` when it follows `prev` in one body.
///
/// A blank line, or the edge of a bullet list, opens a paragraph gap. Sibling bullets, and a
/// quote or code block right under a line, sit tight. Lines a single newline joins share one
/// block and get no gap at all.
pub fn block_gap_px(prev: &MrkdwnBlock, next: &MrkdwnBlock) -> f32 {
    let prev_bullet = prev.kind == MrkdwnBlockKind::Bullet;
    let next_bullet = next.kind == MrkdwnBlockKind::Bullet;
    if next.after_blank_line || prev_bullet != next_bullet {
        PARAGRAPH_GAP_PX
    } else {
        TIGHT_BLOCK_GAP_PX
    }
}

/// Colors for the styled ranges of a Slack body, per theme, each readable at WCAG AA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RichTextColors {
    /// Regular text: a step softer than `strong` on the default surface, so bold stands out.
    pub body: u32,
    pub strong: u32,
    pub link: u32,
    pub mention_fg: u32,
    pub mention_bg: u32,
    pub self_mention_fg: u32,
    pub self_mention_bg: u32,
    pub code_fg: u32,
    pub code_bg: u32,
}

impl RichTextColors {
    /// Colors for a body drawn with `foreground` on `surface` in `theme`.
    ///
    /// Only the theme's own foreground gets the softer body tone. A bubble with a foreground of
    /// its own keeps it for both weights, so text never loses contrast on a dark bubble.
    pub fn for_theme(theme: ThemeChoice, surface: u32, foreground: u32) -> Self {
        let p = ShadcnPalette::for_choice(theme);
        let light = theme == ThemeChoice::Light;
        let soft_body = if light { 0x27272A } else { 0xE4E4E7 };
        let (body, strong) = if foreground == p.foreground {
            (soft_body, p.foreground)
        } else {
            (foreground, foreground)
        };
        let mention_bg = if light { 0xEFF6FF } else { 0x1E293B };
        let dark_surface = relative_luminance(surface) < 0.2;
        let code_fg = if dark_surface { 0xFDA4AF } else { 0xBE123C };
        let code_bg = if dark_surface {
            if surface == p.bubble_outgoing {
                if light { 0x27272A } else { p.card }
            } else {
                p.accent
            }
        } else if surface == p.accent {
            p.border
        } else {
            p.accent
        };
        Self {
            body,
            strong,
            link: p.link_color(surface),
            mention_fg: p.link_color(mention_bg),
            mention_bg,
            self_mention_fg: if light { 0x92400E } else { 0xFCD34D },
            self_mention_bg: if light { 0xFEF3C7 } else { 0x422006 },
            code_fg,
            code_bg,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::contrast_ratio;
    use postbox_core::ThemeChoice::{Amoled, Light, ZincDark};
    use postbox_media::mrkdwn::{parse_inline, parse_mrkdwn};

    fn flatten(text: &str, owner: &str) -> RichLine {
        RichLine::from_spans(&parse_inline(text, &|_| None), owner)
    }

    fn bold() -> RunStyle {
        RunStyle {
            emphasis: MrkdwnStyle::BOLD,
            role: RunRole::Plain,
        }
    }

    /// Ranges are sorted, never overlap, stay inside the text and fall on char boundaries.
    fn assert_well_formed(line: &RichLine) {
        let runs = line.runs.iter().map(|(r, _)| r);
        let links = line.links.iter().map(|(r, _)| r);
        for ranges in [runs.collect::<Vec<_>>(), links.collect::<Vec<_>>()] {
            let mut end = 0;
            for range in ranges {
                assert!(range.start >= end && range.start < range.end, "{range:?}");
                assert!(line.text.is_char_boundary(range.start));
                assert!(line.text.is_char_boundary(range.end));
                end = range.end;
            }
            assert!(end <= line.text.len());
        }
    }

    fn style_at(line: &RichLine, needle: &str) -> RunStyle {
        let start = line.text.find(needle).expect("needle in line");
        for (range, style) in &line.runs {
            if range.contains(&start) {
                return *style;
            }
        }
        RunStyle::default()
    }

    #[test]
    fn an_italic_line_with_a_mailto_link_flows_as_one_string() {
        let line = flatten(
            "_Posted for <mailto:eirini@inne.io|eirini@inne.io> via the inne Super MCP_",
            "",
        );
        let expected = "Posted for eirini@inne.io via the inne Super MCP";
        assert_eq!(line.text, expected);
        assert_well_formed(&line);
        let link = line.text.find("eirini@inne.io").unwrap();
        let expected_link = (link..link + 14, "mailto:eirini@inne.io".to_owned());
        assert_eq!(line.links, vec![expected_link]);
        assert_eq!(style_at(&line, "eirini").role, RunRole::Link);
        assert!(style_at(&line, "eirini").emphasis.italic);
        assert!(style_at(&line, "Posted").emphasis.italic);
        assert_eq!(style_at(&line, "Posted").role, RunRole::Plain);
    }

    #[test]
    fn mentions_of_the_owner_are_marked_apart_from_other_mentions() {
        let line = flatten("ping @Valentin Yeo, @Kiril and @here", "Valentin Yeo");
        assert_well_formed(&line);
        assert_eq!(style_at(&line, "@Valentin").role, RunRole::SelfMention);
        assert_eq!(style_at(&line, "@Kiril").role, RunRole::Mention);
        assert_eq!(style_at(&line, "@here").role, RunRole::Mention);
        assert_eq!(style_at(&line, " and ").role, RunRole::Plain);

        let first = flatten("thanks @Valentin", "Valentin Yeo");
        assert_eq!(style_at(&first, "@Valentin").role, RunRole::SelfMention);
        let nobody = flatten("thanks @Valentin", "");
        assert_eq!(style_at(&nobody, "@Valentin").role, RunRole::Mention);
    }

    #[test]
    fn entities_are_unescaped_before_ranges_are_measured() {
        let line = flatten("*a &amp; b* <https://x.io/?a=1&amp;b=2|q &amp; a>", "");
        assert_eq!(line.text, "a & b q & a");
        assert_well_formed(&line);
        assert_eq!(line.runs[0], (0..5, bold()));
        let expected = vec![(6..11, "https://x.io/?a=1&b=2".to_owned())];
        assert_eq!(line.links, expected);
    }

    #[test]
    fn a_bare_url_in_plain_text_is_a_link_but_not_inside_code() {
        let line = flatten("see https://inne.io/r now and `https://x.io`", "");
        assert_well_formed(&line);
        assert_eq!(line.links.len(), 1);
        assert_eq!(line.links[0].1, "https://inne.io/r");
        assert_eq!(&line.text[line.links[0].0.clone()], "https://inne.io/r");
        assert!(style_at(&line, "https://x.io").emphasis.code);
    }

    #[test]
    fn nested_and_adjacent_styles_stay_sorted_and_disjoint() {
        let line = flatten(
            "*bold _both_* ~gone~ `code` <https://a.io|one><https://b.io|two> @Pia",
            "Pia",
        );
        assert_well_formed(&line);
        assert_eq!(line.links.len(), 2);
        let both = style_at(&line, "both").emphasis;
        assert!(both.bold && both.italic);
        assert!(style_at(&line, "gone").emphasis.strike);
        assert_eq!(style_at(&line, "@Pia").role, RunRole::SelfMention);
    }

    #[test]
    fn a_slice_clips_and_rebases_runs_and_links() {
        let line = flatten(
            "go *now* <https://a.io|here> :partyparrot: and then *more* after",
            "",
        );
        let cut = line.text.find(":partyparrot:").unwrap();
        let head = line.slice(0..cut);
        assert_eq!(head.text, "go now here ");
        assert_well_formed(&head);
        assert_eq!(head.runs[0], (3..6, bold()));
        assert_eq!(head.links, vec![(7..11, "https://a.io".to_owned())]);
        let emoji_end = cut + ":partyparrot:".len();
        let tail = line.slice(emoji_end..line.text.len());
        assert_eq!(tail.text, " and then more after");
        assert_well_formed(&tail);
        assert_eq!(tail.runs, vec![(10..14, bold())]);
        assert!(tail.links.is_empty());
    }

    #[test]
    fn a_long_link_label_gains_break_opportunities_without_changing_its_text() {
        let url = "https://example.com/very/long/path/with/many/segments/and/a/file";
        let wrapped = wrappable_link_label(url);
        assert!(
            wrapped.contains('\u{200B}'),
            "no break opportunity was added"
        );
        assert_eq!(
            wrapped.replace('\u{200B}', ""),
            url,
            "the visible label changed"
        );
        // A short label is left exactly as it was.
        assert_eq!(wrappable_link_label("short"), "short");
    }

    #[test]
    fn single_newlines_sit_tight_and_blank_lines_open_a_paragraph_gap() {
        let blocks = parse_mrkdwn("a\nb\n\nc\n• x\n• y\n\nz\n> q");
        assert_eq!(
            blocks[0].lines.len(),
            2,
            "a single newline stays in the paragraph"
        );
        // Paragraph break, list edge, sibling bullet, paragraph break, quote under a line.
        let gaps: Vec<u32> = blocks
            .windows(2)
            .map(|pair| block_gap_px(&pair[0], &pair[1]) as u32)
            .collect();
        assert_eq!(gaps, vec![11, 11, 4, 11, 4]);
    }

    #[test]
    fn every_theme_keeps_styled_ranges_readable() {
        for theme in [ZincDark, Amoled, Light] {
            let p = ShadcnPalette::for_choice(theme);
            let c = RichTextColors::for_theme(theme, p.card, p.foreground);
            let pairs = [
                (c.body, p.card),
                (c.strong, p.card),
                (c.link, p.card),
                (c.mention_fg, c.mention_bg),
                (c.self_mention_fg, c.self_mention_bg),
                (c.code_fg, c.code_bg),
                (c.body, c.code_bg),
            ];
            for (fg, bg) in pairs {
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= 4.5,
                    "{theme:?}: {fg:06X} on {bg:06X} is {ratio:.2}"
                );
            }
            // A bubble with its own foreground keeps it for body and bold text.
            let bubble = RichTextColors::for_theme(theme, p.bubble_outgoing, 0x123456);
            assert_eq!((bubble.body, bubble.strong), (0x123456, 0x123456));

            // Incoming and outgoing chat bubbles keep readable code chips and links too.
            for (surface, fg) in [
                (p.bubble_incoming, p.foreground),
                (p.bubble_outgoing, p.bubble_outgoing_foreground),
            ] {
                let bc = RichTextColors::for_theme(theme, surface, fg);
                for (text_fg, text_bg) in [
                    (bc.body, surface),
                    (bc.strong, surface),
                    (bc.link, surface),
                    (bc.code_fg, bc.code_bg),
                    (bc.body, bc.code_bg),
                ] {
                    let ratio = contrast_ratio(text_fg, text_bg);
                    assert!(
                        ratio >= 4.5,
                        "{theme:?} bubble: {text_fg:06X} on {text_bg:06X} is {ratio:.2}"
                    );
                }
            }
        }
    }

    #[test]
    fn chat_spans_preserve_literal_entities_and_split_bare_urls() {
        let spans = postbox_media::mrkdwn::parse_chat_inline(
            "*Spot-check* &amp; visit https://shop.example (password `clickshades`)",
        );
        let line = RichLine::from_chat_spans(&spans);
        assert_well_formed(&line);
        assert_eq!(
            line.text,
            "Spot-check &amp; visit https://shop.example (password clickshades)"
        );
        assert_eq!(line.links.len(), 1);
        assert_eq!(line.links[0].1, "https://shop.example");
        assert!(style_at(&line, "Spot-check").emphasis.bold);
        assert!(style_at(&line, "clickshades").emphasis.code);
    }
}
