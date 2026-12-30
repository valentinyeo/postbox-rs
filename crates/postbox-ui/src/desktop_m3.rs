//! GPUI rendering & Intel Arc `<= 16 MB` VRAM texture LRU for Milestone 3 features (#18–#26).

use crate::desktop::{
    ATTACHMENT_RADIUS_PX, INLINE_IMAGE_RADIUS_PX, PostboxShell, RADIUS_BUBBLE_PX, RADIUS_CHIP_PX,
    RADIUS_MODAL_PX, RADIUS_ROW_PX, SLACK_AVATAR_GUTTER_PX,
};
use crate::desktop_m6::{ExternalMedia, video_loop_tex_key};
use crate::geometry::{EMOJI_INLINE_PX, EMOJI_PICKER_GLYPH_PX, TYPE_LABEL_PX, TYPE_TIME_PX};
use crate::m3::ComposerTarget;
use crate::rich_text::{
    BULLET_INDENT_PX, RichLine, RichTextColors, RunRole, RunStyle, SLACK_BODY_LINE_HEIGHT,
    SLACK_BODY_MAX_WIDTH_PX, block_gap_px,
};
use crate::theme::ShadcnPalette;
use crate::timeline::{
    TextSegment, is_safe_link_target, split_text_and_links, unescape_slack_entities,
};
use crate::viewmodel::PostboxViewModel;
use gpui_kit::assets::IconName;
use gpui_kit::base::ObservedElement;
use gpui_kit::base::SelectableText;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::base::{Scrollbar, ScrollbarMode};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, ClickEvent, Context, Div, Entity, FocusHandle, FontStyle,
    FontWeight, HighlightStyle, InteractiveElement as _, InteractiveText, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, ObjectFit, ParentElement as _, Pixels, Point, Render,
    RenderImage, ScrollDelta, ScrollEvent, SharedString, Size, Stateful,
    StatefulInteractiveElement as _, StrikethroughStyle, Styled as _, StyledImage as _, StyledText,
    UnderlineStyle, Window, div, hsla, img, point, px, relative, rgb,
};
use postbox_core::{ChatKey, MediaKind, Message, Provider, Reaction};
use postbox_keymap::Action as PbAction;
use postbox_media::decode::{
    BitmapLru, DecodedImage, GIPHY_PREVIEW_MAX_BYTES, GIPHY_PREVIEW_MAX_FRAMES,
    decode_circle_avatar_file, decode_file_sync, decode_file_sync_with_anim_budget,
    decode_workspace_icon_file, recommended_decode_workers,
};
use postbox_media::drain::{AttachmentState, MediaItemStatus, is_oversized};
use postbox_media::emoji::{EMOJI_GRID_COLUMNS, EmojiCatalog, EmojiCategory};
use postbox_media::giphy::{
    GIPHY_GRID_COLUMNS, GIPHY_MSG_DOWNLOADING, GiphyPickerState, GiphyStatus,
};
use postbox_media::lightbox::LightboxState;
use postbox_media::mrkdwn::{
    MrkdwnBlock, MrkdwnBlockKind, MrkdwnStyle, parse_chat_markdown, parse_mrkdwn,
};
use postbox_media::unfurl::{
    UNFURL_THUMB_MAX_WIDTH_PX, UNFURL_VIDEO_CARD_HEIGHT_PX, UnfurlCard, UnfurlProvider,
    is_page_fetch_allowed,
};
use postbox_media::{PREVIEW_MAX_H, PREVIEW_MAX_W, VRAM_TEXTURE_BUDGET_BYTES};
use smallvec::smallvec;
use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Picker tab, query length, match count and selection: when it changes, the emoji grid
/// scrolls the selection into view.
pub(crate) type EmojiScrollKey = (EmojiCategory, usize, usize, usize);

/// Names listed in a reaction tooltip before the rest collapse into "+N others".
const MAX_REACTION_TOOLTIP_NAMES: usize = 10;
const REACTION_TOOLTIP_DELAY: Duration = Duration::from_millis(120);

/// Who to list when a reaction chip is hovered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReactionTooltipEntries {
    pub names: Vec<String>,
    /// Reactors counted on the chip but not listed: past the cap, or sent without a name.
    pub extra_count: usize,
}

/// `None` when no reactor is known, as on chips cached before names were kept.
pub(crate) fn reaction_tooltip_entries(reaction: &Reaction) -> Option<ReactionTooltipEntries> {
    let mut names: Vec<String> = Vec::with_capacity(reaction.senders.len() + 1);
    for sender in &reaction.senders {
        let name = sender.trim();
        if !name.is_empty() && !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
        }
    }
    if reaction.from_me && !names.iter().any(|name| name == "You") {
        names.insert(0, "You".to_owned());
    }
    if names.is_empty() {
        return None;
    }
    let past_cap = names.len().saturating_sub(MAX_REACTION_TOOLTIP_NAMES);
    let unnamed = (reaction.count as usize).saturating_sub(names.len());
    names.truncate(MAX_REACTION_TOOLTIP_NAMES);
    Some(ReactionTooltipEntries {
        names,
        extra_count: past_cap + unnamed,
    })
}

/// The `:name:` to type for a reaction, or `None` when the glyph has no known code. Loads the
/// emoji catalog, so call it on hover and never while the message list renders.
pub(crate) fn reaction_shortcode_label(raw_emoji: &str, display_emoji: &str) -> Option<String> {
    if let Some(code) = EmojiCatalog::global().preferred_shortcode_for_emoji(display_emoji) {
        return Some(format!(":{code}:"));
    }
    let raw = raw_emoji.trim();
    (raw.len() > 2 && raw.starts_with(':') && raw.ends_with(':')).then(|| raw.to_owned())
}

/// The CLDR name, unless it only repeats the shortcode in words.
fn emoji_name_line(code: &str, name: &'static str) -> Option<&'static str> {
    let repeats = code.replace('_', " ").eq_ignore_ascii_case(name);
    (!repeats).then_some(name)
}

/// Hover card naming one emoji: the glyph, its `:shortcode:` and its full name.
struct EmojiShortcodeTooltipView {
    /// `None` for custom emoji, whose image is already under the pointer.
    glyph: Option<&'static str>,
    /// With both colons.
    label: String,
    name: Option<&'static str>,
    popover_bg: u32,
    border: u32,
    fg: u32,
    muted_fg: u32,
}

impl EmojiShortcodeTooltipView {
    fn for_catalog_emoji(index: usize, p: &ShadcnPalette) -> Self {
        let catalog = EmojiCatalog::global();
        let code = catalog.preferred_shortcode(index).unwrap_or_default();
        let entry = catalog.get(index);
        Self {
            glyph: entry.map(|e| e.emoji),
            name: entry.and_then(|e| emoji_name_line(code, e.name)),
            ..Self::for_label(format!(":{code}:"), p)
        }
    }

    fn for_label(label: String, p: &ShadcnPalette) -> Self {
        Self {
            glyph: None,
            label,
            name: None,
            popover_bg: p.popover,
            border: p.border,
            fg: p.foreground,
            muted_fg: p.muted_foreground,
        }
    }
}

impl Render for EmojiShortcodeTooltipView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        // Laid out at minimum size like the reaction tooltip: no line may wrap.
        let card = div()
            .id("emoji-shortcode-tooltip")
            .test_support()
            .bg(rgb(self.popover_bg))
            .border_1()
            .border_color(rgb(self.border))
            .rounded(px(8.0))
            .px_2p5()
            .py_1p5()
            .shadow_md()
            .flex()
            .items_center()
            .gap_2()
            .when_some(self.glyph, |el, glyph| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(16.0))
                        .line_height(px(20.0))
                        .whitespace_nowrap()
                        .child(glyph),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .font_family(crate::FONT_MONO)
                            .text_size(px(TYPE_LABEL_PX))
                            .line_height(px(16.0))
                            .text_color(rgb(self.fg))
                            .whitespace_nowrap()
                            .child(self.label.clone()),
                    )
                    .when_some(self.name, |el, name| {
                        el.child(
                            div()
                                .max_w(px(220.0))
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_size(px(11.0))
                                .line_height(px(14.0))
                                .text_color(rgb(self.muted_fg))
                                .child(name),
                        )
                    }),
            );
        div()
            .pt_2()
            .pl_1()
            .font_family(crate::FONT_SANS)
            .child(card)
    }
}

#[derive(Clone)]
struct ReactionTooltipView {
    emoji: String,
    /// With both colons.
    shortcode: Option<String>,
    /// `None` when nobody is known by name.
    entries: Option<ReactionTooltipEntries>,
    popover_bg: u32,
    border: u32,
    fg: u32,
    muted_fg: u32,
}

impl ReactionTooltipView {
    /// A custom emoji has no glyph, only its code, which must not show twice.
    fn glyph(&self) -> Option<String> {
        (self.shortcode.as_ref() != Some(&self.emoji)).then(|| self.emoji.clone())
    }
}

impl Render for ReactionTooltipView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let names = self.entries.iter().flat_map(|entries| &entries.names);
        let extra = match self.entries.as_ref().map_or(0, |e| e.extra_count) {
            0 => None,
            1 => Some("+1 other".to_owned()),
            n => Some(format!("+{n} others")),
        };
        let code_fg = if self.entries.is_some() {
            self.muted_fg
        } else {
            self.fg
        };
        // GPUI lays tooltips out at their minimum size, so every line must refuse to wrap. The
        // padding keeps the card clear of the pointer.
        let card = div()
            .id("reaction-tooltip")
            .test_support()
            .bg(rgb(self.popover_bg))
            .border_1()
            .border_color(rgb(self.border))
            .rounded(px(8.0))
            .px_2p5()
            .py_1p5()
            .shadow_md()
            .flex()
            .items_start()
            .gap_2()
            .text_color(rgb(self.fg))
            .when_some(self.glyph(), |el, glyph| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(14.0))
                        .line_height(px(18.0))
                        .whitespace_nowrap()
                        .child(glyph),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .text_size(px(TYPE_LABEL_PX))
                    .line_height(px(16.0))
                    .when_some(self.shortcode.clone(), |el, code| {
                        el.child(
                            div()
                                .whitespace_nowrap()
                                .text_color(rgb(code_fg))
                                .child(code),
                        )
                    })
                    .children(names.map(|name| {
                        div()
                            .max_w(px(220.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(name.clone())
                    }))
                    .when_some(extra, |el, extra| {
                        el.child(
                            div()
                                .whitespace_nowrap()
                                .text_color(rgb(self.muted_fg))
                                .child(extra),
                        )
                    }),
            );
        div()
            .pt_2()
            .pl_1()
            .font_family(crate::FONT_SANS)
            .child(card)
    }
}

fn format_byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn document_type_badge(filename: Option<&str>) -> &'static str {
    let ext = filename
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext)
        .unwrap_or("");
    if ext.eq_ignore_ascii_case("pdf") {
        "PDF"
    } else if ["doc", "docx", "odt", "rtf", "pages"]
        .iter()
        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
    {
        "DOC"
    } else if ["xls", "xlsx", "ods", "csv", "tsv", "numbers"]
        .iter()
        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
    {
        "XLS"
    } else if ["ppt", "pptx", "odp", "key"]
        .iter()
        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
    {
        "PPT"
    } else if ext.eq_ignore_ascii_case("zip") {
        "ZIP"
    } else if ["txt", "md", "log"]
        .iter()
        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
    {
        "TXT"
    } else if ["json", "xml", "yaml", "yml"]
        .iter()
        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
    {
        "DATA"
    } else if ext.eq_ignore_ascii_case("epub") {
        "BOOK"
    } else {
        "FILE"
    }
}

/// Type, color and id prefix for one rendered message body run.
///
/// Bundled so the body, link and emoji renderers keep a small argument list.
#[derive(Clone, Copy)]
struct BodyStyle<'a> {
    body_px: f32,
    bubble_fg: u32,
    bubble_bg: u32,
    id_prefix: &'a str,
}

fn supports_rich_chat_markdown(provider: Provider) -> bool {
    matches!(
        provider,
        Provider::Whatsapp | Provider::Telegram | Provider::Signal
    )
}

/// `true` when a WhatsApp, Telegram or Signal body uses native rich formatting (emphasis,
/// inline/fenced code, quotes or unordered bullets) and should take the rich block renderer.
///
/// Plain paragraphs, bare URLs and plain numbered digests keep `render_plain_body_runs`,
/// preserving `SelectableText` and per-link `msg-link-*` element IDs.
fn blocks_have_rich_chat_formatting(raw: &str, blocks: &[MrkdwnBlock]) -> bool {
    for block in blocks {
        if matches!(
            block.kind,
            MrkdwnBlockKind::Quote | MrkdwnBlockKind::CodeBlock
        ) {
            return true;
        }
        if block
            .lines
            .iter()
            .flatten()
            .any(|span| span.style != MrkdwnStyle::PLAIN)
        {
            return true;
        }
    }
    raw.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with('\u{2022}') || trimmed.starts_with("- ") || trimmed.starts_with("* ")
    })
}

/// GPUI highlights for every styled range of `rich`, in order and without overlap.
fn rich_highlights(
    rich: &RichLine,
    colors: &RichTextColors,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut out = Vec::with_capacity(rich.runs.len());
    for (range, run) in &rich.runs {
        out.push((range.clone(), run_highlight(*run, colors)));
    }
    out
}

/// The highlight for one styled range of a Slack line. Nested emphasis combines, and a link or
/// mention color wins over bold text color.
fn run_highlight(run: RunStyle, colors: &RichTextColors) -> HighlightStyle {
    let emphasis = run.emphasis;
    let mut style = HighlightStyle::default();
    if emphasis.bold {
        style.font_weight = Some(FontWeight::BOLD);
        style.color = Some(rgb(colors.strong).into());
    }
    if emphasis.italic {
        style.font_style = Some(FontStyle::Italic);
    }
    if emphasis.strike {
        style.strikethrough = Some(StrikethroughStyle {
            thickness: px(1.0),
            color: None,
        });
    }
    if emphasis.code {
        style.color = Some(rgb(colors.code_fg).into());
        style.background_color = Some(rgb(colors.code_bg).into());
    }
    match run.role {
        RunRole::Plain => {}
        RunRole::Mention => {
            style.color = Some(rgb(colors.mention_fg).into());
            style.background_color = Some(rgb(colors.mention_bg).into());
            style.font_weight = style.font_weight.or(Some(FontWeight::MEDIUM));
        }
        RunRole::SelfMention => {
            style.color = Some(rgb(colors.self_mention_fg).into());
            style.background_color = Some(rgb(colors.self_mention_bg).into());
            style.font_weight = style.font_weight.or(Some(FontWeight::SEMIBOLD));
        }
        RunRole::Link => {
            style.color = Some(rgb(colors.link).into());
            style.underline = Some(UnderlineStyle {
                thickness: px(1.0),
                color: None,
                wavy: false,
            });
        }
    }
    style
}

/// Maximum thumbnail width for each image card inside a multi-attachment row in the main timeline
/// so two screenshots sit cleanly side by side like Slack.
const MULTI_MEDIA_THUMB_MAX_W_PX: f32 = 240.0;

struct InlineMediaCardSpec<'a> {
    chat: &'a ChatKey,
    media_id: &'a str,
    kind: MediaKind,
    filename: Option<&'a str>,
    file_size: Option<u64>,
    id_prefix: &'a str,
    image_id: String,
    attach_id: String,
    in_group: bool,
}

/// Texture key prefixes. M5.5 purges by prefix on chat switch and on minimize/idle, so these
/// must stay in sync with the `*_tex_key` builders below.
pub(crate) const INLINE_MEDIA_KEY_PREFIX: &str = "inline:";
pub(crate) const LIGHTBOX_KEY_PREFIX: &str = "lightbox:";
pub(crate) const GIPHY_KEY_PREFIX: &str = "giphy:";
pub(crate) const AVATAR_KEY_PREFIX: &str = "avatar:";
pub(crate) const WORKSPACE_ICON_KEY_PREFIX: &str = "wsicon:";
pub(crate) const SLACK_EMOJI_KEY_PREFIX: &str = "slackemoji:";
pub(crate) const UNFURL_KEY_PREFIX: &str = "unfurl:";
pub(crate) const STAGED_KEY_PREFIX: &str = "staged:";
pub(crate) const VIDEO_THUMB_KEY_PREFIX: &str = "videothumb:";
pub(crate) const VIDEO_PLAYER_KEY_PREFIX: &str = "videoplayer:";

/// Messages on each side of the selected one whose images decode before the rest.
const SELECTION_PRIORITY_RADIUS: usize = 10;
/// Newest messages with images that stay resident whatever else decodes: the bottom of the
/// chat is what the user looks at while typing. Also caps the scrolled-to rows.
pub(crate) const MAX_PRIORITY_NEWEST_INLINE_IMAGES: usize = 8;
/// Newest thread panel messages with images that stay resident.
const MAX_PRIORITY_NEWEST_THREAD_IMAGES: usize = 4;
/// Inline images decoded per refresh. Queueing the whole history would only make old photos
/// evict the visible ones from the texture budget.
pub(crate) const MAX_QUEUED_INLINE_IMAGES: usize = 16;
/// Sidebar avatars decoded per refresh.
pub(crate) const MAX_QUEUED_SIDEBAR_AVATARS: usize = 40;
/// Sidebar rows above and below the selected chat, and at the top, whose avatars decode.
const SIDEBAR_AVATAR_ROWS_ABOVE: usize = 12;
const SIDEBAR_AVATAR_ROWS_BELOW: usize = 16;
const SIDEBAR_AVATAR_TOP_ROWS: usize = 24;
/// Link preview thumbnails decoded per refresh.
const MAX_QUEUED_UNFURL_THUMBS: usize = 12;

pub(crate) fn inline_media_tex_key(chat_id: &str, msg_id: &str, path: &Path) -> String {
    format!(
        "{INLINE_MEDIA_KEY_PREFIX}{chat_id}:{msg_id}:{}",
        path.display()
    )
}

pub(crate) fn lightbox_tex_key(msg_id: &str, path: &Path) -> String {
    format!("{LIGHTBOX_KEY_PREFIX}{msg_id}:{}", path.display())
}

pub(crate) fn giphy_tex_key(idx: usize, path: &Path) -> String {
    format!("{GIPHY_KEY_PREFIX}{idx}:{}", path.display())
}

pub(crate) fn avatar_tex_key(chat: &ChatKey, path: &Path) -> String {
    format!(
        "{AVATAR_KEY_PREFIX}{:?}:{}:{}:{}",
        chat.provider,
        chat.account,
        chat.id,
        path.display()
    )
}

pub(crate) fn workspace_icon_tex_key(team: &str, path: &Path) -> String {
    format!("{WORKSPACE_ICON_KEY_PREFIX}{team}:{}", path.display())
}

pub(crate) fn slack_emoji_tex_key(team: &str, name: &str, path: &Path) -> String {
    format!("{SLACK_EMOJI_KEY_PREFIX}{team}:{name}:{}", path.display())
}

pub(crate) fn unfurl_tex_key(provider: UnfurlProvider, id: &str, path: &Path) -> String {
    format!(
        "{UNFURL_KEY_PREFIX}{}:{id}:{}",
        provider.as_str(),
        path.display()
    )
}

/// Keys that survive an idle/minimize trim: small, reused across chats, and cheap to keep.
pub(crate) fn is_persistent_texture_key(key: &str) -> bool {
    key.starts_with(AVATAR_KEY_PREFIX)
        || key.starts_with(WORKSPACE_ICON_KEY_PREFIX)
        || key.starts_with(SLACK_EMOJI_KEY_PREFIX)
        || key.starts_with(STAGED_KEY_PREFIX)
}

/// Keys whose lifetime is bound to one chat's timeline and must go when that chat is left.
pub(crate) fn is_transient_chat_texture_key(key: &str, chat_id: &str) -> bool {
    key.starts_with(&format!("{INLINE_MEDIA_KEY_PREFIX}{chat_id}:"))
        || key.starts_with(&format!("{VIDEO_THUMB_KEY_PREFIX}{chat_id}:"))
        || key.starts_with(VIDEO_PLAYER_KEY_PREFIX)
        || key.starts_with(UNFURL_KEY_PREFIX)
}

/// Texture key and file of every downloaded image in a message, extra files included.
fn inline_image_files(vm: &PostboxViewModel, msg: &Message) -> Vec<(String, PathBuf)> {
    let mut media_ids: Vec<&str> = Vec::new();
    if postbox_media::lightbox::is_viewer_image(msg) {
        media_ids.push(msg.msg_id.as_str());
    }
    if !msg.deleted {
        for extra in vm.extra_media_for(&msg.chat, &msg.msg_id) {
            if extra.media_kind.is_viewer_image() {
                media_ids.push(extra.media_id.as_str());
            }
        }
    }
    media_ids
        .into_iter()
        .filter_map(|media_id| {
            let path = vm.media_path_for(&msg.chat, media_id)?;
            Some((
                inline_media_tex_key(&msg.chat.id, media_id, path),
                path.clone(),
            ))
        })
        .collect()
}

#[derive(Clone, Debug)]
pub(crate) enum DecodeKind {
    Standard {
        max_dims: (u32, u32),
        allow_upscale_2x: bool,
    },
    /// A picker tile: few enough frames that every visible tile stays resident.
    GiphyPreview {
        max_dims: (u32, u32),
    },
    CircleAvatar {
        target_size: usize,
    },
    WorkspaceIcon {
        target_size: usize,
        radius: f32,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct DecodeJob {
    pub key: String,
    pub path: PathBuf,
    pub kind: DecodeKind,
}

fn execute_decode_job(job: DecodeJob) -> Option<DecodedImage> {
    match job.kind {
        DecodeKind::Standard {
            max_dims,
            allow_upscale_2x,
        } => decode_file_sync(&job.path, max_dims.0, max_dims.1, allow_upscale_2x).ok(),
        DecodeKind::GiphyPreview { max_dims } => decode_file_sync_with_anim_budget(
            &job.path,
            max_dims.0,
            max_dims.1,
            false,
            GIPHY_PREVIEW_MAX_FRAMES,
            GIPHY_PREVIEW_MAX_BYTES,
        )
        .ok(),
        DecodeKind::CircleAvatar { target_size } => {
            decode_circle_avatar_file(&job.path, target_size).ok()
        }
        DecodeKind::WorkspaceIcon {
            target_size,
            radius,
        } => decode_workspace_icon_file(&job.path, target_size, radius).ok(),
    }
}

#[derive(Clone)]
pub(crate) struct GpuTextureEntry {
    pub frames: Vec<Arc<RenderImage>>,
    pub width: u32,
    pub height: u32,
    pub is_animated: bool,
    /// How long one frame of an inline video loop stays up (see `loop_frame_at`).
    pub frame_delay_ms: u32,
}

impl GpuTextureEntry {
    /// Frame of an inline video loop at real playback speed. `frame_at` steps one frame per tick,
    /// which only suits GIFs; loops space their frames by clip length.
    pub fn loop_frame_at(&self, tick: usize) -> Option<Arc<RenderImage>> {
        let elapsed_ms = (tick as u64).wrapping_mul(postbox_media::GIF_FRAME_INTERVAL_MS);
        self.frame_at((elapsed_ms / u64::from(self.frame_delay_ms.max(1))) as usize)
    }

    pub fn frame_at(&self, tick: usize) -> Option<Arc<RenderImage>> {
        if self.frames.is_empty() {
            None
        } else {
            Some(self.frames[tick % self.frames.len()].clone())
        }
    }
}

/// Intel Arc GPU texture atlas LRU strictly capped at `VRAM_TEXTURE_BUDGET_BYTES` (16 MiB, M5.5 RAM diet) with
/// bounded off-UI-thread decode scheduling and deduplication.
/// Drops every evicted `Arc<RenderImage>` via `cx.drop_image(frame, Some(window))`.
pub(crate) struct GpuTextureLru {
    lru: BitmapLru<String, GpuTextureEntry>,
    pending_queue: VecDeque<DecodeJob>,
    queued_or_in_flight: HashSet<String>,
    failed_keys: HashSet<String>,
    /// Textures that later decodes must not push out of the budget, most wanted first.
    priority_keys: Vec<String>,
    in_flight: usize,
    max_concurrent: usize,
}

impl Default for GpuTextureLru {
    fn default() -> Self {
        Self {
            lru: BitmapLru::new(VRAM_TEXTURE_BUDGET_BYTES),
            pending_queue: VecDeque::new(),
            queued_or_in_flight: HashSet::new(),
            failed_keys: HashSet::new(),
            priority_keys: Vec::new(),
            in_flight: 0,
            max_concurrent: recommended_decode_workers(),
        }
    }
}

impl GpuTextureLru {
    pub fn total_vram_bytes(&self) -> usize {
        self.lru.total_bytes()
    }

    /// Number of resident textures (test observability).
    #[cfg(test)]
    pub fn resident_count(&self) -> usize {
        self.lru.len()
    }

    /// Resident texture keys, least-recently-used first (test observability).
    #[cfg(test)]
    pub fn resident_keys(&self) -> Vec<String> {
        self.lru.keys()
    }

    /// Keys protected from eviction, most wanted first (test observability).
    #[cfg(test)]
    pub fn priority_keys(&self) -> &[String] {
        &self.priority_keys
    }

    pub fn peek(&self, key: &str) -> Option<&GpuTextureEntry> {
        self.lru.peek(key)
    }

    #[cfg(test)]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight
    }

    pub fn touch_or_needs_decode(&mut self, key: &str) -> bool {
        if self.lru.get(&key.to_owned()).is_some() {
            return false;
        }
        !self.queued_or_in_flight.contains(key) && !self.failed_keys.contains(key)
    }

    pub fn enqueue(&mut self, job: DecodeJob) -> bool {
        if !self.touch_or_needs_decode(&job.key) {
            return false;
        }
        self.queued_or_in_flight.insert(job.key.clone());
        self.pending_queue.push_back(job);
        true
    }

    /// Names the textures that stay resident while less important images decode after them.
    pub fn set_priority_keys(&mut self, keys: Vec<String>) {
        self.priority_keys = keys;
    }

    /// Priority images decode first, so without a touch they would also be evicted first. The
    /// most wanted key is touched last, so it is the last one to go if they overflow the budget.
    fn touch_priority_keys(&mut self) {
        for priority_key in self.priority_keys.iter().rev() {
            let _ = self.lru.get(priority_key);
        }
    }

    pub fn pop_next_job(&mut self) -> Option<DecodeJob> {
        if self.in_flight >= self.max_concurrent {
            return None;
        }
        let job = self.pending_queue.pop_front()?;
        self.in_flight += 1;
        Some(job)
    }

    pub fn complete_job(
        &mut self,
        key: &str,
        decoded: Option<DecodedImage>,
        window: &mut Window,
        cx: &mut Context<PostboxShell>,
    ) -> bool {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.queued_or_in_flight.remove(key);
        let Some(img) = decoded else {
            if self.failed_keys.len() >= 512 {
                self.failed_keys.clear();
            }
            self.failed_keys.insert(key.to_owned());
            return false;
        };
        let byte_size = img.byte_size();
        let Some(entry) = decoded_to_gpu_entry(img) else {
            if self.failed_keys.len() >= 512 {
                self.failed_keys.clear();
            }
            self.failed_keys.insert(key.to_owned());
            return false;
        };
        self.touch_priority_keys();
        let evicted = self.lru.insert(key.to_owned(), entry, byte_size);
        for (_k, old_entry) in evicted {
            for frame in old_entry.frames {
                cx.drop_image(frame, Some(window));
            }
        }
        true
    }

    pub fn ensure_decoded_inserted(
        &mut self,
        key: &str,
        decoded: &DecodedImage,
        window: &mut Window,
        cx: &mut Context<PostboxShell>,
    ) -> Option<GpuTextureEntry> {
        if let Some(existing) = self.lru.get(&key.to_owned()) {
            return Some(existing.clone());
        }
        let byte_size = decoded.byte_size();
        let entry = decoded_to_gpu_entry(decoded.clone())?;
        self.touch_priority_keys();
        let evicted = self.lru.insert(key.to_owned(), entry.clone(), byte_size);
        for (_k, old_entry) in evicted {
            for frame in old_entry.frames {
                cx.drop_image(frame, Some(window));
            }
        }
        Some(entry)
    }

    /// Drops one texture by key (the video player keeps exactly one frame resident).
    pub fn remove_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<PostboxShell>,
    ) -> bool {
        self.pending_queue.retain(|job| job.key != key);
        self.queued_or_in_flight.remove(key);
        let mut dropped = false;
        for entry in self.lru.remove_where(|k| k == key) {
            dropped = true;
            for frame in entry.frames {
                cx.drop_image(frame, Some(window));
            }
        }
        dropped
    }

    /// Drops every texture whose key starts with `prefix`, along with its queued decodes and
    /// remembered failures.
    pub fn evict_prefix(
        &mut self,
        prefix: &str,
        window: &mut Window,
        cx: &mut Context<PostboxShell>,
    ) {
        let queued = &mut self.queued_or_in_flight;
        self.pending_queue.retain(|job| {
            let keep = !job.key.starts_with(prefix);
            if !keep {
                queued.remove(&job.key);
            }
            keep
        });
        self.failed_keys.retain(|key| !key.starts_with(prefix));
        for entry in self.lru.remove_where(|key| key.starts_with(prefix)) {
            for frame in entry.frames {
                cx.drop_image(frame, Some(window));
            }
        }
    }

    pub fn clear_all(&mut self, window: &mut Window, cx: &mut Context<PostboxShell>) {
        self.pending_queue.clear();
        self.queued_or_in_flight.clear();
        self.failed_keys.clear();
        self.in_flight = 0;
        for (_k, old_entry) in self.lru.clear() {
            for frame in old_entry.frames {
                cx.drop_image(frame, Some(window));
            }
        }
    }

    /// Drops decoded images and animated GIF frames that belong to a chat the user just left,
    /// keeping avatars, workspace icons, Slack custom emoji, and the newly selected chat.
    /// Returns how many entries were released.
    pub fn evict_chat_media(
        &mut self,
        previous_chat_id: &str,
        window: &mut Window,
        cx: &mut Context<PostboxShell>,
    ) -> usize {
        let doomed: Vec<String> = self
            .lru
            .keys()
            .into_iter()
            .filter(|key| {
                !is_persistent_texture_key(key)
                    && is_transient_chat_texture_key(key, previous_chat_id)
            })
            .collect();
        // Queued decodes for the chat we just left must not resurrect its textures.
        self.pending_queue
            .retain(|job| !doomed.iter().any(|key| key == &job.key));
        self.queued_or_in_flight
            .retain(|key| !doomed.iter().any(|doomed_key| doomed_key == key));
        let mut dropped = 0usize;
        for entry in self
            .lru
            .remove_where(|key| doomed.iter().any(|doomed_key| doomed_key == key))
        {
            dropped += 1;
            for frame in entry.frames {
                cx.drop_image(frame, Some(window));
            }
        }
        dropped
    }

    /// Purges every transient texture (inline media, animated GIF frames, lightbox, Giphy
    /// previews, unfurl thumbnails) when the window is minimized or idle. Avatars, workspace
    /// icons, and Slack custom emoji stay because they are small and reused across chats;
    /// everything else is re-decoded on demand from the on-disk media cache.
    pub fn purge_transient_textures(
        &mut self,
        window: &mut Window,
        cx: &mut Context<PostboxShell>,
    ) -> usize {
        self.pending_queue.clear();
        self.queued_or_in_flight.clear();
        self.in_flight = 0;
        let mut dropped = 0usize;
        for entry in self.lru.remove_where(|key| !is_persistent_texture_key(key)) {
            dropped += 1;
            for frame in entry.frames {
                cx.drop_image(frame, Some(window));
            }
        }
        dropped
    }
}

/// Converts a BGRA `DecodedImage` into GPUI `RenderImage` frames (R/B already swapped to BGRA).
pub(crate) fn decoded_to_gpu_entry(decoded: DecodedImage) -> Option<GpuTextureEntry> {
    let frame_delay_ms = decoded.first_frame()?.delay_ms;
    let mut frames = Vec::with_capacity(decoded.frames.len());
    for frame in decoded.frames {
        let img_buf = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra)?;
        let gpui_frame = image::Frame::new(img_buf);
        frames.push(Arc::new(RenderImage::new(smallvec![gpui_frame])));
    }
    if frames.is_empty() {
        return None;
    }
    Some(GpuTextureEntry {
        width: decoded.width,
        height: decoded.height,
        is_animated: decoded.is_animated_gif && frames.len() > 1,
        frame_delay_ms,
        frames,
    })
}

impl PostboxShell {
    /// Ensures the pause-when-occluded `120 ms` GIF tick task is running ONLY when the window is
    /// active AND an animated GIF is currently visible (`0.0%` idle CPU/GPU otherwise!).
    pub(crate) fn sync_gif_animation_timer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let has_visible_anim = window.is_window_active() && self.has_visible_animated_gif();
        if !has_visible_anim {
            self.gif_timer_task = None;
            return;
        }
        if self.gif_timer_task.is_some() {
            return;
        }
        let task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(
                        postbox_media::GIF_FRAME_INTERVAL_MS,
                    ))
                    .await;
                let keep_going = this
                    .update_in(cx, |shell, window, cx| {
                        if !window.is_window_active() || !shell.has_visible_animated_gif() {
                            shell.gif_timer_task = None;
                            return false;
                        }
                        shell.gif_tick = shell.gif_tick.wrapping_add(1);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });
        self.gif_timer_task = Some(task);
    }

    pub(crate) fn has_visible_animated_gif(&self) -> bool {
        if let Some(lb) = self.vm.lightbox()
            && lb.current().is_some_and(|c| c.is_animated_gif)
        {
            return true;
        }
        let thread_msgs: &[Message] = self
            .vm
            .thread_panel()
            .map_or(&[], |panel| panel.messages.as_slice());
        for msg in self.vm.messages().iter().chain(thread_msgs.iter()) {
            if let Some(path) = self.vm.media_path_for(&msg.chat, &msg.msg_id) {
                for key in [
                    inline_media_tex_key(&msg.chat.id, &msg.msg_id, path),
                    video_loop_tex_key(&msg.chat.id, &msg.msg_id, path),
                ] {
                    if self.gpu_textures.peek(&key).is_some_and(|e| e.is_animated) {
                        return true;
                    }
                }
            }
            for extra in self.vm.extra_media_for(&msg.chat, &msg.msg_id) {
                if let Some(path) = self.vm.media_path_for(&msg.chat, &extra.media_id) {
                    let key = inline_media_tex_key(&msg.chat.id, &extra.media_id, path);
                    if self.gpu_textures.peek(&key).is_some_and(|e| e.is_animated) {
                        return true;
                    }
                }
            }
            if let Some((card, _)) = self.vm.unfurl_card_for_message(msg)
                && card.provider == UnfurlProvider::Image
                && let Some(path) = card.thumb_path.as_ref()
            {
                let key = unfurl_tex_key(card.provider, &card.id, path);
                if self.gpu_textures.peek(&key).is_some_and(|e| e.is_animated) {
                    return true;
                }
            }
        }
        let gp = self.vm.giphy_picker();
        if gp.is_open() && gp.status == GiphyStatus::Ready {
            let (start, visible) = gp.visible_slice();
            for offset in 0..visible.len() {
                let idx = start + offset;
                if let Some(path) = self.vm.giphy_preview_path(idx) {
                    let key = giphy_tex_key(idx, path);
                    if self.gpu_textures.peek(&key).is_some_and(|e| e.is_animated) {
                        return true;
                    }
                }
            }
        }
        if let Some(chat) = self.vm.selected_chat()
            && chat.key.provider == Provider::Slack
        {
            let team = chat.key.account.as_str();
            for ((t, name), path) in &self.vm.m3().slack_emoji_paths {
                if t == team {
                    let key = slack_emoji_tex_key(t, name, path);
                    if self.gpu_textures.peek(&key).is_some_and(|e| e.is_animated) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn pump_texture_decodes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(job) = self.gpu_textures.pop_next_job() {
            let key = job.key.clone();
            let bg_task = cx
                .background_executor()
                .spawn(async move { execute_decode_job(job) });
            cx.spawn_in(
                window,
                async move |this: gpui_kit::WeakEntity<PostboxShell>,
                            cx: &mut gpui_kit::AsyncWindowContext| {
                    let decoded = bg_task.await;
                    let _ = this.update_in(cx, |shell, window, cx| {
                        let inserted = shell.gpu_textures.complete_job(&key, decoded, window, cx);
                        if inserted {
                            shell.sync_gif_animation_timer(window, cx);
                            cx.notify();
                        }
                        shell.pump_texture_decodes(window, cx);
                    });
                },
            )
            .detach();
        }
    }

    /// Schedules bounded off-UI-thread decodes for all visible textures (inline media, lightbox,
    /// Giphy tiles, sidebar avatars, view-rail Slack workspace icons, Slack custom emoji, and
    /// unfurl thumbnails) into `GpuTextureLru` (`<= 16 MB` VRAM) and updates the GIF timer.
    pub(crate) fn refresh_visible_gpu_textures(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 0. Only the active chat's media stays resident: drop the chat we just left first.
        self.evict_previous_chat_media(window, cx);
        let giphy_open = self.vm.giphy_picker().is_open();
        if !giphy_open {
            self.giphy_wheel_px = 0.0;
            let textures = &mut self.gpu_textures;
            textures.evict_prefix(GIPHY_KEY_PREFIX, window, cx);
            // 0b. Milestone 6: cached video thumbnails join the same bounded decode queue.
            self.queue_video_thumb_textures();
        }
        self.pump_video_thumbnails(window, cx);
        let kept_loop = self.pump_inline_video_loops(window, cx);

        // 1. Inline message images/GIFs/stickers. While the lightbox or the Giphy picker covers
        //    the chat they are hidden, so they leave the texture budget to what is on top.
        let inline_visible = self.vm.lightbox().is_none() && !giphy_open;
        let mut jobs: Vec<(String, PathBuf)> = Vec::new();
        let mut priority_keys: Vec<String> = kept_loop.into_iter().collect();
        if inline_visible {
            let vm = &self.vm;
            let messages = vm.messages();
            let thread_msgs: &[Message] = vm
                .thread_panel()
                .map_or(&[], |panel| panel.messages.as_slice());
            let has_image = |m: &&Message| !inline_image_files(vm, m).is_empty();
            // What is on screen decodes first and stays resident: the selection, the rows
            // scrolled to, and the newest images. Then quote thumbnails and the area around
            // the selection (a jump target).
            let mut priority: Vec<&Message> = vm.selected_message().into_iter().collect();
            priority.extend(
                self.scrolled_to_messages(cx)
                    .into_iter()
                    .filter(has_image)
                    .take(MAX_PRIORITY_NEWEST_INLINE_IMAGES),
            );
            priority.extend(
                messages
                    .iter()
                    .rev()
                    .filter(has_image)
                    .take(MAX_PRIORITY_NEWEST_INLINE_IMAGES),
            );
            priority.extend(
                thread_msgs
                    .iter()
                    .rev()
                    .filter(has_image)
                    .take(MAX_PRIORITY_NEWEST_THREAD_IMAGES),
            );
            // Quotes follow the replies that show them, so the cap drops off-screen ones first.
            priority.extend(
                self.scrolled_to_messages(cx)
                    .into_iter()
                    .chain(messages.iter().rev())
                    .chain(thread_msgs.iter().rev())
                    .filter_map(|m| vm.resolve_quoted_message(m.reply_to_id.as_deref()?))
                    .filter(has_image)
                    .take(MAX_QUEUED_INLINE_IMAGES),
            );
            if let Some(idx) = vm.selected_message_idx() {
                let end = (idx + SELECTION_PRIORITY_RADIUS + 1).min(messages.len());
                let start = idx.saturating_sub(SELECTION_PRIORITY_RADIUS).min(end);
                priority.extend(&messages[start..end]);
            }
            let priority_len = priority.len();
            let rest = messages.iter().rev().chain(thread_msgs.iter().rev());
            let mut seen: HashSet<String> = HashSet::new();
            for (rank, m) in priority.into_iter().chain(rest).enumerate() {
                if jobs.len() >= MAX_QUEUED_INLINE_IMAGES {
                    break;
                }
                for (key, path) in inline_image_files(vm, m) {
                    if jobs.len() >= MAX_QUEUED_INLINE_IMAGES {
                        break;
                    }
                    if !seen.insert(key.clone()) {
                        continue;
                    }
                    if rank < priority_len {
                        priority_keys.push(key.clone());
                    }
                    jobs.push((key, path));
                }
            }
        }
        let giphy_jobs: Vec<DecodeJob> = if giphy_open {
            let (start, visible) = self.vm.giphy_picker().visible_slice();
            (start..start + visible.len())
                .filter_map(|tile_idx| {
                    let path = self.vm.giphy_preview_path(tile_idx)?;
                    Some(DecodeJob {
                        key: giphy_tex_key(tile_idx, path),
                        path: path.clone(),
                        kind: DecodeKind::GiphyPreview {
                            max_dims: GIPHY_TILE_IMAGE_DIMS,
                        },
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        priority_keys.extend(giphy_jobs.iter().map(|job| job.key.clone()));
        self.gpu_textures.set_priority_keys(priority_keys);
        for (key, path) in jobs {
            self.gpu_textures.enqueue(DecodeJob {
                key,
                path,
                kind: DecodeKind::Standard {
                    max_dims: (PREVIEW_MAX_W, PREVIEW_MAX_H),
                    allow_upscale_2x: false,
                },
            });
        }

        // 2. Lightbox full-resolution image if open
        if let Some(lb) = self.vm.lightbox().cloned()
            && let Some(cur) = lb.current()
            && let Some(path) = &cur.local_path
        {
            let key = lightbox_tex_key(&cur.msg_id, path);
            let max_dims = if cur.is_animated_gif {
                LIGHTBOX_GIF_DECODE_MAX
            } else {
                (LIGHTBOX_DECODE_MAX_PX, LIGHTBOX_DECODE_MAX_PX)
            };
            self.gpu_textures.enqueue(DecodeJob {
                key,
                path: path.clone(),
                kind: DecodeKind::Standard {
                    max_dims,
                    allow_upscale_2x: false,
                },
            });
        }

        // 3. Staged attachment 44x44 preview thumbnails (already decoded in memory during staging)
        let staged: Vec<(String, DecodedImage)> = self
            .vm
            .staged_attachments()
            .items()
            .iter()
            .filter_map(|item| {
                let thumb = item.thumb.clone()?;
                Some((format!("{STAGED_KEY_PREFIX}{}", item.path.display()), thumb))
            })
            .collect();
        for (key, thumb) in staged {
            let _ = self
                .gpu_textures
                .ensure_decoded_inserted(&key, &thumb, window, cx);
        }

        // 4. Visible Giphy preview tiles, in grid order
        for job in giphy_jobs {
            self.gpu_textures.enqueue(job);
        }

        // 5. Sidebar chat avatars (circle masked): the rows on screen, then the neighborhood of
        //    the selected chat, then the top of the list.
        let around_selected = self.vm.selected_chat_idx().map_or(0..0, |ix| {
            ix.saturating_sub(SIDEBAR_AVATAR_ROWS_ABOVE)..ix + SIDEBAR_AVATAR_ROWS_BELOW
        });
        let mut seen_rows: HashSet<usize> = HashSet::new();
        let avatar_jobs: Vec<(String, PathBuf)> = self
            .sidebar_visible_rows
            .clone()
            .chain(around_selected)
            .chain(0..SIDEBAR_AVATAR_TOP_ROWS)
            .filter(|ix| seen_rows.insert(*ix))
            .filter_map(|ix| {
                let row = self.sidebar_rows_cache.get(ix)?;
                let path = self.vm.avatar_path_for(&row.chat.key)?;
                Some((avatar_tex_key(&row.chat.key, path), path.clone()))
            })
            .take(MAX_QUEUED_SIDEBAR_AVATARS)
            .collect();
        for (key, path) in avatar_jobs {
            self.gpu_textures.enqueue(DecodeJob {
                key,
                path,
                kind: DecodeKind::CircleAvatar {
                    target_size: postbox_media::avatar::AVATAR_BASE_SIZE,
                },
            });
        }

        // 6. View-rail Slack workspace icons (square area + rounded-rect SDF mask)
        let ws_jobs: Vec<(String, PathBuf)> = self
            .vm
            .accounts()
            .iter()
            .filter(|acc| acc.provider == Provider::Slack)
            .filter_map(|acc| {
                let path = self.vm.workspace_icon_path_for(&acc.account_id)?;
                Some((workspace_icon_tex_key(&acc.account_id, path), path.clone()))
            })
            .collect();
        for (key, path) in ws_jobs {
            self.gpu_textures.enqueue(DecodeJob {
                key,
                path,
                kind: DecodeKind::WorkspaceIcon {
                    target_size: 34,
                    radius: 10.0,
                },
            });
        }

        // 7. Open Slack chat custom emoji
        if let Some(chat) = self.vm.selected_chat()
            && chat.key.provider == Provider::Slack
        {
            let team = chat.key.account.clone();
            let emoji_jobs: Vec<(String, PathBuf)> = self
                .vm
                .m3()
                .slack_emoji_paths
                .iter()
                .filter(|((t, _), _)| t == &team)
                .map(|((t, name), path)| (slack_emoji_tex_key(t, name, path), path.clone()))
                .collect();
            for (key, path) in emoji_jobs {
                self.gpu_textures.enqueue(DecodeJob {
                    key,
                    path,
                    kind: DecodeKind::Standard {
                        max_dims: (48, 48),
                        allow_upscale_2x: false,
                    },
                });
            }
        }

        // 8. Visible link unfurl card thumbnails and direct-image unfurl previews, newest first,
        //    unless the Giphy picker covers them
        let unfurl_thread_msgs: &[Message] = self
            .vm
            .thread_panel()
            .map_or(&[], |panel| panel.messages.as_slice());
        let mut seen_unfurls: HashSet<String> = HashSet::new();
        let unfurl_jobs: Vec<(String, PathBuf, (u32, u32))> = self
            .scrolled_to_messages(cx)
            .into_iter()
            .chain(self.vm.messages().iter().rev())
            .chain(unfurl_thread_msgs.iter().rev())
            .filter(|_| !giphy_open)
            .filter_map(|msg| {
                let (card, _) = self.vm.unfurl_card_for_message(msg)?;
                let path = card.thumb_path.as_ref()?;
                let max_dims = if card.provider == UnfurlProvider::Image {
                    (PREVIEW_MAX_W, PREVIEW_MAX_H)
                } else {
                    (UNFURL_THUMB_MAX_WIDTH_PX, UNFURL_VIDEO_CARD_HEIGHT_PX)
                };
                Some((
                    unfurl_tex_key(card.provider, &card.id, path),
                    path.clone(),
                    max_dims,
                ))
            })
            .filter(|(key, _, _)| seen_unfurls.insert(key.clone()))
            .take(MAX_QUEUED_UNFURL_THUMBS)
            .collect();
        for (key, path, max_dims) in unfurl_jobs {
            self.gpu_textures.enqueue(DecodeJob {
                key,
                path,
                kind: DecodeKind::Standard {
                    max_dims,
                    allow_upscale_2x: false,
                },
            });
        }

        self.pump_texture_decodes(window, cx);
        self.sync_gif_animation_timer(window, cx);
    }

    pub(crate) fn render_message_body_element(
        &self,
        msg: &Message,
        body_text: String,
        body_px: f32,
        bubble_fg: u32,
        ix: usize,
        id_prefix: &str,
    ) -> AnyElement {
        let p = ShadcnPalette::for_choice(self.vm.theme());
        let style = BodyStyle {
            body_px,
            bubble_fg,
            bubble_bg: self.message_surface_color(msg, id_prefix, &p),
            id_prefix,
        };
        if msg.chat.provider == Provider::Slack {
            return self.render_slack_body(msg, &body_text, ix, style);
        }
        if supports_rich_chat_markdown(msg.chat.provider) {
            let blocks = parse_chat_markdown(&body_text);
            if blocks_have_rich_chat_formatting(&body_text, &blocks) {
                return self.render_chat_rich_body(msg, &blocks, ix, style);
            }
        }
        self.render_plain_body_runs(msg, &body_text, ix, style)
    }

    /// The background a message body sits on, so link color can be checked against it.
    fn message_surface_color(&self, msg: &Message, id_prefix: &str, p: &ShadcnPalette) -> u32 {
        let slack_style = crate::desktop::uses_flat_slack_rows(
            id_prefix,
            self.vm.chat_replies_fold(),
            msg.chat.provider,
        );
        if slack_style {
            return p.card;
        }
        if msg.from_me {
            p.bubble_outgoing
        } else {
            p.bubble_incoming
        }
    }

    /// Renders a plain or WhatsApp body as wrapping runs, with every link its own blue,
    /// clickable span. Reading `split_text_and_links` here is what makes `Ctrl+O` and the
    /// bubble agree on which text is a link.
    ///
    /// A body with links is laid out one row per line, and every run in a row may shrink to
    /// the row width, so a long paragraph wraps inside the bubble instead of running past its
    /// right edge.
    fn render_plain_body_runs(
        &self,
        msg: &Message,
        body_text: &str,
        ix: usize,
        style: BodyStyle,
    ) -> AnyElement {
        let BodyStyle {
            body_px,
            bubble_fg,
            bubble_bg,
            id_prefix,
        } = style;
        let link_color = ShadcnPalette::for_choice(self.vm.theme()).link_color(bubble_bg);
        let segments = split_text_and_links(body_text);
        // No link in the body: a single text child wraps and clips exactly as before.
        if !segments
            .iter()
            .any(|segment| matches!(segment, TextSegment::Link { .. }))
        {
            let sel_id = SharedString::from(format!("{id_prefix}-plain-sel-{ix}-{}", msg.msg_id));
            return div()
                .w_full()
                .min_w_0()
                .text_size(px(body_px))
                .text_color(rgb(bubble_fg))
                .child(SelectableText::new(sel_id, body_text.to_owned()))
                .into_any_element();
        }
        // Link ids keep the segment index of the whole body, so `Ctrl+O` and tests address the
        // same link whatever line it lands on.
        let mut lines: Vec<Vec<AnyElement>> = vec![Vec::new()];
        for (segment_ix, segment) in segments.into_iter().enumerate() {
            match segment {
                TextSegment::Text(text) => {
                    for (piece_ix, piece) in text.split('\n').enumerate() {
                        if piece_ix > 0 {
                            lines.push(Vec::new());
                        }
                        if piece.is_empty() {
                            continue;
                        }
                        let id = format!("{id_prefix}-text-{}-{segment_ix}-{piece_ix}", msg.msg_id);
                        let sel_id = SharedString::from(format!("{id}-sel-{ix}"));
                        if let Some(line) = lines.last_mut() {
                            line.push(
                                div()
                                    .id(SharedString::from(id))
                                    .test_support()
                                    .min_w_0()
                                    .max_w_full()
                                    .child(SelectableText::new(sel_id, piece.to_owned()))
                                    .into_any_element(),
                            );
                        }
                    }
                }
                TextSegment::Link { display, target } => {
                    let link = self.render_link_span(
                        SharedString::from(format!("{id_prefix}-link-{}-{segment_ix}", msg.msg_id)),
                        &display,
                        &target,
                        link_color,
                    );
                    if let Some(line) = lines.last_mut() {
                        line.push(link);
                    }
                }
            }
        }
        let rows = lines.into_iter().map(|parts| {
            // A blank line keeps its height, so paragraph gaps match the plain-text body.
            if parts.is_empty() {
                return div().w_full().child("\u{00A0}").into_any_element();
            }
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_baseline()
                .w_full()
                .min_w_0()
                .children(parts)
                .into_any_element()
        });
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .text_size(px(body_px))
            .text_color(rgb(bubble_fg))
            .children(rows)
            .into_any_element()
    }

    /// One blue, underlined, clickable run of a message body.
    ///
    /// A click never selects the bubble or starts a drag, and a target outside http, https
    /// and mailto is refused, so a message body can never steer the shell.
    fn render_link_span(
        &self,
        id: SharedString,
        display: &str,
        target: &str,
        link_color: u32,
    ) -> AnyElement {
        let url = target.to_owned();
        // A long URL gets a break opportunity after each separator, so it wraps instead of
        // running past the right edge of a narrow thread column. The label and the target stay
        // exactly as the message carried them.
        let label = crate::rich_text::wrappable_link_label(display);
        div()
            .id(id)
            .test_support()
            .aria_label(url.clone())
            .min_w_0()
            .max_w_full()
            .text_color(rgb(link_color))
            .underline()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                if is_safe_link_target(&url) {
                    cx.open_url(&url);
                }
                window.refresh();
            })
            .child(label)
            .into_any_element()
    }

    /// Renders a Slack body: blocks of single-flow rich text with quotes, bullets, fenced code,
    /// emphasis, mention pills and clickable links, and custom emoji swapped for their texture.
    ///
    /// Lines a single newline joins sit tight in one block. A blank line opens a paragraph gap.
    fn render_slack_body(
        &self,
        msg: &Message,
        body_text: &str,
        ix: usize,
        style: BodyStyle,
    ) -> AnyElement {
        let p = ShadcnPalette::for_choice(self.vm.theme());
        let colors = self.rich_colors(style);
        let blocks = parse_mrkdwn(body_text);
        let body = div()
            .flex()
            .flex_col()
            .min_w_0()
            .max_w(px(SLACK_BODY_MAX_WIDTH_PX))
            .text_size(px(style.body_px))
            .line_height(relative(SLACK_BODY_LINE_HEIGHT))
            .text_color(rgb(colors.body));
        if blocks.is_empty() {
            let clean = unescape_slack_entities(body_text);
            let sel_id = format!("{}-slk-sel-{ix}-{}", style.id_prefix, msg.msg_id);
            return body
                .child(SelectableText::new(SharedString::from(sel_id), clean))
                .into_any_element();
        }
        let owner = self.self_mention_name.as_str();
        let mut rows: Vec<AnyElement> = Vec::new();
        // One running counter per body, so every custom emoji texture gets a unique id.
        let mut emoji_ix = 0usize;
        for (block_ix, block) in blocks.iter().enumerate() {
            let gap = match block_ix {
                0 => 0.0,
                _ => block_gap_px(&blocks[block_ix - 1], block),
            };
            let block_id = format!("{}-md-{ix}-{block_ix}", style.id_prefix);
            if block.kind == MrkdwnBlockKind::CodeBlock {
                rows.push(self.render_code_block(&block_id, block, style, gap, true));
                continue;
            }
            let mut lines: Vec<AnyElement> = Vec::new();
            for (line_ix, spans) in block.lines.iter().enumerate() {
                let rich = RichLine::from_spans(spans, owner);
                let line_id = format!("{block_id}-{line_ix}");
                lines.push(self.render_rich_line(msg, ix, &line_id, &rich, style, &mut emoji_ix));
            }
            let quote = block.kind == MrkdwnBlockKind::Quote;
            let bullet = block.kind == MrkdwnBlockKind::Bullet;
            // A quote draws one 3px muted bar down its whole run of lines. A bullet hangs its
            // mark in the indent, so wrapped lines line up with the first.
            rows.push(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .when(gap > 0.0, |el| el.mt(px(gap)))
                    .when(quote, |el| {
                        el.border_l_3()
                            .border_color(rgb(p.muted_foreground))
                            .pl_2p5()
                    })
                    .when(bullet, |el| {
                        el.pl(px(BULLET_INDENT_PX))
                            .child(div().absolute().left(px(6.0)).top_0().child("\u{2022}"))
                    })
                    .children(lines)
                    .into_any_element(),
            );
        }
        body.children(rows).into_any_element()
    }

    /// Renders a WhatsApp, Telegram or Signal body with native emphasis, inline/fenced code,
    /// quotes, bullets, paragraph gaps and clickable bare URLs.
    fn render_chat_rich_body(
        &self,
        msg: &Message,
        blocks: &[MrkdwnBlock],
        ix: usize,
        style: BodyStyle,
    ) -> AnyElement {
        let p = ShadcnPalette::for_choice(self.vm.theme());
        let colors = self.rich_colors(style);
        let quote_bar = if msg.from_me {
            p.bubble_outgoing_muted
        } else {
            p.muted_foreground
        };
        let mut rows: Vec<AnyElement> = Vec::with_capacity(blocks.len());
        for (block_ix, block) in blocks.iter().enumerate() {
            let gap = match block_ix {
                0 => 0.0,
                _ => block_gap_px(&blocks[block_ix - 1], block),
            };
            let block_id = format!("{}-md-{ix}-{block_ix}", style.id_prefix);
            if block.kind == MrkdwnBlockKind::CodeBlock {
                rows.push(self.render_code_block(&block_id, block, style, gap, false));
                continue;
            }
            let mut lines: Vec<AnyElement> = Vec::with_capacity(block.lines.len());
            for (line_ix, spans) in block.lines.iter().enumerate() {
                let rich = RichLine::from_chat_spans(spans);
                let line_id = SharedString::from(format!("{block_id}-{line_ix}"));
                lines.push(self.render_rich_run(line_id, &rich, style));
            }
            let quote = block.kind == MrkdwnBlockKind::Quote;
            let bullet = block.kind == MrkdwnBlockKind::Bullet;
            rows.push(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .min_w_0()
                    .when(gap > 0.0, |el| el.mt(px(gap)))
                    .when(quote, |el| {
                        el.border_l_3().border_color(rgb(quote_bar)).pl_2p5()
                    })
                    .when(bullet, |el| {
                        el.pl(px(BULLET_INDENT_PX))
                            .child(div().absolute().left(px(6.0)).top_0().child("\u{2022}"))
                    })
                    .children(lines)
                    .into_any_element(),
            );
        }
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .text_size(px(style.body_px))
            .line_height(relative(SLACK_BODY_LINE_HEIGHT))
            .text_color(rgb(colors.body))
            .children(rows)
            .into_any_element()
    }

    /// Theme colors for the rich text of one body.
    fn rich_colors(&self, style: BodyStyle) -> RichTextColors {
        RichTextColors::for_theme(self.vm.theme(), style.bubble_bg, style.bubble_fg)
    }

    /// One fenced code block: its lines verbatim, in a tinted monospace box.
    fn render_code_block(
        &self,
        block_id: &str,
        block: &MrkdwnBlock,
        style: BodyStyle,
        gap: f32,
        unescape_entities: bool,
    ) -> AnyElement {
        let p = ShadcnPalette::for_choice(self.vm.theme());
        let colors = self.rich_colors(style);
        let code = if unescape_entities {
            unescape_slack_entities(&block.plain_text())
        } else {
            block.plain_text()
        };
        let sel_id = SharedString::from(format!("{block_id}-0-sel"));
        div()
            .id(SharedString::from(format!("{block_id}-0")))
            .test_support()
            .aria_label(code.clone())
            .min_w_0()
            .max_w_full()
            .when(gap > 0.0, |el| el.mt(px(gap)))
            .px_3()
            .py_2()
            .rounded(px(RADIUS_CHIP_PX))
            .bg(rgb(colors.code_bg))
            .border_1()
            .border_color(rgb(p.border))
            .font_family(crate::FONT_MONO)
            .child(SelectableText::new(sel_id, code))
            .into_any_element()
    }

    /// Draws one mrkdwn line as a single flowing paragraph.
    ///
    /// Only a line that shows a loaded custom emoji texture splits, into rich text pieces
    /// around each image.
    fn render_rich_line(
        &self,
        msg: &Message,
        ix: usize,
        line_id: &str,
        rich: &RichLine,
        style: BodyStyle,
        emoji_ix: &mut usize,
    ) -> AnyElement {
        let textures = self.custom_emoji_textures(msg, &rich.text);
        if textures.is_empty() {
            return self.render_rich_run(SharedString::from(line_id.to_owned()), rich, style);
        }
        // Custom emoji images match Unicode emoji: 16px at 100%, scaled with the text.
        let emoji_px = (EMOJI_INLINE_PX * style.body_px / crate::BASE_FONT_PX).round();
        let p = ShadcnPalette::for_choice(self.vm.theme());
        let mut parts: Vec<AnyElement> = Vec::new();
        let mut cursor = 0usize;
        for (piece_ix, (range, frame)) in textures.into_iter().enumerate() {
            if range.start > cursor {
                let id = SharedString::from(format!("{line_id}-p{piece_ix}"));
                parts.push(self.render_rich_run(id, &rich.slice(cursor..range.start), style));
            }
            // Emoji ids stay `{id_prefix}-slack-emoji-{row}-{n}` wherever the image lands.
            let emoji_id = format!("{}-slack-emoji-{ix}-{emoji_ix}", style.id_prefix);
            let label = rich.text[range.clone()].to_owned();
            parts.push(
                div()
                    .id(SharedString::from(emoji_id))
                    .test_support()
                    .w(px(emoji_px))
                    .h(px(emoji_px))
                    .flex_shrink_0()
                    .tooltip_show_delay(REACTION_TOOLTIP_DELAY)
                    .tooltip(move |_, cx| {
                        let view = EmojiShortcodeTooltipView::for_label(label.clone(), &p);
                        cx.new(|_| view).into()
                    })
                    .child(
                        img(frame)
                            .w(px(emoji_px))
                            .h(px(emoji_px))
                            .object_fit(ObjectFit::Contain),
                    )
                    .into_any_element(),
            );
            *emoji_ix += 1;
            cursor = range.end;
        }
        if cursor < rich.text.len() {
            let id = SharedString::from(format!("{line_id}-tail"));
            parts.push(self.render_rich_run(id, &rich.slice(cursor..rich.text.len()), style));
        }
        div()
            .id(SharedString::from(line_id.to_owned()))
            .test_support()
            .aria_label(rich.text.clone())
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .w_full()
            .min_w_0()
            .children(parts)
            .into_any_element()
    }

    /// Custom Slack emoji in `text` whose texture is loaded, in order, with their byte ranges.
    /// Standard shortcodes already arrived as Unicode.
    fn custom_emoji_textures(
        &self,
        msg: &Message,
        text: &str,
    ) -> Vec<(Range<usize>, Arc<RenderImage>)> {
        let team = msg.chat.account.as_str();
        let mut found = Vec::new();
        let mut scan = 0usize;
        while let Some(tok) = postbox_media::avatar::next_slack_emoji_token(text, scan) {
            scan = tok.end;
            let Some(path) = self.vm.slack_emoji_path_for(team, tok.name) else {
                continue;
            };
            let Some(entry) = self
                .gpu_textures
                .peek(&slack_emoji_tex_key(team, tok.name, path))
            else {
                continue;
            };
            if let Some(frame) = entry.frame_at(self.gif_tick) {
                found.push((tok.start..tok.end, frame));
            }
        }
        found
    }

    /// One run of rich text that wraps as a single paragraph.
    ///
    /// Without links it is selectable text. With links it is interactive text: a press on a
    /// link opens it and never selects the row, and a press anywhere else reaches the row.
    fn render_rich_run(&self, id: SharedString, rich: &RichLine, style: BodyStyle) -> AnyElement {
        let highlights = rich_highlights(rich, &self.rich_colors(style));
        let text = SharedString::from(rich.text.clone());
        let wrapper = div()
            .id(id.clone())
            .test_support()
            .aria_label(text.clone())
            .min_w_0()
            .max_w_full();
        if rich.links.is_empty() {
            let sel_id = SharedString::from(format!("{id}-sel"));
            return wrapper
                .child(SelectableText::new(sel_id, text).highlights(highlights))
                .into_any_element();
        }
        let styled = StyledText::new(text).with_highlights(highlights);
        // The layout is shared with the element that paints it, so a press can be hit-tested.
        let layout = styled.layout().clone();
        let mut ranges = Vec::with_capacity(rich.links.len());
        let mut urls = Vec::with_capacity(rich.links.len());
        for (range, url) in &rich.links {
            ranges.push(range.clone());
            urls.push(url.clone());
        }
        let press_ranges = ranges.clone();
        let text_id = SharedString::from(format!("{id}-text"));
        let link_text =
            InteractiveText::new(text_id, styled).on_click(ranges, move |link_ix, window, cx| {
                // Only http, https and mailto open, so a message body can never steer the shell.
                if let Some(url) = urls.get(link_ix)
                    && is_safe_link_target(url)
                {
                    cx.open_url(url);
                }
                window.refresh();
            });
        wrapper
            .on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, _, cx| {
                if let Ok(ix) = layout.index_for_position(event.position)
                    && press_ranges.iter().any(|range| range.contains(&ix))
                {
                    cx.stop_propagation();
                }
            })
            .child(link_text)
            .into_any_element()
    }

    fn render_inline_media_card(
        &self,
        spec: InlineMediaCardSpec<'_>,
        p: &ShadcnPalette,
        shell: &Entity<Self>,
    ) -> AnyElement {
        if let Some(path) = self.vm.media_path_for(spec.chat, spec.media_id) {
            let key = inline_media_tex_key(&spec.chat.id, spec.media_id, path);
            if let Some(entry) = self.gpu_textures.peek(&key)
                && let Some(frame) = entry.frame_at(self.gif_tick)
            {
                let shell_click = shell.clone();
                let open_id = spec.media_id.to_owned();
                // A thread column is narrower than a preview can be, so the picture shrinks to
                // the room the row actually has instead of overhanging the panel edge.
                let mut max_w = crate::desktop::media_width_cap(spec.id_prefix, entry.width as f32);
                if spec.in_group && spec.id_prefix != "thread" {
                    max_w = max_w.min(MULTI_MEDIA_THUMB_MAX_W_PX);
                }
                let media_w = (entry.width as f32).min(max_w);
                let media_h = if entry.width > 0 {
                    (entry.height as f32 * media_w / entry.width as f32).round()
                } else {
                    entry.height as f32
                };
                return div()
                    .id(SharedString::from(spec.image_id))
                    .test_support()
                    .w(px(media_w))
                    .max_w_full()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .rounded(px(INLINE_IMAGE_RADIUS_PX))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        shell_click.update(cx, |this, cx| {
                            let now = this.now_ms();
                            this.vm.open_lightbox_for_message(&open_id, now);
                            this.sync_after_vm_change(window, cx);
                        });
                    })
                    .child(
                        img(frame)
                            .w(px(media_w))
                            .h(px(media_h))
                            .object_fit(ObjectFit::Contain)
                            .rounded(px(INLINE_IMAGE_RADIUS_PX)),
                    )
                    .into_any_element();
            }
        }

        // Attachment / loading / oversized / retry / gone card
        let label = self.vm.attachment_display_label_for_item(
            spec.chat,
            spec.media_id,
            spec.kind,
            spec.filename,
            spec.file_size,
        );
        let shell_dl = shell.clone();
        let click_chat = spec.chat.clone();
        let click_id = spec.media_id.to_owned();
        let click_kind = spec.kind;
        let click_filename = spec.filename.map(str::to_owned);
        let click_file_size = spec.file_size;

        if spec.kind == MediaKind::Document {
            let status = self.vm.media_status_for(spec.chat, spec.media_id);
            let state = if matches!(status, MediaItemStatus::Idle) {
                if spec.file_size.is_some_and(is_oversized) {
                    AttachmentState::Oversized
                } else {
                    AttachmentState::Downloading
                }
            } else {
                status.to_attachment_state()
            };
            let badge = document_type_badge(spec.filename);
            let display_name = spec
                .filename
                .filter(|s| !s.is_empty())
                .unwrap_or("Attachment")
                .to_owned();
            let size_text = spec.file_size.filter(|&sz| sz > 0).map(format_byte_size);
            let meta_text = match state {
                AttachmentState::Local => size_text.unwrap_or_else(|| "Document".to_owned()),
                AttachmentState::Downloading => match size_text {
                    Some(sz) => format!("{sz} · Downloading..."),
                    None => "Downloading...".to_owned(),
                },
                AttachmentState::Oversized => match size_text {
                    Some(sz) => format!("{sz} · Click to download"),
                    None => "Click to download".to_owned(),
                },
                AttachmentState::Retry => match size_text {
                    Some(sz) => format!("{sz} · Tap to retry"),
                    None => "Tap to retry".to_owned(),
                },
                AttachmentState::Unavailable => {
                    "Not available, ask the sender to send it again".to_owned()
                }
            };
            let action_pill: Option<(&'static str, u32)> = match state {
                AttachmentState::Local => Some(("Open", p.foreground)),
                AttachmentState::Oversized => Some(("Download", p.foreground)),
                AttachmentState::Retry => Some(("Retry", p.foreground)),
                AttachmentState::Downloading => Some(("Loading", p.muted_foreground)),
                AttachmentState::Unavailable => None,
            };
            let card_max_w = if spec.id_prefix == "thread" {
                crate::desktop::THREAD_MEDIA_MAX_WIDTH_PX
            } else {
                360.0
            };
            div()
                .id(SharedString::from(spec.attach_id))
                .test_support()
                .aria_label(SharedString::from(label))
                .px_2p5()
                .py_2()
                .rounded(px(ATTACHMENT_RADIUS_PX))
                .bg(rgb(p.card))
                .border_1()
                .border_color(rgb(p.border))
                .hover(|s| s.bg(rgb(p.accent)).border_color(rgb(p.ring)))
                .max_w(px(card_max_w))
                .min_w_0()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    shell_dl.update(cx, |this, cx| {
                        let now = this.now_ms();
                        this.vm.open_attachment_item(
                            &click_chat,
                            &click_id,
                            click_kind,
                            click_filename.as_deref(),
                            click_file_size,
                            now,
                            true,
                        );
                        this.sync_after_vm_change(window, cx);
                    });
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2p5()
                        .min_w_0()
                        .child(
                            div()
                                .w(px(36.0))
                                .h(px(32.0))
                                .flex_shrink_0()
                                .rounded(px(RADIUS_CHIP_PX))
                                .bg(rgb(p.secondary))
                                .border_1()
                                .border_color(rgb(p.border))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(p.foreground))
                                .child(badge),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_size(px(TYPE_LABEL_PX))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(p.foreground))
                                        .truncate()
                                        .child(display_name),
                                )
                                .child(
                                    div()
                                        .text_size(px(TYPE_TIME_PX))
                                        .text_color(rgb(p.muted_foreground))
                                        .truncate()
                                        .child(meta_text),
                                ),
                        )
                        .when_some(action_pill, |el, (pill_text, pill_fg)| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(RADIUS_CHIP_PX))
                                    .bg(rgb(p.secondary))
                                    .border_1()
                                    .border_color(rgb(p.border))
                                    .text_size(px(TYPE_TIME_PX))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(pill_fg))
                                    .child(pill_text),
                            )
                        }),
                )
                .into_any_element()
        } else {
            div()
                .id(SharedString::from(spec.attach_id))
                .test_support()
                .aria_label(SharedString::from(label.clone()))
                .px_2p5()
                .py_1p5()
                .rounded(px(ATTACHMENT_RADIUS_PX))
                .bg(rgb(p.secondary))
                .border_1()
                .border_color(rgb(p.border))
                .hover(|s| s.bg(rgb(p.accent)))
                .when(spec.id_prefix == "thread", |el| {
                    el.max_w(px(crate::desktop::THREAD_MEDIA_MAX_WIDTH_PX))
                        .min_w_0()
                })
                .text_size(px(TYPE_LABEL_PX))
                .text_color(rgb(p.foreground))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    shell_dl.update(cx, |this, cx| {
                        let now = this.now_ms();
                        this.vm.open_attachment_item(
                            &click_chat,
                            &click_id,
                            click_kind,
                            click_filename.as_deref(),
                            click_file_size,
                            now,
                            true,
                        );
                        this.sync_after_vm_change(window, cx);
                    });
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w_0()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(rgb(p.muted_foreground))
                                .child(sized_icon(IconName::Paperclip, 13.0)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(label),
                        ),
                )
                .into_any_element()
        }
    }

    pub(crate) fn render_inline_media_element(
        &self,
        msg: &Message,
        p: &ShadcnPalette,
        ix: usize,
        id_prefix: &str,
        shell: &Entity<Self>,
    ) -> Option<AnyElement> {
        let extras = if msg.deleted {
            &[][..]
        } else {
            self.vm.extra_media_for(&msg.chat, &msg.msg_id)
        };
        if extras.is_empty() {
            let kind = msg.media_kind?;
            if kind.is_voice_or_audio() {
                return Some(self.render_voice_note_pill(msg, p, ix, id_prefix, shell));
            }
            // Milestone 6: videos render their cached thumbnail + play badge + duration chip.
            if crate::m6::is_video_message(msg)
                && let Some(el) = self.render_video_bubble(msg, p, ix, id_prefix, shell)
            {
                return Some(el);
            }
            return Some(self.render_inline_media_card(
                InlineMediaCardSpec {
                    chat: &msg.chat,
                    media_id: &msg.msg_id,
                    kind,
                    filename: msg.filename.as_deref(),
                    file_size: msg.file_size,
                    id_prefix,
                    image_id: format!("{id_prefix}-media-{ix}"),
                    attach_id: format!("{id_prefix}-attach-{ix}"),
                    in_group: false,
                },
                p,
                shell,
            ));
        }

        let mut cards = Vec::with_capacity(extras.len() + 1);
        if let Some(kind) = msg.media_kind {
            if kind.is_voice_or_audio() {
                cards.push(self.render_voice_note_pill(msg, p, ix, id_prefix, shell));
            } else if crate::m6::is_video_message(msg)
                && let Some(el) = self.render_video_bubble(msg, p, ix, id_prefix, shell)
            {
                cards.push(el);
            } else {
                cards.push(self.render_inline_media_card(
                    InlineMediaCardSpec {
                        chat: &msg.chat,
                        media_id: &msg.msg_id,
                        kind,
                        filename: msg.filename.as_deref(),
                        file_size: msg.file_size,
                        id_prefix,
                        image_id: format!("{id_prefix}-media-{ix}"),
                        attach_id: format!("{id_prefix}-attach-{ix}"),
                        in_group: true,
                    },
                    p,
                    shell,
                ));
            }
        }
        for extra in extras {
            cards.push(self.render_inline_media_card(
                InlineMediaCardSpec {
                    chat: &msg.chat,
                    media_id: &extra.media_id,
                    kind: extra.media_kind,
                    filename: extra.filename.as_deref(),
                    file_size: extra.file_size,
                    id_prefix,
                    image_id: format!("{id_prefix}-media-{ix}-file-{}", extra.file_index),
                    attach_id: format!("{id_prefix}-attach-{ix}-file-{}", extra.file_index),
                    in_group: true,
                },
                p,
                shell,
            ));
        }
        Some(
            div()
                .id(SharedString::from(format!("{id_prefix}-media-group-{ix}")))
                .test_support()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_start()
                .gap_2()
                .max_w_full()
                .children(cards)
                .into_any_element(),
        )
    }

    pub(crate) fn render_reaction_chips(
        &self,
        msg: &Message,
        p: &ShadcnPalette,
        ix: usize,
        id_prefix: &str,
        shell: &Entity<Self>,
    ) -> Option<AnyElement> {
        if msg.deleted || msg.reactions.is_empty() {
            return None;
        }
        let pending = self.vm.is_reaction_pending(&msg.chat, &msg.msg_id);
        let slack_style = msg.chat.provider == Provider::Slack;
        // Slack chips sit under the body on the text column; a WhatsApp chip tucks into the
        // bubble corner. Either way no chip floats outside a card border.
        let mut row = div()
            .when(slack_style, |el| el.mt_1().pl(px(SLACK_AVATAR_GUTTER_PX)))
            .when(!slack_style, |el| el.mt(px(-8.0)).mx_2p5())
            .when(id_prefix == "thread", |el| {
                el.max_w_full().min_w_0().pl(px(SLACK_AVATAR_GUTTER_PX))
            })
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1();
        for (seg_ix, r) in msg.reactions.iter().enumerate() {
            let emoji = postbox_media::mrkdwn::reaction_display_emoji(&r.emoji);
            let count = (r.count > 1).then(|| r.count.to_string());
            let bg = if r.from_me { p.accent } else { p.card };
            let fg = if pending {
                p.muted_foreground
            } else {
                p.foreground
            };
            let tooltip = ReactionTooltipView {
                emoji: emoji.clone(),
                shortcode: None,
                entries: reaction_tooltip_entries(r),
                popover_bg: p.popover,
                border: p.border,
                fg: p.foreground,
                muted_fg: p.muted_foreground,
            };
            let raw_emoji = r.emoji.clone();
            let shell_chip = shell.clone();
            let msg_id = msg.msg_id.clone();
            row = row.child(
                div()
                    .id(SharedString::from(format!(
                        "{id_prefix}-react-{ix}-{seg_ix}"
                    )))
                    .test_support()
                    .h(px(26.0))
                    .px_1p5()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded(px(RADIUS_CHIP_PX))
                    .bg(rgb(bg))
                    .border_1()
                    .border_color(rgb(p.border))
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(fg))
                    .max_w_full()
                    .min_w_0()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        shell_chip.update(cx, |this, cx| {
                            this.vm.click_reaction_chip(&msg_id, seg_ix);
                            this.sync_after_vm_change(window, cx);
                        });
                    })
                    .tooltip_show_delay(REACTION_TOOLTIP_DELAY)
                    .tooltip(move |_, cx| {
                        // Resolved on hover, so the message list never loads the catalog.
                        let mut view = tooltip.clone();
                        view.shortcode = reaction_shortcode_label(&raw_emoji, &view.emoji);
                        cx.new(|_| view).into()
                    })
                    .child(
                        div()
                            .text_size(px(EMOJI_INLINE_PX))
                            .line_height(px(EMOJI_INLINE_PX + 2.0))
                            .child(emoji),
                    )
                    .when_some(count, |el, count| {
                        el.child(div().text_size(px(TYPE_LABEL_PX)).child(count))
                    }),
            );
        }
        let chat = msg.chat.clone();
        let msg_id = msg.msg_id.clone();
        let shell_add = shell.clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("{id_prefix}-react-add-{ix}")))
                .test_support()
                .h(px(26.0))
                .px_1p5()
                .flex()
                .items_center()
                .rounded(px(RADIUS_CHIP_PX))
                .bg(rgb(p.card))
                .border_1()
                .border_color(rgb(p.border))
                .text_size(px(TYPE_LABEL_PX))
                .text_color(rgb(p.foreground))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(p.accent)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    shell_add.update(cx, |this, cx| {
                        this.vm.open_reaction_picker_for_message(&chat, &msg_id);
                        this.sync_after_vm_change(window, cx);
                    });
                })
                .child(sized_icon(IconName::Plus, 13.0)),
        );
        Some(row.into_any_element())
    }

    pub(crate) fn render_unfurl_card(
        &self,
        card: &UnfurlCard,
        p: &ShadcnPalette,
        ix: usize,
        id_prefix: &str,
        shell: &Entity<Self>,
    ) -> AnyElement {
        if card.provider == UnfurlProvider::Image {
            if let Some(path) = card.thumb_path.as_ref() {
                let key = unfurl_tex_key(card.provider, &card.id, path);
                if let Some(entry) = self.gpu_textures.peek(&key)
                    && let Some(frame) = entry.frame_at(self.gif_tick)
                {
                    let open_url = card.canonical.clone();
                    let shell_click = shell.clone();
                    let thumb_id = format!("{id_prefix}-unfurl-thumb-{ix}");
                    let max_w = crate::desktop::media_width_cap(id_prefix, entry.width as f32);
                    let media_w = (entry.width as f32).min(max_w);
                    let media_h = if entry.width > 0 {
                        (entry.height as f32 * media_w / entry.width as f32).round()
                    } else {
                        entry.height as f32
                    };
                    return div()
                        .id(SharedString::from(format!("{id_prefix}-unfurl-{ix}")))
                        .test_support()
                        .mt_1()
                        .w(px(media_w))
                        .max_w_full()
                        .flex_shrink_0()
                        .cursor_pointer()
                        .rounded(px(INLINE_IMAGE_RADIUS_PX))
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            if is_page_fetch_allowed(&open_url) {
                                cx.open_url(&open_url);
                                shell_click.update(cx, |this, cx| {
                                    this.vm.set_status_notice(format!("Opened {open_url}"));
                                    this.sync_after_vm_change(window, cx);
                                });
                            }
                        })
                        .child(
                            div().id(SharedString::from(thumb_id)).test_support().child(
                                img(frame)
                                    .w(px(media_w))
                                    .h(px(media_h))
                                    .object_fit(ObjectFit::Contain)
                                    .rounded(px(INLINE_IMAGE_RADIUS_PX)),
                            ),
                        )
                        .into_any_element();
                }
            }
            let open_url = card.canonical.clone();
            let shell_click = shell.clone();
            return div()
                .id(SharedString::from(format!("{id_prefix}-unfurl-{ix}")))
                .test_support()
                .mt_1()
                .px_2p5()
                .py_1p5()
                .rounded(px(ATTACHMENT_RADIUS_PX))
                .bg(rgb(p.secondary))
                .border_1()
                .border_color(rgb(p.border))
                .text_size(px(TYPE_LABEL_PX))
                .text_color(rgb(p.muted_foreground))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    if is_page_fetch_allowed(&open_url) {
                        cx.open_url(&open_url);
                        shell_click.update(cx, |this, cx| {
                            this.vm.set_status_notice(format!("Opened {open_url}"));
                            this.sync_after_vm_change(window, cx);
                        });
                    }
                })
                .child(format!("{} · Loading image...", card.site))
                .into_any_element();
        }

        let open_url = card.canonical.clone();
        let shell_click = shell.clone();

        // A thread row is a narrow column, so its card is measured against the room the row has
        // rather than a fixed 320px that would overhang the panel edge.
        let available_w = if id_prefix == "thread" {
            crate::desktop::THREAD_MEDIA_MAX_WIDTH_PX as u32
        } else {
            postbox_media::unfurl::UNFURL_CARD_WIDTH_PX
        };
        let (card_w, card_h, thumb_w) = card.card_geometry(available_w);
        let is_video_unfurl = matches!(
            card.provider,
            UnfurlProvider::Youtube | UnfurlProvider::Instagram | UnfurlProvider::Facebook
        );
        let mut container = div()
            .id(SharedString::from(format!("{id_prefix}-unfurl-{ix}")))
            .test_support()
            .mt_1()
            .w(px(card_w as f32))
            .max_w_full()
            .min_w_0()
            .flex_shrink_0()
            .min_h(px(card_h as f32))
            .rounded(px(RADIUS_BUBBLE_PX))
            .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(p.border))
            .overflow_hidden()
            .flex()
            .flex_row()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                if is_page_fetch_allowed(&open_url) {
                    cx.open_url(&open_url);
                    shell_click.update(cx, |this, cx| {
                        this.vm.set_status_notice(format!("Opened {open_url}"));
                        this.sync_after_vm_change(window, cx);
                    });
                }
            });

        if thumb_w > 0 {
            let decoded_thumb = card.thumb_path.as_ref().and_then(|path| {
                let key = unfurl_tex_key(card.provider, &card.id, path);
                self.gpu_textures.peek(&key).and_then(|e| e.frame_at(0))
            });
            if let Some(frame) = decoded_thumb {
                let thumb_box = div()
                    .id(SharedString::from(format!("{id_prefix}-unfurl-thumb-{ix}")))
                    .test_support()
                    .relative()
                    .w(px(thumb_w as f32))
                    .h(px(card_h as f32))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .child(
                        img(frame)
                            .w(px(thumb_w as f32))
                            .h(px(card_h as f32))
                            .object_fit(ObjectFit::Cover),
                    )
                    .when(is_video_unfurl, |el| {
                        el.child(
                            div()
                                .absolute()
                                .inset_0()
                                .bg(hsla(0.0, 0.0, 0.0, 0.25))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .w(px(28.0))
                                        .h(px(28.0))
                                        .rounded(px(RADIUS_CHIP_PX))
                                        .bg(hsla(0.0, 0.0, 0.0, 0.65))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_color(rgb(0xFFFFFF))
                                        .child(sized_icon(IconName::Play, 18.0)),
                                ),
                        )
                    });
                container = container.child(thumb_box);
            } else {
                let accent = card.provider.placeholder_color_hex().unwrap_or(p.secondary);
                container = container.child(
                    div()
                        .w(px(thumb_w as f32))
                        .h(px(card_h as f32))
                        .flex_shrink_0()
                        .bg(rgb(accent))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(TYPE_LABEL_PX))
                        .text_color(rgb(p.foreground))
                        .child(if is_video_unfurl {
                            sized_icon(IconName::Play, 18.0).into_any_element()
                        } else {
                            card.site.clone().into_any_element()
                        }),
                );
            }
        }

        container = container.child(
            div()
                .flex_1()
                .min_w_0()
                .p_2()
                .flex()
                .flex_col()
                .justify_center()
                .gap_0p5()
                .child(
                    div()
                        .text_size(px(TYPE_TIME_PX))
                        .text_color(rgb(p.muted_foreground))
                        .truncate()
                        .child(card.site.clone()),
                )
                .child(
                    div()
                        .text_size(px(TYPE_LABEL_PX))
                        .text_color(rgb(p.foreground))
                        .truncate()
                        .child(card.display_title().to_owned()),
                )
                .when(!card.description.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(TYPE_TIME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .truncate()
                            .child(card.description.clone()),
                    )
                }),
        );

        container.into_any_element()
    }

    pub(crate) fn render_staged_attachments_strip(
        &self,
        p: &ShadcnPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let items = self.vm.staged_attachments().items();
        if items.is_empty() {
            return None;
        }
        let mut strip = div()
            .id("staged-attachments-strip")
            .test_support()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .py_1();

        for (idx, item) in items.iter().enumerate() {
            let key = format!("{STAGED_KEY_PREFIX}{}", item.path.display());
            let mut chip = div()
                .id(SharedString::from(format!("staged-chip-{idx}")))
                .test_support()
                .relative()
                .rounded(px(ATTACHMENT_RADIUS_PX))
                .bg(rgb(p.secondary))
                .border_1()
                .border_color(rgb(p.border))
                .flex()
                .flex_row()
                .items_center()
                .overflow_hidden();

            if item.is_image {
                chip = chip.w(px(56.0)).h(px(56.0)).p_0().justify_center();
                if let Some(entry) = self.gpu_textures.peek(&key)
                    && let Some(frame) = entry.frame_at(0)
                {
                    chip = chip.child(
                        img(frame)
                            .w(px(56.0))
                            .h(px(56.0))
                            .object_fit(ObjectFit::Cover)
                            .rounded(px(ATTACHMENT_RADIUS_PX)),
                    );
                }
            } else {
                let mime = postbox_core::mime::mime_type_for_filename(&item.filename);
                let (badge, tint) = if mime == "application/pdf" {
                    ("PDF".to_owned(), hsla(0.0, 0.7, 0.5, 0.16))
                } else if mime.starts_with("video/") {
                    ("VID".to_owned(), hsla(0.6, 0.7, 0.5, 0.16))
                } else if mime.starts_with("audio/") {
                    ("AUD".to_owned(), hsla(0.75, 0.7, 0.5, 0.16))
                } else {
                    let ext = Path::new(&item.filename)
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .filter(|ext| !ext.is_empty())
                        .unwrap_or("FILE");
                    (
                        ext.chars().take(5).collect::<String>().to_uppercase(),
                        rgb(p.muted).into(),
                    )
                };
                chip = chip
                    .h(px(36.0))
                    .max_w(px(260.0))
                    .min_w_0()
                    .px_2()
                    .gap_2()
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1()
                            .rounded(px(4.0))
                            .bg(tint)
                            .text_size(px(TYPE_TIME_PX))
                            .text_color(rgb(p.foreground))
                            .child(badge),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(TYPE_LABEL_PX))
                            .text_color(rgb(p.foreground))
                            .truncate()
                            .child(item.filename.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(TYPE_TIME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .child(format_byte_size(item.byte_size)),
                    );
            }

            let remove_icon_px = if item.is_image { 10.0 } else { 12.0 };
            chip = chip.child(
                div()
                    .id(SharedString::from(format!("staged-remove-{idx}")))
                    .test_support()
                    .flex_shrink_0()
                    .w(px(18.0))
                    .h(px(18.0))
                    .rounded(px(RADIUS_CHIP_PX))
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .hover(|style| style.bg(rgb(p.accent)).text_color(rgb(p.foreground)))
                    .when(item.is_image, |el| {
                        el.absolute()
                            .top(px(3.0))
                            .right(px(3.0))
                            .w(px(14.0))
                            .h(px(14.0))
                            .bg(rgb(p.destructive))
                            .text_size(px(10.0))
                            .text_color(rgb(p.primary_foreground))
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.vm.remove_staged_attachment(idx);
                        this.sync_after_vm_change(window, cx);
                    }))
                    .child(sized_icon(IconName::X, remove_icon_px)),
            );

            strip = strip.child(chip);
        }

        Some(strip.into_any_element())
    }

    /// The open `@mention` or `:shortcode:` popup, when it belongs to `target`'s text box.
    pub(crate) fn render_composer_popups(
        &self,
        p: &ShadcnPalette,
        target: ComposerTarget,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.vm.has_composer_popup_for(target) {
            return None;
        }
        let id_prefix = match target {
            ComposerTarget::Main => "",
            ComposerTarget::Thread => "thread-",
        };
        if let Some(mp) = self.vm.mention_popup() {
            let mut list = div()
                .id(SharedString::from(format!("{id_prefix}mention-popup")))
                .test_support()
                .w(px(300.0))
                .p_1()
                .rounded(px(RADIUS_MODAL_PX))
                .bg(rgb(p.popover))
                .border_1()
                .border_color(rgb(p.border))
                .flex()
                .flex_col()
                .gap_0p5();
            for (idx, m) in mp.matches.iter().enumerate() {
                let selected = idx == mp.selected;
                let fg = if m.in_chat() {
                    p.foreground
                } else {
                    p.muted_foreground
                };
                list = list.child(
                    div()
                        .id(SharedString::from(format!("{id_prefix}mention-row-{idx}")))
                        .test_support()
                        .px_2p5()
                        .py_1()
                        .rounded(px(RADIUS_ROW_PX))
                        .bg(rgb(if selected { p.accent } else { p.popover }))
                        .text_size(px(TYPE_LABEL_PX))
                        .text_color(rgb(fg))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(pop) = &mut this.vm.m3.mention_popup {
                                pop.selected = idx;
                            }
                            this.vm.accept_composer_popup();
                            this.sync_after_vm_change(window, cx);
                        }))
                        .child(m.display_label().to_owned()),
                );
            }
            return Some(list.into_any_element());
        }

        if let Some(sp) = self.vm.shortcode_popup() {
            let mut list = div()
                .id(SharedString::from(format!("{id_prefix}shortcode-popup")))
                .test_support()
                .w(px(300.0))
                .p_1()
                .rounded(px(RADIUS_MODAL_PX))
                .bg(rgb(p.popover))
                .border_1()
                .border_color(rgb(p.border))
                .flex()
                .flex_col()
                .gap_0p5();
            for (idx, m) in sp.matches.iter().enumerate() {
                let selected = idx == sp.selected;
                list = list.child(
                    div()
                        .id(SharedString::from(format!(
                            "{id_prefix}shortcode-row-{idx}"
                        )))
                        .test_support()
                        .px_2p5()
                        .py_1()
                        .rounded(px(RADIUS_ROW_PX))
                        .bg(rgb(if selected { p.accent } else { p.popover }))
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(TYPE_LABEL_PX))
                        .text_color(rgb(p.foreground))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(pop) = &mut this.vm.m3.shortcode_popup {
                                pop.selected = idx;
                            }
                            this.vm.accept_composer_popup();
                            this.sync_after_vm_change(window, cx);
                        }))
                        .child(div().text_size(px(EMOJI_INLINE_PX)).child(m.emoji))
                        .child(format!(":{}:", m.code)),
                );
            }
            return Some(list.into_any_element());
        }

        None
    }

    /// Decoded frame and size of the photo the lightbox shows, once its texture is resident.
    fn lightbox_frame(&self) -> Option<(Arc<RenderImage>, u32, u32)> {
        let item = self.vm.lightbox()?.current()?;
        let path = item.local_path.as_ref()?;
        let key = lightbox_tex_key(&item.msg_id, path);
        let entry = self.gpu_textures.peek(&key)?;
        Some((entry.frame_at(self.gif_tick)?, entry.width, entry.height))
    }

    /// How far the zoomed photo may move each way in the current window.
    fn lightbox_pan_limits(&self, window: &Window) -> (i32, i32) {
        let Some(lb) = self.vm.lightbox() else {
            return (0, 0);
        };
        let Some((_, img_w, img_h)) = self.lightbox_frame() else {
            return (0, 0);
        };
        let (vp_w, vp_h) = viewport_px(window);
        lb.pan_limits_for_viewport(img_w, img_h, vp_w, vp_h)
    }

    /// Pulls the pan back inside the limits, which shrink when the photo zooms out.
    pub(crate) fn clamp_lightbox_pan(&mut self, window: &Window) {
        let (max_x, max_y) = self.lightbox_pan_limits(window);
        self.vm.lightbox_pan_by(0, 0, max_x, max_y);
    }

    /// Runs one lightbox zoom action from a key, a button or the wheel.
    pub(crate) fn apply_lightbox_zoom(
        &mut self,
        action: PbAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = self.now_ms();
        self.vm.handle_action(action, now);
        self.clamp_lightbox_pan(window);
        cx.notify();
    }

    /// Opens the lightbox right-click menu at `position`, closing any chat or message menu.
    pub(crate) fn open_lightbox_menu(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if self.vm.lightbox().is_none() {
            return;
        }
        self.chat_menu = None;
        self.message_menu = None;
        self.lightbox_menu = Some(LightboxContextMenu { position });
        cx.notify();
    }

    pub(crate) fn close_lightbox_menu(&mut self, cx: &mut Context<Self>) {
        if self.lightbox_menu.take().is_some() {
            cx.notify();
        }
    }

    /// Copies the open photo to the clipboard and hides the confirmation chip a few seconds later.
    pub(crate) fn copy_lightbox_image_ui(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.vm.copy_lightbox_image();
        Self::clear_media_notices_later(cx);
        self.sync_after_vm_change(window, cx);
    }

    fn copy_lightbox_slack_link_ui(
        &mut self,
        chat: &ChatKey,
        base_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.vm.copy_slack_link(chat, base_id) {
            self.vm.set_lightbox_notice("Slack link copied");
            Self::clear_media_notices_later(cx);
        }
        self.sync_after_vm_change(window, cx);
    }

    /// Saves the open photo to Downloads and hides the confirmation chip a few seconds later.
    pub(crate) fn download_lightbox_image_ui(&mut self, cx: &mut Context<Self>) {
        let _ = self.vm.download_current_lightbox_image();
        Self::clear_media_notices_later(cx);
        cx.notify();
    }

    /// Opens the photo in the OS photo viewer and keeps the lightbox open behind it.
    pub(crate) fn open_lightbox_externally_ui(&mut self, cx: &mut Context<Self>) {
        let launch = self.external_launcher;
        self.vm
            .open_lightbox_photo_externally(|path| launch(path, ExternalMedia::Photo));
        Self::clear_media_notices_later(cx);
        cx.notify();
    }

    /// Hides the lightbox and video player notices a few seconds after an action shows one.
    pub(crate) fn clear_media_notices_later(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(LIGHTBOX_NOTICE_MS))
                .await;
            let _ = this.update(cx, |shell, cx| {
                let lightbox = shell.vm.clear_lightbox_notice();
                let video = shell.vm.clear_video_notice();
                if lightbox || video {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn run_lightbox_control(
        &mut self,
        control: LightboxControl,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.lightbox_menu = None;
        match control {
            LightboxControl::Prev => {
                self.end_lightbox_drag();
                self.vm.lightbox_prev();
                self.sync_after_vm_change(window, cx);
            }
            LightboxControl::Next => {
                self.end_lightbox_drag();
                self.vm.lightbox_next();
                self.sync_after_vm_change(window, cx);
            }
            LightboxControl::Close => {
                self.end_lightbox_drag();
                self.vm.close_lightbox();
                self.sync_after_vm_change(window, cx);
            }
            LightboxControl::ZoomOut => {
                self.apply_lightbox_zoom(PbAction::ZoomOutLightbox, window, cx);
            }
            LightboxControl::ResetZoom => {
                self.apply_lightbox_zoom(PbAction::ResetLightboxZoom, window, cx);
            }
            LightboxControl::ZoomIn => {
                self.apply_lightbox_zoom(PbAction::ZoomInLightbox, window, cx);
            }
            LightboxControl::CopyImage => self.copy_lightbox_image_ui(window, cx),
            LightboxControl::Download => self.download_lightbox_image_ui(cx),
            LightboxControl::OpenExternal => self.open_lightbox_externally_ui(cx),
        }
    }

    fn end_lightbox_drag(&mut self) {
        self.lightbox_drag_origin = None;
        self.lightbox_dragged = false;
        self.lightbox_wheel_px = 0.0;
    }

    /// A press on a zoomed photo starts a pan; a press at fit-to-window is only a click.
    fn start_lightbox_drag(&mut self, position: Point<Pixels>) {
        self.lightbox_dragged = false;
        let zoomed = self.vm.lightbox().is_some_and(LightboxState::is_zoomed);
        self.lightbox_drag_origin = zoomed.then_some(position);
    }

    fn on_lightbox_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(origin) = self.lightbox_drag_origin else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            // The button came up somewhere this overlay never heard about.
            self.lightbox_drag_origin = None;
            cx.notify();
            return;
        }
        let dx = f32::from(event.position.x - origin.x).round();
        let dy = f32::from(event.position.y - origin.y).round();
        if !self.lightbox_dragged && dx.abs().max(dy.abs()) < LIGHTBOX_DRAG_SLOP_PX {
            return;
        }
        self.lightbox_dragged = true;
        // Advance by whole pixels only, so a slow drag keeps its sub-pixel remainder.
        self.lightbox_drag_origin = Some(point(origin.x + px(dx), origin.y + px(dy)));
        let (max_x, max_y) = self.lightbox_pan_limits(window);
        self.vm.lightbox_pan_by(dx as i32, dy as i32, max_x, max_y);
        cx.notify();
    }

    /// Wheel up zooms in and wheel down zooms out, one 25% step per notch.
    fn on_lightbox_scroll(
        &mut self,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The chat behind the backdrop must not scroll.
        cx.stop_propagation();
        let dy = match event.delta {
            ScrollDelta::Lines(lines) => lines.y * LIGHTBOX_WHEEL_STEP_PX,
            ScrollDelta::Pixels(delta) => f32::from(delta.y),
        };
        self.lightbox_wheel_px += dy;
        if self.lightbox_wheel_px.abs() < LIGHTBOX_WHEEL_STEP_PX {
            return;
        }
        let action = if self.lightbox_wheel_px > 0.0 {
            PbAction::ZoomInLightbox
        } else {
            PbAction::ZoomOutLightbox
        };
        self.lightbox_wheel_px = 0.0;
        self.apply_lightbox_zoom(action, window, cx);
    }

    /// The photo at its zoomed size, centred in the stage and offset by the pan.
    fn render_lightbox_photo(
        &self,
        lb: &LightboxState,
        (frame, img_w, img_h): (Arc<RenderImage>, u32, u32),
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (vp_w, vp_h) = viewport_px(window);
        let (w, h) = lb.display_size_for_viewport(img_w, img_h, vp_w, vp_h);
        let (max_x, max_y) = lb.pan_limits_for_viewport(img_w, img_h, vp_w, vp_h);
        let (w, h) = (w as f32, h as f32);
        let pan_x = lb.pan_x.clamp(-max_x, max_x) as f32;
        let pan_y = lb.pan_y.clamp(-max_y, max_y) as f32;
        let photo = div()
            .id("lightbox-image")
            .test_support()
            .absolute()
            .left(relative(0.5))
            .top(relative(0.5))
            .ml(px(pan_x - w / 2.0))
            .mt(px(pan_y - h / 2.0))
            .w(px(w))
            .h(px(h))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, _| {
                    this.start_lightbox_drag(event.position);
                }),
            )
            // A click on the photo never closes the viewer; a double-click toggles 100%/200%.
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if std::mem::take(&mut this.lightbox_dragged) {
                    return;
                }
                if event.click_count() == 2 && this.vm.lightbox_toggle_zoom() {
                    this.clamp_lightbox_pan(window);
                    cx.notify();
                }
            }))
            .child(
                img(frame)
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .rounded(px(RADIUS_BUBBLE_PX)),
            );
        if !lb.is_zoomed() {
            photo.into_any_element()
        } else if self.lightbox_drag_origin.is_some() {
            photo.cursor_grabbing().into_any_element()
        } else {
            photo.cursor_grab().into_any_element()
        }
    }

    /// Bottom pill with the counter, zoom controls, Download and Open externally, as in Slack
    /// and WhatsApp.
    fn render_lightbox_controls(
        &self,
        lb: &LightboxState,
        p: &ShadcnPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let hover_bg = rgb(p.muted);
        let divider = || div().w(px(1.0)).h(px(20.0)).mx_1().bg(rgb(p.border));
        let zoom_out = lightbox_control(LightboxControl::ZoomOut, cx)
            .text_color(rgb(lightbox_control_fg(lb.is_zoomed(), p)))
            .hover(move |style| style.bg(hover_bg))
            .child(lightbox_icon(IconName::ZoomOut));
        let zoom_reset = lightbox_control(LightboxControl::ResetZoom, cx)
            .min_w(px(56.0))
            .px_2()
            .hover(move |style| style.bg(hover_bg))
            .child(lb.zoom_label());
        let zoom_in = lightbox_control(LightboxControl::ZoomIn, cx)
            .text_color(rgb(lightbox_control_fg(lb.can_zoom_in(), p)))
            .hover(move |style| style.bg(hover_bg))
            .child(lightbox_icon(IconName::ZoomIn));
        let copy = lightbox_control(LightboxControl::CopyImage, cx)
            .px_3()
            .gap_1p5()
            .hover(move |style| style.bg(hover_bg))
            .child(lightbox_icon(IconName::Copy))
            .child("Copy");
        let download = lightbox_control(LightboxControl::Download, cx)
            .px_3()
            .gap_1p5()
            .hover(move |style| style.bg(hover_bg))
            .child(lightbox_icon(IconName::Download))
            .child("Download");
        let open_external = lightbox_control(LightboxControl::OpenExternal, cx)
            .px_3()
            .gap_1p5()
            .hover(move |style| style.bg(hover_bg))
            .child(lightbox_icon(IconName::ExternalLink))
            .child("Open externally");
        let mut bar = div()
            .id("lightbox-controls")
            .test_support()
            .occlude()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .rounded(px(RADIUS_CHIP_PX))
            .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(p.border))
            .text_size(px(TYPE_LABEL_PX))
            .text_color(rgb(p.foreground))
            .child(
                div()
                    .id("lightbox-counter")
                    .test_support()
                    .px_2()
                    .child(lb.position_label()),
            )
            .child(divider())
            .child(zoom_out)
            .child(zoom_reset)
            .child(zoom_in)
            .child(divider())
            .child(copy)
            .child(download)
            .child(open_external);
        if let Some(notice) = lb.notice.clone() {
            bar = bar.child(
                div()
                    .id("lightbox-notice")
                    .test_support()
                    .px_2()
                    .text_color(rgb(p.muted_foreground))
                    .child(notice),
            );
        }
        bar.into_any_element()
    }

    fn render_lightbox_context_menu(
        &self,
        lb: &LightboxState,
        p: &ShadcnPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.lightbox_menu.as_ref()?;
        let cur = lb.current();
        let has_local = cur.and_then(|item| item.local_path.as_ref()).is_some();
        let slack_target = cur.and_then(|item| {
            let base_id = item
                .msg_id
                .split_once(":file:")
                .map(|(b, _)| b)
                .unwrap_or(&item.msg_id);
            self.vm
                .slack_link_for_message(&item.chat, base_id)
                .map(|_| (item.chat.clone(), base_id.to_owned()))
        });
        let height = lightbox_menu_estimated_height(slack_target.is_some());
        let position = clamp_lightbox_menu_position(menu.position, height, window.viewport_size());
        let action_fg = if has_local {
            p.foreground
        } else {
            p.muted_foreground
        };

        let mut rows = vec![
            lightbox_menu_item(
                p,
                LightboxMenuItem {
                    id: "lightbox-menu-copy",
                    label: "Copy image",
                    shortcut: Some("Ctrl+C"),
                    label_color: action_fg,
                    enabled: has_local,
                },
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.lightbox_menu = None;
                    this.copy_lightbox_image_ui(window, cx);
                }),
            ),
            lightbox_menu_item(
                p,
                LightboxMenuItem {
                    id: "lightbox-menu-download",
                    label: "Download",
                    shortcut: Some("S"),
                    label_color: action_fg,
                    enabled: has_local,
                },
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.lightbox_menu = None;
                    this.download_lightbox_image_ui(cx);
                }),
            ),
            lightbox_menu_item(
                p,
                LightboxMenuItem {
                    id: "lightbox-menu-open-external",
                    label: "Open externally",
                    shortcut: Some("O"),
                    label_color: action_fg,
                    enabled: has_local,
                },
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.lightbox_menu = None;
                    this.open_lightbox_externally_ui(cx);
                }),
            ),
        ];

        if let Some((chat, base_id)) = slack_target {
            rows.push(
                div()
                    .h(px(1.0))
                    .my_1()
                    .mx_1()
                    .bg(rgb(p.border))
                    .into_any_element(),
            );
            rows.push(lightbox_menu_item(
                p,
                LightboxMenuItem {
                    id: "lightbox-menu-copy-slack-link",
                    label: "Copy Slack link",
                    shortcut: None,
                    label_color: p.foreground,
                    enabled: true,
                },
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.lightbox_menu = None;
                    this.copy_lightbox_slack_link_ui(&chat, &base_id, window, cx);
                }),
            ));
        }

        let card = div()
            .id("lightbox-context-menu")
            .test_support()
            .occlude()
            .absolute()
            .left(position.x)
            .top(position.y)
            .w(px(LIGHTBOX_MENU_WIDTH_PX))
            .p(px(LIGHTBOX_MENU_PADDING_PX))
            .rounded(px(RADIUS_ROW_PX))
            .bg(rgb(p.popover))
            .border_1()
            .border_color(rgb(p.border))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap_0p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .children(rows);

        Some(
            div()
                .id("lightbox-context-menu-backdrop")
                .test_support()
                .occlude()
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.lightbox_dragged = true;
                        this.close_lightbox_menu(cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.open_lightbox_menu(event.position, cx);
                    }),
                )
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(card)
                .into_any_element(),
        )
    }

    pub(crate) fn render_lightbox_overlay(
        &self,
        p: &ShadcnPalette,
        focus: &FocusHandle,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let lb = self.vm.lightbox()?;
        let photo = match self.lightbox_frame() {
            Some(frame) => self.render_lightbox_photo(lb, frame, window, cx),
            None => lightbox_status_card(lb.fallback_status_label(), p),
        };
        let mut edge_button = |control, enabled, icon| {
            lightbox_control(control, cx)
                .w(px(40.0))
                .h(px(48.0))
                .bg(rgb(p.card))
                .text_color(rgb(lightbox_control_fg(enabled, p)))
                .child(lightbox_icon(icon))
        };
        let (has_prev, has_next) = (lb.has_prev(), lb.has_next());
        let prev = edge_button(LightboxControl::Prev, has_prev, IconName::ChevronLeft);
        let next = edge_button(LightboxControl::Next, has_next, IconName::ChevronRight);
        let close = edge_button(LightboxControl::Close, true, IconName::X).h(px(40.0));
        let controls = self.render_lightbox_controls(lb, p, cx);
        let context_menu = self.render_lightbox_context_menu(lb, p, window, cx);

        Some(
            div()
                .id("lightbox-overlay")
                .test_support()
                .occlude()
                .track_focus(focus)
                .key_context("PostboxLightbox")
                .absolute()
                .inset_0()
                .bg(hsla(0.0, 0.0, 0.0, 0.85))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        if this.lightbox_menu.take().is_some() {
                            this.lightbox_dragged = true;
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        this.lightbox_dragged = false;
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.open_lightbox_menu(event.position, cx);
                    }),
                )
                .on_mouse_move(cx.listener(Self::on_lightbox_mouse_move))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        if this.lightbox_drag_origin.take().is_some() {
                            cx.notify();
                        }
                    }),
                )
                .on_scroll(cx.listener(Self::on_lightbox_scroll))
                // Only the dark backdrop closes the viewer, and never as the end of a pan.
                .on_click(cx.listener(|this, _, window, cx| {
                    if std::mem::take(&mut this.lightbox_dragged) {
                        return;
                    }
                    let now = this.now_ms();
                    if this.vm.close_lightbox_on_click(now) {
                        this.end_lightbox_drag();
                        this.sync_after_vm_change(window, cx);
                    }
                }))
                .child(
                    div()
                        .id("lightbox-stage")
                        .test_support()
                        .absolute()
                        .inset_0()
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(photo),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(16.0))
                        .flex()
                        .items_center()
                        .child(prev),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right(px(16.0))
                        .flex()
                        .items_center()
                        .child(next),
                )
                .child(div().absolute().top(px(16.0)).right(px(16.0)).child(close))
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(px(20.0))
                        .flex()
                        .justify_center()
                        .child(controls),
                )
                .when_some(context_menu, |el, menu| el.child(menu))
                .into_any_element(),
        )
    }

    /// The wheel over the picker's search box, tabs or footer scrolls the emoji grid.
    fn on_emoji_picker_card_scroll(
        &mut self,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let delta_y = event.delta.pixel_delta(window.line_height()).y;
        let max_y = self.emoji_picker_scroll.max_offset().y;
        let offset = self.emoji_picker_scroll.offset();
        let next_y = (offset.y + delta_y).clamp(-max_y, px(0.0));
        if next_y != offset.y {
            self.emoji_picker_scroll.set_offset(point(offset.x, next_y));
            cx.notify();
        }
    }

    /// Desktop emoji picker: search, nine category tabs, a scrolling 8-column grid and a
    /// preview of the selected emoji.
    pub(crate) fn render_emoji_picker_overlay(
        &self,
        p: &ShadcnPalette,
        focus: &FocusHandle,
        input: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(picker) = self.vm.emoji_picker() else {
            self.emoji_picker_scrolled_to.set(None);
            self.emoji_picker_scroll.set_offset(Point::default());
            return None;
        };
        let catalog = EmojiCatalog::global();
        let theme = *p;
        let searching = !picker.query.trim_matches(' ').is_empty();

        let mut tabs = div()
            .flex()
            .items_center()
            .justify_between()
            .pb_1()
            .border_b_1()
            .border_color(rgb(p.border));
        for category in EmojiCategory::ALL {
            let active = !searching && picker.active_category == category;
            let tab_id = SharedString::from(format!("emoji-category-{}", category.id_slug()));
            tabs = tabs.child(
                div()
                    .id(tab_id)
                    .test_support()
                    .aria_label(category.label())
                    .w(px(36.0))
                    .h(px(32.0))
                    .rounded(px(RADIUS_ROW_PX))
                    .when(active, |el| el.bg(rgb(p.accent)))
                    .hover(|s| s.bg(rgb(p.accent)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(18.0))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.vm.set_emoji_picker_category(category);
                        this.sync_after_vm_change(window, cx);
                    }))
                    .child(category.icon_emoji()),
            );
        }

        let all = 0..picker.matches.len();
        let sections = if searching {
            vec![("Search results", all)]
        } else if picker.active_category == EmojiCategory::Recent {
            let split = picker.recent_len.min(all.end);
            vec![
                ("Recently used", 0..split),
                (EmojiCategory::Smileys.label(), split..all.end),
            ]
        } else {
            vec![(picker.active_category.label(), all)]
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut selected_row = 0;
        for (heading, range) in sections {
            if range.is_empty() {
                continue;
            }
            rows.push(
                div()
                    .flex_shrink_0()
                    .pt_1()
                    .pb_0p5()
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child(heading)
                    .into_any_element(),
            );
            for row_start in range.clone().step_by(EMOJI_GRID_COLUMNS) {
                let row_end = (row_start + EMOJI_GRID_COLUMNS).min(range.end);
                if (row_start..row_end).contains(&picker.selected) {
                    selected_row = rows.len();
                }
                let mut row_el = div().flex_shrink_0().flex().flex_row().gap_1();
                for match_idx in row_start..row_end {
                    let selected = match_idx == picker.selected;
                    let cat_idx = picker.matches[match_idx];
                    let emoji = catalog.get(cat_idx).map(|e| e.emoji).unwrap_or("?");
                    row_el = row_el.child(
                        div()
                            .id(SharedString::from(format!("emoji-cell-{match_idx}")))
                            .test_support()
                            .w(px(40.0))
                            .h(px(40.0))
                            .flex_shrink_0()
                            .rounded(px(RADIUS_ROW_PX))
                            .when(selected, |el| el.bg(rgb(p.accent)))
                            .hover(|s| s.bg(rgb(p.accent)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(EMOJI_PICKER_GLYPH_PX))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.vm.activate_emoji_picker_index(match_idx);
                                this.sync_after_vm_change(window, cx);
                            }))
                            .tooltip_show_delay(REACTION_TOOLTIP_DELAY)
                            .tooltip(move |_, cx| {
                                let view =
                                    EmojiShortcodeTooltipView::for_catalog_emoji(cat_idx, &theme);
                                cx.new(|_| view).into()
                            })
                            .child(emoji),
                    );
                }
                rows.push(row_el.into_any_element());
            }
        }
        if rows.is_empty() {
            rows.push(
                div()
                    .p_4()
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child("No matching emoji")
                    .into_any_element(),
            );
        }
        // Keep the selection in view after arrow keys, a tab switch or a new search, but never
        // undo the user's own wheel scrolling.
        let scroll_key = (
            picker.active_category,
            picker.query.len(),
            picker.matches.len(),
            picker.selected,
        );
        if self.emoji_picker_scrolled_to.replace(Some(scroll_key)) != Some(scroll_key) {
            let first_row = picker.selected < EMOJI_GRID_COLUMNS;
            let target = if first_row { 0 } else { selected_row };
            self.emoji_picker_scroll.scroll_to_item(target);
        }
        let grid = div()
            .id("emoji-picker-scroll")
            .test_support()
            .w_full()
            .h(px(300.0))
            .min_h_0()
            .pr_2()
            .overflow_y_scroll()
            .track_scroll(&self.emoji_picker_scroll)
            .flex()
            .flex_col()
            .gap_1()
            // The grid has already scrolled itself; the card must not scroll it again.
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .children(rows);
        let grid = div()
            .relative()
            .w_full()
            .h(px(300.0))
            .child(grid)
            .child(Scrollbar::vertical(&self.emoji_picker_scroll).mode(ScrollbarMode::Always));

        let preview = picker.selected_entry().map(|entry| {
            let code = catalog
                .preferred_shortcode(entry.index)
                .unwrap_or(&entry.normalized_code);
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(px(EMOJI_PICKER_GLYPH_PX))
                        .child(entry.emoji),
                )
                .child(div().text_color(rgb(p.foreground)).child(entry.name))
                .child(format!(":{code}:"))
        });

        Some(
            div()
                .id("emoji-picker-overlay")
                .test_support()
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_scroll(|_, _, cx| cx.stop_propagation())
                .track_focus(focus)
                .key_context("PostboxEmojiPicker")
                .absolute()
                .inset_0()
                .bg(hsla(0.0, 0.0, 0.0, 0.35))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.vm.close_emoji_picker();
                    this.sync_after_vm_change(window, cx);
                }))
                .child(
                    div()
                        .id("emoji-picker-card")
                        .test_support()
                        .w(px(388.0))
                        .p_3()
                        .rounded(px(RADIUS_MODAL_PX))
                        .bg(rgb(p.popover))
                        .border_1()
                        .border_color(rgb(p.border))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                        .on_scroll(cx.listener(Self::on_emoji_picker_card_scroll))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(div().flex_1().min_w_0().child(Input::new(input)))
                                .child(
                                    div()
                                        .id("emoji-picker-close-btn")
                                        .test_support()
                                        .aria_label("Close")
                                        .px_2()
                                        .py_1()
                                        .rounded(px(RADIUS_CHIP_PX))
                                        .text_color(rgb(p.foreground))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(p.accent)))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.vm.close_emoji_picker();
                                            this.sync_after_vm_change(window, cx);
                                        }))
                                        .child(sized_icon(IconName::X, 13.0)),
                                ),
                        )
                        .child(tabs)
                        .child(grid)
                        .child(
                            div()
                                .id("emoji-picker-footer")
                                .test_support()
                                .h(px(36.0))
                                .pt_2()
                                .border_t_1()
                                .border_color(rgb(p.border))
                                .text_size(px(TYPE_LABEL_PX))
                                .text_color(rgb(p.muted_foreground))
                                .when_some(preview, |el, row| el.child(row)),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The wheel anywhere on the picker card scrolls the GIF grid, one row per notch.
    fn on_giphy_picker_scroll(
        &mut self,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.giphy_wheel_px += match event.delta {
            ScrollDelta::Lines(lines) => lines.y * GIPHY_WHEEL_STEP_PX,
            ScrollDelta::Pixels(delta) => f32::from(delta.y),
        };
        if self.giphy_wheel_px.abs() < GIPHY_WHEEL_STEP_PX {
            return;
        }
        // Wheel down arrives as a negative delta.
        let delta_rows = if self.giphy_wheel_px < 0.0 { 1 } else { -1 };
        self.giphy_wheel_px = 0.0;
        if self.vm.scroll_giphy_picker(delta_rows) {
            self.refresh_visible_gpu_textures(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn render_giphy_picker_overlay(
        &self,
        p: &ShadcnPalette,
        focus: &FocusHandle,
        input: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let gp = self.vm.giphy_picker();
        if !gp.is_open() {
            return None;
        }

        let mut grid = div().flex().flex_col().gap_2();
        if gp.status != GiphyStatus::Ready || gp.items.is_empty() {
            grid = grid.child(
                div()
                    .p_6()
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child(gp.empty_state_text()),
            );
        } else {
            let (start, visible) = gp.visible_slice();
            for (row_idx, chunk) in visible.chunks(GIPHY_GRID_COLUMNS).enumerate() {
                let mut row_el = div().flex().flex_row().gap_2();
                for (col_idx, item) in chunk.iter().enumerate() {
                    let tile_idx = start + row_idx * GIPHY_GRID_COLUMNS + col_idx;
                    let selected = tile_idx == gp.selected;
                    let loading = gp.downloading_index == Some(tile_idx);
                    let highlighted = selected || loading;
                    let preview_el = if let Some(path) = self.vm.giphy_preview_path(tile_idx)
                        && let Some(entry) = self.gpu_textures.peek(&giphy_tex_key(tile_idx, path))
                        && let Some(frame) = entry.frame_at(self.gif_tick)
                    {
                        img(frame)
                            .w(px(124.0))
                            .h(px(96.0))
                            .object_fit(ObjectFit::Contain)
                            .rounded(px(RADIUS_BUBBLE_PX))
                            .into_any_element()
                    } else {
                        div()
                            .text_size(px(TYPE_TIME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .truncate()
                            .child(if item.title.is_empty() {
                                item.id.clone()
                            } else {
                                item.title.clone()
                            })
                            .into_any_element()
                    };

                    row_el = row_el.child(
                        div()
                            .id(SharedString::from(format!("giphy-tile-{tile_idx}")))
                            .test_support()
                            .relative()
                            .w(px(132.0))
                            .h(px(104.0))
                            .p_1()
                            .rounded(px(RADIUS_BUBBLE_PX))
                            .bg(rgb(p.secondary))
                            .border_1()
                            .border_color(rgb(if highlighted { p.ring } else { p.border }))
                            .hover(|s| s.border_color(rgb(p.ring)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.vm.request_giphy_tile_download(tile_idx);
                                this.sync_after_vm_change(window, cx);
                            }))
                            .child(preview_el)
                            .when(loading, |el| el.child(giphy_tile_loading_overlay(tile_idx))),
                    );
                }
                grid = grid.child(row_el);
            }
        }

        let footer_text = giphy_footer_text(gp);
        let footer_color = if gp.downloading_index.is_some() || gp.error_message.is_some() {
            p.foreground
        } else {
            p.muted_foreground
        };

        Some(
            div()
                .id("giphy-picker-overlay")
                .test_support()
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_scroll(|_, _, cx| cx.stop_propagation())
                .track_focus(focus)
                .key_context("PostboxGiphyPicker")
                .absolute()
                .inset_0()
                .bg(hsla(0.0, 0.0, 0.0, 0.4))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.vm.close_giphy_picker();
                    this.sync_after_vm_change(window, cx);
                }))
                .child(
                    div()
                        .id("giphy-picker-card")
                        .test_support()
                        .w(px(584.0))
                        .p_3()
                        .rounded(px(RADIUS_MODAL_PX))
                        .bg(rgb(p.popover))
                        .border_1()
                        .border_color(rgb(p.border))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                        .on_scroll(cx.listener(Self::on_giphy_picker_scroll))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_color(rgb(p.foreground))
                                .child("Giphy GIFs")
                                .child(
                                    div()
                                        .id("giphy-picker-close-btn")
                                        .test_support()
                                        .px_2()
                                        .py_1()
                                        .rounded(px(RADIUS_CHIP_PX))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(p.accent)))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.vm.close_giphy_picker();
                                            this.sync_after_vm_change(window, cx);
                                        }))
                                        .child(sized_icon(IconName::X, 13.0)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(div().flex_1().min_w_0().child(Input::new(input)))
                                .child(
                                    div()
                                        .id("giphy-search-btn")
                                        .test_support()
                                        .px_3()
                                        .py_1()
                                        .rounded(px(RADIUS_CHIP_PX))
                                        .bg(rgb(p.accent))
                                        .text_color(rgb(p.foreground))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            cx.stop_propagation();
                                            let q = this
                                                .giphy_search_input
                                                .read(cx)
                                                .value()
                                                .to_string();
                                            this.vm.set_giphy_query(q);
                                            this.refresh_giphy_key_availability();
                                            this.vm.submit_giphy_search();
                                            this.sync_after_vm_change(window, cx);
                                        }))
                                        .child("Search"),
                                ),
                        )
                        .child(grid)
                        .child(
                            div()
                                .id("giphy-picker-footer")
                                .test_support()
                                .aria_label(footer_text.clone())
                                .h(px(28.0))
                                .pt_2()
                                .border_t_1()
                                .border_color(rgb(p.border))
                                .text_size(px(TYPE_LABEL_PX))
                                .text_color(rgb(footer_color))
                                .truncate()
                                .child(footer_text),
                        ),
                )
                .into_any_element(),
        )
    }
}

/// Box a Giphy preview is decoded into; the tile draws it at the same size.
const GIPHY_TILE_IMAGE_DIMS: (u32, u32) = (124, 96);
/// One mouse-wheel notch, or this much trackpad travel, scrolls the GIF grid by one row.
const GIPHY_WHEEL_STEP_PX: f32 = 40.0;

/// Status line under the GIF grid. The app's own notice bar sits behind the dimmed backdrop, so
/// download progress and errors have to show here.
fn giphy_footer_text(gp: &GiphyPickerState) -> String {
    if gp.downloading_index.is_some() {
        return GIPHY_MSG_DOWNLOADING.to_owned();
    }
    if let Some(error) = &gp.error_message
        && error.as_str() != gp.empty_state_text()
    {
        return error.clone();
    }
    if gp.status != GiphyStatus::Ready || gp.items.is_empty() {
        return String::new();
    }
    let (start, visible) = gp.visible_slice();
    format!(
        "Showing {}-{} of {} · Click or Enter to attach · Scroll or arrows for more",
        start + 1,
        start + visible.len(),
        gp.items.len()
    )
}

/// Dark scrim over the clicked tile while its full GIF downloads.
fn giphy_tile_loading_overlay(tile_idx: usize) -> AnyElement {
    div()
        .id(SharedString::from(format!("giphy-tile-loading-{tile_idx}")))
        .test_support()
        .absolute()
        .inset_0()
        .rounded(px(RADIUS_BUBBLE_PX))
        .bg(hsla(0.0, 0.0, 0.0, 0.6))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(TYPE_LABEL_PX))
        .text_color(rgb(0xffffff))
        .child("Loading...")
        .into_any_element()
}

/// Lightbox decode box: at most `1792 x 1792 x 4 B` = 12.25 MiB, so the photo fits the 16 MiB
/// texture budget with room to spare and stays sharp well past fit-to-window. A bigger texture
/// would evict itself and re-decode forever.
const LIGHTBOX_DECODE_MAX_PX: u32 = 1792;
/// Animated GIFs share an 8 MiB frame budget, so bigger frames would cut the animation short.
const LIGHTBOX_GIF_DECODE_MAX: (u32, u32) = (1120, 740);
/// One mouse-wheel notch, or this much trackpad travel, is one 25% zoom step.
const LIGHTBOX_WHEEL_STEP_PX: f32 = 40.0;
/// Pointer travel before a press on a zoomed photo counts as a pan rather than a click.
const LIGHTBOX_DRAG_SLOP_PX: f32 = 3.0;
/// How long the save confirmation stays in the lightbox control bar.
const LIGHTBOX_NOTICE_MS: u64 = 3000;
const LIGHTBOX_BUTTON_PX: f32 = 36.0;
const LIGHTBOX_ICON_PX: f32 = 18.0;
const LIGHTBOX_MENU_WIDTH_PX: f32 = 220.0;
const LIGHTBOX_MENU_PADDING_PX: f32 = 6.0;
const LIGHTBOX_MENU_ITEM_HEIGHT_PX: f32 = 30.0;
const LIGHTBOX_MENU_DIVIDER_PX: f32 = 9.0;
const LIGHTBOX_MENU_GAP_PX: f32 = 2.0;
const LIGHTBOX_MENU_VIEWPORT_MARGIN_PX: f32 = 8.0;

/// An open right-click menu on the lightbox stage or photo.
#[derive(Debug, Clone)]
pub(crate) struct LightboxContextMenu {
    pub(crate) position: Point<Pixels>,
}

fn lightbox_menu_estimated_height(has_slack_link: bool) -> f32 {
    let items = 3 + usize::from(has_slack_link);
    let dividers = usize::from(has_slack_link);
    let children = items + dividers;
    2.0 * (LIGHTBOX_MENU_PADDING_PX + 1.0)
        + items as f32 * LIGHTBOX_MENU_ITEM_HEIGHT_PX
        + dividers as f32 * LIGHTBOX_MENU_DIVIDER_PX
        + (children - 1) as f32 * LIGHTBOX_MENU_GAP_PX
}

fn clamp_lightbox_menu_position(
    anchor: Point<Pixels>,
    menu_height: f32,
    viewport: Size<Pixels>,
) -> Point<Pixels> {
    let margin = LIGHTBOX_MENU_VIEWPORT_MARGIN_PX;
    let max_x = f32::from(viewport.width) - LIGHTBOX_MENU_WIDTH_PX - margin;
    let max_y = f32::from(viewport.height) - menu_height - margin;
    Point::new(
        px(f32::from(anchor.x).clamp(margin, max_x.max(margin))),
        px(f32::from(anchor.y).clamp(margin, max_y.max(margin))),
    )
}

struct LightboxMenuItem {
    id: &'static str,
    label: &'static str,
    shortcut: Option<&'static str>,
    label_color: u32,
    enabled: bool,
}

fn lightbox_menu_item(
    p: &ShadcnPalette,
    item: LightboxMenuItem,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let LightboxMenuItem {
        id,
        label,
        shortcut,
        label_color,
        enabled,
    } = item;
    div()
        .id(SharedString::from(id))
        .test_support()
        .aria_label(SharedString::from(label))
        .px_2p5()
        .h(px(LIGHTBOX_MENU_ITEM_HEIGHT_PX))
        .rounded(px(RADIUS_ROW_PX - 4.0))
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .when(enabled, |el| {
            el.cursor_pointer()
                .hover(|style| style.bg(rgb(p.accent)))
                .on_click(on_click)
        })
        .child(
            div()
                .text_size(px(TYPE_LABEL_PX + 1.0))
                .text_color(rgb(label_color))
                .child(SharedString::from(label)),
        )
        .when_some(shortcut, |el, hint| {
            el.child(
                div()
                    .font_family(crate::FONT_MONO)
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child(hint),
            )
        })
        .into_any_element()
}

/// A button in the lightbox chrome.
#[derive(Clone, Copy)]
enum LightboxControl {
    Prev,
    Next,
    Close,
    ZoomOut,
    ResetZoom,
    ZoomIn,
    CopyImage,
    Download,
    OpenExternal,
}

impl LightboxControl {
    fn id(self) -> &'static str {
        match self {
            Self::Prev => "lightbox-prev",
            Self::Next => "lightbox-next",
            Self::Close => "lightbox-close",
            Self::ZoomOut => "lightbox-zoom-out",
            Self::ResetZoom => "lightbox-zoom-reset",
            Self::ZoomIn => "lightbox-zoom-in",
            Self::CopyImage => "lightbox-copy",
            Self::Download => "lightbox-download",
            Self::OpenExternal => "lightbox-open-external",
        }
    }

    fn aria_label(self) -> &'static str {
        match self {
            Self::Prev => "Previous photo",
            Self::Next => "Next photo",
            Self::Close => "Close",
            Self::ZoomOut => "Zoom out",
            Self::ResetZoom => "Reset zoom",
            Self::ZoomIn => "Zoom in",
            Self::CopyImage => "Copy",
            Self::Download => "Download photo",
            Self::OpenExternal => "Open externally",
        }
    }
}

/// Clickable lightbox button. It hides the photo and backdrop under it from the mouse, so a
/// click never starts a pan or closes the viewer.
fn lightbox_control(
    control: LightboxControl,
    cx: &mut Context<PostboxShell>,
) -> ObservedElement<Stateful<Div>> {
    div()
        .id(control.id())
        .test_support()
        .aria_label(control.aria_label())
        .occlude()
        .h(px(LIGHTBOX_BUTTON_PX))
        .min_w(px(LIGHTBOX_BUTTON_PX))
        .flex_none()
        .rounded(px(RADIUS_CHIP_PX))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.run_lightbox_control(control, window, cx);
        }))
}

pub(crate) fn lightbox_control_fg(enabled: bool, p: &ShadcnPalette) -> u32 {
    if enabled {
        p.foreground
    } else {
        p.muted_foreground
    }
}

/// A Lucide icon drawn `size_px` square.
pub(crate) fn sized_icon(name: IconName, size_px: f32) -> gpui_kit::component::Icon {
    gpui_kit::component::Icon::new(name)
        .w(px(size_px))
        .h(px(size_px))
}

pub(crate) fn lightbox_icon(name: IconName) -> gpui_kit::component::Icon {
    gpui_kit::component::Icon::new(name)
        .w(px(LIGHTBOX_ICON_PX))
        .h(px(LIGHTBOX_ICON_PX))
}

/// "Loading...", "Could not load image" and friends, in place of the photo.
fn lightbox_status_card(label: &'static str, p: &ShadcnPalette) -> AnyElement {
    div()
        .px_4()
        .py_3()
        .rounded(px(RADIUS_BUBBLE_PX))
        .bg(rgb(p.card))
        .border_1()
        .border_color(rgb(p.border))
        .text_size(px(TYPE_LABEL_PX))
        .text_color(rgb(p.foreground))
        .child(label)
        .into_any_element()
}

fn viewport_px(window: &Window) -> (i32, i32) {
    let size = window.viewport_size();
    let width = f32::from(size.width) as i32;
    let height = f32::from(size.height) as i32;
    (width, height)
}

#[cfg(test)]
mod ram_diet_tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    fn tooltip(count: u32, from_me: bool, senders: &[&str]) -> Option<(Vec<String>, usize)> {
        reaction_tooltip_entries(&Reaction {
            emoji: "👍".into(),
            count,
            from_me,
            senders: names(senders),
        })
        .map(|entries| (entries.names, entries.extra_count))
    }

    #[test]
    fn reaction_tooltip_lists_reactors_and_counts_the_rest() {
        assert_eq!(
            tooltip(1, false, &["Paul Belaj"]),
            Some((names(&["Paul Belaj"]), 0))
        );
        assert_eq!(
            tooltip(2, false, &["Markus Dallapiazza", " ", "Paul Belaj"]),
            Some((names(&["Markus Dallapiazza", "Paul Belaj"]), 0))
        );
        // Chips cached before names were kept still know about you.
        assert_eq!(tooltip(1, true, &[]), Some((names(&["You"]), 0)));
        assert_eq!(
            tooltip(2, true, &["Paul Belaj"]),
            Some((names(&["You", "Paul Belaj"]), 0))
        );
        // Slack can count more people than it names.
        assert_eq!(tooltip(13, false, &["Ada"]), Some((names(&["Ada"]), 12)));
        assert_eq!(tooltip(3, false, &[]), None);
    }

    #[test]
    fn reaction_tooltip_caps_long_lists() {
        let senders: Vec<String> = (0..12).map(|n| format!("Person {n}")).collect();
        let refs: Vec<&str> = senders.iter().map(String::as_str).collect();
        let (shown, extra) = tooltip(15, false, &refs).unwrap();
        assert_eq!(shown, senders[..MAX_REACTION_TOOLTIP_NAMES]);
        assert_eq!(extra, 5);
    }

    #[test]
    fn reaction_shortcode_labels_are_typeable() {
        let label = reaction_shortcode_label;
        assert_eq!(label("👍", "👍").as_deref(), Some(":thumbsup:"));
        assert_eq!(label("😆", "😆").as_deref(), Some(":laughing:"));
        assert_eq!(label(":+1:", "👍").as_deref(), Some(":thumbsup:"));
        let custom = ":custom_fixture:";
        assert_eq!(label(custom, custom).as_deref(), Some(custom));
        assert_eq!(label("", ""), None);
        assert_eq!(label("::", "::"), None);
    }

    #[test]
    fn emoji_tooltips_never_repeat_themselves() {
        assert_eq!(emoji_name_line("fire", "fire"), None);
        assert_eq!(emoji_name_line("melting_face", "Melting face"), None);
        assert_eq!(
            emoji_name_line("laughing", "grinning squinting face"),
            Some("grinning squinting face")
        );

        let p = ShadcnPalette::for_choice(postbox_core::ThemeChoice::ZincDark);
        let index = EmojiCatalog::global().index_of("😆").unwrap();
        let view = EmojiShortcodeTooltipView::for_catalog_emoji(index, &p);
        assert_eq!(view.glyph, Some("😆"));
        assert_eq!(view.label, ":laughing:");
        assert_eq!(view.name, Some("grinning squinting face"));

        // A custom emoji chip shows its code once; a Unicode one keeps its glyph.
        let glyph = |emoji: &str, shortcode: Option<&str>| {
            let view = ReactionTooltipView {
                emoji: emoji.to_owned(),
                shortcode: shortcode.map(str::to_owned),
                entries: None,
                popover_bg: p.popover,
                border: p.border,
                fg: p.foreground,
                muted_fg: p.muted_foreground,
            };
            view.glyph()
        };
        assert_eq!(glyph(":shipit:", Some(":shipit:")), None);
        assert_eq!(glyph("😂", Some(":joy:")).as_deref(), Some("😂"));
        assert_eq!(glyph("?", None).as_deref(), Some("?"));
    }

    #[test]
    fn attachment_sizes_are_readable() {
        assert_eq!(format_byte_size(0), "0 B");
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(184 * 1024), "184 KB");
        assert_eq!(format_byte_size(2_516_582), "2.4 MB");
        assert_eq!(format_byte_size(64 * 1024 * 1024), "64.0 MB");
    }

    #[test]
    fn video_loops_play_at_real_speed_on_the_shared_tick() {
        let frame = |value: u8| postbox_media::decode::DecodedFrame {
            width: 1,
            height: 1,
            bgra: vec![value; 4],
            delay_ms: 240,
        };
        let entry = decoded_to_gpu_entry(DecodedImage {
            src_width: 1,
            src_height: 1,
            width: 1,
            height: 1,
            frames: vec![frame(1), frame(2)],
            is_animated_gif: true,
        })
        .unwrap();
        // 240 ms per frame is two 120 ms ticks.
        for (tick, expected) in [(0, 0), (1, 0), (2, 1), (3, 1), (4, 0)] {
            let shown = entry.loop_frame_at(tick).unwrap();
            assert!(Arc::ptr_eq(&shown, &entry.frames[expected]), "tick {tick}");
        }
    }

    #[test]
    fn transient_and_persistent_texture_keys_partition_by_prefix() {
        let chat = ChatKey::new(
            postbox_core::Provider::Whatsapp,
            "main",
            "alice@s.whatsapp.net",
        );
        let p = Path::new("/tmp/media.png");

        // Persistent: avatars, workspace icons, Slack custom emoji, staged thumbnails.
        for key in [
            avatar_tex_key(&chat, p),
            workspace_icon_tex_key("T1", p),
            slack_emoji_tex_key("T1", "shipit", p),
            format!("{STAGED_KEY_PREFIX}{}", p.display()),
        ] {
            assert!(is_persistent_texture_key(&key), "{key} must survive a trim");
            assert!(
                !is_transient_chat_texture_key(&key, &chat.id),
                "{key} must not be chat-evicted"
            );
        }

        // Transient: inline media for the chat being left, and unfurl cards.
        let inline = inline_media_tex_key(&chat.id, "msg1", p);
        assert!(is_transient_chat_texture_key(&inline, &chat.id));
        assert!(!is_persistent_texture_key(&inline));
        let unfurl = unfurl_tex_key(UnfurlProvider::Page, "abc", p);
        assert!(is_transient_chat_texture_key(&unfurl, &chat.id));

        // Inline media of a different chat must not be evicted by this chat's switch.
        assert!(!is_transient_chat_texture_key(&inline, "someone-else"));

        // Inline video loops leave with their chat too.
        let video_loop = video_loop_tex_key(&chat.id, "msg1", p);
        assert_ne!(video_loop, inline);
        assert!(is_transient_chat_texture_key(&video_loop, &chat.id));
        assert!(!is_transient_chat_texture_key(&video_loop, "someone-else"));
        assert!(!is_persistent_texture_key(&video_loop));

        // Lightbox and Giphy tiles are transient but not chat-scoped.
        assert!(!is_persistent_texture_key(&lightbox_tex_key("msg1", p)));
        assert!(!is_persistent_texture_key(&giphy_tex_key(3, p)));
    }

    #[test]
    fn lru_remove_where_returns_only_matching_values_and_keeps_budget_honest() {
        let mut lru: postbox_media::decode::BitmapLru<String, u32> =
            postbox_media::decode::BitmapLru::new(1024);
        lru.insert("keep-a".into(), 1, 100);
        lru.insert("drop-1".into(), 2, 100);
        lru.insert("keep-b".into(), 3, 100);
        lru.insert("drop-2".into(), 4, 100);
        assert_eq!(lru.total_bytes(), 400);

        let mut removed = lru.remove_where(|k| k.starts_with("drop-"));
        removed.sort_unstable();
        assert_eq!(removed, vec![2, 4]);
        assert_eq!(lru.total_bytes(), 200);
        assert_eq!(lru.len(), 2);
        assert!(lru.contains(&"keep-a".to_owned()));
        assert!(lru.contains(&"keep-b".to_owned()));

        // Removing what is not there is a no-op, and the LRU keeps evicting to budget after.
        assert!(lru.remove_where(|k| k == "nope").is_empty());
        lru.insert("big".into(), 5, 900);
        assert!(lru.total_bytes() <= lru.budget_bytes());
    }
}
