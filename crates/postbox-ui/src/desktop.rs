use crate::desktop_m3::{
    EmojiScrollKey, GpuTextureLru, LightboxContextMenu, avatar_tex_key, inline_media_tex_key,
    workspace_icon_tex_key,
};
use crate::desktop_m6::video_thumb_tex_key;
use crate::desktop_message_menu::{MessageContextMenu, format_message_menu_timestamp};
use crate::geometry::{
    CHAT_COLUMN_MAX_WIDTH_PX, SIDEBAR_WIDTH_PX, TYPE_BODY_PX, TYPE_CHAT_NAME_PX, TYPE_LABEL_PX,
    TYPE_PREVIEW_PX, TYPE_TIME_PX, VIEW_RAIL_WIDTH_PX,
};
use crate::m3::ComposerTarget;
use crate::m6::{VideoSizeStep, VideoThumbState, is_video_message};
use crate::palette::PaletteMode;
use crate::sync_bridge::{HubConnectionStatus, SyncBridge, SyncCommand, SyncEvent};
use crate::theme::{ShadcnPalette, archived_row_color, archived_text_color};
use crate::timeline::{
    OutboxBadge, ReadTickDisplay, TimelineItem, failed_send_label, format_time_hm,
    resolve_reply_quote, should_hide_media_placeholder_body, split_leading_reply_quote,
};
use crate::viewmodel::{FocusTarget, PostboxLaunchContext, PostboxViewModel, SidebarChatRow};
use crate::{BASE_FONT_PX, FONT_MONO, FONT_SANS, scaled_px};
use gpui_kit::assets::{AllAssets, IconName};
use gpui_kit::base::actions::Cancel;
use gpui_kit::base::{SelectableText, TestSupportExt as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::input::{InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::{IndexPath, Theme, ThemeMode, VirtualListScrollHandle, v_virtual_list};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action as GpuiAction, AnyElement, App, AppContext as _, AsyncWindowContext, ClickEvent,
    Context, Entity, ExternalPaths, FocusHandle, Focusable, Hsla, InteractiveElement as _,
    IntoElement, KeyBinding, KeyBindingContextPredicate, KeyDownEvent, Keystroke, Modifiers,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, ObjectFit, ParentElement as _, Pixels,
    Point, Render, ScrollStrategy, SharedString, Size, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, Subscription, Task, TitlebarOptions, WeakEntity, Window,
    WindowOptions, div, hsla, img, px, rgb, size,
};
use postbox_core::threads::replies_line;
use postbox_core::{ChatKey, FontScale, Provider, StagedReplyDraft, ThemeChoice};
use postbox_keymap::{Action as PbAction, Keymap, f1_shortcut_groups};
use postbox_media::markdown_paste::convert_markdown_for_provider;
use postbox_media::paste::PasteStageResult;
use postbox_media::unfurl::omit_unfurled_url_from_body;
use postbox_platform::{ClipboardBackend, MemoryPressure, NativePlatform};
use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

pub const RADIUS_BUBBLE_PX: f32 = 18.0;
pub const RADIUS_GROUPED_INNER_PX: f32 = 6.0;
pub const RADIUS_MODAL_PX: f32 = 18.0;
pub const RADIUS_ROW_PX: f32 = 12.0;
pub const RADIUS_CHIP_PX: f32 = 9999.0;
/// Nested reply quotes and the composer reply preview keep the row radius, never a pill.
pub const REPLY_PREVIEW_RADIUS_PX: f32 = RADIUS_ROW_PX;
/// Widest a staged reply card grows inside the chat column.
const STAGED_REPLY_MAX_WIDTH_PX: f32 = 560.0;
/// Glyph size of the compact icon buttons on the hover bar and the reply preview.
const SMALL_ICON_PX: f32 = 14.0;

fn small_icon(name: gpui_kit::assets::IconName) -> gpui_kit::component::Icon {
    gpui_kit::component::Icon::new(name)
        .w(px(SMALL_ICON_PX))
        .h(px(SMALL_ICON_PX))
}

fn staged_drafts_label(count: usize) -> String {
    if count == 1 {
        "1 draft".to_owned()
    } else {
        format!("{count} drafts")
    }
}

/// One header height for the sidebar, the chat column and the thread panel.
pub const HEADER_HEIGHT_PX: f32 = 48.0;
/// Circular rail button that carries one account.
pub const RAIL_ITEM_PX: f32 = 34.0;
/// Left active indicator on the rail item, in the gutter the rail padding leaves free.
pub const RAIL_INDICATOR_WIDTH_PX: f32 = 3.0;
/// Circular sidebar avatar, plus the corner provider badge that overlaps it.
pub const SIDEBAR_AVATAR_PX: f32 = 30.0;
pub const SIDEBAR_PROVIDER_BADGE_PX: f32 = 12.0;
/// Circular header icon button (jump to latest, search, thread, close).
pub const HEADER_ICON_BUTTON_PX: f32 = 28.0;
/// Uniform horizontal padding for the timeline, matching the 48px chat header.
pub const TIMELINE_PADDING_PX: f32 = 20.0;
/// `MessageScroller` already wraps every row in a 12px inset, so a row asks for the rest.
pub const MESSAGE_SCROLLER_ROW_INSET_PX: f32 = 12.0;
/// What a timeline row adds on each side to land on the header's 20px gridline.
pub const TIMELINE_ROW_INSET_PX: f32 = TIMELINE_PADDING_PX - MESSAGE_SCROLLER_ROW_INSET_PX;
/// How far the widest hover bar (react, reply, delete) and its gap reach past a message row.
pub const HOVER_BAR_OVERHANG_PX: f32 = 96.0;
/// Narrowest message pane with room for the Slack hover bar beside the centred column.
pub const SLACK_BAR_OUTSIDE_MIN_PANE_PX: f32 =
    CHAT_COLUMN_MAX_WIDTH_PX + 2.0 * (MESSAGE_SCROLLER_ROW_INSET_PX + HOVER_BAR_OVERHANG_PX);
/// Circular sender avatar in a flat Slack message row.
pub const SLACK_AVATAR_PX: f32 = 28.0;
/// Gap between that avatar and the message column.
pub const SLACK_AVATAR_GAP_PX: f32 = 10.0;
/// Header line height, so the sender name, `APP` badge and timestamp share one baseline band.
pub const SLACK_HEADER_LINE_PX: f32 = 28.0;
/// Left inset of a Slack message row: padding plus the avatar and its gap.
pub const SLACK_TEXT_INSET_PX: f32 = TIMELINE_PADDING_PX + SLACK_AVATAR_PX + SLACK_AVATAR_GAP_PX;
/// Gap under a sender avatar that a grouped message leaves blank.
pub const SLACK_AVATAR_GUTTER_PX: f32 = SLACK_AVATAR_PX + SLACK_AVATAR_GAP_PX;
/// Width of the right-hand thread panel at its default size.
pub const THREAD_PANEL_WIDTH_PX: f32 = 420.0;
/// Width a thread row leaves for an image, a video, an unfurl card or an attachment label.
///
/// The row sits 20px in from each panel edge and the 28px avatar plus its 10px gap take another
/// 38px, so anything wider than this would overhang the panel's right edge.
pub const THREAD_MEDIA_MAX_WIDTH_PX: f32 =
    THREAD_PANEL_WIDTH_PX - TIMELINE_PADDING_PX * 2.0 - SLACK_AVATAR_GUTTER_PX - 1.0;
/// Corner radius of the floating composer card, matching the approved wireframe pill.
pub const COMPOSER_CARD_RADIUS_PX: f32 = 24.0;
/// Crisp card corners for attachments and inline reply quote cards, never bubble pills.
pub const ATTACHMENT_RADIUS_PX: f32 = 8.0;
/// Corner radius of the floating composer once it grows past a single-line pill.
pub const COMPOSER_EXPANDED_RADIUS_PX: f32 = 14.0;
/// Square thumbnail of the quoted photo or video on a reply quote card.
pub const QUOTE_THUMB_PX: f32 = 40.0;
/// Corner radius of that thumbnail.
const QUOTE_THUMB_RADIUS_PX: f32 = 4.0;
/// Photo corners for inline image previews, slightly softer than attachment cards.
pub const INLINE_IMAGE_RADIUS_PX: f32 = 10.0;

/// Picks the composer card corner radius: a tall card collapses to clean rounded-rectangle
/// corners whenever staged attachments, a reply preview or multi-line text expand it.
pub fn composer_card_radius_px(has_attachments: bool, has_reply: bool, composer_text: &str) -> f32 {
    if has_attachments || has_reply || composer_text.contains('\n') {
        COMPOSER_EXPANDED_RADIUS_PX
    } else {
        COMPOSER_CARD_RADIUS_PX
    }
}

/// Timeline rows from the first visible one whose media decodes while reading history. Enough
/// short text rows to fill a maximized window; the image caps bound the decodes.
const SCROLLED_TO_ROWS: usize = 40;

/// What the shell draws around a composer. The text box repaints itself, so typing only needs
/// a shell repaint when one of these is affected.
struct ComposerChrome {
    empty: bool,
    radius: f32,
    popup_open: bool,
    dictating: bool,
}

impl ComposerChrome {
    /// An open popup or live dictation can change on any key, so either one always repaints.
    fn needs_repaint(&self, after: &Self) -> bool {
        self.empty != after.empty
            || self.radius != after.radius
            || self.popup_open
            || after.popup_open
            || self.dictating
            || after.dictating
    }
}

/// Gap between the floating composer card and the bottom edge of the chat column.
pub const COMPOSER_FLOAT_GAP_PX: f32 = 14.0;
/// Diameter of the circular composer action buttons (`+`, dictate, voice, send).
pub const COMPOSER_ACTION_BUTTON_PX: f32 = 34.0;
/// Width of the Beeper-style `+` composer menu.
pub const COMPOSER_MENU_WIDTH_PX: f32 = 244.0;
/// Extra bottom clearance on the newest timeline row, so the newest message scrolls
/// fully clear of the floating composer instead of sliding underneath it.
pub const TIMELINE_FLOAT_CLEARANCE_PX: f32 = 96.0;
/// The taller clearance the newest row asks for while the composer card carries a reply
/// preview or a staged attachment strip above its textarea.
pub const TIMELINE_FLOAT_CLEARANCE_TALL_PX: f32 = 156.0;

/// Bottom clearance the newest timeline row carries for the current composer height.
pub fn timeline_float_clearance_px(composer_is_tall: bool) -> f32 {
    if composer_is_tall {
        TIMELINE_FLOAT_CLEARANCE_TALL_PX
    } else {
        TIMELINE_FLOAT_CLEARANCE_PX
    }
}

/// Two-letter provider tag for a rail tab, matching the wireframe rail glyphs.
pub fn rail_provider_badge(provider: Provider) -> &'static str {
    match provider {
        Provider::Whatsapp => "WA",
        Provider::Slack => "SL",
        Provider::Telegram => "TG",
        Provider::Signal => "SG",
        Provider::Sms => "SM",
    }
}

/// One-glyph provider badge on the sidebar avatar corner.
pub fn sidebar_provider_glyph(provider: Provider) -> &'static str {
    match provider {
        Provider::Whatsapp => "W",
        Provider::Slack => "S",
        Provider::Telegram => "TG",
        Provider::Signal => "SG",
        Provider::Sms => "SM",
    }
}

/// Brand colour behind the sidebar provider badge, so the glyph reads at 12px.
pub fn sidebar_provider_color(provider: Provider) -> u32 {
    match provider {
        Provider::Whatsapp => 0x16A34A,
        Provider::Slack => 0x4A154B,
        Provider::Telegram => 0x2AABEE,
        Provider::Signal => 0x3A76F0,
        Provider::Sms => 0x0F766E,
    }
}

/// Provider name for the header workspace tag (`Slack \u{00B7} Acme`).
pub fn provider_display_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Whatsapp => "WhatsApp",
        Provider::Slack => "Slack",
        Provider::Telegram => "Telegram",
        Provider::Signal => "Signal",
        Provider::Sms => "SMS",
    }
}

/// Slack group chats are channels: `#name` title and a hash avatar, not an initial.
pub fn is_slack_channel(chat: &postbox_core::Chat) -> bool {
    chat.key.provider == Provider::Slack && chat.is_group
}

/// Header title for the open chat, with the `#` channel prefix the wireframe shows.
pub fn header_chat_title(chat: &postbox_core::Chat) -> String {
    if is_slack_channel(chat) {
        if chat.title.trim_start().starts_with('#') {
            chat.title.clone()
        } else {
            format!("#{}", chat.title)
        }
    } else {
        chat.title.clone()
    }
}

/// Pill tag naming the provider, the account workspace, and non-Slack group chats.
pub fn header_workspace_tag(
    provider: Provider,
    account_label: Option<&str>,
    is_group: bool,
) -> String {
    let mut tag = provider_display_name(provider).to_owned();
    if let Some(label) = account_label
        .map(str::trim)
        .filter(|label| !label.is_empty())
    {
        tag.push_str(" \u{00B7} ");
        tag.push_str(label);
    }
    if is_group && provider != Provider::Slack {
        tag.push_str(" \u{00B7} Group");
    }
    tag
}

/// Sub-label per rail tab: `None` when the provider appears once, else a distinct short tag.
/// Duplicate `WA` circles are told apart by the account label's first character.
pub fn rail_sublabels(accounts: &[postbox_core::Account]) -> Vec<Option<String>> {
    let mut labels = Vec::with_capacity(accounts.len());
    for (idx, account) in accounts.iter().enumerate() {
        let same_provider = accounts
            .iter()
            .filter(|other| other.provider == account.provider)
            .count();
        if same_provider < 2 {
            labels.push(None);
            continue;
        }
        let from_label = account
            .label
            .chars()
            .find(|c| c.is_alphanumeric())
            .map(|c| c.to_uppercase().to_string());
        labels.push(Some(from_label.unwrap_or_else(|| (idx + 1).to_string())));
    }
    labels
}

/// Sidebar chat context menu geometry, shared by the click clamp and the popover itself.
const CHAT_MENU_WIDTH_PX: f32 = 224.0;
const CHAT_MENU_ITEM_HEIGHT_PX: f32 = 30.0;
const CHAT_MENU_PADDING_PX: f32 = 4.0;
const CHAT_MENU_VIEWPORT_MARGIN_PX: f32 = 8.0;

/// An open right-click menu: which chat it acts on and where the pointer opened it.
#[derive(Debug, Clone)]
pub(crate) struct ChatContextMenu {
    pub(crate) key: postbox_core::ChatKey,
    /// Window-local pointer position, clamped at render time so the popover stays on screen.
    pub(crate) position: Point<Pixels>,
}

/// Keeps the chat menu fully inside the window, flipping nothing but sliding it in.
fn clamp_chat_menu_position(
    position: Point<Pixels>,
    item_count: usize,
    viewport: Size<Pixels>,
) -> Point<Pixels> {
    let menu_h = item_count as f32 * CHAT_MENU_ITEM_HEIGHT_PX + CHAT_MENU_PADDING_PX * 2.0;
    let max_x = f32::from(viewport.width) - CHAT_MENU_WIDTH_PX - CHAT_MENU_VIEWPORT_MARGIN_PX;
    let max_y = f32::from(viewport.height) - menu_h - CHAT_MENU_VIEWPORT_MARGIN_PX;
    Point::new(
        px(f32::from(position.x).clamp(
            CHAT_MENU_VIEWPORT_MARGIN_PX,
            max_x.max(CHAT_MENU_VIEWPORT_MARGIN_PX),
        )),
        px(f32::from(position.y).clamp(
            CHAT_MENU_VIEWPORT_MARGIN_PX,
            max_y.max(CHAT_MENU_VIEWPORT_MARGIN_PX),
        )),
    )
}

pub(crate) fn is_slack_display_style(id_prefix: &str, chat_replies_fold: bool) -> bool {
    id_prefix == "msg" && chat_replies_fold
}

/// True when a row draws the flat Slack shape: no bubble card, a 28px avatar on the text column.
///
/// The main timeline follows the chat's folded-thread toggle, while a Slack thread panel is always
/// flat so a thread never falls back to WhatsApp bubble styling.
pub(crate) fn uses_flat_slack_rows(
    id_prefix: &str,
    chat_replies_fold: bool,
    provider: Provider,
) -> bool {
    is_slack_display_style(id_prefix, chat_replies_fold)
        || (id_prefix == "thread" && provider == Provider::Slack)
}

/// The widest an image, a video, an unfurl card or an attachment label may draw in a row.
///
/// A thread row lives in a `420px` column inside a 28px avatar and its 10px gap, so anything wider
/// than [`THREAD_MEDIA_MAX_WIDTH_PX`] would hang off the panel's right edge.
pub(crate) fn media_width_cap(id_prefix: &str, natural_px: f32) -> f32 {
    if id_prefix == "thread" {
        natural_px.min(THREAD_MEDIA_MAX_WIDTH_PX)
    } else {
        natural_px
    }
}

/// True when a message came from a Slack app or bot, which a small `APP` badge marks.
///
/// A bot id (`B…`/`U…` with a `.bot` suffix) or a person-shaped name ending in `bot` is the only
/// signal the Hub carries. The badge is decorative, so a false positive costs nothing.
pub(crate) fn is_app_sender(message: &postbox_core::Message) -> bool {
    let id = message.sender_id.trim();
    if id.ends_with(".bot") || id.starts_with('B') {
        return true;
    }
    let name = message.sender_name.trim().to_ascii_lowercase();
    name.ends_with("bot") || name.ends_with("bot)") || name.contains(" bot ")
}

pub(crate) fn show_sender_profile_gutter(
    id_prefix: &str,
    slack_style: bool,
    provider: Provider,
) -> bool {
    slack_style || (id_prefix == "thread" && provider == Provider::Slack)
}

pub(crate) fn message_group_spacing(
    grouped_with_prev: bool,
    grouped_with_next: bool,
) -> (f32, f32) {
    let top_pt = if grouped_with_prev { 1.0 } else { 10.0 };
    let bottom_pb = if grouped_with_next { 1.0 } else { 2.0 };
    (top_pt, bottom_pb)
}

pub(crate) fn should_show_message_meta(
    grouped_with_next: bool,
    selected: bool,
    marked: bool,
    has_outbox_status: bool,
) -> bool {
    !grouped_with_next || selected || marked || has_outbox_status
}

gpui_kit::actions!(
    postbox,
    [
        OpenPalette,
        ShowShortcutsHelp,
        SearchChats,
        ClearSearchOrBack,
        ToggleUnread,
        ToggleArchived,
        ArchiveSelected,
        KeepArchivedSelected,
        UndoArchive,
        UndoArchiveFromComposer,
        SelectAllChats,
        Refresh,
        RestartLiveSync,
        Quit,
        NextChat,
        PrevChat,
        FirstChat,
        LastChat,
        PageUpChats,
        PageDownChats,
        OpenChatSlot1,
        OpenChatSlot2,
        OpenChatSlot3,
        OpenChatSlot4,
        OpenChatSlot5,
        OpenChatSlot6,
        OpenChatSlot7,
        OpenChatSlot8,
        OpenChatSlot9,
        SwitchCombinedInbox,
        SwitchAccountView2,
        SwitchAccountView3,
        SwitchAccountView4,
        SwitchAccountView5,
        SwitchAccountView6,
        SwitchAccountView7,
        SwitchAccountView8,
        SwitchAccountView9,
        NextMessage,
        PrevMessage,
        PageUpMessages,
        PageDownMessages,
        JumpLatest,
        ReactToMessage,
        ReplyToMessage,
        OpenThread,
        ResendFailedMessage,
        OpenImageLightbox,
        PasteImage,
        PasteRaw,
        CloseLightbox,
        PrevLightboxImage,
        NextLightboxImage,
        ZoomInLightbox,
        ZoomOutLightbox,
        ResetLightboxZoom,
        DownloadLightboxImage,
        EmojiMoveUp,
        EmojiMoveDown,
        EmojiMoveLeft,
        EmojiMoveRight,
        EmojiActivate,
        CloseEmojiPicker,
        ShortcodePrev,
        ShortcodeNext,
        ShortcodeAccept,
        CloseShortcodePopup,
        CloseThreadPanel,
        CycleThreadFocus,
        ToggleThreadBroadcast,
        OpenLinksAndMedia,
        FocusComposer,
        FontSmaller,
        FontLarger,
        FontReset,
        PlayPauseVoice,
        ToggleTranscript,
        ToggleVoiceRecord,
        FinishVoiceRecord,
        CancelVoiceRecord,
        ToggleDictation,
        FinishDictation,
        CancelDictation,
        CopyMessageText,
        SmartCopy,
        PaletteNext,
        PalettePrev,
        PaletteActivate,
        ClosePalette,
        MoveViewUp,
        MoveViewDown,
        ToggleVideoFullscreen,
        CloseVideoPlayer,
        ToggleVideoPlayPause,
        ToggleVideoMute,
    ]
);

fn gpui_action_for(action: PbAction) -> Option<Box<dyn GpuiAction>> {
    match action {
        PbAction::OpenPalette => Some(Box::new(OpenPalette)),
        PbAction::ShowShortcutsHelp => Some(Box::new(ShowShortcutsHelp)),
        PbAction::SearchChats => Some(Box::new(SearchChats)),
        PbAction::ClearSearchOrBack => Some(Box::new(ClearSearchOrBack)),
        PbAction::ToggleUnread => Some(Box::new(ToggleUnread)),
        PbAction::ToggleArchived => Some(Box::new(ToggleArchived)),
        PbAction::ArchiveSelected => Some(Box::new(ArchiveSelected)),
        PbAction::KeepArchivedSelected => Some(Box::new(KeepArchivedSelected)),
        PbAction::UndoArchive => Some(Box::new(UndoArchive)),
        PbAction::SelectAllChats => Some(Box::new(SelectAllChats)),
        PbAction::Refresh => Some(Box::new(Refresh)),
        PbAction::RestartLiveSync => Some(Box::new(RestartLiveSync)),
        PbAction::Quit => Some(Box::new(Quit)),
        PbAction::NextChat => Some(Box::new(NextChat)),
        PbAction::PrevChat => Some(Box::new(PrevChat)),
        PbAction::FirstChat => Some(Box::new(FirstChat)),
        PbAction::LastChat => Some(Box::new(LastChat)),
        PbAction::PageUpChats => Some(Box::new(PageUpChats)),
        PbAction::PageDownChats => Some(Box::new(PageDownChats)),
        PbAction::OpenChatSlot(1) => Some(Box::new(OpenChatSlot1)),
        PbAction::OpenChatSlot(2) => Some(Box::new(OpenChatSlot2)),
        PbAction::OpenChatSlot(3) => Some(Box::new(OpenChatSlot3)),
        PbAction::OpenChatSlot(4) => Some(Box::new(OpenChatSlot4)),
        PbAction::OpenChatSlot(5) => Some(Box::new(OpenChatSlot5)),
        PbAction::OpenChatSlot(6) => Some(Box::new(OpenChatSlot6)),
        PbAction::OpenChatSlot(7) => Some(Box::new(OpenChatSlot7)),
        PbAction::OpenChatSlot(8) => Some(Box::new(OpenChatSlot8)),
        PbAction::OpenChatSlot(9) => Some(Box::new(OpenChatSlot9)),
        PbAction::SwitchCombinedInbox => Some(Box::new(SwitchCombinedInbox)),
        PbAction::SwitchAccountView(2) => Some(Box::new(SwitchAccountView2)),
        PbAction::SwitchAccountView(3) => Some(Box::new(SwitchAccountView3)),
        PbAction::SwitchAccountView(4) => Some(Box::new(SwitchAccountView4)),
        PbAction::SwitchAccountView(5) => Some(Box::new(SwitchAccountView5)),
        PbAction::SwitchAccountView(6) => Some(Box::new(SwitchAccountView6)),
        PbAction::SwitchAccountView(7) => Some(Box::new(SwitchAccountView7)),
        PbAction::SwitchAccountView(8) => Some(Box::new(SwitchAccountView8)),
        PbAction::SwitchAccountView(9) => Some(Box::new(SwitchAccountView9)),
        PbAction::NextMessage => Some(Box::new(NextMessage)),
        PbAction::PrevMessage => Some(Box::new(PrevMessage)),
        PbAction::PageUpMessages => Some(Box::new(PageUpMessages)),
        PbAction::PageDownMessages => Some(Box::new(PageDownMessages)),
        PbAction::JumpLatest => Some(Box::new(JumpLatest)),
        PbAction::ReactToMessage => Some(Box::new(ReactToMessage)),
        PbAction::ReplyToMessage => Some(Box::new(ReplyToMessage)),
        PbAction::OpenThread => Some(Box::new(OpenThread)),
        PbAction::ResendFailedMessage => Some(Box::new(ResendFailedMessage)),
        PbAction::OpenImageLightbox => Some(Box::new(OpenImageLightbox)),
        PbAction::PasteImage => Some(Box::new(PasteImage)),
        PbAction::CloseLightbox => Some(Box::new(CloseLightbox)),
        PbAction::PrevLightboxImage => Some(Box::new(PrevLightboxImage)),
        PbAction::NextLightboxImage => Some(Box::new(NextLightboxImage)),
        PbAction::ZoomInLightbox => Some(Box::new(ZoomInLightbox)),
        PbAction::ZoomOutLightbox => Some(Box::new(ZoomOutLightbox)),
        PbAction::ResetLightboxZoom => Some(Box::new(ResetLightboxZoom)),
        PbAction::DownloadLightboxImage => Some(Box::new(DownloadLightboxImage)),
        PbAction::EmojiMoveUp => Some(Box::new(EmojiMoveUp)),
        PbAction::EmojiMoveDown => Some(Box::new(EmojiMoveDown)),
        PbAction::EmojiMoveLeft => Some(Box::new(EmojiMoveLeft)),
        PbAction::EmojiMoveRight => Some(Box::new(EmojiMoveRight)),
        PbAction::EmojiActivate => Some(Box::new(EmojiActivate)),
        PbAction::CloseEmojiPicker => Some(Box::new(CloseEmojiPicker)),
        PbAction::ShortcodePrev => Some(Box::new(ShortcodePrev)),
        PbAction::ShortcodeNext => Some(Box::new(ShortcodeNext)),
        PbAction::ShortcodeAccept => Some(Box::new(ShortcodeAccept)),
        PbAction::CloseShortcodePopup => Some(Box::new(CloseShortcodePopup)),
        PbAction::CloseThreadPanel => Some(Box::new(CloseThreadPanel)),
        PbAction::CycleThreadFocus => Some(Box::new(CycleThreadFocus)),
        PbAction::ToggleThreadBroadcast => Some(Box::new(ToggleThreadBroadcast)),
        PbAction::OpenLinksAndMedia => Some(Box::new(OpenLinksAndMedia)),
        PbAction::FocusComposer => Some(Box::new(FocusComposer)),
        PbAction::FontSmaller => Some(Box::new(FontSmaller)),
        PbAction::FontLarger => Some(Box::new(FontLarger)),
        PbAction::FontReset => Some(Box::new(FontReset)),
        PbAction::PlayPauseVoice => Some(Box::new(PlayPauseVoice)),
        PbAction::ToggleTranscript => Some(Box::new(ToggleTranscript)),
        PbAction::ToggleVoiceRecord => Some(Box::new(ToggleVoiceRecord)),
        PbAction::FinishVoiceRecord => Some(Box::new(FinishVoiceRecord)),
        PbAction::CancelVoiceRecord => Some(Box::new(CancelVoiceRecord)),
        PbAction::ToggleDictation => Some(Box::new(ToggleDictation)),
        PbAction::FinishDictation => Some(Box::new(FinishDictation)),
        PbAction::CancelDictation => Some(Box::new(CancelDictation)),
        PbAction::CopyMessageText => Some(Box::new(CopyMessageText)),
        PbAction::SmartCopy => Some(Box::new(SmartCopy)),
        PbAction::PaletteNext => Some(Box::new(PaletteNext)),
        PbAction::PalettePrev => Some(Box::new(PalettePrev)),
        PbAction::PaletteActivate => Some(Box::new(PaletteActivate)),
        PbAction::ClosePalette => Some(Box::new(ClosePalette)),
        PbAction::MoveViewUp => Some(Box::new(MoveViewUp)),
        PbAction::MoveViewDown => Some(Box::new(MoveViewDown)),
        PbAction::ToggleVideoFullscreen => Some(Box::new(ToggleVideoFullscreen)),
        PbAction::CloseVideoPlayer => Some(Box::new(CloseVideoPlayer)),
        _ => None,
    }
}

/// Registers all 6 bundled IBM Plex Sans & Mono TTF fonts with GPUI's text system.
pub fn register_bundled_fonts(cx: &App) {
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!("../../../assets/IBMPlexSans-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../../../assets/IBMPlexSans-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../../../assets/IBMPlexSans-SemiBold.ttf")),
        Cow::Borrowed(include_bytes!("../../../assets/IBMPlexSans-Bold.ttf")),
        Cow::Borrowed(include_bytes!("../../../assets/IBMPlexSans-Italic.ttf")),
        Cow::Borrowed(include_bytes!("../../../assets/IBMPlexMono-Regular.ttf")),
    ];
    let _ = cx.text_system().add_fonts(fonts);
}

/// Translates `postbox-keymap` bindings (including `keymap.json` overrides) into GPUI `KeyBinding`s.
///
/// Scopes `PostboxComposerEmpty` (`ctrl-a`, `up`, `down`) and `PostboxThreadPanel` (`escape`, `tab`)
/// beneath `gpui-base`'s inner `Input` context (`"PostboxComposerEmpty > Input"`) so they override
/// `Textarea`'s default `Input` bindings while empty, and automatically defer to `Textarea` as soon
/// as text is entered (`key_context` switches to `"PostboxComposer"`).
pub fn bind_postbox_keys(cx: &mut App, keymap: &Keymap) {
    let mut bindings = Vec::new();
    for entry in keymap.bindings() {
        let is_raw_paste = entry.action == PbAction::PasteImage && entry.stroke == "ctrl-shift-v";
        let Some(action) = (if is_raw_paste {
            Some(Box::new(PasteRaw) as Box<dyn GpuiAction>)
        } else {
            gpui_action_for(entry.action)
        }) else {
            continue;
        };
        // Voice recording and dictation are keystroke-driven, not action-driven: the root
        // `capture_key_down` guard needs `KeyDownEvent::is_held` (to consume held repeats) and
        // `window.is_window_active()` (to ignore shortcuts while the window is in the
        // background). A GPUI action binding fires *before* that guard and cannot see either
        // value, so binding one here would silently start recording on an inactive window.
        if entry.action == PbAction::ToggleVoiceRecord || entry.action == PbAction::ToggleDictation
        {
            continue;
        }
        // Scope `ToggleThreadBroadcast` ("space") strictly to `PostboxThreadBroadcast` so
        // Space inserts `' '` normally inside `thread_composer` (`Textarea`) and toggles the
        // broadcast checkbox only when focus is on `thread-broadcast-wrap` (via `Tab`).
        if entry.context == postbox_keymap::KeyContext::ThreadPanel
            && entry.action == PbAction::ToggleThreadBroadcast
        {
            let pred = KeyBindingContextPredicate::parse("PostboxThreadBroadcast")
                .ok()
                .map(Rc::new);
            if let Ok(kb) = KeyBinding::load(&entry.stroke, action, pred, false, None, cx) {
                bindings.push(kb);
            }
            continue;
        }

        let extra_descendant_ctx: Option<&'static str> = match entry.context {
            postbox_keymap::KeyContext::ComposerEmpty => Some("PostboxComposerEmpty > Input"),
            postbox_keymap::KeyContext::Composer if entry.action == PbAction::PasteImage => {
                Some("PostboxComposer > Input")
            }
            postbox_keymap::KeyContext::Composer if entry.action == PbAction::UndoArchive => {
                Some("PostboxComposer > Input")
            }
            // `Ctrl+O` must open the `Open` palette even while the user is typing, so it
            // binds below the composer's own `Input` too, which would otherwise eat it.
            postbox_keymap::KeyContext::Composer if entry.action == PbAction::OpenLinksAndMedia => {
                Some("PostboxComposer > Input")
            }
            postbox_keymap::KeyContext::ThreadPanel
                if entry.action == PbAction::OpenLinksAndMedia =>
            {
                Some("PostboxThreadPanel > Input")
            }
            postbox_keymap::KeyContext::ThreadPanel if entry.action == PbAction::PasteImage => {
                Some("PostboxThreadPanel > Input")
            }
            postbox_keymap::KeyContext::ShortcodePopup => Some("PostboxShortcodePopup > Input"),
            postbox_keymap::KeyContext::EmojiPicker => Some("PostboxEmojiPicker > Input"),
            postbox_keymap::KeyContext::GiphyPicker => Some("PostboxGiphyPicker > Input"),
            postbox_keymap::KeyContext::VoiceRecording => Some("PostboxVoiceRecording > Input"),
            postbox_keymap::KeyContext::Dictating => Some("PostboxDictating > Input"),
            postbox_keymap::KeyContext::ThreadPanel
                if matches!(entry.stroke.as_str(), "escape" | "tab") =>
            {
                Some("PostboxThreadPanel > Input")
            }
            _ => None,
        };

        // Inside the composer `Ctrl+Z` undoes an archive only until the user edits the text,
        // so it gets its own action that can hand the key back to the text box's undo.
        // `Ctrl+Shift+V` maps to `PasteRaw` so users can paste unformatted Markdown verbatim.
        let desc_action: Option<Box<dyn GpuiAction>> = if entry.action == PbAction::UndoArchive {
            Some(Box::new(UndoArchiveFromComposer))
        } else if is_raw_paste {
            Some(Box::new(PasteRaw))
        } else {
            gpui_action_for(entry.action)
        };
        if let Some(desc_ctx) = extra_descendant_ctx
            && let Some(desc_action) = desc_action
        {
            let pred = KeyBindingContextPredicate::parse(desc_ctx)
                .ok()
                .map(Rc::new);
            if let Ok(kb) = KeyBinding::load(&entry.stroke, desc_action, pred, false, None, cx) {
                bindings.push(kb);
            }
        }

        let predicate = KeyBindingContextPredicate::parse(entry.context.as_gpui_context())
            .ok()
            .map(Rc::new);
        if let Ok(kb) = KeyBinding::load(&entry.stroke, action, predicate, false, None, cx) {
            bindings.push(kb);
        }
    }
    cx.bind_keys(bindings);
}

fn hsla_rgb(hex: u32) -> Hsla {
    Hsla::from(rgb(hex))
}

/// Applies `ShadcnPalette` and `FontScale` to `gpui_kit::component::Theme`.
/// Switches `ThemeMode` via `Theme::change` FIRST so `Theme::update` overrides are never clobbered.
pub fn apply_postbox_theme(cx: &mut App, choice: ThemeChoice, scale: FontScale) {
    let mode = match choice {
        ThemeChoice::Light => ThemeMode::Light,
        ThemeChoice::ZincDark | ThemeChoice::Amoled => ThemeMode::Dark,
    };
    if Theme::global(cx).mode != mode {
        Theme::change(mode, None, cx);
    }

    let p = ShadcnPalette::for_choice(choice);
    let body_px = scaled_px(BASE_FONT_PX, scale.percent());
    let mono_px = scaled_px(13.0, scale.percent());

    Theme::update(cx, |theme| {
        theme.font_family = SharedString::from(FONT_SANS);
        theme.mono_font_family = SharedString::from(FONT_MONO);
        theme.font_size = px(body_px);
        theme.mono_font_size = px(mono_px);
        theme.radius = px(RADIUS_ROW_PX);
        theme.radius_lg = px(RADIUS_BUBBLE_PX);

        let c = &mut theme.colors;
        c.background = hsla_rgb(p.background);
        c.foreground = hsla_rgb(p.foreground);
        c.sidebar = hsla_rgb(p.sidebar);
        c.sidebar_foreground = hsla_rgb(p.foreground);
        c.sidebar_border = hsla_rgb(p.border);
        c.sidebar_accent = hsla_rgb(p.accent);
        c.sidebar_accent_foreground = hsla_rgb(p.foreground);
        c.sidebar_primary = hsla_rgb(p.primary);
        c.sidebar_primary_foreground = hsla_rgb(p.primary_foreground);
        c.popover = hsla_rgb(p.popover);
        c.popover_foreground = hsla_rgb(p.foreground);
        c.primary = hsla_rgb(p.primary);
        c.primary_foreground = hsla_rgb(p.primary_foreground);
        c.secondary = hsla_rgb(p.secondary);
        c.secondary_foreground = hsla_rgb(p.foreground);
        c.muted = hsla_rgb(p.muted);
        c.muted_foreground = hsla_rgb(p.muted_foreground);
        c.accent = hsla_rgb(p.accent);
        c.accent_foreground = hsla_rgb(p.foreground);
        c.border = hsla_rgb(p.border);
        c.input = hsla_rgb(p.border);
        c.ring = hsla_rgb(p.ring);
        c.danger = hsla_rgb(p.destructive);
        c.list = hsla_rgb(p.sidebar);
        c.list_active = hsla_rgb(p.accent);
        c.list_active_border = hsla_rgb(p.border);
        c.list_hover = hsla_rgb(p.muted);
        c.selection = hsla_rgb(p.selection_fill);
        c.caret = hsla_rgb(p.foreground);
    });
}

/// Everything one rail circle needs, so the render helper keeps a short signature.
struct RailItemSpec {
    id: SharedString,
    label: String,
    sublabel: Option<String>,
    is_active: bool,
    icon: Option<AnyElement>,
    key: String,
}

/// One circular header icon button carrying a lucide icon.
struct HeaderButtonSpec {
    id: SharedString,
    label: String,
    icon: gpui_kit::component::IconName,
}

/// Text and state of one right-click menu row.
struct ChatMenuItem {
    id: &'static str,
    label: &'static str,
    shortcut: Option<&'static str>,
    dimmed: bool,
}

fn slot_kbd_badge(slot: u8) -> Kbd {
    Kbd::new(Keystroke {
        modifiers: Modifiers::none(),
        key: slot.to_string(),
        key_char: None,
    })
    .outline()
}

pub struct PostboxShell {
    pub(crate) vm: PostboxViewModel,
    pub(crate) started_at: Instant,
    init_elapsed_ms: u128,
    root_focus: FocusHandle,
    sidebar_focus: FocusHandle,
    message_list_focus: FocusHandle,
    thread_broadcast_focus: FocusHandle,
    lightbox_focus: FocusHandle,
    /// Last pointer position of a drag that pans a zoomed lightbox photo.
    pub(crate) lightbox_drag_origin: Option<Point<Pixels>>,
    /// Set once that drag moves, so releasing it over the backdrop does not close the viewer.
    pub(crate) lightbox_dragged: bool,
    /// Wheel travel not yet turned into a zoom step: trackpads send many small deltas.
    pub(crate) lightbox_wheel_px: f32,
    /// Wheel travel not yet turned into a row of GIF tiles.
    pub(crate) giphy_wheel_px: f32,
    emoji_picker_focus: FocusHandle,
    pub(crate) emoji_picker_scroll: gpui_kit::ScrollHandle,
    shortcuts_scroll: gpui_kit::ScrollHandle,
    /// The picker state the emoji grid last scrolled for, so a wheel scroll is never undone.
    pub(crate) emoji_picker_scrolled_to: std::cell::Cell<Option<EmojiScrollKey>>,
    giphy_picker_focus: FocusHandle,
    pub(crate) voice_record_focus: FocusHandle,
    sidebar_scroll: VirtualListScrollHandle,
    sidebar_item_sizes: Rc<Vec<Size<Pixels>>>,
    pub(crate) sidebar_rows_cache: Vec<SidebarChatRow>,
    /// Sidebar rows on screen in the last painted frame; their avatars decode first.
    pub(crate) sidebar_visible_rows: Range<usize>,
    /// Right-click context menu for a sidebar chat row, when one is open.
    pub(crate) chat_menu: Option<ChatContextMenu>,
    /// Right-click menu for a message bubble, when one is open.
    pub(crate) message_menu: Option<MessageContextMenu>,
    /// Right-click menu for the open lightbox image, when one is open.
    pub(crate) lightbox_menu: Option<LightboxContextMenu>,
    /// Beeper-style `+` composer menu, when one is open.
    pub(crate) composer_menu_open: bool,
    /// Chat the `+` composer menu opened on, so switching chats closes it.
    composer_menu_chat: Option<String>,
    timeline_state: Entity<MessageScrollerState>,
    thread_timeline_state: Entity<MessageScrollerState>,
    /// First visible row of the main and thread timelines the last time media was queued for a
    /// scroll; `None` at the tail.
    media_scroll_anchors: [Option<usize>; 2],
    composer: Entity<TextareaState>,
    thread_composer: Entity<TextareaState>,
    pub(crate) emoji_search_input: Entity<InputState>,
    pub(crate) giphy_search_input: Entity<InputState>,
    palette_state: Entity<CommandState>,
    last_window_title: String,
    last_applied_theme: ThemeChoice,
    last_applied_scale: FontScale,
    last_applied_reply_style: bool,
    last_staged_reply_revision: u64,
    pub(crate) gpu_textures: GpuTextureLru,
    pub(crate) gif_tick: usize,
    pub(crate) gif_timer_task: Option<Task<()>>,
    pub(crate) dictation_timer_task: Option<Task<()>>,
    /// Milestone 6: `16 ms` presentation timer, armed only while a video is playing.
    pub(crate) video_timer_task: Option<Task<()>>,
    video_player_focus: FocusHandle,
    pub(crate) video_backend: Option<std::sync::Arc<dyn postbox_platform::VideoBackend>>,
    pub(crate) audio_backend: Option<std::sync::Arc<dyn postbox_platform::AudioBackend>>,
    pub(crate) video_thumb_cache: Option<postbox_media::VideoThumbnailCache>,
    pub(crate) video_runtime: Option<crate::desktop_m6::VideoRuntime>,
    /// Inline video loops of the open chat by texture key. Cleared on chat switch and idle trim.
    pub(crate) inline_video_loops:
        std::collections::HashMap<String, crate::desktop_m6::InlineLoopState>,
    /// The player put the OS window into fullscreen, so leaving the player's fullscreen
    /// must undo it. A window the user made fullscreen is left alone.
    pub(crate) video_entered_os_fullscreen: bool,
    /// Hands a cached photo or video to the OS default app. Tests swap in a recorder so no
    /// real viewer opens on a CI runner.
    pub(crate) external_launcher: crate::desktop_m6::ExternalLauncher,
    /// M5.5 RAM diet: chat whose media is currently resident, so a chat switch can evict the
    /// previous chat's inline images/GIF frames before decoding the next chat's.
    pub(crate) resident_chat_id: Option<String>,
    /// Working-set trim + `GetProcessMemoryInfo` telemetry source.
    pub(crate) memory_platform: Option<std::sync::Arc<dyn MemoryPressure>>,
    /// Number of idle/minimize trims performed (test observability).
    pub(crate) memory_trim_count: u32,
    /// Frames painted since launch, reported in `TelemetryCounters::frames_rendered`.
    pub(crate) frames_rendered: u64,
    applying_dictation_sync: bool,
    /// PORU-47: the user typed in the composer since the last chat switch, archive or undo,
    /// so `Ctrl+Z` there is text undo rather than archive undo.
    composer_dirty_for_undo: bool,
    /// Open chat and archive undo depth `composer_dirty_for_undo` was last reset for.
    composer_undo_scope: (Option<ChatKey>, usize),
    /// The owner name Slack bodies highlight as a self-mention. Resolving it can query the
    /// store, so it is read once here and refreshed when the open chat changes.
    pub(crate) self_mention_name: String,
    pub(crate) hibernation_wake_task: Option<Task<()>>,
    hibernation_wake_at: Option<i64>,
    pub(crate) reaction_retry_task: Option<Task<()>>,
    pub(crate) reaction_retry_deadline_ms: Option<u64>,
    sync_cmd_tx: Option<async_channel::Sender<SyncCommand>>,
    _sync_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    /// Milestone 7: OS queue for links and `postboxctl` requests, when OS integration is on.
    pub(crate) os_runtime: Option<crate::desktop_m7::OsRuntime>,
    /// Milestone 7: Toast sink (`NativePlatform` on Windows, a mock in tests).
    pub(crate) notifier: Option<std::sync::Arc<dyn postbox_platform::Notifier>>,
    /// Milestone 7: frames-per-second over a one-second window, reported by `postboxctl status`.
    pub(crate) fps_meter: crate::desktop_m7::SharedFpsMeter,
    /// Milestone 7: timer that drains the OS queue into UI work.
    pub(crate) os_pump_task: Option<Task<()>>,
    /// Milestone 7: directory the running executable lives in, where updates are staged.
    pub(crate) install_dir: std::path::PathBuf,
    /// Milestone 7: manifest/archive source, injected by `postbox-app`.
    pub(crate) release_source: Option<std::sync::Arc<dyn postbox_platform::ReleaseSource>>,
    /// Milestone 7: the verified, staged update waiting for the restart click.
    pub(crate) staged_update: Option<postbox_platform::StagedUpdate>,
    /// Milestone 7: deferred first check plus the repeating background update loop.
    pub(crate) update_scheduler_task: Option<Task<()>>,
    pub(crate) last_update_check: Option<Instant>,
    /// Milestone 7: how the restart click launches the installed build.
    pub(crate) relauncher: std::sync::Arc<dyn postbox_platform::Relauncher>,
}

impl Drop for PostboxShell {
    fn drop(&mut self) {
        if let Some(tx) = &self.sync_cmd_tx {
            let _ = tx.try_send(SyncCommand::Shutdown);
        }
    }
}

impl PostboxShell {
    pub fn new(ctx: PostboxLaunchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let started_at = ctx.started_at;
        let mut vm = PostboxViewModel::new_uninitialized(ctx.store, ctx.keymap, ctx.version)
            .with_hub_status(ctx.hub_status)
            .with_data_dir(ctx.data_dir)
            .with_giphy_key_available(ctx.giphy_key_available)
            .with_deepgram_key_available(ctx.deepgram_key_available)
            .with_llm_format_key_available(ctx.llm_format_key_available);
        if let Some(bridge) = &ctx.sync_bridge {
            vm.attach_sync_sender(bridge.cmd_tx.clone());
        }
        vm.initialize();
        Self::from_view_model_with_bridge(vm, ctx.sync_bridge, started_at, window, cx)
            .with_memory_platform(ctx.memory_platform)
            .with_video_support(ctx.video_backend, ctx.audio_backend, ctx.video_thumb_cache)
            .with_release_source(ctx.release_source)
    }

    /// Installs the Milestone 6 video backend (Media Foundation + Intel Arc DXVA), the WASAPI
    /// render backend that clocks playback, and the disk thumbnail cache.
    pub fn with_video_support(
        mut self,
        video_backend: Option<std::sync::Arc<dyn postbox_platform::VideoBackend>>,
        audio_backend: Option<std::sync::Arc<dyn postbox_platform::AudioBackend>>,
        video_thumb_cache: Option<postbox_media::VideoThumbnailCache>,
    ) -> Self {
        self.video_backend = video_backend;
        self.audio_backend = audio_backend;
        self.video_thumb_cache = video_thumb_cache;
        self
    }

    /// Installs the OS memory-pressure source (working-set trim + `GetProcessMemoryInfo`).
    pub fn with_memory_platform(
        mut self,
        platform: Option<std::sync::Arc<dyn MemoryPressure>>,
    ) -> Self {
        self.memory_platform = platform;
        self
    }

    pub fn from_view_model(
        vm: PostboxViewModel,
        started_at: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::from_view_model_with_bridge(vm, None, started_at, window, cx)
    }

    pub fn from_view_model_with_bridge(
        vm: PostboxViewModel,
        sync_bridge: Option<SyncBridge>,
        started_at: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_theme = vm.theme();
        let initial_scale = vm.font_scale();
        let initial_title = vm.window_title();
        let initial_timeline_len = vm.timeline_items().len();
        let resident_chat_id = vm.selected_chat().map(|c| c.key.id.clone());
        let memory_platform: Option<std::sync::Arc<dyn MemoryPressure>> = None;
        let sidebar_rows_cache = vm.sidebar_rows();
        let row_h = vm.row_geometry().height;
        let sidebar_item_sizes = Rc::new(vec![
            size(px(SIDEBAR_WIDTH_PX), px(row_h));
            sidebar_rows_cache.len()
        ]);

        let root_focus = cx.focus_handle();
        let sidebar_focus = cx.focus_handle();
        let message_list_focus = cx.focus_handle();
        let thread_broadcast_focus = cx.focus_handle();
        let lightbox_focus = cx.focus_handle();
        let emoji_picker_focus = cx.focus_handle();
        let giphy_picker_focus = cx.focus_handle();
        let voice_record_focus = cx.focus_handle();
        let video_player_focus = cx.focus_handle();
        sidebar_focus.focus(window, cx);

        let timeline_state = cx.new(|cx| MessageScrollerState::new(initial_timeline_len, cx));
        let thread_timeline_state = cx.new(|cx| MessageScrollerState::new(0, cx));
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .submit_on_enter(true)
                .placeholder("Write a message... (Ctrl+K for commands)")
        });
        let thread_composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 5)
                .submit_on_enter(true)
                .placeholder("Reply in thread...")
        });
        let emoji_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("React: search emoji (thumbs, heart, laugh...)")
        });
        let giphy_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search GIPHY"));
        let palette_state = cx.new(|cx| CommandState::new(window, cx));

        let emoji_search_sub = cx.subscribe_in(
            &emoji_search_input,
            window,
            |this: &mut Self, state: &Entity<InputState>, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        let q = state.read(cx).value().to_string();
                        this.vm.set_emoji_picker_query(q);
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        this.vm.activate_emoji_picker();
                        this.sync_after_vm_change(window, cx);
                    }
                    _ => {}
                }
            },
        );

        let giphy_search_sub = cx.subscribe_in(
            &giphy_search_input,
            window,
            |this: &mut Self, state: &Entity<InputState>, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        // The search field repaints itself, and nothing else shows the query.
                        let q = state.read(cx).value().to_string();
                        this.vm.set_giphy_query(q);
                    }
                    InputEvent::PressEnter { .. } => {
                        let q = state.read(cx).value().to_string();
                        this.vm.set_giphy_query(q);
                        this.vm.activate_giphy_enter();
                        this.sync_after_vm_change(window, cx);
                    }
                    _ => {}
                }
            },
        );

        let composer_sub = cx.subscribe_in(
            &composer,
            window,
            |this: &mut Self, state: &Entity<TextareaState>, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        if this.applying_dictation_sync {
                            return;
                        }
                        this.composer_dirty_for_undo = true;
                        let (value, sel) = {
                            let st = state.read(cx);
                            (st.value().to_string(), st.selected_range())
                        };
                        let before = this.composer_chrome(ComposerTarget::Main);
                        this.vm.set_composer_selection(sel);
                        this.vm.set_composer_text(value);
                        // Sync back immediately if closed `:shortcode:` auto-replaced!
                        let updated = this.vm.composer_text().to_owned();
                        let replaced = state.read(cx).value().as_ref() != updated.as_str();
                        if replaced {
                            this.applying_dictation_sync = true;
                            state.update(cx, |input, cx| input.set_value(updated, window, cx));
                            this.applying_dictation_sync = false;
                        }
                        let sidebar_changed = this.update_selected_sidebar_draft_preview();
                        let after = this.composer_chrome(ComposerTarget::Main);
                        if replaced || sidebar_changed || before.needs_repaint(&after) {
                            cx.notify();
                        }
                    }
                    InputEvent::PressEnter { shift, .. } if !shift => {
                        if this.vm.has_composer_popup_for(ComposerTarget::Main) {
                            this.vm.accept_composer_popup();
                            this.sync_after_vm_change(window, cx);
                        } else if this.vm.submit_composer_message() {
                            state.update(cx, |input, cx| input.clean(window, cx));
                            this.vm.set_focus(FocusTarget::Composer);
                            this.sync_after_vm_change(window, cx);
                        }
                    }
                    InputEvent::Focus => {
                        this.vm.set_composer_focused(true);
                        cx.notify();
                    }
                    InputEvent::Blur => {
                        // GPUI also reports a blur when the window loses OS focus (Alt+Tab, a
                        // Windows toast) while the composer keeps window focus. Only a real move
                        // elsewhere hands the keys to the chat list.
                        let still_focused = state.read(cx).focus_handle(cx).is_focused(window);
                        if !still_focused
                            && !this.vm.voice_record_state().is_active()
                            && !this.vm.is_dictation_active()
                        {
                            this.vm.set_composer_focused(false);
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            },
        );

        let thread_composer_sub = cx.subscribe_in(
            &thread_composer,
            window,
            |this: &mut Self, state: &Entity<TextareaState>, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        if this.applying_dictation_sync {
                            return;
                        }
                        let (value, sel) = {
                            let st = state.read(cx);
                            (st.value().to_string(), st.selected_range())
                        };
                        let before = this.composer_chrome(ComposerTarget::Thread);
                        this.vm.set_thread_selection(sel);
                        this.vm.set_thread_composer_text(value);
                        // A closed `:shortcode:` auto-replaces, so write the vm text back.
                        let updated = this
                            .vm
                            .thread_panel()
                            .map(|p| p.composer_text.clone())
                            .unwrap_or_default();
                        let replaced = state.read(cx).value().as_ref() != updated.as_str();
                        if replaced {
                            this.applying_dictation_sync = true;
                            state.update(cx, |input, cx| input.set_value(updated, window, cx));
                            this.applying_dictation_sync = false;
                        }
                        let after = this.composer_chrome(ComposerTarget::Thread);
                        if replaced || before.needs_repaint(&after) {
                            cx.notify();
                        }
                    }
                    InputEvent::PressEnter { shift, .. } if !shift => {
                        if this.vm.has_composer_popup_for(ComposerTarget::Thread) {
                            this.vm.accept_composer_popup();
                            this.sync_after_vm_change(window, cx);
                        } else if this.vm.submit_thread_reply() {
                            state.update(cx, |input, cx| input.clean(window, cx));
                            this.vm.set_focus(FocusTarget::ThreadComposer);
                            this.sync_after_vm_change(window, cx);
                        }
                    }
                    InputEvent::Focus => {
                        this.vm.set_focus(FocusTarget::ThreadComposer);
                        cx.notify();
                    }
                    _ => {}
                }
            },
        );

        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.gif_timer_task = None;
                this.dictation_timer_task = None;
                // Milestone 6: minimize/occlude pauses video, stops the render stream and
                // drops the presentation timer (0.0% idle CPU/GPU when nothing plays).
                this.pause_video_when_occluded(cx);
                // M5.5 RAM diet: losing focus counts as idle, so drop transient textures,
                // release SQLite pages, and hand reclaimable pages back to Windows.
                this.trim_memory_for_idle(window, cx);
                if this.vm.on_window_blur() {
                    this.sync_sidebar_cache();
                }
                cx.notify();
            } else {
                this.vm.wake_due_hibernations();
                this.sync_after_vm_change(window, cx);
                this.maybe_check_updates_on_focus(cx);
                this.refresh_visible_gpu_textures(window, cx);
                this.sync_gif_animation_timer(window, cx);
                this.sync_dictation_meter_timer(window, cx);
                cx.notify();
            }
        });

        let timeline_scroll_sub = cx.observe_in(&timeline_state, window, |this, _, window, cx| {
            this.refresh_media_after_scroll(window, cx);
        });
        let thread_scroll_sub =
            cx.observe_in(&thread_timeline_state, window, |this, _, window, cx| {
                this.refresh_media_after_scroll(window, cx);
            });

        let sync_cmd_tx = sync_bridge.as_ref().map(|b| b.cmd_tx.clone());
        let sync_task = sync_bridge.map(|bridge| {
            let rx = bridge.event_rx;
            cx.spawn_in(
                window,
                async move |this: WeakEntity<PostboxShell>, cx: &mut AsyncWindowContext| {
                    // Parked with 0% idle CPU/GPU until background Tokio sync engine sends an event.
                    while let Ok(first) = rx.recv().await {
                        let mut batch = vec![first];
                        while let Ok(next) = rx.try_recv() {
                            batch.push(next);
                        }
                        let alive = this
                            .update_in(cx, |shell, window, cx| {
                                shell.apply_sync_events(batch, window, cx);
                            })
                            .is_ok();
                        if !alive {
                            break;
                        }
                    }
                },
            )
        });

        window.set_window_title(&initial_title);
        let init_elapsed_ms = started_at.elapsed().as_millis();
        let initial_reply_style = vm.chat_replies_fold();
        let self_mention_name = vm.resolved_owner_name();

        let mut shell = Self {
            vm,
            started_at,
            init_elapsed_ms,
            root_focus,
            sidebar_focus,
            message_list_focus,
            thread_broadcast_focus,
            lightbox_focus,
            lightbox_drag_origin: None,
            lightbox_dragged: false,
            lightbox_wheel_px: 0.0,
            giphy_wheel_px: 0.0,
            emoji_picker_focus,
            emoji_picker_scroll: gpui_kit::ScrollHandle::new(),
            shortcuts_scroll: gpui_kit::ScrollHandle::new(),
            emoji_picker_scrolled_to: std::cell::Cell::new(None),
            giphy_picker_focus,
            voice_record_focus,
            sidebar_scroll: VirtualListScrollHandle::new(),
            sidebar_item_sizes,
            sidebar_rows_cache,
            sidebar_visible_rows: 0..0,
            chat_menu: None,
            message_menu: None,
            lightbox_menu: None,
            composer_menu_open: false,
            composer_menu_chat: None,
            timeline_state,
            thread_timeline_state,
            media_scroll_anchors: [None, None],
            composer,
            thread_composer,
            emoji_search_input,
            giphy_search_input,
            palette_state,
            last_window_title: initial_title,
            last_applied_theme: initial_theme,
            last_applied_scale: initial_scale,
            last_applied_reply_style: initial_reply_style,
            last_staged_reply_revision: 0,
            gpu_textures: GpuTextureLru::default(),
            gif_tick: 0,
            gif_timer_task: None,
            dictation_timer_task: None,
            video_timer_task: None,
            video_player_focus,
            video_backend: None,
            audio_backend: None,
            video_thumb_cache: None,
            video_runtime: None,
            inline_video_loops: std::collections::HashMap::new(),
            video_entered_os_fullscreen: false,
            external_launcher: crate::desktop_m6::launch_with_os,
            resident_chat_id,
            memory_platform,
            memory_trim_count: 0,
            frames_rendered: 0,
            applying_dictation_sync: false,
            composer_dirty_for_undo: false,
            composer_undo_scope: (None, 0),
            self_mention_name,
            hibernation_wake_task: None,
            hibernation_wake_at: None,
            reaction_retry_task: None,
            reaction_retry_deadline_ms: None,
            sync_cmd_tx,
            _sync_task: sync_task,
            _subscriptions: vec![
                composer_sub,
                thread_composer_sub,
                emoji_search_sub,
                giphy_search_sub,
                activation_sub,
                timeline_scroll_sub,
                thread_scroll_sub,
            ],
            os_runtime: None,
            notifier: None,
            fps_meter: crate::desktop_m7::SharedFpsMeter::default(),
            os_pump_task: None,
            install_dir: std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
                .unwrap_or_else(std::env::temp_dir),
            release_source: None,
            staged_update: None,
            update_scheduler_task: None,
            last_update_check: None,
            relauncher: std::sync::Arc::new(postbox_platform::ProcessRelauncher),
        };
        shell.refresh_visible_gpu_textures(window, cx);
        shell.sync_reaction_retry_timer(window, cx);
        shell.sync_hibernation_wake_timer(window, cx);
        shell
    }

    /// Arms a single on-demand one-shot GPUI timer ONLY when a reaction has a scheduled retry
    /// (`3s / 10s / 30s`). Drops the task (`0.0%` idle CPU) when no retries are scheduled.
    pub(crate) fn sync_reaction_retry_timer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(deadline_ms) = self.vm.next_reaction_retry_at_ms() else {
            self.reaction_retry_task = None;
            self.reaction_retry_deadline_ms = None;
            return;
        };
        if self.reaction_retry_task.is_some()
            && self.reaction_retry_deadline_ms == Some(deadline_ms)
        {
            return;
        }
        let now_ms = crate::viewmodel::now_epoch_millis_public() as u64;
        let delay_ms = deadline_ms.saturating_sub(now_ms);
        self.reaction_retry_deadline_ms = Some(deadline_ms);
        let task = cx.spawn_in(
            window,
            async move |this: WeakEntity<PostboxShell>, cx: &mut AsyncWindowContext| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(delay_ms))
                    .await;
                let _ = this.update_in(cx, |shell, window, cx| {
                    shell.reaction_retry_task = None;
                    shell.reaction_retry_deadline_ms = None;
                    // `.max(deadline_ms)` prevents 1ms wall-clock jitter AND makes fake-clock
                    // `cx.background_executor().advance_clock(...)` tests deterministic.
                    let fire_ms =
                        (crate::viewmodel::now_epoch_millis_public() as u64).max(deadline_ms);
                    shell.vm.retry_due_reactions(fire_ms);
                    shell.sync_after_vm_change(window, cx);
                });
            },
        );
        self.reaction_retry_task = Some(task);
    }

    fn sync_hibernation_wake_timer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wake_at = self.vm.next_hibernation_wake_at();
        if self.hibernation_wake_task.is_some() && self.hibernation_wake_at == wake_at {
            return;
        }
        self.hibernation_wake_task = None;
        self.hibernation_wake_at = wake_at;
        let Some(wake_at) = wake_at else {
            return;
        };
        // Recheck the wall clock hourly so sleep and clock changes cannot defer a multi-day wake.
        let delay_secs = wake_at
            .saturating_sub(self.vm.hibernate_now())
            .clamp(0, 3_600) as u64;
        self.hibernation_wake_task = Some(cx.spawn_in(
            window,
            async move |this: WeakEntity<PostboxShell>, cx: &mut AsyncWindowContext| {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(delay_secs))
                    .await;
                let _ = this.update_in(cx, |shell, window, cx| {
                    shell.hibernation_wake_task = None;
                    shell.vm.wake_due_hibernations();
                    shell.sync_after_vm_change(window, cx);
                });
            },
        ));
    }

    pub fn view_model(&self) -> &PostboxViewModel {
        &self.vm
    }

    pub fn init_elapsed_ms(&self) -> u128 {
        self.init_elapsed_ms
    }

    pub(crate) fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    pub fn gpu_vram_bytes(&self) -> usize {
        self.gpu_textures.total_vram_bytes()
    }

    fn apply_sync_events(
        &mut self,
        events: Vec<SyncEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_selections_to_vm(cx);
        // A sync batch re-applies `vm.focus()`. If the view model drifted to the chat list while
        // the composer still holds focus, that would move typing into chat-list keys mid-word.
        if self.vm.focus() == FocusTarget::ChatList
            && self.composer.read(cx).focus_handle(cx).is_focused(window)
        {
            self.vm.set_focus(FocusTarget::Composer);
        }
        let mut total_prepended = 0usize;
        for ev in events {
            total_prepended += self.vm.apply_sync_event(ev);
        }
        if total_prepended > 0 {
            self.timeline_state.update(cx, |state, cx| {
                state.prepend(total_prepended, cx);
            });
        }
        self.sync_after_vm_change(window, cx);
    }

    fn sync_sidebar_cache(&mut self) {
        self.sidebar_rows_cache = self.vm.sidebar_rows();
        let row_h = self.vm.row_geometry().height;
        self.sidebar_item_sizes = Rc::new(vec![
            size(px(SIDEBAR_WIDTH_PX), px(row_h));
            self.sidebar_rows_cache.len()
        ]);
    }

    /// Refreshes the open chat's `DRAFT:` line in place while the user types, without cloning
    /// the other rows or making the sidebar list measure itself again. Returns whether the
    /// sidebar changed; past the preview's length limit it does not.
    fn update_selected_sidebar_draft_preview(&mut self) -> bool {
        let Some(ix) = self.vm.selected_chat_idx() else {
            return false;
        };
        let Some(chat) = self.vm.selected_chat() else {
            return false;
        };
        let cache_matches = self.sidebar_rows_cache.len() == self.vm.chats().len()
            && self
                .sidebar_rows_cache
                .get(ix)
                .is_some_and(|row| row.chat.key == chat.key);
        let next_preview = self
            .vm
            .draft_for_chat(&chat.key)
            .filter(|draft| !draft.text_body.is_empty())
            .map(postbox_core::Draft::sidebar_preview);
        if !cache_matches {
            self.sync_sidebar_cache();
            return true;
        }
        let row = &mut self.sidebar_rows_cache[ix];
        if row.draft_preview == next_preview {
            return false;
        }
        row.draft_preview = next_preview;
        true
    }

    /// Reads what the shell itself draws around one composer.
    fn composer_chrome(&self, target: ComposerTarget) -> ComposerChrome {
        let popup_open = self.vm.has_composer_popup_for(target);
        let dictating = self.vm.is_dictation_active();
        match target {
            ComposerTarget::Main => ComposerChrome {
                empty: self.vm.composer_text().is_empty(),
                radius: composer_card_radius_px(
                    !self.vm.staged_attachments().is_empty(),
                    self.vm.reply_preview_target().is_some(),
                    self.vm.composer_text(),
                ),
                popup_open,
                dictating,
            },
            ComposerTarget::Thread => ComposerChrome {
                empty: self
                    .vm
                    .thread_panel()
                    .is_none_or(|panel| panel.composer_text.is_empty()),
                radius: 0.0,
                popup_open,
                dictating,
            },
        }
    }

    /// Messages on screen in a timeline scrolled away from its newest row. At the tail the
    /// newest messages already are what is visible, so that timeline adds nothing.
    pub(crate) fn scrolled_to_messages(&self, cx: &App) -> Vec<&postbox_core::Message> {
        let thread_items: &[TimelineItem] = self
            .vm
            .thread_panel()
            .map_or(&[], |panel| panel.timeline_items.as_slice());
        let mut visible: Vec<&postbox_core::Message> = Vec::new();
        for (state, items) in [
            (&self.timeline_state, self.vm.timeline_items()),
            (&self.thread_timeline_state, thread_items),
        ] {
            let state = state.read(cx);
            if !state.is_scrolled_up() {
                continue;
            }
            let rows = items
                .iter()
                .skip(state.logical_scroll_top().item_ix)
                .take(SCROLLED_TO_ROWS);
            visible.extend(rows.filter_map(|item| match item {
                TimelineItem::MessageRow { message, .. } => Some(message.as_ref()),
                TimelineItem::DateDivider { .. } | TimelineItem::StagedReplyDraft { .. } => None,
            }));
        }
        visible
    }

    /// Decodes the media a scroll brought on screen, once per newly reached row.
    fn refresh_media_after_scroll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let anchors = [&self.timeline_state, &self.thread_timeline_state].map(|state| {
            let state = state.read(cx);
            state
                .is_scrolled_up()
                .then(|| state.logical_scroll_top().item_ix)
        });
        if anchors != self.media_scroll_anchors {
            self.media_scroll_anchors = anchors;
            self.refresh_visible_gpu_textures(window, cx);
        }
    }

    /// Decodes the avatars of sidebar rows that just came on screen.
    fn track_visible_sidebar_rows(
        &mut self,
        rows: &Range<usize>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // The list also renders row 0 alone every frame, only to measure its width.
        if rows.len() <= 1 || *rows == self.sidebar_visible_rows {
            return;
        }
        self.sidebar_visible_rows = rows.clone();
        cx.defer_in(window, |this, window, cx| {
            this.refresh_visible_gpu_textures(window, cx);
        });
    }

    fn sync_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        let voice_owns_keys = self.vm.voice_record_state().is_active()
            && !self.vm.palette_open()
            && !self.vm.shortcuts_open()
            && self.vm.lightbox().is_none()
            && self.vm.emoji_picker().is_none()
            && !self.vm.giphy_picker().is_open();
        let handle = if voice_owns_keys {
            self.voice_record_focus.clone()
        } else {
            match self.vm.focus() {
                FocusTarget::ChatList => self.sidebar_focus.clone(),
                FocusTarget::MessageList => self.message_list_focus.clone(),
                FocusTarget::Composer => self.composer.read(cx).focus_handle(cx),
                FocusTarget::ThreadComposer => self.thread_composer.read(cx).focus_handle(cx),
                FocusTarget::ThreadBroadcast => self.thread_broadcast_focus.clone(),
                FocusTarget::Palette => self.palette_state.read(cx).focus_handle(cx),
                FocusTarget::ShortcutsOverlay => self.root_focus.clone(),
                FocusTarget::Lightbox => self.lightbox_focus.clone(),
                FocusTarget::EmojiPicker => self.emoji_search_input.read(cx).focus_handle(cx),
                FocusTarget::GiphyPicker => self.giphy_search_input.read(cx).focus_handle(cx),
                FocusTarget::VideoPlayer => self.video_player_focus.clone(),
            }
        };
        // Every background sync batch lands here. Focusing the bare handle is a no-op when it
        // already holds focus, unlike the inputs' own `focus()`, which restarts the caret blink.
        handle.focus(window, cx);
    }

    /// M5.5 RAM diet: drops the previous chat's inline media and animated GIF textures when the
    /// selected chat changes, so only the active chat's media stays resident.
    pub(crate) fn evict_previous_chat_media(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let current = self.vm.selected_chat().map(|c| c.key.id.clone());
        let previous = self.resident_chat_id.clone();
        self.resident_chat_id = current.clone();
        let Some(previous_id) = previous.filter(|prev| current.as_deref() != Some(prev.as_str()))
        else {
            return 0;
        };
        // Milestone 6: leaving a chat stops the player and releases its frame + render stream.
        let active_chat = self.vm.selected_chat().map(|c| c.key.clone());
        self.vm.cleanup_video_player_for_chat(active_chat.as_ref());
        self.release_video_runtime(window, cx);
        self.inline_video_loops.clear();
        self.gpu_textures.evict_chat_media(&previous_id, window, cx)
    }

    /// M5.5 RAM diet idle/minimize trim: purges transient GPU textures, asks SQLite to release
    /// its page cache, and asks Windows to move reclaimable pages out of the working set.
    /// Returns the number of textures released.
    pub fn trim_memory_for_idle(&mut self, window: &mut Window, cx: &mut Context<Self>) -> usize {
        self.gif_timer_task = None;
        self.inline_video_loops.clear();
        self.memory_trim_count = self.memory_trim_count.saturating_add(1);
        let dropped = self.gpu_textures.purge_transient_textures(window, cx);
        let _ = self.vm.shrink_store_memory();
        if let Some(platform) = &self.memory_platform {
            let _ = platform.trim_process_working_set();
        }
        dropped
    }

    /// Working-set and private-commit telemetry, filled from `GetProcessMemoryInfo` on Windows.
    pub fn process_memory_stats(&self) -> postbox_platform::ProcessMemoryStats {
        self.memory_platform
            .as_ref()
            .and_then(|p| p.read_process_memory_stats().ok())
            .unwrap_or_default()
    }

    /// `postboxctl status` telemetry: frames rendered, working set, private commit, GPU texture
    /// bytes, and queued outbox rows for the active chat.
    pub fn telemetry_counters(&self) -> postbox_core::control::TelemetryCounters {
        let mem = self.process_memory_stats();
        postbox_core::control::TelemetryCounters {
            frames_rendered: self.frames_rendered,
            working_set_kb: mem.working_set_kb(),
            private_usage_kb: mem.private_usage_kb(),
            gpu_texture_bytes: self.gpu_textures.total_vram_bytes() as u64,
            pending_outbox: self.vm.outbox_for_chat().len() as u32,
        }
    }

    pub(crate) fn sync_after_vm_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let undo_scope = (
            self.vm.selected_chat().map(|c| c.key.clone()),
            self.vm.archive_undo_depth(),
        );
        if undo_scope != self.composer_undo_scope {
            self.composer_undo_scope = undo_scope;
            self.composer_dirty_for_undo = false;
            self.self_mention_name = self.vm.resolved_owner_name();
        }
        // A message menu acts on one loaded message: switching chats or losing the row closes it.
        if let Some(menu) = &self.message_menu
            && self
                .vm
                .loaded_message(&menu.chat, &menu.msg_id)
                .is_none_or(|msg| msg.deleted)
        {
            self.message_menu = None;
        }
        if self.vm.lightbox().is_some() {
            self.chat_menu = None;
            self.message_menu = None;
        } else {
            self.lightbox_menu = None;
        }
        // Switching chats closes the Beeper `+` composer menu: it belongs to one composer.
        if self.composer_menu_open {
            let current = self.vm.selected_chat().map(|c| c.key.id.clone());
            if current != self.composer_menu_chat {
                self.close_composer_menu();
            }
        }
        let theme = self.vm.theme();
        let scale = self.vm.font_scale();
        let scale_changed = scale != self.last_applied_scale;
        if theme != self.last_applied_theme || scale_changed {
            apply_postbox_theme(cx, theme, scale);
            self.last_applied_theme = theme;
            self.last_applied_scale = scale;
            if scale_changed {
                self.timeline_state.update(cx, |s, cx| s.remeasure(cx));
                self.thread_timeline_state
                    .update(cx, |s, cx| s.remeasure(cx));
            }
        }

        if self.vm.palette_open()
            && self.vm.palette_mode() == PaletteMode::HibernateTime
            && self.palette_state.read(cx).query(cx).as_ref() != self.vm.palette_query()
        {
            let query = self.vm.palette_query().to_owned();
            self.palette_state.update(cx, |state, cx| {
                state.set_query(query, window, cx);
            });
        }
        self.sync_sidebar_cache();
        if let Some(sel) = self.vm.selected_chat_idx() {
            self.sidebar_scroll
                .scroll_to_item(sel, ScrollStrategy::Nearest);
        }

        let reply_style = self.vm.chat_replies_fold();
        if reply_style != self.last_applied_reply_style {
            self.last_applied_reply_style = reply_style;
            self.timeline_state
                .update(cx, |state, cx| state.remeasure(cx));
        }
        // A staged reply can change its text, and so its height, without changing the row count.
        let staged_revision = self.vm.staged_reply_revision();
        if staged_revision != self.last_staged_reply_revision {
            self.last_staged_reply_revision = staged_revision;
            self.timeline_state.update(cx, |s, cx| s.remeasure(cx));
        }
        let new_timeline_len = self.vm.timeline_items().len();
        let scroll_latest = self.vm.take_scroll_to_latest_pending();
        let scroll_target = self.vm.take_scroll_to_timeline_index_pending();
        let current_len = self.timeline_state.read(cx).item_count();
        if current_len != new_timeline_len || scroll_latest || scroll_target.is_some() {
            self.timeline_state.update(cx, |state, cx| {
                let follow_tail = scroll_latest || !state.is_scrolled_up();
                let anchor = state.logical_scroll_top();
                // Another chat can have the same row count, so opening at the tail also resets.
                if current_len != new_timeline_len || scroll_latest {
                    state.reset(new_timeline_len, cx);
                }
                if let Some(item_ix) = scroll_target {
                    state.scroll_to_item(item_ix, cx);
                } else if follow_tail {
                    state.scroll_to_end(cx);
                } else {
                    state.scroll_to_offset(anchor, cx);
                }
            });
        }

        let new_thread_len = self
            .vm
            .thread_panel()
            .map(|p| p.timeline_items.len())
            .unwrap_or(0);
        let thread_scroll_target = self.vm.take_scroll_to_thread_timeline_index_pending();
        let current_thread_len = self.thread_timeline_state.read(cx).item_count();
        if current_thread_len != new_thread_len || thread_scroll_target.is_some() {
            self.thread_timeline_state.update(cx, |state, cx| {
                if current_thread_len != new_thread_len {
                    state.reset(new_thread_len, cx);
                }
                if let Some(item_ix) = thread_scroll_target {
                    state.scroll_to_item(item_ix, cx);
                } else if new_thread_len > 0 {
                    state.scroll_to_end(cx);
                }
            });
        }

        // Sync main & thread composer text and pending UTF-8 selection (e.g., dictation interim/final/Esc restore).
        self.applying_dictation_sync = true;
        let wanted_composer = self.vm.composer_text().to_owned();
        if self.composer.read(cx).value().as_ref() != wanted_composer.as_str() {
            self.composer.update(cx, |input, cx| {
                input.set_value(wanted_composer, window, cx);
            });
        }
        if let Some(sel) = self.vm.take_pending_composer_selection() {
            self.composer.update(cx, |input, cx| {
                input.set_selected_range(sel, cx);
            });
        }

        let wanted_thread_composer = self
            .vm
            .thread_panel()
            .map(|p| p.composer_text.clone())
            .unwrap_or_default();
        if self.thread_composer.read(cx).value().as_ref() != wanted_thread_composer.as_str() {
            self.thread_composer.update(cx, |input, cx| {
                input.set_value(wanted_thread_composer, window, cx);
            });
        }
        if let Some(sel) = self.vm.take_pending_thread_selection() {
            self.thread_composer.update(cx, |input, cx| {
                input.set_selected_range(sel, cx);
            });
        }
        self.applying_dictation_sync = false;

        if let Some(picker) = self.vm.emoji_picker() {
            let wanted = picker.query.as_str();
            if self.emoji_search_input.read(cx).value().as_ref() != wanted {
                let wanted_owned = wanted.to_owned();
                self.emoji_search_input.update(cx, |input, cx| {
                    input.set_value(wanted_owned, window, cx);
                });
            }
        }
        if self.vm.giphy_picker().is_open() {
            let wanted = self.vm.giphy_picker().query.as_str();
            if self.giphy_search_input.read(cx).value().as_ref() != wanted {
                let wanted_owned = wanted.to_owned();
                self.giphy_search_input.update(cx, |input, cx| {
                    input.set_value(wanted_owned, window, cx);
                });
            }
        }

        if let Some(chat) = self.vm.take_attachment_picker_request() {
            match postbox_platform::pick_attachment_file() {
                Ok(Some(path)) => {
                    self.vm.stage_picked_attachment(&chat, path);
                }
                Ok(None) => {}
                Err(_) => self.vm.set_status_notice("Could not open the file picker"),
            }
        }
        if let Some(path) = self.vm.take_pending_external_video_path() {
            let video = crate::desktop_m6::ExternalMedia::Video;
            let notice = if (self.external_launcher)(&path, video).is_ok() {
                "Opened video externally"
            } else {
                "Windows could not open the video"
            };
            self.vm.set_status_notice(notice);
        }
        if let Some((path, name)) = self.vm.take_pending_external_document() {
            let doc = crate::desktop_m6::ExternalMedia::Document;
            let notice = match (self.external_launcher)(&path, doc) {
                Ok(()) => format!("Opened {name}"),
                Err(postbox_platform::PlatformError::InvalidPath) => {
                    format!("This file type cannot open outside Postbox: {name}")
                }
                Err(_) => format!("Could not open {name}"),
            };
            self.vm.set_status_notice(notice);
        }
        if let Some(url) = self.vm.take_pending_external_url() {
            cx.open_url(&url);
        }

        self.refresh_visible_gpu_textures(window, cx);
        // `Ctrl+K > Play video inline` queues an open request; answer it here.
        if let Some(msg_id) = self.vm.take_pending_video_open() {
            self.open_video_player_for(&msg_id, window, cx);
        }
        if !self.vm.video_player_is_open() {
            self.release_video_runtime(window, cx);
        }
        self.sync_video_player_timer(window, cx);
        self.sync_dictation_meter_timer(window, cx);
        self.sync_reaction_retry_timer(window, cx);
        self.sync_hibernation_wake_timer(window, cx);
        self.sync_focus(window, cx);

        let title = self.vm.window_title();
        if title != self.last_window_title {
            window.set_window_title(&title);
            self.last_window_title = title;
        }

        if let Some(text) = self.vm.take_pending_clipboard_text() {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
        }
        if let Some(path) = self.vm.take_pending_clipboard_image() {
            self.write_image_path_to_clipboard(&path, cx);
        }

        if self.vm.quit_requested() {
            self.gpu_textures.clear_all(window, cx);
            self.record_clean_exit();
            cx.quit();
        }

        // Milestone 7: the `Ctrl+K` update commands, both run off the UI thread.
        if self.vm.take_update_check_request() {
            self.start_update_cycle(cx, true);
        }
        if self.vm.take_update_restart_request() {
            self.request_update_restart(window, cx);
        }

        cx.notify();
    }

    fn write_image_path_to_clipboard(&mut self, path: &Path, cx: &mut Context<Self>) {
        match postbox_media::lightbox::encode_image_for_clipboard(path) {
            Ok(payload) => {
                let image =
                    gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, payload.png_bytes);
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_image(&image));
                #[cfg(all(target_os = "windows", not(test)))]
                if let Err(err) = postbox_platform::write_image_to_windows_clipboard(
                    image.bytes(),
                    &payload.dib_bytes,
                ) {
                    eprintln!("postbox: windows clipboard image write failed: {err}");
                }
            }
            Err(_) => {
                self.vm.set_status_notice("Could not copy image");
                self.vm.set_lightbox_notice("Could not copy image");
            }
        }
    }

    fn open_palette_mode(
        &mut self,
        mode: PaletteMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chat_menu = None;
        self.message_menu = None;
        self.close_composer_menu();
        match mode {
            PaletteMode::Normal => self.vm.open_palette(),
            PaletteMode::SearchChats => self.vm.open_search_palette(),
            PaletteMode::SortViews => self.vm.open_sort_views_palette(),
            PaletteMode::Links => self.vm.open_links_palette(),
            PaletteMode::HibernateTime => {
                self.vm.hibernate_selected_chat();
            }
        }
        self.palette_state.update(cx, |state, cx| {
            state.set_query("", window, cx);
        });
        self.sync_after_vm_change(window, cx);
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.vm.close_palette();
        self.sync_after_vm_change(window, cx);
    }

    pub(crate) fn sync_selections_to_vm(&mut self, cx: &App) {
        let main_sel = self.composer.read(cx).selected_range();
        let thread_sel = self.thread_composer.read(cx).selected_range();
        self.vm.set_composer_selection(main_sel);
        self.vm.set_thread_selection(thread_sel);
    }

    fn insert_pasted_text_into_composer(
        &mut self,
        in_thread: bool,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if in_thread {
            self.thread_composer.update(cx, |input, cx| {
                input.replace(text, window, cx);
            });
            let (value, sel) = {
                let st = self.thread_composer.read(cx);
                (st.value().to_string(), st.selected_range())
            };
            self.vm.set_thread_selection(sel);
            self.vm.set_thread_composer_text(value);
        } else {
            self.composer.update(cx, |input, cx| {
                input.replace(text, window, cx);
            });
            let (value, sel) = {
                let st = self.composer.read(cx);
                (st.value().to_string(), st.selected_range())
            };
            let caret = sel.end;
            self.vm.set_composer_selection(sel);
            self.vm.set_composer_text_with_caret(value, caret);
        }
        self.sync_sidebar_cache();
        cx.notify();
    }

    fn handle_composer_paste(
        &mut self,
        in_thread: bool,
        raw_text: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !in_thread {
            let plat = NativePlatform::default();
            let mut payload = plat
                .read_paste_payload()
                .unwrap_or(postbox_platform::ClipboardPayload::Empty);
            if matches!(payload, postbox_platform::ClipboardPayload::Empty)
                && cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .is_some()
            {
                payload = postbox_platform::ClipboardPayload::Text;
            }
            if !matches!(
                self.vm.handle_paste_clipboard_payload(payload),
                PasteStageResult::PropagateTextPaste
            ) {
                self.sync_after_vm_change(window, cx);
                return;
            }
        }

        let Some(raw) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            if !raw_text {
                cx.propagate();
            }
            return;
        };
        if raw.is_empty() {
            if !raw_text {
                cx.propagate();
            }
            return;
        }
        if raw_text {
            self.insert_pasted_text_into_composer(in_thread, raw, window, cx);
            return;
        }
        let provider = if in_thread {
            self.vm.thread_panel().map(|p| p.chat.provider)
        } else {
            self.vm.selected_chat().map(|c| c.key.provider)
        };
        if let Some(provider) = provider {
            let normalized = raw.replace("\r\n", "\n");
            let converted = convert_markdown_for_provider(&normalized, provider);
            if converted != normalized {
                self.insert_pasted_text_into_composer(in_thread, converted, window, cx);
                return;
            }
        }
        cx.propagate();
    }

    pub(crate) fn refresh_deepgram_key_availability(&mut self) {
        if !self.vm.deepgram_key_available() {
            let plat = NativePlatform::default();
            if let postbox_platform::ApiKeyOutcome::Ready(_) =
                postbox_platform::discover_cohere_api_key_from_system(&plat, &plat)
            {
                self.vm.set_deepgram_key_available(true);
            }
        }
    }

    pub(crate) fn refresh_giphy_key_availability(&mut self) {
        if !self.vm.giphy_key_available() {
            let plat = NativePlatform::default();
            if let postbox_platform::GiphyKeyOutcome::Ready(_) =
                postbox_platform::discover_giphy_api_key_from_system(&plat, &plat)
            {
                self.vm.set_giphy_key_available(true);
            }
        }
    }

    fn execute_palette_index(
        &mut self,
        index: IndexPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_selections_to_vm(cx);
        self.vm
            .execute_palette_section_row(index.section, index.row);
        if self.vm.palette_open() {
            self.palette_state.update(cx, |state, cx| {
                state.set_query("", window, cx);
            });
        }
        self.sync_after_vm_change(window, cx);
    }

    /// Points the palette list widget at the view model's selected row, so a `Ctrl+J`/`Ctrl+K`
    /// move repaints the same row the view model will act on.
    fn sync_palette_widget_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.vm.palette_open() || self.palette_state.read(cx).matched_count() == 0 {
            return;
        }
        let Some((section, row)) = self.vm.palette_selected_section_row() else {
            return;
        };
        let target = IndexPath::new(row).section(section);
        self.palette_state.update(cx, |state, cx| {
            state.set_selected_index(Some(target), window, cx);
        });
    }

    fn dispatch_vm_action(
        &mut self,
        action: PbAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.vm.reset_chords();
        match action {
            PbAction::OpenPalette => self.open_palette_mode(PaletteMode::Normal, window, cx),
            PbAction::SearchChats => self.open_palette_mode(PaletteMode::SearchChats, window, cx),
            PbAction::OpenLinksAndMedia => self.open_palette_mode(PaletteMode::Links, window, cx),
            PbAction::PageUpMessages => {
                let at_scroll_top = self.timeline_state.read(cx).logical_scroll_top().item_ix == 0;
                if at_scroll_top || self.vm.selected_message_idx() == Some(0) {
                    self.vm.request_older_messages();
                }
                let now = self.now_ms();
                self.vm.handle_action(PbAction::PageUpMessages, now);
                self.sync_after_vm_change(window, cx);
            }
            PbAction::MoveViewUp | PbAction::MoveViewDown => {
                let moved = if matches!(action, PbAction::MoveViewUp) {
                    self.vm.palette_move_view_up()
                } else {
                    self.vm.palette_move_view_down()
                };
                if moved {
                    self.sync_palette_widget_selection(window, cx);
                }
                self.sync_after_vm_change(window, cx);
            }
            // `Ctrl+J`/`Ctrl+K`/`Ctrl+N`/`Ctrl+P` walk the open list whatever its mode, so they
            // use the list's own cursor rather than the sort-views account reorder.
            PbAction::PaletteNext => {
                self.vm.palette_next();
                self.sync_palette_widget_selection(window, cx);
                self.sync_after_vm_change(window, cx);
            }
            PbAction::PalettePrev => {
                self.vm.palette_prev();
                self.sync_palette_widget_selection(window, cx);
                self.sync_after_vm_change(window, cx);
            }
            // Recording and dictation capture the microphone, so every action path (tests,
            // future bindings) must honour the same inactive-window guard as the keystroke path.
            PbAction::ZoomInLightbox => self.apply_lightbox_zoom(action, window, cx),
            PbAction::ZoomOutLightbox => self.apply_lightbox_zoom(action, window, cx),
            PbAction::ResetLightboxZoom => self.apply_lightbox_zoom(action, window, cx),
            PbAction::DownloadLightboxImage => self.download_lightbox_image_ui(cx),
            PbAction::ToggleVoiceRecord => {
                if self.vm.toggle_voice_recording(window.is_window_active()) {
                    self.sync_after_vm_change(window, cx);
                }
            }
            PbAction::ToggleDictation => {
                self.sync_selections_to_vm(cx);
                self.refresh_deepgram_key_availability();
                if self.vm.toggle_dictation(window.is_window_active()) {
                    self.sync_after_vm_change(window, cx);
                }
            }
            other => {
                let now = self.now_ms();
                self.vm.handle_action(other, now);
                self.sync_after_vm_change(window, cx);
            }
        }
    }

    fn is_text_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.composer.read(cx).focus_handle(cx).is_focused(window)
            || self
                .thread_composer
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .emoji_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .giphy_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .palette_state
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
    }

    fn copy_window_text_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let selected = gpui_kit::base::TextSelection::selected_text(window, cx);
        if selected.is_empty() {
            return false;
        }
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(selected));
        self.vm.set_status_notice("Selection copied");
        cx.notify();
        true
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let now = self.now_ms();

        if self.vm.lightbox().is_some() {
            if (mods.control || mods.platform)
                && !mods.alt
                && !mods.shift
                && key.eq_ignore_ascii_case("c")
            {
                self.lightbox_menu = None;
                self.copy_lightbox_image_ui(window, cx);
                return;
            }
            if !mods.control && !mods.alt && !mods.platform && !mods.shift {
                if key.eq_ignore_ascii_case("s") {
                    self.lightbox_menu = None;
                    self.download_lightbox_image_ui(cx);
                    return;
                }
                if key.eq_ignore_ascii_case("o") {
                    self.lightbox_menu = None;
                    self.open_lightbox_externally_ui(cx);
                    return;
                }
            }
        }

        let copy_chord = (mods.control || mods.platform)
            && !mods.alt
            && !mods.shift
            && key.eq_ignore_ascii_case("c");
        if copy_chord && !self.is_text_input_focused(window, cx) {
            if self.copy_window_text_selection(window, cx) {
                cx.stop_propagation();
                return;
            }
            self.dispatch_vm_action(PbAction::SmartCopy, window, cx);
            cx.stop_propagation();
            return;
        }

        // Milestone 6: while the inline player is open, `Space` plays/pauses, `M` mutes, `F`
        // toggles fullscreen and `+`/`-`/`0` resize, mirroring every desktop video player.
        // `F11`/`Esc` come from the keymap.
        if self.vm.video_player_is_open()
            && self.vm.focus() == FocusTarget::VideoPlayer
            && !mods.control
            && !mods.alt
            && !mods.platform
        {
            match key {
                "space" => {
                    self.toggle_video_play_pause_ui(window, cx);
                    return;
                }
                "m" if !mods.shift => {
                    self.toggle_video_mute_ui(cx);
                    return;
                }
                "f" if !mods.shift => {
                    self.toggle_video_fullscreen_ui(window, cx);
                    return;
                }
                "+" | "=" => {
                    self.resize_video_player_ui(VideoSizeStep::Larger, window, cx);
                    return;
                }
                "-" => {
                    self.resize_video_player_ui(VideoSizeStep::Smaller, window, cx);
                    return;
                }
                "0" => {
                    self.resize_video_player_ui(VideoSizeStep::Reset, window, cx);
                    return;
                }
                _ => {}
            }
        }

        // Alt+G, Alt+G jump-to-latest chord
        if mods.alt
            && !mods.control
            && !mods.shift
            && !mods.platform
            && key.eq_ignore_ascii_case("g")
        {
            self.vm.reset_inbox_chord();
            self.vm.handle_alt_g(now, event.is_held);
            self.sync_after_vm_change(window, cx);
            return;
        }

        self.vm.reset_latest_chord();

        let mods_active = mods.control || mods.alt || mods.platform || mods.shift;
        if !mods_active && key.len() == 1 {
            if let Some(ch) = key.chars().next()
                && self
                    .vm
                    .handle_inbox_chord_key(ch, now, event.is_held, false)
            {
                self.sync_after_vm_change(window, cx);
            }
        } else {
            self.vm.reset_inbox_chord();
        }
    }

    /// 48px sidebar header holding the pill search field, straight from the wireframe.
    fn render_sidebar_header(&self, p: &ShadcnPalette, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("chat-sidebar-header")
            .test_support()
            .h(px(HEADER_HEIGHT_PX))
            .flex_shrink_0()
            .px_3()
            .border_b_1()
            .border_color(rgb(p.border))
            .flex()
            .items_center()
            .child(
                div()
                    .id("sidebar-search-btn")
                    .test_support()
                    .aria_label("Search chats")
                    .w_full()
                    .h(px(32.0))
                    .px_3()
                    .rounded_full()
                    .bg(rgb(p.secondary))
                    .border_1()
                    .border_color(rgb(p.border))
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(p.muted)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_palette_mode(PaletteMode::SearchChats, window, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .text_color(rgb(p.muted_foreground))
                                    .child(gpui_kit::component::Icon::new(
                                        gpui_kit::component::IconName::Search,
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(TYPE_TIME_PX))
                                    .text_color(rgb(p.muted_foreground))
                                    .child("Search chats"),
                            ),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .rounded_full()
                            .border_1()
                            .border_color(rgb(p.border))
                            .text_size(px(10.0))
                            .text_color(rgb(p.muted_foreground))
                            .child("Ctrl K"),
                    ),
            )
            .into_any_element()
    }

    /// Circular 28px header icon button.
    fn render_header_icon_button(
        &self,
        p: &ShadcnPalette,
        spec: HeaderButtonSpec,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let HeaderButtonSpec { id, label, icon } = spec;
        div()
            .id(id)
            .test_support()
            .aria_label(label)
            .w(px(HEADER_ICON_BUTTON_PX))
            .h(px(HEADER_ICON_BUTTON_PX))
            .flex_shrink_0()
            .rounded_full()
            .bg(rgb(p.secondary))
            .border_1()
            .border_color(rgb(p.border))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(TYPE_TIME_PX))
            .text_color(rgb(p.foreground))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(p.muted)))
            .on_click(cx.listener(move |this, _, window, cx| {
                on_click(this, window, cx);
            }))
            .child(
                div()
                    .text_size(px(14.0))
                    .child(gpui_kit::component::Icon::new(icon)),
            )
            .into_any_element()
    }

    /// One circular rail item: dark container, left active pill bar, optional corner sub-label.
    fn render_rail_item(
        &self,
        p: &ShadcnPalette,
        spec: RailItemSpec,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let RailItemSpec {
            id,
            label,
            sublabel,
            is_active,
            icon,
            key,
        } = spec;
        let mut circle = div()
            .w(px(RAIL_ITEM_PX))
            .h(px(RAIL_ITEM_PX))
            .rounded_full()
            .overflow_hidden()
            .border_1()
            .border_color(rgb(if is_active { p.ring } else { p.border }))
            .bg(rgb(if is_active { p.accent } else { p.secondary }))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(TYPE_LABEL_PX))
            .text_color(rgb(if is_active {
                p.foreground
            } else {
                p.muted_foreground
            }));
        let hibernated = self.vm.accounts().iter().any(|account| {
            account.view_key() == key
                && self
                    .vm
                    .hibernation_for_account(account.provider, &account.account_id)
                    .is_some()
        });
        if hibernated {
            circle = circle.opacity(0.55);
        }
        match icon {
            Some(icon) => {
                circle = circle.child(icon);
            }
            None => {
                circle = circle.child(label);
            }
        }

        let mut item = div()
            .id(id)
            .test_support()
            .relative()
            .w(px(RAIL_ITEM_PX))
            .h(px(RAIL_ITEM_PX))
            .flex_shrink_0()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                if key == "all" {
                    this.vm.switch_to_combined_inbox();
                } else {
                    this.vm.switch_to_view_key(&key);
                }
                if this.vm.selected_chat().is_some() {
                    this.vm.set_focus(FocusTarget::Composer);
                }
                this.sync_after_vm_change(window, cx);
            }));

        if is_active {
            item = item.child(
                div()
                    .id(SharedString::from("rail-active-bar"))
                    .test_support()
                    .absolute()
                    .top(px(7.0))
                    .bottom(px(7.0))
                    .left(px(-((VIEW_RAIL_WIDTH_PX - RAIL_ITEM_PX) / 2.0)))
                    .w(px(RAIL_INDICATOR_WIDTH_PX))
                    .rounded_full()
                    .bg(rgb(p.foreground)),
            );
        }

        item = item.child(circle);

        if let Some(sublabel) = sublabel {
            item = item.child(
                div()
                    .id(SharedString::from("rail-sublabel"))
                    .test_support()
                    .absolute()
                    .bottom(px(-3.0))
                    .right(px(-3.0))
                    .min_w(px(13.0))
                    .h(px(13.0))
                    .px(px(3.0))
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(p.sidebar))
                    .bg(rgb(p.accent))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(8.0))
                    .text_color(rgb(p.foreground))
                    .child(sublabel),
            );
        }

        item.into_any_element()
    }

    fn render_view_rail(&self, p: &ShadcnPalette, cx: &mut Context<Self>) -> AnyElement {
        let active_is_inbox = matches!(
            self.vm.active_view(),
            Some(postbox_core::ViewTab::CombinedInbox)
        );
        let accounts = self.vm.accounts().to_vec();
        let sublabels = rail_sublabels(&accounts);
        let active_view_key = self
            .vm
            .active_view()
            .map(postbox_core::ViewTab::view_key)
            .unwrap_or_default();

        let mut rail = div()
            .id("view-rail")
            .test_support()
            .w(px(VIEW_RAIL_WIDTH_PX))
            .h_full()
            .bg(rgb(p.sidebar))
            .border_r_1()
            .border_color(rgb(p.border))
            .flex()
            .flex_col()
            .items_center()
            .py_3()
            .gap_2p5()
            .child(self.render_rail_item(
                p,
                RailItemSpec {
                    id: SharedString::from("view-tab-inbox"),
                    label: "All".to_owned(),
                    sublabel: None,
                    is_active: active_is_inbox,
                    icon: None,
                    key: "all".to_owned(),
                },
                cx,
            ));

        for (idx, account) in accounts.into_iter().enumerate() {
            let key = account.view_key();
            let is_active = key == active_view_key;
            let element_id = SharedString::from(format!("view-tab-{}", idx + 2));

            let decoded_ws_icon = if account.provider == Provider::Slack {
                self.vm
                    .workspace_icon_path_for(&account.account_id)
                    .and_then(|path| {
                        self.gpu_textures
                            .peek(&workspace_icon_tex_key(&account.account_id, path))
                            .and_then(|e| e.frame_at(0))
                    })
            } else {
                None
            };

            let label = if account.provider == Provider::Slack {
                postbox_media::avatar::avatar_initial(&account.label)
            } else {
                rail_provider_badge(account.provider).to_owned()
            };

            let icon = decoded_ws_icon.map(|frame| {
                img(frame)
                    .w(px(RAIL_ITEM_PX))
                    .h(px(RAIL_ITEM_PX))
                    .object_fit(ObjectFit::Cover)
                    .rounded_full()
                    .into_any_element()
            });

            rail = rail.child(self.render_rail_item(
                p,
                RailItemSpec {
                    id: element_id,
                    label,
                    sublabel: sublabels.get(idx).cloned().flatten(),
                    is_active,
                    icon,
                    key,
                },
                cx,
            ));
        }

        rail.into_any_element()
    }

    fn render_chat_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.sidebar_rows_cache.get(ix) else {
            return div().into_any_element();
        };
        let p = ShadcnPalette::for_choice(self.vm.theme());
        let geom = self.vm.row_geometry();

        let row_bg = if row.active { p.accent } else { p.sidebar };
        let title_color = if row.chat.is_archived() {
            archived_row_color(p.foreground, row_bg)
        } else {
            p.foreground
        };
        let preview_color = if row.draft_preview.is_some() {
            p.draft_color(row_bg)
        } else if row.chat.is_archived() {
            archived_text_color(p.muted_foreground, row_bg)
        } else {
            p.muted_foreground
        };
        let preview_text = row
            .draft_preview
            .clone()
            .unwrap_or_else(|| row.chat.last_msg_preview.clone());

        let mut top_line = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_1()
            .w_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .flex_1()
                    .overflow_hidden()
                    .when_some(row.slot_badge, |el, slot| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("ctrl-badge-{slot}")))
                                .test_support()
                                .child(slot_kbd_badge(slot)),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(geom.name_font_px))
                            .text_color(rgb(title_color))
                            .truncate()
                            .child(row.chat.title.clone()),
                    ),
            )
            .child(
                div()
                    .text_size(px(geom.time_font_px))
                    .text_color(rgb(p.muted_foreground))
                    .child(format_time_hm(&row.chat.last_msg_ts)),
            );

        if row.chat.pinned {
            top_line = top_line.child(
                div()
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child("Pin"),
            );
        }

        let mut bottom_line = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .w_full()
            .child(
                div()
                    .flex_1()
                    .text_size(px(geom.preview_font_px))
                    .text_color(rgb(preview_color))
                    .truncate()
                    .child(preview_text),
            );

        if let Some(archive_label) = row.archive_status.label() {
            bottom_line = bottom_line.child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded(px(RADIUS_CHIP_PX))
                    .bg(rgb(p.muted))
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child(archive_label),
            );
        }

        if row.staged_reply_count > 0 {
            bottom_line = bottom_line.child(
                div()
                    .id(SharedString::from(format!("chat-staged-drafts-{ix}")))
                    .test_support()
                    .flex_shrink_0()
                    .px_1p5()
                    .rounded(px(RADIUS_CHIP_PX))
                    .bg(rgb(p.primary))
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.primary_foreground))
                    .child(staged_drafts_label(row.staged_reply_count)),
            );
        }

        if row.chat.unread_count > 0 {
            bottom_line = bottom_line.child(
                div()
                    .id(SharedString::from(format!("chat-unread-{ix}")))
                    .test_support()
                    .px_1p5()
                    .rounded(px(RADIUS_CHIP_PX))
                    .bg(rgb(p.muted))
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child(row.chat.unread_count.to_string()),
            );
        }

        let avatar_px = SIDEBAR_AVATAR_PX.min(geom.height - geom.padding * 2.0);
        let channel = is_slack_channel(&row.chat);
        let avatar_el = if let Some(path) = self.vm.avatar_path_for(&row.chat.key)
            && let Some(entry) = self.gpu_textures.peek(&avatar_tex_key(&row.chat.key, path))
            && let Some(frame) = entry.frame_at(0)
        {
            div()
                .id(SharedString::from(format!("chat-avatar-img-{ix}")))
                .test_support()
                .w(px(avatar_px))
                .h(px(avatar_px))
                .flex_shrink_0()
                .rounded_full()
                .overflow_hidden()
                .child(
                    img(frame)
                        .w(px(avatar_px))
                        .h(px(avatar_px))
                        .object_fit(ObjectFit::Cover)
                        .rounded_full(),
                )
                .into_any_element()
        } else {
            let color_hex = postbox_media::avatar::SENDER_PALETTE_HEX
                [postbox_media::avatar::sender_color_index(&row.chat.key.id, &row.chat.title)];
            let glyph = if channel {
                "#".to_owned()
            } else {
                postbox_media::avatar::avatar_initial(&row.chat.title)
            };
            div()
                .id(SharedString::from(format!("chat-avatar-fallback-{ix}")))
                .test_support()
                .w(px(avatar_px))
                .h(px(avatar_px))
                .flex_shrink_0()
                .rounded_full()
                .bg(rgb(color_hex))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px((avatar_px * 0.44).clamp(11.0, 16.0)))
                .text_color(rgb(0xFFFFFF))
                .child(glyph)
                .into_any_element()
        };

        let menu_key = row.chat.key.clone();

        let badge_px = SIDEBAR_PROVIDER_BADGE_PX;
        let avatar_el = div()
            .id(SharedString::from(format!("chat-avatar-{ix}")))
            .test_support()
            .relative()
            .w(px(avatar_px))
            .h(px(avatar_px))
            .flex_shrink_0()
            .child(avatar_el)
            .child(
                div()
                    .id(SharedString::from(format!("chat-provider-badge-{ix}")))
                    .test_support()
                    .absolute()
                    .bottom(px(-2.0))
                    .right(px(-2.0))
                    .w(px(badge_px))
                    .h(px(badge_px))
                    .rounded_full()
                    .border_2()
                    .border_color(rgb(row_bg))
                    .bg(rgb(sidebar_provider_color(row.chat.key.provider)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(7.0))
                    .text_color(rgb(0xFFFFFF))
                    .child(sidebar_provider_glyph(row.chat.key.provider)),
            )
            .into_any_element();

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(SharedString::from(format!("chat-row-{ix}")))
                    .test_support()
                    .h(px(geom.height))
                    .px_3()
                    .py(px(geom.padding))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2p5()
                    .bg(rgb(row_bg))
                    .hover(|style| style.bg(rgb(p.accent)))
                    .when(row.bulk_selected, |el| {
                        el.border_1().border_color(rgb(p.ring))
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.vm.select_chat_index(ix);
                        this.vm.set_focus(FocusTarget::Composer);
                        this.sync_after_vm_change(window, cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            if this.vm.prepare_chat_menu_target(&menu_key) {
                                this.vm.set_focus(FocusTarget::ChatList);
                            }
                            this.close_composer_menu();
                            this.message_menu = None;
                            this.chat_menu = Some(ChatContextMenu {
                                key: menu_key.clone(),
                                position: event.position,
                            });
                            this.sync_after_vm_change(window, cx);
                        }),
                    )
                    .child(avatar_el)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .justify_center()
                            .child(top_line)
                            .child(bottom_line),
                    ),
            )
            .into_any_element()
    }

    /// Thumbnail for a quote card: the photo or video frame, a muted tile while it is still
    /// loading, or nothing when the quoted message has no picture to show.
    fn render_quote_thumb(
        &self,
        quoted: &postbox_core::Message,
        p: &ShadcnPalette,
        ix: usize,
        id_prefix: &str,
    ) -> Option<AnyElement> {
        let chat = &quoted.chat;
        let frame = if let Some(media_id) = self.vm.quoted_visual_media_id(quoted) {
            self.vm.media_path_for(chat, &media_id).and_then(|path| {
                let key = inline_media_tex_key(&chat.id, &media_id, path);
                self.gpu_textures.peek(&key)?.frame_at(self.gif_tick)
            })
        } else if !quoted.deleted && is_video_message(quoted) {
            let state = self.vm.video_thumb_state(chat, &quoted.msg_id)?;
            let VideoThumbState::Ready(thumb) = state else {
                return None;
            };
            let key = video_thumb_tex_key(&chat.id, &quoted.msg_id, &thumb.path);
            self.gpu_textures.peek(&key).and_then(|e| e.frame_at(0))
        } else {
            return None;
        };
        let tile = div()
            .w(px(QUOTE_THUMB_PX))
            .h(px(QUOTE_THUMB_PX))
            .flex_shrink_0()
            .rounded(px(QUOTE_THUMB_RADIUS_PX));
        Some(match frame {
            Some(frame) => tile
                .id(SharedString::from(format!("{id_prefix}-quote-thumb-{ix}")))
                .test_support()
                .overflow_hidden()
                .child(
                    img(frame)
                        .w(px(QUOTE_THUMB_PX))
                        .h(px(QUOTE_THUMB_PX))
                        .object_fit(ObjectFit::Cover)
                        .rounded(px(QUOTE_THUMB_RADIUS_PX)),
                )
                .into_any_element(),
            None => tile
                .id(SharedString::from(format!(
                    "{id_prefix}-quote-thumb-placeholder-{ix}"
                )))
                .test_support()
                .bg(rgb(p.muted))
                .border_1()
                .border_color(rgb(p.border))
                .flex()
                .items_center()
                .justify_center()
                .text_color(rgb(p.muted_foreground))
                .child(small_icon(IconName::Image))
                .into_any_element(),
        })
    }

    fn render_timeline_item(
        &self,
        item: &TimelineItem,
        id_prefix: &str,
        ix: usize,
        shell: Entity<Self>,
        pane_width: f32,
    ) -> AnyElement {
        let p = ShadcnPalette::for_choice(self.vm.theme());
        let scale = self.vm.font_scale().percent();
        let body_px = scaled_px(BASE_FONT_PX, scale);
        let time_px = scaled_px(TYPE_TIME_PX, scale);
        let label_px = scaled_px(TYPE_LABEL_PX, scale);
        // A Slack thread panel stays flat and never borrows the WhatsApp bubble, whatever the
        // main timeline's fold toggle says.
        let slack_style = uses_flat_slack_rows(
            id_prefix,
            self.vm.chat_replies_fold(),
            match item {
                TimelineItem::MessageRow { message, .. } => message.chat.provider,
                TimelineItem::StagedReplyDraft { draft, .. } => draft.chat.provider,
                TimelineItem::DateDivider { .. } => Provider::Slack,
            },
        );
        // A thread row is a narrow column: its media, cards and quote strips must stay inside it.
        let narrow = id_prefix == "thread";
        let beside_bubble = !slack_style && !narrow && pane_width >= CHAT_COLUMN_MAX_WIDTH_PX;
        // The Slack hover bar sits outside the column, to its right, when the pane leaves room.
        let slack_bar_outside =
            slack_style && !narrow && pane_width >= SLACK_BAR_OUTSIDE_MIN_PANE_PX;
        let bar_outside = beside_bubble || slack_bar_outside;

        match item {
            TimelineItem::StagedReplyDraft {
                draft,
                target_sender,
                target_snippet,
            } => {
                let label = match (target_sender, target_snippet) {
                    (Some(sender), Some(snippet)) => {
                        format!("AI draft reply to {sender}: {snippet}")
                    }
                    _ => "AI draft reply".to_owned(),
                };
                self.render_staged_reply_card(draft, label, shell)
            }

            TimelineItem::DateDivider { date_label } => {
                // A hairline that runs to the trailing edge, never a floating pill.
                let mut divider = div()
                    .id(SharedString::from(format!("{id_prefix}-date-{ix}")))
                    .test_support()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .pt(px(if slack_style { 8.0 } else { 6.0 }))
                    .pb(px(4.0))
                    // The date divider sits on the same centred column as the rows, so its
                    // label and its hairline never disagree with the messages below it.
                    .when(!narrow, |el| {
                        el.max_w(px(CHAT_COLUMN_MAX_WIDTH_PX)).mx_auto()
                    });
                divider = if narrow {
                    if slack_style {
                        divider
                            // The scroller row already insets every child by 12px.
                            .pl(px(SLACK_TEXT_INSET_PX - MESSAGE_SCROLLER_ROW_INSET_PX))
                            .pr(px(TIMELINE_ROW_INSET_PX))
                    } else {
                        divider.px(px(TIMELINE_ROW_INSET_PX))
                    }
                } else if slack_style {
                    // Land the label on the message text column inside the centred 920px row:
                    // 16px of row padding plus the avatar and its gap.
                    divider.pl(px(16.0 + SLACK_AVATAR_GUTTER_PX)).pr_4()
                } else {
                    divider.px_4()
                };
                divider
                    .child(
                        div()
                            .id(SharedString::from(format!("{id_prefix}-date-label-{ix}")))
                            .test_support()
                            .flex_shrink_0()
                            .text_size(px(label_px))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(rgb(p.muted_foreground))
                            .child(date_label.clone()),
                    )
                    .child(div().flex_1().h(px(1.0)).bg(rgb(p.border)))
                    .into_any_element()
            }

            TimelineItem::MessageRow {
                message,
                grouped_with_prev,
                grouped_with_next,
                selected,
                marked,
                thread_reply_count,
                outbox_status,
                read_ticks,
                ..
            } => {
                let show_profile_gutter =
                    show_sender_profile_gutter(id_prefix, slack_style, message.chat.provider);
                let bubble_bg = if slack_style {
                    if *selected { p.accent } else { p.card }
                } else if message.from_me {
                    p.bubble_outgoing
                } else {
                    p.bubble_incoming
                };
                let bubble_fg = if !slack_style && message.from_me {
                    p.bubble_outgoing_foreground
                } else {
                    p.foreground
                };
                let bubble_meta = if !slack_style && message.from_me {
                    p.bubble_outgoing_muted
                } else {
                    p.muted_foreground
                };
                let is_failed = matches!(outbox_status, Some(OutboxBadge::Failed { .. }));
                let border_col = if is_failed {
                    p.destructive
                } else if *selected {
                    p.ring
                } else {
                    p.border
                };

                // Only your own confirmed message offers Delete; an unsent row has no Hub id.
                let deletable = message.from_me
                    && outbox_status.is_none()
                    && !message.msg_id.starts_with("local:");
                let msg_id_dbl = message.msg_id.clone();
                let shell_dbl = shell.clone();
                let (menu_chat, menu_msg_id) = (message.chat.clone(), message.msg_id.clone());
                let (menu_ts, menu_from_me) = (message.ts.clone(), message.from_me);
                // The thread panel has no inline reply, matching its hover bar.
                let menu_allow_reply = id_prefix == "msg";
                let shell_menu = shell.clone();
                let mut bubble = div()
                    .id(SharedString::from(format!("{id_prefix}-bubble-{ix}")))
                    .test_support()
                    // A flat Slack row is text on the timeline: no card box, no outline. Only a
                    // soft tint marks the hovered or selected row.
                    .when(slack_style, |el| {
                        el.w_full()
                            .max_w_full()
                            .min_w_0()
                            .py_1()
                            .rounded(px(RADIUS_ROW_PX))
                            .when(*selected || *marked, |el| {
                                el.bg(rgb(if *selected { p.accent } else { p.secondary }))
                            })
                    })
                    .when(!slack_style, |el| {
                        el.px_3()
                            .py_1p5()
                            .bg(rgb(bubble_bg))
                            .border_1()
                            .border_color(rgb(border_col))
                    })
                    .when(!slack_style, |el| {
                        el.max_w(px(620.0))
                            .min_w_0()
                            .rounded(px(RADIUS_BUBBLE_PX))
                            .when(message.from_me && *grouped_with_prev, |el| {
                                el.rounded_tr(px(RADIUS_GROUPED_INNER_PX))
                            })
                            .when(message.from_me && *grouped_with_next, |el| {
                                el.rounded_br(px(RADIUS_GROUPED_INNER_PX))
                            })
                            .when(!message.from_me && *grouped_with_prev, |el| {
                                el.rounded_tl(px(RADIUS_GROUPED_INNER_PX))
                            })
                            .when(!message.from_me && *grouped_with_next, |el| {
                                el.rounded_bl(px(RADIUS_GROUPED_INNER_PX))
                            })
                    })
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .on_mouse_down(
                        MouseButton::Left,
                        move |event: &MouseDownEvent, window, cx| {
                            if event.click_count == 2 {
                                shell_dbl.update(cx, |this, cx| {
                                    // Videos open the inline player; other bubbles keep the
                                    // double-click thumbs-up reaction.
                                    if this.vm.is_video_message_id(&msg_id_dbl) {
                                        this.open_video_player_for(&msg_id_dbl, window, cx);
                                    } else if this.vm.double_click_message_bubble(&msg_id_dbl) {
                                        this.sync_after_vm_change(window, cx);
                                    }
                                });
                            } else if event.click_count == 1 {
                                shell_dbl.update(cx, |this, cx| {
                                    if event.modifiers.shift {
                                        if let Some(idx) = this
                                            .vm
                                            .messages
                                            .iter()
                                            .position(|m| m.msg_id == msg_id_dbl)
                                        {
                                            this.vm.range_mark_messages_to(
                                                idx,
                                                event.modifiers.control,
                                            );
                                            this.sync_after_vm_change(window, cx);
                                        }
                                    } else if event.modifiers.control {
                                        this.vm.toggle_mark_message(&msg_id_dbl);
                                        this.sync_after_vm_change(window, cx);
                                    } else if let Some(idx) =
                                        this.vm.messages.iter().position(|m| m.msg_id == msg_id_dbl)
                                    {
                                        this.vm.select_message_index(idx);
                                        this.sync_after_vm_change(window, cx);
                                    }
                                });
                            }
                        },
                    )
                    // Right-click opens the message menu without selecting the row, so closing
                    // it leaves no selection ring behind.
                    .when(!message.deleted, |el| {
                        el.on_mouse_down(
                            MouseButton::Right,
                            move |event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                let position = event.position;
                                shell_menu.update(cx, |this, cx| {
                                    if this.vm.lightbox().is_some() {
                                        return;
                                    }
                                    let allow_copy_image = this
                                        .vm
                                        .copyable_image_path_for_message(&menu_chat, &menu_msg_id)
                                        .is_some();
                                    let allow_copy_link = this
                                        .vm
                                        .first_link_for_message(&menu_chat, &menu_msg_id)
                                        .is_some();
                                    let allow_copy_slack_link = this
                                        .vm
                                        .slack_link_for_message(&menu_chat, &menu_msg_id)
                                        .is_some();
                                    let menu = MessageContextMenu {
                                        chat: menu_chat.clone(),
                                        msg_id: menu_msg_id.clone(),
                                        allow_reply: menu_allow_reply,
                                        allow_copy_image,
                                        allow_copy_link,
                                        allow_copy_slack_link,
                                        allow_delete: deletable,
                                        timestamp_label: format_message_menu_timestamp(
                                            &menu_ts,
                                            menu_from_me,
                                        ),
                                        position,
                                    };
                                    this.open_message_menu(menu);
                                    this.sync_after_vm_change(window, cx);
                                });
                            },
                        )
                    });

                let sender_label = if message.from_me {
                    "You".to_owned()
                } else if !message.sender_name.is_empty() {
                    message.sender_name.clone()
                } else {
                    message.sender_id.clone()
                };
                // Slack header line: bold sender, a subtle `APP` badge, then the muted time right
                // beside them on the same 28px band.
                let sender_name_id = SharedString::from(format!("{id_prefix}-sender-name-{ix}"));
                let time_id = SharedString::from(format!("{id_prefix}-time-{ix}"));
                let meta_row = div()
                    .flex()
                    .items_center()
                    .when(slack_style, |el| {
                        el.h(px(SLACK_HEADER_LINE_PX)).w_full().min_w_0()
                    })
                    .when(!slack_style, |el| el.justify_end())
                    .gap_2()
                    .text_size(px(time_px))
                    .text_color(rgb(bubble_meta))
                    .when(slack_style, |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(
                                    div()
                                        .id(sender_name_id)
                                        .test_support()
                                        .flex_shrink_1()
                                        .truncate()
                                        .font_weight(gpui_kit::FontWeight::BOLD)
                                        .text_size(px(TYPE_PREVIEW_PX))
                                        .text_color(rgb(p.foreground))
                                        .child(sender_label.clone()),
                                )
                                .when(is_app_sender(message), |el| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(RADIUS_CHIP_PX))
                                            .bg(rgb(p.secondary))
                                            .border_1()
                                            .border_color(rgb(p.border))
                                            .text_size(px(10.0))
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(rgb(p.muted_foreground))
                                            .child("APP"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id(time_id)
                                .test_support()
                                .flex_shrink_0()
                                .text_size(px(label_px))
                                .text_color(rgb(p.muted_foreground))
                                .child(format_time_hm(&message.ts)),
                        )
                    })
                    .when(!slack_style, |el| {
                        el.when(*marked, |el| el.child("Marked"))
                            .child(format_time_hm(&message.ts))
                    });

                let mut meta_row = meta_row;
                if *read_ticks != ReadTickDisplay::None {
                    let tick_color = match *read_ticks {
                        ReadTickDisplay::DoublePlayed => p.link_color(p.bubble_outgoing),
                        ReadTickDisplay::DoubleRead => p.ring,
                        ReadTickDisplay::None
                        | ReadTickDisplay::SingleMuted
                        | ReadTickDisplay::DoubleMuted => bubble_meta,
                    };
                    let tick_icon = if *read_ticks == ReadTickDisplay::SingleMuted {
                        gpui_kit::assets::IconName::Check
                    } else {
                        gpui_kit::assets::IconName::CheckCheck
                    };
                    meta_row = meta_row.child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(tick_color))
                            .child(small_icon(tick_icon)),
                    );
                }

                let mut content_children = Vec::new();
                let bottom_meta = if slack_style && !grouped_with_prev {
                    content_children.push(meta_row.into_any_element());
                    None
                } else {
                    Some(meta_row)
                };

                if !slack_style && !grouped_with_prev && !message.from_me {
                    content_children.push(
                        div()
                            .text_size(px(label_px))
                            .text_color(rgb(bubble_meta))
                            .child(message.sender_name.clone())
                            .into_any_element(),
                    );
                }

                // The thread panel pins its root at the top, so a reply to that root needs no
                // quote card; a broadcast reply keeps only a muted note.
                let thread_root = self.vm.thread_panel().map(|p| p.root_msg_id.as_str());
                let replies_to_pinned_root = narrow
                    && message.reply_to_id.is_some()
                    && message.reply_to_id.as_deref() == thread_root;

                let unfurl_match = self.vm.unfurl_card_for_message(message);
                let mut body_text = if message.deleted {
                    "Message deleted".to_owned()
                } else {
                    let base = self.vm.render_message_text_with_slack_emoji(message);
                    if let Some((_, ref cls)) = unfurl_match {
                        omit_unfurled_url_from_body(&base, cls)
                    } else {
                        base
                    }
                };

                if replies_to_pinned_root {
                    if message.reply_broadcast {
                        content_children.push(
                            div()
                                .id(SharedString::from(format!("{id_prefix}-broadcast-{ix}")))
                                .test_support()
                                .text_size(px(label_px))
                                .text_color(rgb(p.muted_foreground))
                                .child("Also sent to channel")
                                .into_any_element(),
                        );
                    }
                } else if let Some(reply_id) = &message.reply_to_id {
                    let inline_quote = if !slack_style && !message.deleted {
                        let (inline_quote, stripped_body) = split_leading_reply_quote(&body_text);
                        body_text = stripped_body;
                        inline_quote
                    } else {
                        None
                    };
                    let quote = resolve_reply_quote(
                        self.vm.reply_preview_for(reply_id),
                        inline_quote,
                        message.reply_broadcast,
                    );
                    let mut text_stack = div().flex_1().min_w_0().flex().flex_col().gap_0p5();
                    let header = match (quote.broadcast, quote.sender.as_deref()) {
                        (true, Some(sender)) => Some(format!("Broadcast reply · {sender}")),
                        (true, None) => Some("Broadcast reply".to_owned()),
                        (false, Some(sender)) => Some(sender.to_owned()),
                        (false, None) => None,
                    };
                    if let Some(header) = header {
                        text_stack = text_stack.child(
                            div()
                                .text_size(px(TYPE_LABEL_PX))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(rgb(p.foreground))
                                .truncate()
                                .child(header),
                        );
                    }
                    let text_stack = text_stack.child(
                        div()
                            .id(SharedString::from(format!(
                                "{id_prefix}-quote-snippet-{ix}"
                            )))
                            .test_support()
                            .aria_label(SharedString::from(quote.snippet.clone()))
                            .text_size(px(TYPE_TIME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .child(quote.snippet),
                    );
                    let quote_thumb = self
                        .vm
                        .resolve_quoted_message(reply_id)
                        .and_then(|quoted| self.render_quote_thumb(quoted, &p, ix, id_prefix))
                        .map(|thumb| div().flex().flex_shrink_0().items_center().child(thumb));
                    let jump_reply_id = reply_id.clone();
                    let shell_quote = shell.clone();
                    content_children.push(
                        div()
                            .id(SharedString::from(format!("{id_prefix}-quote-{ix}")))
                            .test_support()
                            .w_full()
                            .min_w_0()
                            .px_2p5()
                            .py_1p5()
                            .mb_1()
                            .rounded(px(ATTACHMENT_RADIUS_PX))
                            .bg(rgb(p.secondary))
                            .border_1()
                            .border_color(rgb(p.border))
                            .flex()
                            .flex_row()
                            .items_stretch()
                            .gap_2()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(p.accent)).border_color(rgb(p.ring)))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                shell_quote.update(cx, |this, cx| {
                                    this.vm.jump_to_quoted_message(&jump_reply_id, narrow);
                                    this.sync_after_vm_change(window, cx);
                                });
                            })
                            .child(
                                div()
                                    .id(SharedString::from(format!("{id_prefix}-quote-bar-{ix}")))
                                    .test_support()
                                    .w(px(3.0))
                                    .rounded_full()
                                    .flex_shrink_0()
                                    .bg(rgb(p.link)),
                            )
                            .child(text_stack)
                            .children(quote_thumb)
                            .into_any_element(),
                    );
                }

                if let Some(media_el) =
                    self.render_inline_media_element(message, &p, ix, id_prefix, &shell)
                {
                    content_children.push(media_el);
                }

                if !body_text.is_empty() && !should_hide_media_placeholder_body(message, &body_text)
                {
                    content_children.push(
                        div()
                            .id(SharedString::from(format!("{id_prefix}-body-{ix}")))
                            .test_support()
                            .aria_label(SharedString::from(body_text.clone()))
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(self.render_message_body_element(
                                message, body_text, body_px, bubble_fg, ix, id_prefix,
                            ))
                            .into_any_element(),
                    );
                }
                if let Some((card, _)) = unfurl_match {
                    content_children.push(self.render_unfurl_card(card, &p, ix, id_prefix, &shell));
                }
                let show_bottom_meta = if slack_style {
                    *selected || *marked || outbox_status.is_some()
                } else {
                    should_show_message_meta(
                        *grouped_with_next,
                        *selected,
                        *marked,
                        outbox_status.is_some(),
                    )
                };
                if show_bottom_meta && let Some(meta_row) = bottom_meta {
                    content_children.push(meta_row.into_any_element());
                }

                if let Some(badge) = outbox_status {
                    match badge {
                        OutboxBadge::Sending => {
                            content_children.push(
                                div()
                                    .text_size(px(label_px))
                                    .text_color(rgb(bubble_meta))
                                    .child("Sending...")
                                    .into_any_element(),
                            );
                        }
                        OutboxBadge::Failed { reason, ambiguous } => {
                            let label = failed_send_label(reason, *ambiguous);
                            let retry_id = message.msg_id.clone();
                            let shell_retry = shell.clone();
                            content_children.push(
                                div()
                                    .id(SharedString::from(format!("{id_prefix}-retry-{ix}")))
                                    .test_support()
                                    .text_size(px(label_px))
                                    .text_color(rgb(p.destructive))
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        shell_retry.update(cx, |this, cx| {
                                            this.vm.retry_failed_message(&retry_id);
                                            this.sync_after_vm_change(window, cx);
                                        });
                                    })
                                    .child(label)
                                    .into_any_element(),
                            );
                        }
                    }
                }

                if *thread_reply_count > 0 {
                    let root_id = message.msg_id.clone();
                    let label = if slack_style {
                        let reply_word = if *thread_reply_count == 1 {
                            "reply"
                        } else {
                            "replies"
                        };
                        format!("{thread_reply_count} {reply_word} · View thread >")
                    } else {
                        replies_line(*thread_reply_count)
                    };
                    let shell_thread = shell.clone();
                    content_children.push(
                        div()
                            .id(SharedString::from(format!("{id_prefix}-thread-pill-{ix}")))
                            .test_support()
                            .mt_1()
                            .px_2()
                            .py_0p5()
                            .when(slack_style, |el| el.w_full().border_t_1())
                            .when(!slack_style, |el| {
                                el.rounded(px(RADIUS_CHIP_PX))
                                    .bg(rgb(p.secondary))
                                    .border_1()
                            })
                            .border_color(rgb(p.border))
                            .text_size(px(label_px))
                            .text_color(rgb(p.foreground))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                shell_thread.update(cx, |this, cx| {
                                    this.vm.open_thread(&root_id);
                                    this.sync_after_vm_change(window, cx);
                                });
                            })
                            .child(label)
                            .into_any_element(),
                    );
                }

                if show_profile_gutter {
                    let content_col = div()
                        .flex_1()
                        .min_w_0()
                        .max_w_full()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .children(content_children);
                    let avatar_gutter = if !*grouped_with_prev {
                        let sender_label = if message.from_me {
                            "You"
                        } else if !message.sender_name.is_empty() {
                            message.sender_name.as_str()
                        } else {
                            message.sender_id.as_str()
                        };
                        let avatar_px = if slack_style { SLACK_AVATAR_PX } else { 30.0 };
                        let avatar = div()
                            .id(SharedString::from(format!(
                                "{id_prefix}-sender-avatar-{ix}"
                            )))
                            .test_support()
                            .w(px(avatar_px))
                            .h(px(avatar_px))
                            .flex_shrink_0()
                            .rounded_full();
                        if message.chat.provider == Provider::Whatsapp
                            && !message.from_me
                            && !self.vm.selected_chat().is_some_and(|c| c.is_group)
                            && let Some(path) = self.vm.avatar_path_for(&message.chat)
                            && let Some(entry) =
                                self.gpu_textures.peek(&avatar_tex_key(&message.chat, path))
                            && let Some(frame) = entry.frame_at(0)
                        {
                            avatar
                                .overflow_hidden()
                                .child(
                                    img(frame)
                                        .w(px(avatar_px))
                                        .h(px(avatar_px))
                                        .object_fit(ObjectFit::Cover)
                                        .rounded_full(),
                                )
                                .into_any_element()
                        } else {
                            let seed = if !message.sender_id.is_empty() {
                                message.sender_id.as_str()
                            } else {
                                sender_label
                            };
                            let color_hex = postbox_media::avatar::SENDER_PALETTE_HEX
                                [postbox_media::avatar::sender_color_index(seed, sender_label)];
                            let initial = postbox_media::avatar::avatar_initial(sender_label);
                            avatar
                                .bg(rgb(color_hex))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(label_px))
                                .font_weight(gpui_kit::FontWeight::BOLD)
                                .text_color(rgb(0xFFFFFF))
                                .child(initial)
                                .into_any_element()
                        }
                    } else if slack_style {
                        // The flex row also adds the 10px avatar gap, so the spacer is only the
                        // avatar width. 28 + 10 puts a grouped line on the group's own column.
                        div()
                            .w(px(SLACK_AVATAR_PX))
                            .h(px(1.0))
                            .flex_shrink_0()
                            .into_any_element()
                    } else {
                        div()
                            .w(px(30.0))
                            .h(px(1.0))
                            .flex_shrink_0()
                            .into_any_element()
                    };
                    bubble = bubble.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_start()
                            .when(slack_style, |el| el.gap(px(SLACK_AVATAR_GAP_PX)))
                            .when(!slack_style, |el| el.gap_2p5())
                            .child(avatar_gutter)
                            .child(content_col),
                    );
                } else {
                    bubble = bubble.children(content_children);
                }

                let group_name = SharedString::from(format!("{id_prefix}-row-{ix}"));
                let mut reaction_bar = div()
                    .id(SharedString::from(format!("{id_prefix}-react-bar-{ix}")))
                    .test_support()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .flex()
                    .flex_shrink_0()
                    .when(!bar_outside, |el| el.flex_wrap().max_w_full())
                    .items_center()
                    .gap_0p5()
                    .opacity(if *selected { 1.0 } else { 0.0 })
                    .group_hover(group_name.clone(), |s| s.opacity(1.0))
                    // A bar outside the row keeps showing while the pointer is on it.
                    .hover(|s| s.opacity(1.0));
                if !message.deleted {
                    let react_chat = message.chat.clone();
                    let react_msg_id = message.msg_id.clone();
                    let shell_more = shell.clone();
                    reaction_bar = reaction_bar.child(
                        div()
                            .id(SharedString::from(format!("{id_prefix}-react-more-{ix}")))
                            .test_support()
                            .aria_label("Add reaction")
                            .w(px(26.0))
                            .h(px(26.0))
                            .rounded(px(RADIUS_CHIP_PX))
                            .text_color(rgb(p.muted_foreground))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(p.accent)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                shell_more.update(cx, |this, cx| {
                                    this.vm.open_reaction_picker_for_message(
                                        &react_chat,
                                        &react_msg_id,
                                    );
                                    this.sync_after_vm_change(window, cx);
                                });
                            })
                            .child(small_icon(gpui_kit::assets::IconName::FaceSlightlySmiling)),
                    );
                    if id_prefix == "msg" {
                        let reply_msg_id = message.msg_id.clone();
                        let shell_reply = shell.clone();
                        reaction_bar = reaction_bar.child(
                            div()
                                .id(SharedString::from(format!("{id_prefix}-reply-btn-{ix}")))
                                .test_support()
                                .aria_label("Reply")
                                .w(px(26.0))
                                .h(px(26.0))
                                .rounded(px(RADIUS_CHIP_PX))
                                .text_color(rgb(p.muted_foreground))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(p.accent)))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    shell_reply.update(cx, |this, cx| {
                                        this.vm.start_reply_to_message(&reply_msg_id);
                                        this.sync_after_vm_change(window, cx);
                                    });
                                })
                                .child(small_icon(gpui_kit::assets::IconName::Reply)),
                        );
                    }
                    if deletable {
                        let delete_chat = message.chat.clone();
                        let delete_msg_id = message.msg_id.clone();
                        let shell_delete = shell.clone();
                        reaction_bar = reaction_bar.child(
                            div()
                                .id(SharedString::from(format!("{id_prefix}-delete-{ix}")))
                                .test_support()
                                .aria_label("Delete message")
                                .w(px(26.0))
                                .h(px(26.0))
                                .rounded(px(RADIUS_CHIP_PX))
                                .text_color(rgb(p.muted_foreground))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(p.accent)).text_color(rgb(p.destructive)))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    shell_delete.update(cx, |this, cx| {
                                        this.vm.delete_message_for_everyone(
                                            &delete_chat,
                                            &delete_msg_id,
                                        );
                                        this.sync_after_vm_change(window, cx);
                                    });
                                })
                                .child(small_icon(gpui_kit::assets::IconName::Trash)),
                        );
                    }
                }

                // Outside the row, the bar hangs off a zero-width anchor beside the bubble,
                // vertically centred on it, so the column never changes width or alignment. The
                // 8px padding bridges the gap, so the pointer never leaves the row's hover group.
                let mut inside_bar = None;
                let bubble_slot = if bar_outside && !message.deleted {
                    let bar_on_left = !slack_style && message.from_me;
                    let anchor = div()
                        .relative()
                        .w(px(0.0))
                        .h(px(0.0))
                        .flex_shrink_0()
                        .child(
                            div()
                                .absolute()
                                // Half the 26px buttons, so the bar centres on the anchor.
                                .top(px(-13.0))
                                .when(bar_on_left, |el| el.right_0().pr_2())
                                .when(!bar_on_left, |el| el.left_0().pl_2())
                                .child(reaction_bar),
                        );
                    let wrapper = div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .when(slack_style, |el| el.w_full());
                    let wrapper = if bar_on_left {
                        wrapper.child(anchor).child(bubble)
                    } else {
                        wrapper.child(bubble).child(anchor)
                    };
                    wrapper.into_any_element()
                } else {
                    inside_bar = Some(reaction_bar);
                    bubble.into_any_element()
                };
                let mut bubble_column = div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .when(slack_style, |el| el.w_full().max_w_full().items_start())
                    .when(!slack_style, |el| {
                        el.max_w(px(620.0))
                            .when(narrow, |el| el.w_full())
                            .when(message.from_me, |el| el.items_end())
                            .when(!message.from_me, |el| el.items_start())
                    })
                    .child(bubble_slot);
                if let Some(chips) = self.render_reaction_chips(message, &p, ix, id_prefix, &shell)
                {
                    bubble_column = bubble_column.child(chips);
                }

                // A Slack group breathes once at its head and stays tight inside.
                let (top_pt, bottom_pb) = if slack_style {
                    (if *grouped_with_prev { 2.0 } else { 10.0 }, 2.0)
                } else {
                    message_group_spacing(*grouped_with_prev, *grouped_with_next)
                };
                let mut row = div()
                    .relative()
                    .when(!message.deleted, |el| el.group(group_name.clone()))
                    .w_full()
                    .min_w_0()
                    // A Slack main-timeline row shares the composer's centred column, so a wide
                    // window never stretches it. Only the narrow thread panel keeps the 20px
                    // gutter, because it is already a column of its own.
                    .when(narrow, |el| el.px(px(TIMELINE_ROW_INSET_PX)))
                    .when(!narrow, |el| {
                        el.max_w(px(CHAT_COLUMN_MAX_WIDTH_PX)).mx_auto().px_4()
                    })
                    .pt(px(top_pt))
                    .pb(px(bottom_pb))
                    .flex()
                    .when(!slack_style && message.from_me, |el| el.justify_end())
                    .when(slack_style || !message.from_me, |el| el.justify_start());
                row = row.child(bubble_column);
                if let Some(bar) = inside_bar.filter(|_| !message.deleted) {
                    // Flush with the bubble, which sits on the row's own 16px padding in the
                    // centred column and on the 20px gutter in the thread panel.
                    let slack_right = if narrow { TIMELINE_ROW_INSET_PX } else { 16.0 };
                    row = row.child(
                        bar.absolute()
                            // A Slack row has no margin to spare here: the bar floats as an
                            // opaque pill on the row's top edge, clear of the timestamp.
                            .when(slack_style, |el| {
                                el.top(px((top_pt - 10.0).max(0.0)))
                                    .right(px(slack_right))
                                    .px_0p5()
                                    .rounded(px(RADIUS_CHIP_PX))
                                    .bg(rgb(p.popover))
                                    .border_1()
                                    .border_color(rgb(p.border))
                                    .shadow_sm()
                            })
                            .when(!slack_style, |el| el.top(px(top_pt)))
                            .when(!slack_style && message.from_me, |el| el.left(px(16.0)))
                            .when(!slack_style && !message.from_me, |el| el.right(px(16.0))),
                    );
                }
                row.into_any_element()
            }
        }
    }

    /// Click handler for one staged reply button. It never reaches the message underneath.
    fn staged_reply_click(
        shell: Entity<Self>,
        draft_id: String,
        action: fn(&mut PostboxViewModel, &str) -> bool,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        move |_, window, cx| {
            cx.stop_propagation();
            shell.update(cx, |this, cx| {
                action(&mut this.vm, &draft_id);
                this.sync_after_vm_change(window, cx);
            });
        }
    }

    /// The card for one reply an agent staged: badge and source, the text, then the actions.
    fn render_staged_reply_card(
        &self,
        draft: &StagedReplyDraft,
        label: String,
        shell: Entity<Self>,
    ) -> AnyElement {
        let p = ShadcnPalette::for_choice(self.vm.theme());
        let scale = self.vm.font_scale().percent();
        let body_px = scaled_px(TYPE_BODY_PX, scale);
        let time_px = scaled_px(TYPE_TIME_PX, scale);
        let label_px = scaled_px(TYPE_LABEL_PX, scale);
        let id = draft.draft_id.as_str();
        let source = if draft.source.is_empty() {
            "Staged reply".to_owned()
        } else {
            format!("via {}", draft.source)
        };
        let hint = if draft.reply_to_id.is_some() {
            "Quoted reply attached"
        } else {
            "Reply draft"
        };

        let dismiss = div()
            .id(SharedString::from(format!("staged-draft-dismiss-{id}")))
            .test_support()
            .aria_label("Dismiss draft")
            .w(px(24.0))
            .h(px(24.0))
            .flex_shrink_0()
            .rounded(px(RADIUS_CHIP_PX))
            .text_color(rgb(p.muted_foreground))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(p.accent)).text_color(rgb(p.foreground)))
            .flex()
            .items_center()
            .justify_center()
            .on_click(Self::staged_reply_click(
                shell.clone(),
                draft.draft_id.clone(),
                PostboxViewModel::dismiss_staged_reply_draft,
            ))
            .child(small_icon(IconName::X));
        let header = div()
            .w_full()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_shrink_0()
                    .px_2()
                    .py_0p5()
                    .rounded(px(RADIUS_CHIP_PX))
                    .bg(rgb(p.secondary))
                    .border_1()
                    .border_color(rgb(p.border))
                    .text_size(px(label_px))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(rgb(p.foreground))
                    .child("AI Draft"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(time_px))
                    .text_color(rgb(p.muted_foreground))
                    .child(source),
            )
            .child(dismiss);

        let body = div()
            .w_full()
            .min_w_0()
            .text_size(px(body_px))
            .text_color(rgb(p.foreground))
            .child(SelectableText::new(
                SharedString::from(format!("staged-draft-text-{id}")),
                draft.text_body.clone(),
            ));

        let button = |kind: &str| {
            div()
                .id(SharedString::from(format!("staged-draft-{kind}-{id}")))
                .test_support()
                .flex_shrink_0()
                .px_3()
                .py_1()
                .rounded(px(RADIUS_CHIP_PX))
                .border_1()
                .text_size(px(time_px))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .cursor_pointer()
        };
        let dismiss_btn = button("dismiss-btn")
            .bg(rgb(p.secondary))
            .border_color(rgb(p.border))
            .text_color(rgb(p.muted_foreground))
            .hover(|s| s.bg(rgb(p.accent)).text_color(rgb(p.foreground)))
            .on_click(Self::staged_reply_click(
                shell.clone(),
                draft.draft_id.clone(),
                PostboxViewModel::dismiss_staged_reply_draft,
            ))
            .child("Dismiss");
        let edit = button("edit")
            .bg(rgb(p.secondary))
            .border_color(rgb(p.border))
            .text_color(rgb(p.foreground))
            .hover(|s| s.bg(rgb(p.accent)))
            .on_click(Self::staged_reply_click(
                shell.clone(),
                draft.draft_id.clone(),
                PostboxViewModel::edit_staged_reply_draft,
            ))
            .child("Edit");
        let send = button("send")
            .bg(rgb(p.primary))
            .border_color(rgb(p.primary))
            .text_color(rgb(p.primary_foreground))
            .hover(|s| s.opacity(0.9))
            .on_click(Self::staged_reply_click(
                shell,
                draft.draft_id.clone(),
                PostboxViewModel::send_staged_reply_draft,
            ))
            .child("Send reply");
        let actions = div()
            .w_full()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(label_px))
                    .text_color(rgb(p.muted_foreground))
                    .child(hint),
            )
            .child(dismiss_btn)
            .child(edit)
            .child(send);

        div()
            .w_full()
            .max_w(px(CHAT_COLUMN_MAX_WIDTH_PX))
            .mx_auto()
            .px_4()
            .py_1p5()
            .flex()
            .justify_end()
            .child(
                div()
                    .id(SharedString::from(format!("staged-draft-{id}")))
                    .test_support()
                    .aria_label(SharedString::from(label))
                    .w_full()
                    .max_w(px(STAGED_REPLY_MAX_WIDTH_PX))
                    .min_w_0()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .rounded(px(RADIUS_BUBBLE_PX))
                    .bg(rgb(p.card))
                    .border_1()
                    .border_color(rgb(p.border))
                    .child(header)
                    .child(body)
                    .child(actions),
            )
            .into_any_element()
    }

    fn render_timeline_row(&self, ix: usize, shell: Entity<Self>, window: &Window) -> AnyElement {
        let Some(item) = self.vm.timeline_items().get(ix) else {
            return div().into_any_element();
        };
        let pane_width = f32::from(window.viewport_size().width)
            - VIEW_RAIL_WIDTH_PX
            - SIDEBAR_WIDTH_PX
            - if self.vm.thread_panel().is_some() {
                THREAD_PANEL_WIDTH_PX
            } else {
                0.0
            };
        let row = self.render_timeline_item(item, "msg", ix, shell, pane_width);
        if ix + 1 == self.vm.timeline_items().len() {
            // The floating composer overlays the timeline, so the newest row carries a
            // bottom clearance and scrolls fully clear of it instead of hiding under it.
            // A reply preview or a staged attachment strip makes the card taller, so the
            // clearance grows with it and the newest message stays visible.
            let composer_is_tall =
                self.vm.reply_to_msg_id().is_some() || !self.vm.staged_attachments().is_empty();
            let clearance = timeline_float_clearance_px(composer_is_tall);
            div()
                .w_full()
                .pb(px(clearance))
                .child(row)
                .into_any_element()
        } else {
            row
        }
    }

    fn render_thread_timeline_row(&self, ix: usize, shell: Entity<Self>) -> AnyElement {
        let Some(item) = self
            .vm
            .thread_panel()
            .and_then(|p| p.timeline_items.get(ix))
        else {
            return div().into_any_element();
        };
        // The row above the first thread reply answers `N replies` on the text column, then hands
        // the rest of the width to a hairline, the wireframe's `.reply-sep`.
        let is_slack = self
            .vm
            .thread_panel()
            .is_some_and(|p| p.chat.provider == Provider::Slack);
        let sep_label = if is_slack {
            match item {
                TimelineItem::MessageRow { message, .. }
                    if self
                        .vm
                        .thread_panel()
                        .is_some_and(|p| p.root_msg_id == message.msg_id) =>
                {
                    self.vm.thread_panel().and_then(|p| {
                        let replies = p
                            .messages
                            .iter()
                            .filter(|m| m.reply_to_id.is_some())
                            .count();
                        (replies > 0).then(|| replies_line(replies))
                    })
                }
                _ => None,
            }
        } else {
            None
        };
        let row = self.render_timeline_item(item, "thread", ix, shell, THREAD_PANEL_WIDTH_PX);
        match sep_label {
            Some(label) => {
                let p = ShadcnPalette::for_choice(self.vm.theme());
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .min_w_0()
                    .child(row)
                    .child(self.render_thread_reply_separator(&p, ix, label))
                    .into_any_element()
            }
            None => row,
        }
    }

    /// `N replies` plus a trailing hairline, indented onto the thread's text column.
    fn render_thread_reply_separator(
        &self,
        p: &ShadcnPalette,
        ix: usize,
        label: String,
    ) -> AnyElement {
        let scale = self.vm.font_scale().percent();
        let label_px = scaled_px(TYPE_LABEL_PX, scale);
        div()
            .id(SharedString::from(format!("thread-reply-sep-{ix}")))
            .test_support()
            .w_full()
            .min_w_0()
            .pt(px(2.0))
            .pb(px(8.0))
            .pl(px(SLACK_TEXT_INSET_PX - MESSAGE_SCROLLER_ROW_INSET_PX))
            .pr(px(TIMELINE_ROW_INSET_PX))
            .flex()
            .flex_row()
            .items_center()
            .gap_2p5()
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(label_px))
                    .text_color(rgb(p.muted_foreground))
                    .child(label),
            )
            .child(div().flex_1().min_w_0().h(px(1.0)).bg(rgb(p.border)))
            .into_any_element()
    }

    fn render_hub_status_card(&self, p: &ShadcnPalette, cx: &mut Context<Self>) -> AnyElement {
        let mut card = div()
            .id("hub-status-card")
            .test_support()
            .max_w(px(540.0))
            .w_full()
            .p_5()
            .rounded(px(RADIUS_BUBBLE_PX))
            .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(
                if matches!(self.vm.hub_status(), HubConnectionStatus::Error { .. }) {
                    p.destructive
                } else {
                    p.border
                },
            ))
            .flex()
            .flex_col()
            .gap_3();

        match self.vm.hub_status() {
            HubConnectionStatus::NotConfigured {
                missing_url,
                missing_token,
                configured_url,
                detail,
            } => {
                let subtitle = if *missing_url && *missing_token {
                    "No Hub URL or token detected yet.".to_owned()
                } else if *missing_url {
                    "Missing Hub URL.".to_owned()
                } else if let Some(u) = configured_url {
                    format!("Missing Hub token for {u}.")
                } else {
                    "Missing Hub token.".to_owned()
                };

                card = card
                    .child(
                        div()
                            .text_size(px(18.0))
                            .text_color(rgb(p.foreground))
                            .child("Connect Postbox to your Hub"),
                    )
                    .child(
                        div()
                            .text_size(px(TYPE_CHAT_NAME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .child(subtitle),
                    );
                if let Some(d) = detail {
                    card = card.child(
                        div()
                            .text_size(px(TYPE_TIME_PX))
                            .text_color(rgb(p.destructive))
                            .child(d.clone()),
                    );
                }
                card = card
                    .child(
                        div()
                            .p_3()
                            .rounded(px(RADIUS_BUBBLE_PX))
                            .bg(rgb(p.secondary))
                            .border_1()
                            .border_color(rgb(p.border))
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .font_family(FONT_MONO)
                            .text_size(px(TYPE_TIME_PX))
                            .text_color(rgb(p.foreground))
                            .child("POSTBOX_HUB_URL (or WAZIG_HUB_URL) = https://your-hub.example")
                            .child("POSTBOX_HUB_TOKEN (or WAZIG_HUB_TOKEN) = <your-bearer-token>"),
                    )
                    .child(
                        div()
                            .text_size(px(TYPE_TIME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .child(
                                "On Windows, Postbox automatically reads HKCU\\Environment and reuses existing Zig Postbox DPAPI credentials from HKCU\\Software\\Messages\\HubToken. Restart after setting environment variables, or press Ctrl+K for commands.",
                            ),
                    );
            }
            HubConnectionStatus::Connecting { url } => {
                card = card
                    .child(
                        div()
                            .text_size(px(18.0))
                            .text_color(rgb(p.foreground))
                            .child("Connecting to Hub..."),
                    )
                    .child(
                        div()
                            .text_size(px(TYPE_CHAT_NAME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .child(format!("Fetching chats from {url}")),
                    );
            }
            HubConnectionStatus::Connected { url, .. } => {
                let body = if self.vm.unread_only() {
                    "No unread chats in this view. Press U to show all chats or Esc to reset."
                        .to_owned()
                } else if !self.vm.search_filter().is_empty() {
                    "No matching chats. Press Esc to clear search.".to_owned()
                } else {
                    format!(
                        "Connected to {url}. No chats in this view — press R to refresh, Esc to clear filters, or Ctrl+K for commands."
                    )
                };
                card = card
                    .child(
                        div()
                            .text_size(px(18.0))
                            .text_color(rgb(p.foreground))
                            .child("Connected to Hub"),
                    )
                    .child(
                        div()
                            .text_size(px(TYPE_CHAT_NAME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .child(body),
                    );
            }
            HubConnectionStatus::Reconnecting {
                url,
                attempt,
                retry_in_secs,
                last_error,
            } => {
                card = card
                    .child(
                        div()
                            .text_size(px(18.0))
                            .text_color(rgb(p.foreground))
                            .child("Reconnecting to Hub..."),
                    )
                    .child(
                        div()
                            .text_size(px(TYPE_CHAT_NAME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .child(format!(
                                "{url} — attempt #{attempt}, retrying in {retry_in_secs}s ({last_error})"
                            )),
                    )
                    .child(
                        div()
                            .id("hub-retry-now-btn")
                            .test_support()
                            .px_3()
                            .py_1p5()
                            .rounded(px(RADIUS_CHIP_PX))
                            .bg(rgb(p.primary))
                            .text_size(px(TYPE_TIME_PX))
                            .text_color(rgb(p.primary_foreground))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.vm.request_restart_live_sync();
                                this.sync_after_vm_change(window, cx);
                            }))
                            .child("Retry now (S)"),
                    );
            }
            HubConnectionStatus::Error { url, message } => {
                let url_hint = url
                    .as_deref()
                    .map(|u| format!(" ({u})"))
                    .unwrap_or_default();
                card = card
                    .child(
                        div()
                            .text_size(px(18.0))
                            .text_color(rgb(p.destructive))
                            .child(format!("Hub connection error{url_hint}")),
                    )
                    .child(
                        div()
                            .text_size(px(TYPE_CHAT_NAME_PX))
                            .text_color(rgb(p.foreground))
                            .child(message.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(TYPE_TIME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .child(
                                "Verify POSTBOX_HUB_URL / WAZIG_HUB_URL and POSTBOX_HUB_TOKEN / WAZIG_HUB_TOKEN, then press S to retry.",
                            ),
                    );
            }
        }

        div()
            .id("message-timeline-empty")
            .test_support()
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .child(card)
            .into_any_element()
    }

    /// 48px main header: `# channel` or circular avatar plus the workspace tag, then actions.
    fn render_chat_header(&self, p: &ShadcnPalette, cx: &mut Context<Self>) -> AnyElement {
        let chat = self.vm.selected_chat().cloned();
        let title = match chat.as_ref() {
            Some(chat) => header_chat_title(chat),
            None => "Combined inbox".to_owned(),
        };
        let tag = match chat.as_ref() {
            Some(chat) => header_workspace_tag(
                chat.key.provider,
                self.vm.selected_chat_account_label(),
                chat.is_group,
            ),
            None => self
                .vm
                .active_view()
                .map(postbox_core::ViewTab::label)
                .unwrap_or("All accounts")
                .to_owned(),
        };

        let mut title_group = div().flex().items_center().gap_2p5();
        if let Some(chat) = chat.as_ref()
            && !is_slack_channel(chat)
        {
            let color_hex = postbox_media::avatar::SENDER_PALETTE_HEX
                [postbox_media::avatar::sender_color_index(&chat.key.id, &chat.title)];
            let initial = postbox_media::avatar::avatar_initial(&chat.title);
            title_group = title_group.child(
                div()
                    .id("chat-header-avatar")
                    .test_support()
                    .w(px(24.0))
                    .h(px(24.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(rgb(color_hex))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .text_color(rgb(0xFFFFFF))
                    .child(initial),
            );
        }
        title_group = title_group
            .child(
                div()
                    .id("chat-header-title")
                    .test_support()
                    .min_w_0()
                    .truncate()
                    .text_size(px(14.0))
                    .text_color(rgb(p.foreground))
                    .child(title),
            )
            .child(
                div()
                    .id("chat-header-workspace-tag")
                    .test_support()
                    .flex_shrink_0()
                    .px_2p5()
                    .py_0p5()
                    .rounded_full()
                    .bg(rgb(p.secondary))
                    .border_1()
                    .border_color(rgb(p.border))
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child(tag),
            );

        let thread_open = self.vm.thread_panel().is_some();
        let mut actions = div()
            .flex()
            .items_center()
            .gap_2()
            .children(self.render_header_update_pill(p, cx))
            .children(self.render_header_staged_drafts_pill(p, cx))
            .child(self.render_header_icon_button(
                p,
                HeaderButtonSpec {
                    id: SharedString::from("chat-header-jump-btn"),
                    label: "Jump to latest".to_owned(),
                    icon: gpui_kit::component::IconName::ArrowDown,
                },
                cx,
                |this, window, cx| {
                    this.vm.jump_to_latest();
                    this.sync_after_vm_change(window, cx);
                },
            ));
        actions = actions.child(self.render_header_icon_button(
            p,
            HeaderButtonSpec {
                id: SharedString::from("chat-header-search-btn"),
                label: "Search in chat".to_owned(),
                icon: gpui_kit::component::IconName::Search,
            },
            cx,
            |this, window, cx| {
                this.open_palette_mode(PaletteMode::SearchChats, window, cx);
            },
        ));
        if chat.is_some() {
            let icon = if thread_open {
                gpui_kit::component::IconName::PanelRightClose
            } else {
                gpui_kit::component::IconName::PanelRight
            };
            actions = actions.child(self.render_header_icon_button(
                p,
                HeaderButtonSpec {
                    id: SharedString::from("chat-header-thread-btn"),
                    label: "Toggle thread panel".to_owned(),
                    icon,
                },
                cx,
                |this, window, cx| {
                    if this.vm.thread_panel().is_some() {
                        this.vm.close_thread_panel();
                    } else {
                        this.vm.open_thread_for_selected();
                    }
                    this.sync_after_vm_change(window, cx);
                },
            ));
        }

        div()
            .id("chat-main-header")
            .test_support()
            .h(px(HEADER_HEIGHT_PX))
            .flex_shrink_0()
            .w_full()
            .px_5()
            .border_b_1()
            .border_color(rgb(p.border))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(title_group)
            .child(actions)
            .into_any_element()
    }

    /// `N drafts` in the header, which jumps to the first staged reply in the open chat.
    fn render_header_staged_drafts_pill(
        &self,
        p: &ShadcnPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let count = self.vm.staged_reply_count_for_selected_chat();
        if count == 0 {
            return None;
        }
        Some(
            div()
                .flex()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .child(
                    div()
                        .id("chat-header-staged-drafts-btn")
                        .test_support()
                        .aria_label("Jump to staged reply")
                        .h(px(26.0))
                        .px_2p5()
                        .flex_shrink_0()
                        .rounded(px(RADIUS_CHIP_PX))
                        .bg(rgb(p.secondary))
                        .border_1()
                        .border_color(rgb(p.border))
                        .text_size(px(TYPE_TIME_PX))
                        .text_color(rgb(p.foreground))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(p.accent)))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.vm.jump_to_next_staged_reply();
                            this.sync_after_vm_change(window, cx);
                        }))
                        .child(staged_drafts_label(count)),
                )
                .child(
                    div()
                        .id("chat-header-staged-drafts-dismiss-all-btn")
                        .test_support()
                        .aria_label("Dismiss all staged replies")
                        .h(px(26.0))
                        .px_2()
                        .flex_shrink_0()
                        .rounded(px(RADIUS_CHIP_PX))
                        .bg(rgb(p.secondary))
                        .border_1()
                        .border_color(rgb(p.border))
                        .text_size(px(TYPE_TIME_PX))
                        .text_color(rgb(p.muted_foreground))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(p.accent)).text_color(rgb(p.foreground)))
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.vm.dismiss_all_staged_reply_drafts_for_selected_chat() > 0 {
                                this.sync_after_vm_change(window, cx);
                            }
                        }))
                        .child("Dismiss all"),
                )
                .into_any_element(),
        )
    }

    fn render_thread_panel(&self, p: &ShadcnPalette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let panel = self.vm.thread_panel()?;
        let chat_title = self
            .vm
            .selected_chat()
            .map(|c| c.title.clone())
            .unwrap_or_else(|| "chat".to_owned());
        let is_slack = panel.chat.provider == Provider::Slack;
        let reply_count = panel.messages.len().saturating_sub(1);
        let broadcast_checked = panel.broadcast;
        let shell_for_thread = cx.entity();
        let thread_chat = panel.chat.clone();
        let thread_root_id = panel.root_msg_id.clone();
        let can_copy_thread_link = self
            .vm
            .slack_link_for_message(&thread_chat, &thread_root_id)
            .is_some();

        let mut header_actions = div().flex().items_center().gap_1();
        if can_copy_thread_link {
            header_actions = header_actions.child(self.render_header_icon_button(
                p,
                HeaderButtonSpec {
                    id: SharedString::from("thread-copy-link-btn"),
                    label: "Copy Slack thread link".to_owned(),
                    icon: gpui_kit::component::IconName::Copy,
                },
                cx,
                move |this, window, cx| {
                    this.vm.copy_slack_link(&thread_chat, &thread_root_id);
                    this.sync_after_vm_change(window, cx);
                },
            ));
        }
        header_actions = header_actions.child(self.render_header_icon_button(
            p,
            HeaderButtonSpec {
                id: SharedString::from("thread-close-btn"),
                label: "Close thread".to_owned(),
                icon: gpui_kit::component::IconName::Close,
            },
            cx,
            |this, window, cx| {
                this.vm.close_thread_panel();
                this.sync_after_vm_change(window, cx);
            },
        ));

        let header = div()
            .id("thread-header")
            .test_support()
            .w_full()
            .h(px(HEADER_HEIGHT_PX))
            .flex_shrink_0()
            .px_4()
            .border_b_1()
            .border_color(rgb(p.border))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(TYPE_CHAT_NAME_PX))
                            .text_color(rgb(p.foreground))
                            .child("Thread"),
                    )
                    .child(
                        div()
                            .text_size(px(TYPE_LABEL_PX))
                            .text_color(rgb(p.muted_foreground))
                            .child(replies_line(reply_count)),
                    ),
            )
            .child(header_actions);

        let body = MessageScroller::new(
            "thread-message-timeline",
            self.thread_timeline_state.clone(),
            move |ix, _window, cx| {
                shell_for_thread
                    .read(cx)
                    .render_thread_timeline_row(ix, shell_for_thread.clone())
            },
        )
        .flex_1()
        .w_full()
        .with_row_style(gpui_kit::StyleRefinement::default().pb_0())
        .with_bottom_fade(rgb(p.background));

        // The dock mirrors the main composer dock shape for shape: the same 12px outer
        // padding, the same inner card, the same action bar. Two docks built the same way land
        // their top borders on one seam.
        let mut footer = div()
            .id("thread-dock")
            .test_support()
            .w_full()
            .flex_shrink_0()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(rgb(p.border))
            .bg(rgb(p.card))
            .flex()
            .flex_col()
            .gap_1p5();

        if let Some(pill) = self.render_dictation_mic_pill(true, p, cx) {
            footer = footer.child(pill);
        }
        footer = footer.children(self.render_composer_popups(p, ComposerTarget::Thread, cx));

        footer = footer.child(
            div()
                .id("thread-composer-card")
                .test_support()
                .w_full()
                .min_w_0()
                .rounded(px(RADIUS_BUBBLE_PX))
                .bg(rgb(p.secondary))
                .border_1()
                .border_color(rgb(p.border))
                .p_2()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    Textarea::new(&self.thread_composer)
                        .aria_label("Thread reply composer")
                        .bordered(false)
                        .rounded(px(RADIUS_BUBBLE_PX)),
                )
                .child(
                    div()
                        .id("thread-action-bar")
                        .test_support()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_1()
                        .child(
                            div().flex().flex_row().items_center().gap_1p5().child(
                                div()
                                    .id("thread-dictate-btn")
                                    .test_support()
                                    .px_2p5()
                                    .py_1()
                                    .rounded(px(RADIUS_CHIP_PX))
                                    .bg(rgb(p.muted))
                                    .border_1()
                                    .border_color(rgb(p.border))
                                    .text_size(px(TYPE_LABEL_PX))
                                    .text_color(rgb(p.foreground))
                                    .when(self.vm.is_dictation_active(), |button| {
                                        button
                                            .bg(rgb(p.destructive))
                                            .border_color(rgb(p.destructive))
                                            .text_color(rgb(p.primary_foreground))
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh_deepgram_key_availability();
                                        this.vm.set_focus(FocusTarget::ThreadComposer);
                                        this.sync_selections_to_vm(cx);
                                        this.vm.toggle_dictation(true);
                                        this.sync_after_vm_change(window, cx);
                                    }))
                                    .child(if self.vm.is_dictation_active() {
                                        "Stop dictation"
                                    } else {
                                        "Dictate"
                                    }),
                            ),
                        )
                        .child(
                            div()
                                .id("thread-send-btn")
                                .test_support()
                                .px_3()
                                .py_1()
                                .rounded(px(RADIUS_CHIP_PX))
                                .bg(rgb(p.primary))
                                .text_color(rgb(p.primary_foreground))
                                .text_size(px(TYPE_LABEL_PX))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.sync_selections_to_vm(cx);
                                    this.vm.submit_thread_reply();
                                    this.vm.set_focus(FocusTarget::ThreadComposer);
                                    this.sync_after_vm_change(window, cx);
                                }))
                                .child("Reply"),
                        ),
                ),
        );

        // The broadcast row lives in the body column, above the dock's top border, so the thread
        // dock and the main composer dock break on one seam instead of two.
        let broadcast_row = is_slack.then(|| {
            div()
                .id("thread-broadcast-wrap")
                .test_support()
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .px_4()
                .pb_2p5()
                .key_context("PostboxThreadBroadcast")
                .track_focus(&self.thread_broadcast_focus)
                .child(
                    Checkbox::new("thread-broadcast-checkbox")
                        .label(format!("Also send to {chat_title}"))
                        .checked(broadcast_checked)
                        .on_change(cx.listener(|this, checked: &bool, window, cx| {
                            this.vm.set_thread_broadcast(*checked);
                            this.sync_after_vm_change(window, cx);
                        })),
                )
                .into_any_element()
        });

        let thread_key_ctx = match (
            self.vm.has_composer_popup_for(ComposerTarget::Thread),
            self.vm
                .live_dictation()
                .is_some_and(|d| d.in_thread && d.phase.is_active()),
        ) {
            (true, true) => "PostboxThreadPanel PostboxShortcodePopup PostboxDictating",
            (true, false) => "PostboxThreadPanel PostboxShortcodePopup",
            (false, true) => "PostboxThreadPanel PostboxDictating",
            (false, false) => "PostboxThreadPanel",
        };

        Some(
            div()
                .id("thread-panel")
                .test_support()
                .key_context(thread_key_ctx)
                .on_action(cx.listener(|this, _: &PasteImage, window, cx| {
                    this.handle_composer_paste(true, false, window, cx);
                }))
                .on_action(cx.listener(|this, _: &PasteRaw, window, cx| {
                    this.handle_composer_paste(true, true, window, cx);
                }))
                .w(px(THREAD_PANEL_WIDTH_PX))
                .flex_shrink_0()
                .max_w(px(620.0))
                .h_full()
                .bg(rgb(p.background))
                .border_l_1()
                .border_color(rgb(p.border))
                .flex()
                .flex_col()
                .child(header)
                .child(body)
                .children(broadcast_row)
                .child(footer)
                .into_any_element(),
        )
    }

    fn close_chat_menu(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.chat_menu.take().is_some() {
            cx.notify();
        }
    }

    /// Opens the Beeper-style `+` composer menu, remembering the chat it belongs to.
    pub(crate) fn toggle_composer_menu(&mut self) {
        if self.composer_menu_open {
            self.close_composer_menu();
        } else {
            self.message_menu = None;
            self.composer_menu_open = true;
            self.composer_menu_chat = self.vm.selected_chat().map(|c| c.key.id.clone());
        }
    }

    /// Closes the Beeper-style `+` composer menu. Callers repaint via `cx.notify()` or
    /// `sync_after_vm_change`.
    pub(crate) fn close_composer_menu(&mut self) {
        self.composer_menu_open = false;
        self.composer_menu_chat = None;
    }

    /// One row of the right-click chat menu, with its shortcut hint and dimming.
    fn render_chat_menu_item(
        &self,
        p: &ShadcnPalette,
        spec: ChatMenuItem,
        on_click: impl Fn(&mut Self) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ChatMenuItem {
            id,
            label,
            shortcut,
            dimmed,
        } = spec;
        let label_color = if dimmed {
            p.muted_foreground
        } else {
            p.foreground
        };
        div()
            .id(SharedString::from(id))
            .test_support()
            .aria_label(SharedString::from(label))
            .px_2p5()
            .h(px(CHAT_MENU_ITEM_HEIGHT_PX))
            .rounded(px(RADIUS_ROW_PX - 4.0))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .cursor_pointer()
            .hover(|style| style.bg(rgb(p.accent)))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                on_click(this);
                this.chat_menu = None;
                this.sync_after_vm_change(window, cx);
            }))
            .child(
                div()
                    .text_size(px(TYPE_LABEL_PX + 1.0))
                    .text_color(rgb(label_color))
                    .child(SharedString::from(label)),
            )
            .when_some(shortcut, |el, hint| {
                el.child(
                    div()
                        .font_family(FONT_MONO)
                        .text_size(px(TYPE_LABEL_PX))
                        .text_color(rgb(p.muted_foreground))
                        .child(hint),
                )
            })
            .into_any_element()
    }

    fn render_chat_context_menu(
        &self,
        p: &ShadcnPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(menu) = self.chat_menu.clone() else {
            return div().into_any_element();
        };
        let key = menu.key.clone();
        let pinned = self.vm.is_chat_pinned(&key);
        let show_archived = self.vm.show_archived_only() || self.vm.show_archived_inline();
        let archived = self
            .vm
            .chats()
            .iter()
            .find(|c| c.key == key)
            .map(|c| c.is_archived())
            .unwrap_or(show_archived)
            || show_archived;
        let kept = self.vm.is_chat_kept_archived(&key);

        let pin_key = key.clone();
        let archive_key = key.clone();
        let keep_key = key.clone();

        let mut items = vec![
            self.render_chat_menu_item(
                p,
                ChatMenuItem {
                    id: "chat-menu-pin",
                    label: if pinned {
                        "Unpin selected chat"
                    } else {
                        "Pin chat to top"
                    },
                    shortcut: None,
                    dimmed: false,
                },
                move |this| this.vm.toggle_pin_chat(&pin_key),
                cx,
            ),
            self.render_chat_menu_item(
                p,
                ChatMenuItem {
                    id: "chat-menu-archive",
                    label: if archived { "Unarchive" } else { "Archive" },
                    shortcut: Some("Ctrl+E"),
                    dimmed: false,
                },
                move |this| this.vm.toggle_chat_archive(&archive_key),
                cx,
            ),
        ];
        items.push(self.render_chat_menu_item(
            p,
            ChatMenuItem {
                id: "chat-menu-archive-forever",
                label: if kept {
                    "Archived forever"
                } else {
                    "Archive forever"
                },
                shortcut: Some("Ctrl+Shift+E"),
                dimmed: kept,
            },
            move |this| {
                if !this.vm.is_chat_kept_archived(&keep_key) {
                    this.vm.keep_chat_archived(&keep_key);
                }
            },
            cx,
        ));

        let hibernated = self.vm.is_chat_hibernated(&key);
        items.push(self.render_chat_menu_item(
            p,
            ChatMenuItem {
                id: "chat-menu-hibernate",
                label: if hibernated {
                    "Wake now"
                } else {
                    "Hibernate..."
                },
                shortcut: None,
                dimmed: false,
            },
            move |this| {
                if hibernated {
                    this.vm.wake_chat(&key);
                } else {
                    this.vm.open_hibernate_picker_for_chat(&key);
                }
            },
            cx,
        ));

        let bulk_count = self.vm.bulk_selected_count();
        let item_count = items.len() + usize::from(bulk_count > 0);
        let position = clamp_chat_menu_position(menu.position, item_count, window.viewport_size());

        let mut card = div()
            .id("chat-context-menu")
            .test_support()
            .absolute()
            .left(position.x)
            .top(position.y)
            .w(px(CHAT_MENU_WIDTH_PX))
            .p(px(CHAT_MENU_PADDING_PX))
            .rounded(px(RADIUS_ROW_PX))
            .bg(rgb(p.popover))
            .border_1()
            .border_color(rgb(p.border))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap_0p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());
        for item in items {
            card = card.child(item);
        }
        if bulk_count > 0 {
            card = card.child(
                div()
                    .px_2p5()
                    .h(px(CHAT_MENU_ITEM_HEIGHT_PX))
                    .flex()
                    .items_center()
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child(format!("{bulk_count} chats selected - Ctrl+E archives all")),
            );
        }

        div()
            .id("chat-context-menu-backdrop")
            .test_support()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_chat_menu(window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    this.close_chat_menu(window, cx);
                }),
            )
            .child(card)
            .into_any_element()
    }

    fn render_palette_overlay(&self, p: &ShadcnPalette, cx: &mut Context<Self>) -> AnyElement {
        let shell_query = cx.entity();
        let shell_select = cx.entity();
        let shell_confirm = cx.entity();
        let links_mode = self.vm.palette_mode() == PaletteMode::Links;
        let hibernate_mode = self.vm.palette_mode() == PaletteMode::HibernateTime;

        let mut cmd = Command::new(&self.palette_state)
            .bordered(false)
            .filterable(false)
            .placeholder(self.vm.palette_placeholder())
            .max_h(self.palette_list_max_height())
            .on_query(move |query, _window, cx| {
                shell_query.update(cx, |this, cx| {
                    this.vm.set_palette_query(query);
                    this.sync_sidebar_cache();
                    cx.notify();
                });
            })
            .on_select(move |index: IndexPath, _window, cx| {
                shell_select.update(cx, |this, _cx| {
                    this.vm.select_palette_section_row(index.section, index.row);
                });
            })
            .on_confirm(move |index: IndexPath, window, cx| {
                shell_confirm.update(cx, |this, cx| {
                    this.execute_palette_index(index, window, cx);
                });
            });

        for section in self.vm.palette_sections() {
            let mut group = CommandGroup::new().label(section.heading);
            for entry in section.items {
                if links_mode {
                    group = group.item(self.render_open_palette_item(&entry, p));
                    continue;
                }
                let label = if hibernate_mode {
                    match entry.subtitle {
                        Some(wake) => format!("{}  ({wake})", entry.label),
                        None => entry.label,
                    }
                } else if let Some(shortcut) = &entry.shortcut {
                    format!("{}  [{}]", entry.label, shortcut)
                } else {
                    entry.label
                };
                group = group.item(CommandItem::new().label(label));
            }
            cmd = cmd.group(group);
        }

        if links_mode {
            let fg = p.foreground;
            let muted = p.muted_foreground;
            let border = p.border;
            cmd = cmd
                .empty(move |_state, _window, _cx| {
                    div()
                        .id("open-palette-empty")
                        .test_support()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_4()
                        .child(
                            div()
                                .text_size(px(TYPE_CHAT_NAME_PX))
                                .text_color(rgb(fg))
                                .child("No links in this chat"),
                        )
                        .child(
                            div()
                                .text_size(px(TYPE_LABEL_PX))
                                .text_color(rgb(muted))
                                .child("Message URLs and link previews show up here."),
                        )
                        .into_any_element()
                })
                .header(move |_state, _window, _cx| {
                    div()
                        .id("open-palette-header")
                        .test_support()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(rgb(border))
                        .child(
                            div()
                                .text_size(px(TYPE_CHAT_NAME_PX))
                                .text_color(rgb(fg))
                                .child("Open"),
                        )
                        .child(
                            div()
                                .text_size(px(TYPE_LABEL_PX))
                                .text_color(rgb(muted))
                                .child("Enter opens \u{00B7} Esc closes"),
                        )
                        .into_any_element()
                });
        }

        div()
            .id("command-palette-backdrop")
            .test_support()
            .key_context("PostboxPalette")
            .absolute()
            .inset_0()
            .bg(hsla(0.0, 0.0, 0.0, 0.55))
            .flex()
            .items_start()
            .justify_center()
            .pt(px(72.0))
            .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                this.close_palette(window, cx);
            }))
            .on_click(cx.listener(|this, _, window, cx| {
                this.close_palette(window, cx);
            }))
            .child(
                div()
                    .id("command-palette-overlay")
                    .test_support()
                    .w(px(if links_mode { 620.0 } else { 580.0 }))
                    .rounded(px(RADIUS_MODAL_PX))
                    .overflow_hidden()
                    .bg(rgb(p.popover))
                    .border_1()
                    .border_color(rgb(p.border))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(cmd),
            )
            .into_any_element()
    }

    /// The `Open` palette grows with the link list, but never past the window.
    fn palette_list_max_height(&self) -> Pixels {
        if self.vm.palette_mode() == PaletteMode::Links {
            px(460.0)
        } else {
            px(380.0)
        }
    }

    /// One row of the Superhuman-style `Open` dialog: blue link text, or a paperclip.
    fn render_open_palette_item(
        &self,
        entry: &crate::palette::PaletteEntry,
        p: &ShadcnPalette,
    ) -> CommandItem {
        let is_link = crate::timeline::is_safe_link_target(&entry.label);
        let fg = if is_link {
            p.link_color(p.popover)
        } else {
            p.foreground
        };
        let muted = p.muted_foreground;
        let label = entry.label.clone();
        CommandItem::new().child(move |_window, _cx| {
            // Built per render: `IconName` is not `Copy`, so the closure cannot hold one.
            let glyph = if is_link {
                gpui_kit::component::IconName::ExternalLink
            } else {
                gpui_kit::component::IconName::FileText
            };
            div()
                .id(SharedString::from(format!("open-item-{label}")))
                .test_support()
                .flex()
                .flex_row()
                .items_start()
                .gap_2()
                .flex_1()
                .child(
                    div().flex_shrink_0().mt(px(2.0)).child(
                        gpui_kit::component::Icon::new(glyph)
                            .size_4()
                            .text_color(rgb(muted)),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(TYPE_CHAT_NAME_PX))
                        .text_color(rgb(fg))
                        .line_clamp(2)
                        .child(label.clone()),
                )
                .into_any_element()
        })
    }

    fn render_shortcuts_overlay(
        &self,
        p: &ShadcnPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let groups = f1_shortcut_groups();
        let viewport = window.viewport_size();
        let modal_w = (f32::from(viewport.width) - 48.0).clamp(320.0, 960.0);
        let modal_h = (f32::from(viewport.height) - 48.0).clamp(280.0, 740.0);
        let two_col = modal_w >= 680.0;

        let render_column = |col_groups: &[postbox_keymap::ShortcutGroup], start_ix: usize| {
            let mut col = div().flex_1().min_w_0().flex().flex_col().gap_4();
            for (local_ix, group) in col_groups.iter().enumerate() {
                let group_ix = start_ix + local_ix;
                let mut card = div().w_full().min_w_0().flex().flex_col().gap_1p5().child(
                    div()
                        .text_size(px(TYPE_CHAT_NAME_PX))
                        .text_color(rgb(p.foreground))
                        .pb_1()
                        .border_b_1()
                        .border_color(rgb(p.border))
                        .child(group.name),
                );
                for (item_ix, item) in group.items.iter().enumerate() {
                    card = card.child(
                        div()
                            .id(SharedString::from(format!(
                                "f1-shortcut-row-{group_ix}-{item_ix}"
                            )))
                            .test_support()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_start()
                            .justify_between()
                            .gap_3()
                            .py_0p5()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(TYPE_TIME_PX))
                                    .text_color(rgb(p.muted_foreground))
                                    .child(item.desc),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "f1-shortcut-key-{group_ix}-{item_ix}"
                                    )))
                                    .test_support()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(RADIUS_CHIP_PX))
                                    .bg(rgb(p.muted))
                                    .border_1()
                                    .border_color(rgb(p.border))
                                    .font_family(FONT_MONO)
                                    .text_size(px(TYPE_LABEL_PX))
                                    .text_color(rgb(p.foreground))
                                    .whitespace_nowrap()
                                    .child(item.key),
                            ),
                    );
                }
                col = col.child(card);
            }
            col
        };

        let content = if two_col {
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_start()
                .gap_6()
                .child(render_column(&groups[..2], 0))
                .child(render_column(&groups[2..], 2))
        } else {
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_4()
                .child(render_column(groups, 0))
        };
        let body = div()
            .id("f1-shortcuts-scroll")
            .test_support()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.shortcuts_scroll)
            .flex()
            .flex_col()
            .pr_2()
            .child(content);

        div()
            .id("f1-shortcuts-backdrop")
            .test_support()
            .absolute()
            .inset_0()
            .bg(hsla(0.0, 0.0, 0.0, 0.55))
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .on_click(cx.listener(|this, _, window, cx| {
                this.vm.close_shortcuts();
                this.sync_after_vm_change(window, cx);
            }))
            .child(
                div()
                    .id("f1-shortcuts-modal")
                    .test_support()
                    .w(px(modal_w))
                    .h(px(modal_h))
                    .overflow_hidden()
                    .rounded(px(RADIUS_MODAL_PX))
                    .bg(rgb(p.popover))
                    .border_1()
                    .border_color(rgb(p.border))
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(18.0))
                                    .text_color(rgb(p.foreground))
                                    .child("Keyboard Shortcuts"),
                            )
                            .child(
                                div()
                                    .text_size(px(TYPE_TIME_PX))
                                    .text_color(rgb(p.muted_foreground))
                                    .child("Press Esc or F1 to close"),
                            ),
                    )
                    .child(body),
            )
            .into_any_element()
    }
}

impl Focusable for PostboxShell {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.root_focus.clone()
    }
}

impl Render for PostboxShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frames_rendered = self.frames_rendered.saturating_add(1);
        let now_ms = crate::viewmodel::now_epoch_millis_public() as u64;
        self.fps_meter.on_frame(now_ms, self.frames_rendered);
        // Milestone 7: an old status card folds itself away on the next painted frame.
        if self.vm.tick_status_card(now_ms) {
            cx.notify();
        }
        let title = self.vm.window_title();
        if title != self.last_window_title {
            window.set_window_title(&title);
            self.last_window_title = title;
        }

        let p = ShadcnPalette::for_choice(self.vm.theme());
        let shell_for_timeline = cx.entity();
        let bulk_count = self.vm.bulk_selected_count();

        let mut sidebar_pane = div()
            .id("chat-sidebar")
            .test_support()
            .track_focus(&self.sidebar_focus)
            .key_context("PostboxChatList")
            .w(px(SIDEBAR_WIDTH_PX))
            .h_full()
            .bg(rgb(p.sidebar))
            .border_r_1()
            .border_color(rgb(p.border))
            .flex()
            .flex_col()
            .child(self.render_sidebar_header(&p, cx));

        if let Some(rule) = self.vm.active_view_hibernation() {
            let wake = self.vm.hibernation_wake_label(rule);
            sidebar_pane = sidebar_pane.child(
                div()
                    .id("hibernated-workspace-banner")
                    .test_support()
                    .px_3()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child(gpui_kit::component::Icon::new(IconName::Moon))
                    .child(format!("Hibernated until {wake}"))
                    .child(
                        div()
                            .id("hibernated-wake-now-btn")
                            .test_support()
                            .aria_label("Wake now")
                            .cursor_pointer()
                            .child("Wake now")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.vm.wake_active_view();
                                this.sync_after_vm_change(window, cx);
                            })),
                    ),
            );
        }

        // Compact inline bulk-archive banner shown ONLY while Ctrl+A selection is active (zero permanent toolbar).
        if bulk_count > 0 {
            sidebar_pane = sidebar_pane.child(
                div()
                    .id("bulk-selection-banner")
                    .test_support()
                    .px_3()
                    .py_2()
                    .bg(rgb(p.secondary))
                    .border_b_1()
                    .border_color(rgb(p.border))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(TYPE_LABEL_PX))
                            .text_color(rgb(p.foreground))
                            .child(format!("{bulk_count} selected")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("bulk-archive-btn")
                                    .test_support()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(RADIUS_CHIP_PX))
                                    .bg(rgb(p.primary))
                                    .text_size(px(TYPE_LABEL_PX))
                                    .text_color(rgb(p.primary_foreground))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.vm.archive_selected();
                                        this.sync_after_vm_change(window, cx);
                                    }))
                                    .child("Archive"),
                            )
                            .child(
                                div()
                                    .id("bulk-cancel-btn")
                                    .test_support()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(RADIUS_CHIP_PX))
                                    .bg(rgb(p.muted))
                                    .text_size(px(TYPE_LABEL_PX))
                                    .text_color(rgb(p.muted_foreground))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.vm.cancel_bulk_selection();
                                        this.sync_after_vm_change(window, cx);
                                    }))
                                    .child("Cancel"),
                            ),
                    ),
            );
        }

        sidebar_pane = sidebar_pane.child(if self.sidebar_rows_cache.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .text_size(px(TYPE_TIME_PX))
                .text_color(rgb(p.muted_foreground))
                .child(self.vm.hub_status().sidebar_empty_label())
                .into_any_element()
        } else {
            v_virtual_list(
                cx.entity(),
                "chat-sidebar-list",
                self.sidebar_item_sizes.clone(),
                |this, visible_range, window, cx| {
                    this.track_visible_sidebar_rows(&visible_range, window, cx);
                    visible_range
                        .map(|ix| this.render_chat_row(ix, cx))
                        .collect()
                },
            )
            .track_scroll(&self.sidebar_scroll)
            .flex_1()
            .w_full()
            .into_any_element()
        });

        let timeline_pane = if self.vm.timeline_items().is_empty() {
            if self.vm.chats().is_empty() || !self.vm.hub_status().is_configured() {
                self.render_hub_status_card(&p, cx)
            } else {
                div()
                    .id("message-timeline-empty")
                    .test_support()
                    .flex_1()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .child(
                        div()
                            .text_size(px(TYPE_CHAT_NAME_PX))
                            .text_color(rgb(p.muted_foreground))
                            .child("No messages yet"),
                    )
                    .into_any_element()
            }
        } else {
            MessageScroller::new(
                "message-timeline",
                self.timeline_state.clone(),
                move |ix, window, cx| {
                    shell_for_timeline.read(cx).render_timeline_row(
                        ix,
                        shell_for_timeline.clone(),
                        window,
                    )
                },
            )
            .flex_1()
            .w_full()
            // Message rows own group spacing; the scroller's default adds a gap to every row.
            .with_row_style(gpui_kit::StyleRefinement::default().pb_0())
            .with_bottom_fade(rgb(p.background))
            // The floating composer card already sits over the bottom edge of the timeline,
            // so the scroller's own bottom-center jump button would be trapped behind it.
            // The chat header keeps its Jump to latest button.
            .jump_button(false)
            .into_any_element()
        };

        // PORU-24: the composer floats over the timeline as one rounded card. The reply
        // preview and the staged attachments live inside its top; the mention/shortcode
        // popups and the `+` menu anchor directly above it.
        let drop_accent = p.primary;
        let drop_background = p.accent;
        let composer_radius = composer_card_radius_px(
            !self.vm.staged_attachments().is_empty(),
            self.vm.reply_preview_target().is_some(),
            self.vm.composer_text(),
        );
        let mut composer_section = div()
            .id("composer-container")
            .test_support()
            .rounded(px(composer_radius))
            .key_context(
                match (
                    self.vm.composer_text().is_empty(),
                    self.vm.has_composer_popup_for(ComposerTarget::Main),
                    self.vm
                        .live_dictation()
                        .is_some_and(|d| !d.in_thread && d.phase.is_active()),
                ) {
                    (true, true, true) => {
                        "PostboxComposerEmpty PostboxShortcodePopup PostboxDictating"
                    }
                    (true, true, false) => "PostboxComposerEmpty PostboxShortcodePopup",
                    (true, false, true) => "PostboxComposerEmpty PostboxDictating",
                    (true, false, false) => "PostboxComposerEmpty",
                    (false, true, true) => "PostboxComposer PostboxShortcodePopup PostboxDictating",
                    (false, true, false) => "PostboxComposer PostboxShortcodePopup",
                    (false, false, true) => "PostboxComposer PostboxDictating",
                    (false, false, false) => "PostboxComposer",
                },
            )
            .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(p.border))
            .shadow_lg()
            .px_2()
            .py_1p5()
            .flex()
            .flex_col()
            .gap_1p5();

        if let Some((sender, snippet)) = self.vm.reply_preview_target() {
            composer_section = composer_section.child(
                div()
                    .id("composer-reply-preview")
                    .test_support()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2p5()
                    .px_2p5()
                    .py_1p5()
                    .rounded(px(REPLY_PREVIEW_RADIUS_PX))
                    .bg(rgb(p.secondary))
                    .border_1()
                    .border_color(rgb(p.border))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_stretch()
                            .gap_2p5()
                            .child(
                                div()
                                    .id("composer-reply-quote-bar")
                                    .test_support()
                                    .w(px(2.0))
                                    .my_0p5()
                                    .rounded_full()
                                    .flex_shrink_0()
                                    .bg(rgb(p.muted_foreground)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(px(TYPE_LABEL_PX))
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(rgb(p.foreground))
                                            .truncate()
                                            .child(format!("Replying to {sender}")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(TYPE_TIME_PX))
                                            .text_color(rgb(p.muted_foreground))
                                            .truncate()
                                            .child(snippet),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("composer-reply-cancel-btn")
                            .test_support()
                            .flex_shrink_0()
                            .p_1()
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(rgb(p.muted_foreground))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(p.accent)))
                            .on_click(cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.vm.cancel_reply();
                                this.vm.set_focus(FocusTarget::Composer);
                                this.sync_after_vm_change(window, cx);
                            }))
                            .child(small_icon(gpui_kit::assets::IconName::X)),
                    ),
            );
        }

        if let Some(strip) = self.render_staged_attachments_strip(&p, cx) {
            composer_section = composer_section.child(strip);
        }

        composer_section = composer_section
            // The card is opaque, so a click on its textarea, its buttons or its own padding
            // must never reach a message, a link, an image or the scroller underneath. The
            // transparent side margins live on the `composer-anchor` wrapper, so they stay
            // pass-through and clicks outside the card still hit the timeline.
            .block_mouse_except_scroll()
            // External file submits are mouse-up events, which this card otherwise blocks.
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                cx.stop_propagation();
                this.vm.stage_dropped_files(paths.paths());
                this.sync_after_vm_change(window, cx);
            }))
            .drag_over::<ExternalPaths>(move |style, _, _, _| {
                style
                    .border_color(rgb(drop_accent))
                    .bg(rgb(drop_background))
            })
            .group_drag_over::<ExternalPaths>("file-drop-target", move |style| {
                style
                    .border_color(rgb(drop_accent))
                    .bg(rgb(drop_background))
            })
            // The `+` button and the `+` menu stop propagation, so a left click that lands
            // anywhere else on the card closes an open menu.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _window, cx| {
                    if this.composer_menu_open {
                        this.close_composer_menu();
                        cx.notify();
                    }
                }),
            )
            // `Textarea` propagates a submitting Enter, and the message list around the card binds
            // Enter to `OpenImageLightbox`: sending must never also open a highlighted image.
            .on_action(cx.listener(|this, _: &OpenImageLightbox, _, cx| {
                if this.vm.composer_text().trim().is_empty()
                    && this.vm.staged_attachments().is_empty()
                {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &PasteImage, window, cx| {
                this.handle_composer_paste(false, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PasteRaw, window, cx| {
                this.handle_composer_paste(false, true, window, cx);
            }))
            .child(
                div()
                    .id("composer-row")
                    .flex()
                    .flex_row()
                    .items_end()
                    .gap_2()
                    .child(self.render_composer_plus_button(&p, cx))
                    .child(
                        div().flex_1().min_w_0().child(
                            Textarea::new(&self.composer)
                                .aria_label("Message composer")
                                .bordered(false),
                        ),
                    )
                    .child(self.render_composer_action_cluster(&p, cx)),
            );

        let mut main_column = div()
            .id("chat-main-column")
            .test_support()
            .track_focus(&self.message_list_focus)
            .key_context("PostboxMessageList")
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(p.background));
        main_column = main_column.child(self.render_chat_header(&p, cx));
        if let Some(voice_bar) = self.render_voice_playback_bar(&p, cx) {
            main_column = main_column.child(voice_bar);
        }
        // Milestone 7: a dismissible, non-modal card sits above the timeline and never blocks
        // the composer, the sidebar or the palette.
        let mut main_column = main_column;
        let update_card = self.render_update_card(&p, cx);
        let status_card = self.render_status_card(&p, cx);
        if update_card.is_some() || status_card.is_some() {
            main_column = main_column.child(
                div()
                    .w_full()
                    .max_w(px(CHAT_COLUMN_MAX_WIDTH_PX))
                    .mx_auto()
                    .px_4()
                    .pt_2()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .children(update_card)
                    .children(status_card),
            );
        }
        // PORU-24: the timeline and the floating composer share one relative container, so
        // the timeline runs right behind the floating card instead of stopping above a
        // full-width opaque footer.
        let composer_popups = self.render_composer_popups(&p, ComposerTarget::Main, cx);
        let composer_plus_menu = if self.composer_menu_open {
            Some(self.render_composer_plus_menu(&p, cx))
        } else {
            None
        };
        let main_column = main_column.child(
            div()
                .id("chat-timeline-dock")
                .test_support()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .child(timeline_pane)
                .child(
                    div()
                        .id("composer-dock")
                        .absolute()
                        .bottom(px(COMPOSER_FLOAT_GAP_PX))
                        .left_0()
                        .right_0()
                        .child(
                            div()
                                .id("composer-anchor")
                                .w_full()
                                .max_w(px(CHAT_COLUMN_MAX_WIDTH_PX))
                                .mx_auto()
                                .px_4()
                                .flex()
                                .flex_col()
                                .children(composer_popups)
                                .children(composer_plus_menu)
                                .child(composer_section),
                        ),
                ),
        );

        // ZERO TOOLBAR: Root container holds only View Rail + Virtualized Sidebar + Timeline/Composer + Optional Thread Panel + Overlays.
        let mut root = div()
            .id("postbox-root")
            .group("file-drop-target")
            .test_support()
            .track_focus(&self.root_focus)
            .key_context("PostboxWorkspace")
            .relative()
            .flex()
            .flex_row()
            .size_full()
            .bg(rgb(p.background))
            .text_color(rgb(p.foreground))
            .font_family(FONT_SANS)
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                cx.stop_propagation();
                this.vm.stage_dropped_files(paths.paths());
                this.sync_after_vm_change(window, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _window, cx| {
                    // A left click that still reaches the root landed outside the `+` menu
                    // and the `+` button (both stop propagation), so it closes the menu.
                    if this.composer_menu_open {
                        this.close_composer_menu();
                        cx.notify();
                    }
                }),
            )
            .on_modifiers_changed(cx.listener(
                |this, event: &ModifiersChangedEvent, _window, cx| {
                    let ctrl_only = event.modifiers.control
                        && !event.modifiers.alt
                        && !event.modifiers.shift
                        && !event.modifiers.platform;
                    let changed = if ctrl_only {
                        this.vm.on_ctrl_down()
                    } else {
                        this.vm.on_ctrl_up()
                    };
                    if changed {
                        this.sync_sidebar_cache();
                        cx.notify();
                    }
                },
            ))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match postbox_keymap::voice_key(
                    &event.keystroke.key,
                    event.keystroke.modifiers.control,
                    event.keystroke.modifiers.shift,
                    event.keystroke.modifiers.alt,
                    event.is_held,
                ) {
                    postbox_keymap::VoiceKeyOutcome::Ignore => {}
                    postbox_keymap::VoiceKeyOutcome::ConsumeRepeat => {
                        cx.stop_propagation();
                        return;
                    }
                    postbox_keymap::VoiceKeyOutcome::StartOrFinish => {
                        cx.stop_propagation();
                        if this.vm.toggle_voice_recording(window.is_window_active()) {
                            this.sync_after_vm_change(window, cx);
                        }
                        return;
                    }
                }

                let modal_open = this.vm.palette_open()
                    || this.vm.shortcuts_open()
                    || this.vm.lightbox().is_some()
                    || this.vm.emoji_picker().is_some()
                    || this.vm.giphy_picker().is_open()
                    || this.vm.has_composer_popup();
                if !modal_open {
                    match postbox_keymap::dictation_key(
                        &event.keystroke.key,
                        event.keystroke.modifiers.control,
                        event.keystroke.modifiers.shift,
                        event.keystroke.modifiers.alt,
                        event.is_held,
                        this.vm.is_dictation_active(),
                    ) {
                        postbox_keymap::DictationKeyOutcome::Ignore => {}
                        postbox_keymap::DictationKeyOutcome::ConsumeRepeat => {
                            cx.stop_propagation();
                        }
                        postbox_keymap::DictationKeyOutcome::Toggle => {
                            cx.stop_propagation();
                            this.sync_selections_to_vm(cx);
                            this.refresh_deepgram_key_availability();
                            if this.vm.toggle_dictation(window.is_window_active()) {
                                this.sync_after_vm_change(window, cx);
                            }
                        }
                        postbox_keymap::DictationKeyOutcome::FinishAndSend => {
                            cx.stop_propagation();
                            this.sync_selections_to_vm(cx);
                            if this.vm.finish_dictation_and_auto_send() {
                                this.sync_after_vm_change(window, cx);
                            }
                        }
                        postbox_keymap::DictationKeyOutcome::Cancel => {
                            cx.stop_propagation();
                            if this.vm.cancel_dictation() {
                                this.sync_after_vm_change(window, cx);
                            }
                        }
                    }
                }
            }))
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_action(cx.listener(|this, _: &OpenPalette, window, cx| {
                this.dispatch_vm_action(PbAction::OpenPalette, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowShortcutsHelp, window, cx| {
                this.dispatch_vm_action(PbAction::ShowShortcutsHelp, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SearchChats, window, cx| {
                this.dispatch_vm_action(PbAction::SearchChats, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ClearSearchOrBack, window, cx| {
                // `Esc` closes the Beeper `+` composer menu before any other escape step.
                if this.composer_menu_open {
                    this.close_composer_menu();
                    cx.notify();
                    return;
                }
                // `Esc` closes the right-click chat menu before it clears a filter or a reply.
                if this.chat_menu.is_some() {
                    this.close_chat_menu(window, cx);
                    return;
                }
                if this.message_menu.is_some() {
                    this.close_message_menu(cx);
                    return;
                }
                if this.lightbox_menu.is_some() {
                    this.close_lightbox_menu(cx);
                    return;
                }
                this.dispatch_vm_action(PbAction::ClearSearchOrBack, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleUnread, window, cx| {
                this.dispatch_vm_action(PbAction::ToggleUnread, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleArchived, window, cx| {
                this.dispatch_vm_action(PbAction::ToggleArchived, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ArchiveSelected, window, cx| {
                this.dispatch_vm_action(PbAction::ArchiveSelected, window, cx);
            }))
            .on_action(cx.listener(|this, _: &KeepArchivedSelected, window, cx| {
                this.dispatch_vm_action(PbAction::KeepArchivedSelected, window, cx);
            }))
            // `Z` binds on the message pane, which holds the composer: a `z` typed there must
            // reach the text, so the action only fires from the chat list or the message list.
            .on_action(cx.listener(|this, _: &UndoArchive, window, cx| {
                if this.sidebar_focus.is_focused(window)
                    || this.message_list_focus.is_focused(window)
                {
                    this.dispatch_vm_action(PbAction::UndoArchive, window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(
                cx.listener(|this, _: &UndoArchiveFromComposer, window, cx| {
                    if this.composer_dirty_for_undo || !this.vm.can_undo_archive() {
                        cx.propagate();
                    } else {
                        this.dispatch_vm_action(PbAction::UndoArchive, window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &SelectAllChats, window, cx| {
                this.dispatch_vm_action(PbAction::SelectAllChats, window, cx);
            }))
            .on_action(cx.listener(|this, _: &Refresh, window, cx| {
                this.dispatch_vm_action(PbAction::Refresh, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RestartLiveSync, window, cx| {
                this.dispatch_vm_action(PbAction::RestartLiveSync, window, cx);
            }))
            .on_action(cx.listener(|this, _: &Quit, window, cx| {
                this.dispatch_vm_action(PbAction::Quit, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextChat, window, cx| {
                this.dispatch_vm_action(PbAction::NextChat, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevChat, window, cx| {
                this.dispatch_vm_action(PbAction::PrevChat, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FirstChat, window, cx| {
                this.dispatch_vm_action(PbAction::FirstChat, window, cx);
            }))
            .on_action(cx.listener(|this, _: &LastChat, window, cx| {
                this.dispatch_vm_action(PbAction::LastChat, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PageUpChats, window, cx| {
                this.dispatch_vm_action(PbAction::PageUpChats, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PageDownChats, window, cx| {
                this.dispatch_vm_action(PbAction::PageDownChats, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChatSlot1, window, cx| {
                this.dispatch_vm_action(PbAction::OpenChatSlot(1), window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChatSlot2, window, cx| {
                this.dispatch_vm_action(PbAction::OpenChatSlot(2), window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChatSlot3, window, cx| {
                this.dispatch_vm_action(PbAction::OpenChatSlot(3), window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChatSlot4, window, cx| {
                this.dispatch_vm_action(PbAction::OpenChatSlot(4), window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChatSlot5, window, cx| {
                this.dispatch_vm_action(PbAction::OpenChatSlot(5), window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChatSlot6, window, cx| {
                this.dispatch_vm_action(PbAction::OpenChatSlot(6), window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChatSlot7, window, cx| {
                this.dispatch_vm_action(PbAction::OpenChatSlot(7), window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChatSlot8, window, cx| {
                this.dispatch_vm_action(PbAction::OpenChatSlot(8), window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChatSlot9, window, cx| {
                this.dispatch_vm_action(PbAction::OpenChatSlot(9), window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchCombinedInbox, window, cx| {
                this.dispatch_vm_action(PbAction::SwitchCombinedInbox, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchAccountView2, window, cx| {
                this.dispatch_vm_action(PbAction::SwitchAccountView(2), window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchAccountView3, window, cx| {
                this.dispatch_vm_action(PbAction::SwitchAccountView(3), window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchAccountView4, window, cx| {
                this.dispatch_vm_action(PbAction::SwitchAccountView(4), window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchAccountView5, window, cx| {
                this.dispatch_vm_action(PbAction::SwitchAccountView(5), window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchAccountView6, window, cx| {
                this.dispatch_vm_action(PbAction::SwitchAccountView(6), window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchAccountView7, window, cx| {
                this.dispatch_vm_action(PbAction::SwitchAccountView(7), window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchAccountView8, window, cx| {
                this.dispatch_vm_action(PbAction::SwitchAccountView(8), window, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchAccountView9, window, cx| {
                this.dispatch_vm_action(PbAction::SwitchAccountView(9), window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextMessage, window, cx| {
                this.dispatch_vm_action(PbAction::NextMessage, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevMessage, window, cx| {
                this.dispatch_vm_action(PbAction::PrevMessage, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PageUpMessages, window, cx| {
                this.dispatch_vm_action(PbAction::PageUpMessages, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PageDownMessages, window, cx| {
                this.dispatch_vm_action(PbAction::PageDownMessages, window, cx);
            }))
            .on_action(cx.listener(|this, _: &JumpLatest, window, cx| {
                this.dispatch_vm_action(PbAction::JumpLatest, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ReplyToMessage, window, cx| {
                this.dispatch_vm_action(PbAction::ReplyToMessage, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenThread, window, cx| {
                this.dispatch_vm_action(PbAction::OpenThread, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ResendFailedMessage, window, cx| {
                this.dispatch_vm_action(PbAction::ResendFailedMessage, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseThreadPanel, window, cx| {
                this.dispatch_vm_action(PbAction::CloseThreadPanel, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CycleThreadFocus, window, cx| {
                this.dispatch_vm_action(PbAction::CycleThreadFocus, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleThreadBroadcast, window, cx| {
                this.dispatch_vm_action(PbAction::ToggleThreadBroadcast, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenLinksAndMedia, window, cx| {
                this.dispatch_vm_action(PbAction::OpenLinksAndMedia, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusComposer, window, cx| {
                this.dispatch_vm_action(PbAction::FocusComposer, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FontSmaller, window, cx| {
                this.dispatch_vm_action(PbAction::FontSmaller, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FontLarger, window, cx| {
                this.dispatch_vm_action(PbAction::FontLarger, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FontReset, window, cx| {
                this.dispatch_vm_action(PbAction::FontReset, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ReactToMessage, window, cx| {
                this.dispatch_vm_action(PbAction::ReactToMessage, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenImageLightbox, window, cx| {
                this.dispatch_vm_action(PbAction::OpenImageLightbox, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseLightbox, window, cx| {
                if this.lightbox_menu.is_some() {
                    this.close_lightbox_menu(cx);
                    return;
                }
                this.dispatch_vm_action(PbAction::CloseLightbox, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevLightboxImage, window, cx| {
                this.dispatch_vm_action(PbAction::PrevLightboxImage, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextLightboxImage, window, cx| {
                this.dispatch_vm_action(PbAction::NextLightboxImage, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomInLightbox, window, cx| {
                this.dispatch_vm_action(PbAction::ZoomInLightbox, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomOutLightbox, window, cx| {
                this.dispatch_vm_action(PbAction::ZoomOutLightbox, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ResetLightboxZoom, window, cx| {
                this.dispatch_vm_action(PbAction::ResetLightboxZoom, window, cx);
            }))
            .on_action(cx.listener(|this, _: &DownloadLightboxImage, window, cx| {
                this.dispatch_vm_action(PbAction::DownloadLightboxImage, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EmojiMoveUp, window, cx| {
                this.dispatch_vm_action(PbAction::EmojiMoveUp, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EmojiMoveDown, window, cx| {
                this.dispatch_vm_action(PbAction::EmojiMoveDown, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EmojiMoveLeft, window, cx| {
                this.dispatch_vm_action(PbAction::EmojiMoveLeft, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EmojiMoveRight, window, cx| {
                this.dispatch_vm_action(PbAction::EmojiMoveRight, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EmojiActivate, window, cx| {
                this.dispatch_vm_action(PbAction::EmojiActivate, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseEmojiPicker, window, cx| {
                this.dispatch_vm_action(PbAction::CloseEmojiPicker, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShortcodePrev, window, cx| {
                this.dispatch_vm_action(PbAction::ShortcodePrev, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShortcodeNext, window, cx| {
                this.dispatch_vm_action(PbAction::ShortcodeNext, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShortcodeAccept, window, cx| {
                this.dispatch_vm_action(PbAction::ShortcodeAccept, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseShortcodePopup, window, cx| {
                this.dispatch_vm_action(PbAction::CloseShortcodePopup, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PlayPauseVoice, window, cx| {
                this.dispatch_vm_action(PbAction::PlayPauseVoice, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTranscript, window, cx| {
                this.dispatch_vm_action(PbAction::ToggleTranscript, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleVoiceRecord, window, cx| {
                this.dispatch_vm_action(PbAction::ToggleVoiceRecord, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FinishVoiceRecord, window, cx| {
                this.dispatch_vm_action(PbAction::FinishVoiceRecord, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CancelVoiceRecord, window, cx| {
                this.dispatch_vm_action(PbAction::CancelVoiceRecord, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDictation, window, cx| {
                this.dispatch_vm_action(PbAction::ToggleDictation, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FinishDictation, window, cx| {
                this.sync_selections_to_vm(cx);
                this.dispatch_vm_action(PbAction::FinishDictation, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CancelDictation, window, cx| {
                this.dispatch_vm_action(PbAction::CancelDictation, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CopyMessageText, window, cx| {
                this.dispatch_vm_action(PbAction::CopyMessageText, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SmartCopy, window, cx| {
                if this.vm.lightbox().is_some() {
                    this.lightbox_menu = None;
                    this.copy_lightbox_image_ui(window, cx);
                    return;
                }
                if !this.copy_window_text_selection(window, cx) {
                    this.dispatch_vm_action(PbAction::SmartCopy, window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &gpui_kit::base::input::Copy, window, cx| {
                    if !this.copy_window_text_selection(window, cx) {
                        cx.propagate();
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &PaletteNext, window, cx| {
                this.dispatch_vm_action(PbAction::PaletteNext, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PalettePrev, window, cx| {
                this.dispatch_vm_action(PbAction::PalettePrev, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PaletteActivate, window, cx| {
                this.dispatch_vm_action(PbAction::PaletteActivate, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ClosePalette, window, cx| {
                this.dispatch_vm_action(PbAction::ClosePalette, window, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveViewUp, window, cx| {
                this.dispatch_vm_action(PbAction::MoveViewUp, window, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveViewDown, window, cx| {
                this.dispatch_vm_action(PbAction::MoveViewDown, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleVideoFullscreen, window, cx| {
                this.toggle_video_fullscreen_ui(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseVideoPlayer, window, cx| {
                this.handle_video_escape(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleVideoPlayPause, window, cx| {
                this.toggle_video_play_pause_ui(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleVideoMute, _, cx| {
                this.toggle_video_mute_ui(cx);
            }))
            .child(self.render_view_rail(&p, cx))
            .child(sidebar_pane)
            .child(main_column);

        if let Some(thread_panel) = self.render_thread_panel(&p, cx) {
            root = root.child(thread_panel);
        }

        let player = self.render_video_player_overlay(&p, &self.video_player_focus, window, cx);
        if let Some(player) = player {
            root = root.child(player);
        }

        let lightbox_overlay = self.render_lightbox_overlay(&p, &self.lightbox_focus, window, cx);
        if let Some(lightbox) = lightbox_overlay {
            root = root.child(lightbox);
        } else if let Some(emoji_picker) = self.render_emoji_picker_overlay(
            &p,
            &self.emoji_picker_focus,
            &self.emoji_search_input,
            cx,
        ) {
            root = root.child(emoji_picker);
        } else if let Some(giphy_picker) = self.render_giphy_picker_overlay(
            &p,
            &self.giphy_picker_focus,
            &self.giphy_search_input,
            cx,
        ) {
            root = root.child(giphy_picker);
        } else if self.vm.palette_open() {
            root = root.child(self.render_palette_overlay(&p, cx));
        } else if self.vm.shortcuts_open() {
            root = root.child(self.render_shortcuts_overlay(&p, window, cx));
        }

        // Drawn last so the menu always wins the pointer over the rows it opened from.
        if self.chat_menu.is_some()
            && !self.vm.palette_open()
            && !self.vm.shortcuts_open()
            && self.vm.lightbox().is_none()
        {
            root = root.child(self.render_chat_context_menu(&p, window, cx));
        }
        if self.message_menu.is_some()
            && !self.vm.palette_open()
            && !self.vm.shortcuts_open()
            && self.vm.lightbox().is_none()
        {
            root = root.child(self.render_message_context_menu(&p, window, cx));
        }

        root
    }
}

/// Launches the real GPUI + `gpui-kit 0.11.0` desktop window with the provided launch context.
pub fn run_desktop(launch_ctx: PostboxLaunchContext) {
    let settings = launch_ctx.store.load_ui_settings().unwrap_or_default();
    let initial_title = postbox_core::ViewTab::CombinedInbox.window_title(&launch_ctx.version);
    // The updater relaunch passes the geometry it left, so the new build opens maximized on
    // the same monitor instead of snapping back to the default rectangle.
    let initial_bounds = crate::desktop_m7::initial_window_bounds(launch_ctx.restore_window);

    // Milestone 7: start the control server and the link pipe before the window opens, so a
    // `postboxctl status` or a second launch's URL lands as soon as the shell is live.
    let os_runtime = if launch_ctx.os_integration {
        let user = postbox_core::os_integration::current_user();
        Some(crate::desktop_m7::OsRuntime::start(
            &launch_ctx.data_dir,
            &user,
        ))
    } else {
        None
    };
    let notifier: Option<std::sync::Arc<dyn postbox_platform::Notifier>> =
        if launch_ctx.os_integration {
            Some(std::sync::Arc::new(
                postbox_platform::NativePlatform::default(),
            ))
        } else {
            None
        };

    gpui_kit::application()
        .with_assets(AllAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            register_bundled_fonts(cx);
            bind_postbox_keys(cx, &launch_ctx.keymap);
            apply_postbox_theme(cx, settings.theme, settings.font_scale);

            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some(initial_title.clone().into()),
                    ..Default::default()
                }),
                window_bounds: Some(initial_bounds),
                app_id: Some("postbox".to_owned()),
                ..Default::default()
            };

            let startup_link = launch_ctx.startup_link.clone();
            let os_runtime = os_runtime;
            let notifier = notifier;
            gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title(&initial_title);
                cx.new(|cx| {
                    let mut shell = PostboxShell::new(launch_ctx, window, cx);
                    if let Some(os) = os_runtime {
                        shell = shell.with_os_integration(os, notifier);
                    }

                    // Milestone 7: the launch may already carry a `postbox://` URL.
                    if let Some(link) = startup_link.as_deref() {
                        shell.apply_startup_link(link);
                    }
                    if shell.os_runtime.is_some() {
                        shell.os_pump_task = shell.start_os_pump(window, cx);
                    }
                    // Warms nothing at cold start: the first check waits past the first frame.
                    let _ = shell.start_update_scheduler(window, cx);
                    shell
                })
            })
            .expect("failed to open Postbox window");
            postbox_platform::apply_embedded_window_icon();
        });
}

#[cfg(test)]
mod radius_tests {
    use super::*;
    use postbox_core::Account;

    #[test]
    fn voice_recording_and_dictation_have_gpui_actions() {
        assert!(gpui_action_for(PbAction::ToggleVoiceRecord).is_some());
        assert!(gpui_action_for(PbAction::ToggleDictation).is_some());
    }

    #[test]
    fn rounded_ui_uses_grok_bot_radii() {
        assert_eq!(RADIUS_ROW_PX, 12.0);
        assert_eq!(RADIUS_BUBBLE_PX, 18.0);
        assert_eq!(RADIUS_GROUPED_INNER_PX, 6.0);
        assert_eq!(RADIUS_MODAL_PX, 18.0);
        let chip_radius = RADIUS_CHIP_PX;
        assert!(chip_radius >= 9999.0);
    }

    #[test]
    fn reply_preview_quotes_are_rows_not_pills() {
        assert_eq!(REPLY_PREVIEW_RADIUS_PX, RADIUS_ROW_PX);
        assert!(REPLY_PREVIEW_RADIUS_PX < RADIUS_BUBBLE_PX);
    }

    #[test]
    fn attachment_and_expanded_composer_radii_are_cards_not_pills() {
        assert_eq!(ATTACHMENT_RADIUS_PX, 8.0);
        assert!(ATTACHMENT_RADIUS_PX < RADIUS_ROW_PX);
        assert!(INLINE_IMAGE_RADIUS_PX < RADIUS_BUBBLE_PX);
        assert_eq!(
            composer_card_radius_px(false, false, "hi"),
            COMPOSER_CARD_RADIUS_PX
        );
        assert_eq!(
            composer_card_radius_px(true, false, ""),
            COMPOSER_EXPANDED_RADIUS_PX
        );
        assert_eq!(
            composer_card_radius_px(false, true, ""),
            COMPOSER_EXPANDED_RADIUS_PX
        );
        assert_eq!(
            composer_card_radius_px(false, false, "a\nb"),
            COMPOSER_EXPANDED_RADIUS_PX
        );
    }

    #[test]
    fn one_header_height_and_circular_chrome_family() {
        assert_eq!(HEADER_HEIGHT_PX, 48.0);
        assert_eq!(RAIL_ITEM_PX, 34.0);
        assert_eq!(RAIL_INDICATOR_WIDTH_PX, 3.0);
        assert_eq!(SIDEBAR_AVATAR_PX, 30.0);
        assert_eq!(HEADER_ICON_BUTTON_PX, 28.0);
    }

    #[test]
    fn duplicate_provider_rail_tabs_get_distinct_sublabels() {
        let accounts = vec![
            Account {
                provider: Provider::Whatsapp,
                account_id: "work".into(),
                label: "Work".into(),
                state: "connected".into(),
                sort_order: 1,
                last_event_at: None,
            },
            Account {
                provider: Provider::Whatsapp,
                account_id: "personal".into(),
                label: "Personal".into(),
                state: "connected".into(),
                sort_order: 2,
                last_event_at: None,
            },
            Account {
                provider: Provider::Telegram,
                account_id: "tg".into(),
                label: "Telegram".into(),
                state: "connected".into(),
                sort_order: 3,
                last_event_at: None,
            },
        ];
        let labels = rail_sublabels(&accounts);
        assert_eq!(labels[0].as_deref(), Some("W"));
        assert_eq!(labels[1].as_deref(), Some("P"));
        // A provider that appears once needs no sub-label.
        assert_eq!(labels[2], None);
    }

    #[test]
    fn rail_sublabel_falls_back_to_the_slot_number() {
        let accounts = vec![
            Account {
                provider: Provider::Signal,
                account_id: "a".into(),
                label: "   ".into(),
                state: "connected".into(),
                sort_order: 1,
                last_event_at: None,
            },
            Account {
                provider: Provider::Signal,
                account_id: "b".into(),
                label: "".into(),
                state: "connected".into(),
                sort_order: 2,
                last_event_at: None,
            },
        ];
        let labels = rail_sublabels(&accounts);
        assert_eq!(labels[0].as_deref(), Some("1"));
        assert_eq!(labels[1].as_deref(), Some("2"));
    }

    #[test]
    fn header_names_the_chat_provider_and_slack_channel_prefix() {
        let whatsapp = postbox_core::Chat {
            key: postbox_core::ChatKey::new(Provider::Whatsapp, "main", "b@c"),
            title: "BOSNA Imbi\u{00DF}".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: String::new(),
            last_msg_preview: String::new(),
            avatar_hash: None,
        };
        assert_eq!(header_chat_title(&whatsapp), "BOSNA Imbi\u{00DF}");
        assert!(!is_slack_channel(&whatsapp));
        assert_eq!(
            header_workspace_tag(Provider::Whatsapp, Some("Work"), false),
            "WhatsApp \u{00B7} Work"
        );
        // No account label, no dangling separator.
        assert_eq!(
            header_workspace_tag(Provider::Whatsapp, None, false),
            "WhatsApp"
        );
        assert_eq!(
            header_workspace_tag(Provider::Slack, Some("  "), false),
            "Slack"
        );

        // Non-Slack groups say so in the pill; a Slack channel is already `#name`.
        assert_eq!(
            header_workspace_tag(Provider::Whatsapp, Some("Work"), true),
            "WhatsApp \u{00B7} Work \u{00B7} Group"
        );
        assert_eq!(
            header_workspace_tag(Provider::Whatsapp, None, true),
            "WhatsApp \u{00B7} Group"
        );
        assert_eq!(
            header_workspace_tag(Provider::Slack, Some("Acme"), true),
            "Slack \u{00B7} Acme"
        );

        // Slack channels carry the `#` prefix the wireframe shows.
        let mut channel = whatsapp.clone();
        channel.key = postbox_core::ChatKey::new(Provider::Slack, "T1", "C-team-hearts");
        channel.title = "team-hearts".into();
        channel.is_group = true;
        assert!(is_slack_channel(&channel));
        assert_eq!(header_chat_title(&channel), "#team-hearts");
        channel.title = "#already".into();
        assert_eq!(header_chat_title(&channel), "#already");
    }

    #[test]
    fn sidebar_provider_glyphs_name_each_provider() {
        assert_eq!(sidebar_provider_glyph(Provider::Slack), "S");
        assert_eq!(sidebar_provider_glyph(Provider::Whatsapp), "W");
        assert_eq!(sidebar_provider_glyph(Provider::Telegram), "TG");
        assert_eq!(sidebar_provider_glyph(Provider::Signal), "SG");
        assert_eq!(rail_provider_badge(Provider::Whatsapp), "WA");
    }

    #[test]
    fn sms_provider_identity_reads_as_sms_with_a_legible_badge() {
        assert_eq!(rail_provider_badge(Provider::Sms), "SM");
        assert_eq!(sidebar_provider_glyph(Provider::Sms), "SM");
        assert_eq!(provider_display_name(Provider::Sms), "SMS");
        let color = sidebar_provider_color(Provider::Sms);
        assert!(crate::theme::contrast_ratio(0xFFFFFF, color) >= 4.5);
        for other in [
            Provider::Whatsapp,
            Provider::Slack,
            Provider::Telegram,
            Provider::Signal,
        ] {
            assert_ne!(sidebar_provider_color(other), color);
            assert_ne!(rail_provider_badge(other), "SM");
        }
    }
}

#[cfg(test)]
mod message_group_tests {
    use super::*;
    use postbox_core::{MediaKind, Message, ReadStatus};

    fn media_message(media_kind: Option<MediaKind>) -> Message {
        Message {
            chat: ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net"),
            msg_id: "m1".into(),
            sender_id: "alice".into(),
            sender_name: "Alice".into(),
            from_me: true,
            ts: "2026-12-04T10:00:00Z".into(),
            body: String::new(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind,
            mime_type: None,
            filename: None,
            file_size: None,
            reactions: vec![],
            read_status: ReadStatus::None,
            deleted: false,
        }
    }

    #[test]
    fn voice_notes_drop_generic_audio_placeholders() {
        let voice = media_message(Some(MediaKind::Voice));
        let audio = media_message(Some(MediaKind::Audio));
        for body in [
            "Sent audio",
            "received audio",
            " Audio ",
            "[Audio]",
            "Voice message",
            "SENT VOICE MESSAGE",
            "Sent voice note",
        ] {
            assert!(should_hide_media_placeholder_body(&voice, body), "{body}");
            assert!(should_hide_media_placeholder_body(&audio, body), "{body}");
        }
    }

    #[test]
    fn real_captions_and_other_media_keep_their_body() {
        let voice = media_message(Some(MediaKind::Voice));
        for body in ["Sent audio of the meeting", "Listen to this", ""] {
            assert!(!should_hide_media_placeholder_body(&voice, body), "{body}");
        }
        for kind in [None, Some(MediaKind::Image), Some(MediaKind::Video)] {
            let msg = media_message(kind);
            assert!(!should_hide_media_placeholder_body(&msg, "Sent audio"));
        }
    }

    #[test]
    fn slack_display_style_only_applies_to_folded_main_timeline() {
        for (id_prefix, fold, expected) in [
            ("msg", true, true),
            ("msg", false, false),
            ("thread", true, false),
            ("thread", false, false),
            ("", true, false),
            ("other", true, false),
        ] {
            assert_eq!(is_slack_display_style(id_prefix, fold), expected);
        }
    }

    #[test]
    fn sender_profile_gutter_shows_for_slack_style_and_slack_threads() {
        for (id_prefix, slack_style, provider, expected) in [
            ("msg", true, Provider::Slack, true),
            ("msg", false, Provider::Slack, false),
            ("msg", false, Provider::Whatsapp, false),
            ("msg", true, Provider::Whatsapp, true),
            ("thread", false, Provider::Slack, true),
            ("thread", false, Provider::Whatsapp, false),
        ] {
            assert_eq!(
                show_sender_profile_gutter(id_prefix, slack_style, provider),
                expected,
                "{id_prefix}, slack_style={slack_style}, provider={provider:?}"
            );
        }
    }

    #[test]
    fn a_slack_thread_is_always_flat_whatever_the_fold_toggle_says() {
        for (id_prefix, fold, provider, expected) in [
            ("msg", true, Provider::Slack, true),
            ("msg", false, Provider::Slack, false),
            ("thread", true, Provider::Slack, true),
            ("thread", false, Provider::Slack, true),
            // A WhatsApp thread keeps its own bubbles.
            ("thread", true, Provider::Whatsapp, false),
            ("thread", false, Provider::Whatsapp, false),
        ] {
            assert_eq!(
                uses_flat_slack_rows(id_prefix, fold, provider),
                expected,
                "{id_prefix}, fold={fold}, provider={provider:?}"
            );
        }
    }

    #[test]
    fn a_thread_row_caps_media_at_the_panel_width() {
        assert!((media_width_cap("thread", 420.0) - THREAD_MEDIA_MAX_WIDTH_PX).abs() < 0.01);
        assert!((media_width_cap("thread", 120.0) - 120.0).abs() < 0.01);
        assert!((media_width_cap("msg", 420.0) - 420.0).abs() < 0.01);
    }
    #[test]
    fn spacing_distinguishes_single_and_burst_positions() {
        for (position, grouped_with_prev, grouped_with_next, expected) in [
            ("single", false, false, (10.0, 2.0)),
            ("burst start", false, true, (10.0, 1.0)),
            ("burst middle", true, true, (1.0, 1.0)),
            ("burst end", true, false, (1.0, 2.0)),
        ] {
            assert_eq!(
                message_group_spacing(grouped_with_prev, grouped_with_next),
                expected,
                "{position}"
            );
        }
    }

    #[test]
    fn metadata_shows_only_on_single_messages_and_burst_ends() {
        for (position, grouped_with_next, expected) in [
            ("single", false, true),
            ("burst start", true, false),
            ("burst middle", true, false),
            ("burst end", false, true),
        ] {
            assert_eq!(
                should_show_message_meta(grouped_with_next, false, false, false),
                expected,
                "{position}"
            );
        }
    }

    #[test]
    fn metadata_stays_visible_for_selected_marked_and_outbox_messages() {
        for (state, selected, marked, has_outbox_status) in [
            ("selected", true, false, false),
            ("marked", false, true, false),
            ("sending or failed", false, false, true),
            ("selected and marked", true, true, false),
            ("selected and sending", true, false, true),
            ("marked and sending", false, true, true),
            ("selected marked and sending", true, true, true),
        ] {
            for grouped_with_next in [false, true] {
                assert!(
                    should_show_message_meta(
                        grouped_with_next,
                        selected,
                        marked,
                        has_outbox_status
                    ),
                    "{state}, grouped_with_next={grouped_with_next}"
                );
            }
        }
    }
}

#[cfg(all(test, feature = "desktop-test"))]
mod desktop_tests {
    use super::*;
    use crate::sync_bridge::create_sync_bridge;
    use gpui_kit::base::Root;
    use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{Bounds, Point, WindowBounds};
    use gpui_kit::{TestAppContext, WindowHandle};
    use postbox_core::{Account, Chat, ChatKey, Message, Reaction, ReadStatus};
    use postbox_store::Store;

    fn seeded_launch_ctx() -> PostboxLaunchContext {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert_account(&Account {
                provider: Provider::Whatsapp,
                account_id: "main".into(),
                label: "WhatsApp".into(),
                state: "connected".into(),
                sort_order: 1,
                last_event_at: None,
            })
            .unwrap();
        store
            .upsert_account(&Account {
                provider: Provider::Slack,
                account_id: "T1".into(),
                label: "Acme Slack".into(),
                state: "connected".into(),
                sort_order: 2,
                last_event_at: None,
            })
            .unwrap();
        let alice = Chat {
            key: ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net"),
            title: "Alice".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 1,
            last_msg_ts: "2025-01-15T12:00:00Z".into(),
            last_msg_preview: "Hello from Alice".into(),
            avatar_hash: None,
        };
        let bob = Chat {
            key: ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob"),
            title: "Bob".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2025-01-15T11:00:00Z".into(),
            last_msg_preview: "Hello from Bob".into(),
            avatar_hash: None,
        };
        store.upsert_chat(&alice, 100).unwrap();
        store.upsert_chat(&bob, 90).unwrap();
        store
            .upsert_message(&Message {
                chat: alice.key,
                msg_id: "m1".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-15T12:00:00Z".into(),
                body: "Hello from Alice".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();
        store
            .upsert_message(&Message {
                chat: bob.key.clone(),
                msg_id: "1700.1".into(),
                sender_id: "U1".into(),
                sender_name: "Bob".into(),
                from_me: false,
                ts: "2025-01-15T11:00:00Z".into(),
                body: "Thread root".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();
        store
            .upsert_message(&Message {
                chat: bob.key,
                msg_id: "1700.2".into(),
                sender_id: "U2".into(),
                sender_name: "Carol".into(),
                from_me: false,
                ts: "2025-01-15T11:01:00Z".into(),
                body: "First folded reply".into(),
                reply_to_id: Some("1700.1".into()),
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();

        PostboxLaunchContext {
            store,
            keymap: Keymap::postbox_defaults(),
            version: "0.1.0".into(),
            started_at: Instant::now(),
            hub_status: HubConnectionStatus::Connected {
                url: "https://hub.example".into(),
                last_event_id: Some(1),
            },
            sync_bridge: None,
            data_dir: std::env::temp_dir().join("postbox_desktop_test"),
            giphy_key_available: true,
            deepgram_key_available: true,
            llm_format_key_available: false,
            memory_platform: None,
            video_backend: None,
            audio_backend: None,
            video_thumb_cache: None,
            startup_link: None,
            last_exit_record: None,
            os_integration: false,
            release_source: None,
            restore_window: None,
        }
    }

    fn open_shell_with_ctx(
        cx: &mut TestAppContext,
        launch_ctx: PostboxLaunchContext,
    ) -> (WindowHandle<Root>, Entity<PostboxShell>) {
        open_shell_with_ctx_at_width(cx, launch_ctx, 1200.0)
    }

    fn open_shell_with_ctx_at_width(
        cx: &mut TestAppContext,
        launch_ctx: PostboxLaunchContext,
        width: f32,
    ) -> (WindowHandle<Root>, Entity<PostboxShell>) {
        let keymap = launch_ctx.keymap.clone();
        cx.update(|cx| {
            gpui_kit::init(cx);
            register_bundled_fonts(cx);
            bind_postbox_keys(cx, &keymap);
            apply_postbox_theme(cx, ThemeChoice::ZincDark, FontScale::default());
        });

        cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(width), px(800.0)),
            };
            let (window, shell) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| PostboxShell::new(launch_ctx, window, cx)),
            )
            .expect("open Postbox test window");
            (window.downcast::<Root>().expect("Base Root"), shell)
        })
    }

    #[gpui_kit::test]
    fn live_appends_follow_the_tail_without_moving_a_history_reader(cx: &mut TestAppContext) {
        for (reading_history, jump_latest) in [(false, false), (true, false), (true, true)] {
            let mut ctx = seeded_launch_ctx();
            let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
            let template = ctx.store.get_message(&chat, "m1").unwrap().unwrap();
            for index in 1..120 {
                let mut message = template.clone();
                message.msg_id = format!("history-{index}");
                message.ts = format!("2025-01-15T12:{:02}:{:02}Z", index / 60, index % 60);
                message.body = format!("Message {index} for the scroll regression");
                ctx.store.upsert_message(&message).unwrap();
            }
            let (handle, shell) = open_shell_with_ctx(cx, ctx);
            cx.run_until_parked();
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                if reading_history {
                    let timeline_state = shell.read(cx).timeline_state.clone();
                    timeline_state.update(cx, |state, cx| {
                        state.scroll_to_offset(
                            gpui_kit::ListOffset {
                                item_ix: 3,
                                offset_in_item: px(9.0),
                            },
                            cx,
                        );
                    });
                    window.render_frame(cx);
                }
                let anchor = shell.read(cx).timeline_state.read(cx).logical_scroll_top();
                shell.update(cx, |this, cx| {
                    assert_eq!(
                        this.timeline_state.read(cx).is_scrolled_up(),
                        reading_history
                    );
                    let mut message = template.clone();
                    message.msg_id = "live-append".into();
                    message.ts = "2025-01-15T12:03:00Z".into();
                    message.body = "The incoming message must be visible immediately".into();
                    this.vm.store_mut().upsert_message(&message).unwrap();
                    if jump_latest {
                        this.vm.jump_to_latest();
                    }
                    this.apply_sync_events(
                        vec![SyncEvent::MessagesUpdated {
                            chat: chat.clone(),
                            prepended: 0,
                            exhausted: false,
                        }],
                        window,
                        cx,
                    );
                });
                window.render_frame(cx);
                let this = shell.read(cx);
                let state = this.timeline_state.read(cx);
                if reading_history && !jump_latest {
                    assert!(state.is_scrolled_up());
                    let position = state.logical_scroll_top();
                    assert_eq!(
                        (position.item_ix, position.offset_in_item),
                        (anchor.item_ix, anchor.offset_in_item)
                    );
                } else {
                    assert!(state.is_following_tail());
                    let index = this.vm.timeline_items().len() - 1;
                    let bubble = window.find(format!("msg-bubble-{index}")).bounds();
                    let composer = window.find("composer-container").bounds();
                    assert!(bubble.bottom() <= composer.top());
                    assert!(bubble.top() >= px(HEADER_HEIGHT_PX));
                }
            })
            .unwrap();
        }
    }

    /// A copy of the seeded workspace where Alice's chat carries real links.
    fn seeded_launch_ctx_with_links() -> PostboxLaunchContext {
        let mut ctx = seeded_launch_ctx();
        let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        for (id, ts, body) in [
            (
                "link-1",
                "2025-01-16T09:00:00Z",
                "watch :fire: https://www.instagram.com/reel/Cxyz123/ later",
            ),
            (
                "link-2",
                "2025-01-16T10:00:00Z",
                "docs at <https://postbox.example/docs?knvt=MWdqcz==|here> and www.hetzner.com/support",
            ),
        ] {
            ctx.store
                .upsert_message(&Message {
                    chat: chat.clone(),
                    msg_id: id.into(),
                    sender_id: "alice".into(),
                    sender_name: "Alice".into(),
                    from_me: false,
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
                })
                .unwrap();
        }
        ctx
    }

    fn open_shell(cx: &mut TestAppContext) -> (WindowHandle<Root>, Entity<PostboxShell>) {
        open_shell_with_ctx(cx, seeded_launch_ctx())
    }

    #[gpui_kit::test]
    fn m5_real_composer_cursor_interims_final_and_meter_lifecycle(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_composer_text("links rechts");
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
                this.composer
                    .update(cx, |input, cx| input.set_selected_range(6..6, cx));
            });
            window.render_frame(cx);
            window.press("ctrl-d", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            let generation = shell.read(cx).vm.live_dictation().unwrap().generation;
            shell.update(cx, |this, cx| {
                this.apply_sync_events(
                    vec![
                        SyncEvent::DictationConnected { generation },
                        SyncEvent::DictationInterim {
                            generation,
                            revision: 1,
                            text: "Grüße".into(),
                        },
                        SyncEvent::DictationLevel {
                            generation,
                            level: 200,
                        },
                    ],
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert_eq!(
                shell.read(cx).composer.read(cx).value().as_ref(),
                "links Grüße rechts"
            );
            let caret = "links Grüße ".len();
            assert_eq!(
                shell.read(cx).composer.read(cx).selected_range(),
                caret..caret
            );
            assert!(!shell.read(cx).vm.live_dictation().unwrap().live_detached);
            assert!(shell.read(cx).dictation_timer_task.is_some());
            assert!(window.try_find("dictation-mic-pill").is_some());
            for i in 0..8 {
                assert!(window.try_find(format!("dictation-wave-bar-{i}")).is_some());
            }
        })
        .unwrap();
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(120));
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                shell.read(cx).vm.live_dictation().unwrap().meter_bars[7],
                200
            );
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(handle.into(), cx);
        visual.deactivate_window();
        cx.run_until_parked();
        cx.update(|cx| assert!(shell.read(cx).dictation_timer_task.is_none()));
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(240));
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(!window.is_window_active());
            assert_eq!(shell.read(cx).vm.live_dictation().unwrap().meter_bars[6], 0);
            window.activate_window();
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(shell.read(cx).dictation_timer_task.is_some());
            window.render_frame(cx);
            window.press("ctrl-d", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            let generation = shell.read(cx).vm.live_dictation().unwrap().generation;
            shell.update(cx, |this, cx| {
                this.apply_sync_events(
                    vec![SyncEvent::DictationFinal {
                        generation,
                        text: "Grüße!".into(),
                    }],
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert_eq!(
                shell.read(cx).composer.read(cx).value().as_ref(),
                "links Grüße! rechts"
            );
            let caret = "links Grüße! ".len();
            assert_eq!(
                shell.read(cx).composer.read(cx).selected_range(),
                caret..caret
            );
            assert!(shell.read(cx).dictation_timer_task.is_none());
            assert!(window.try_find("dictation-mic-pill").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn m5_cursor_move_during_close_stream_disarms_auto_send(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_composer_text("draft");
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
                this.composer
                    .update(cx, |input, cx| input.set_selected_range(5..5, cx));
            });
            window.render_frame(cx);
            window.press("ctrl-d", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            let generation = shell.read(cx).vm.live_dictation().unwrap().generation;
            shell.update(cx, |this, cx| {
                this.apply_sync_events(
                    vec![SyncEvent::DictationConnected { generation }],
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            window.press("ctrl-enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(shell.read(cx).vm.live_dictation().unwrap().auto_send_armed);
            shell.update(cx, |this, cx| {
                this.composer
                    .update(cx, |input, cx| input.set_selected_range(0..0, cx));
                let generation = this.vm.live_dictation().unwrap().generation;
                this.apply_sync_events(
                    vec![SyncEvent::DictationFinal {
                        generation,
                        text: "dictated".into(),
                    }],
                    window,
                    cx,
                );
                assert_eq!(this.vm.composer_text(), "draft dictated");
                assert!(this.vm.store().list_outbox().unwrap().is_empty());
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn renders_shell_with_zero_toolbar_and_window_title(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("postbox-root").is_some());
            assert!(window.try_find("view-rail").is_some());
            assert!(window.try_find("chat-sidebar").is_some());
            assert!(window.try_find("chat-main-column").is_some());
            assert!(window.try_find("composer-container").is_some());
            assert!(window.try_find("composer-action-bar").is_some());
            // The Beeper `+` menu items live inside the menu, which starts closed.
            assert!(window.try_find("composer-plus-btn").is_some());
            assert!(window.try_find("composer-plus-menu").is_none());
            assert!(window.try_find("composer-attach-btn").is_none());
            assert!(window.try_find("composer-style-btn").is_none());
            assert!(window.try_find("composer-dictate-btn").is_some());
            assert!(window.try_find("composer-voice-btn").is_some());
            assert!(window.try_find("composer-send-btn").is_some());
            assert!(window.try_find("toolbar").is_none());
            assert!(window.try_find("chat-sidebar-header").is_some());
            assert!(window.try_find("sidebar-search-btn").is_some());
            assert!(window.try_find("chat-main-header").is_some());
            assert!(window.try_find("chat-header-title").is_some());
            assert!(window.try_find("chat-header-workspace-tag").is_some());
            assert!(window.try_find("chat-header-jump-btn").is_some());
            assert!(window.try_find("chat-header-search-btn").is_some());
            assert!(window.try_find("chat-header-thread-btn").is_some());
            assert!(window.try_find("view-tab-inbox").is_some());
        })
        .unwrap();
        cx.update(|cx| {
            assert_eq!(
                shell.read(cx).view_model().window_title(),
                "Alice - Postbox v0.1.0"
            );
        });
    }

    #[gpui_kit::test]
    fn sidebar_search_header_opens_the_command_palette(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("chat-sidebar-header").is_some());
            assert!(window.try_find("sidebar-search-btn").is_some());
            assert!(!shell.read(cx).vm.palette_open());
            window.click("sidebar-search-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            assert!(vm.palette_open());
            assert_eq!(vm.palette_mode(), PaletteMode::SearchChats);
        });
    }

    #[gpui_kit::test]
    fn chat_rows_render_previews_and_provider_badges(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("chat-row-0").is_some());
            assert!(window.try_find("chat-avatar-0").is_some());
            assert!(window.try_find("chat-provider-badge-0").is_some());
            assert!(window.try_find("chat-row-1").is_some());
            assert!(window.try_find("chat-provider-badge-1").is_some());
            // Rows carry the truncated last-message preview line.
            assert_eq!(
                shell.read(cx).sidebar_rows_cache[0].chat.last_msg_preview,
                "Hello from Alice"
            );
            // The seeded first chat has one unread message.
            assert!(window.try_find("chat-unread-0").is_some());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn main_header_shows_the_active_chat_workspace_and_actions(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("chat-main-header").is_some());
            assert!(window.try_find("chat-header-avatar").is_some());
            let header = window.find("chat-main-header");
            let header_height: f32 = header.bounds().size.height.into();
            assert!(
                (header_height - HEADER_HEIGHT_PX).abs() < 1.0,
                "header measures {header_height}px, expected {HEADER_HEIGHT_PX}px"
            );
            assert!(window.try_find("chat-header-jump-btn").is_some());
            assert!(window.try_find("chat-header-search-btn").is_some());
            assert!(window.try_find("chat-header-thread-btn").is_some());
        })
        .unwrap();

        // Switching to the Slack channel swaps the tag and adds the `#` prefix.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_index(1);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            // Slack DMs keep the circular avatar; the tag is what names the provider.
            assert!(window.try_find("chat-header-avatar").is_some());
        })
        .unwrap();
        cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            let chat = vm.selected_chat().unwrap();
            assert_eq!(header_chat_title(chat), "Bob");
            assert_eq!(
                header_workspace_tag(
                    chat.key.provider,
                    vm.selected_chat_account_label(),
                    chat.is_group
                ),
                "Slack \u{00B7} Acme Slack"
            );
            assert_eq!(vm.window_title(), "Bob - Postbox v0.1.0");
        });
    }

    #[gpui_kit::test]
    fn duplicate_whatsapp_rail_tabs_get_distinct_sublabels(cx: &mut TestAppContext) {
        let launch_ctx = seeded_launch_ctx();
        launch_ctx
            .store
            .upsert_account(&Account {
                provider: Provider::Whatsapp,
                account_id: "work".into(),
                label: "Work".into(),
                state: "connected".into(),
                sort_order: 3,
                last_event_at: None,
            })
            .unwrap();
        let (handle, shell) = open_shell_with_ctx(cx, launch_ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("view-tab-inbox").is_some());
            assert!(window.try_find("view-tab-2").is_some());
            assert!(window.try_find("view-tab-3").is_some());
            let sublabels = window.find_all("rail-sublabel");
            assert_eq!(
                sublabels.len(),
                2,
                "both WhatsApp circles carry a corner sub-label"
            );
            let active_bars = window.find_all("rail-active-bar");
            assert_eq!(active_bars.len(), 1, "only the active tab shows the bar");
        })
        .unwrap();
        cx.update(|cx| {
            let accounts = shell.read(cx).vm.accounts().to_vec();
            let sublabels = rail_sublabels(&accounts);
            let whatsapp: Vec<_> = accounts
                .iter()
                .zip(sublabels.iter())
                .filter(|(account, _)| account.provider == Provider::Whatsapp)
                .map(|(_, sublabel)| sublabel.clone())
                .collect();
            assert_eq!(whatsapp, vec![Some("W".to_owned()), Some("W".to_owned())]);
        });
    }

    #[gpui_kit::test]
    fn thread_header_uses_a_circular_close_button_that_closes_the_panel(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_index(1);
                this.vm.select_message_index(0);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.click("chat-header-thread-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(shell.read(cx).vm.thread_panel().is_some());
            window.render_frame(cx);
            assert!(window.try_find("thread-panel").is_some());
            assert!(window.try_find("thread-header").is_some());
            let close = window.find("thread-close-btn");
            assert_eq!(close.label(), Some("Close thread"));
            let close_width: f32 = close.bounds().size.width.into();
            assert!(
                (close_width - HEADER_ICON_BUTTON_PX).abs() < 1.0,
                "close button measures {close_width}px, expected {HEADER_ICON_BUTTON_PX}px"
            );
            window.click("thread-close-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(shell.read(cx).vm.thread_panel().is_none());
        });
    }

    #[gpui_kit::test]
    fn composer_style_button_toggles_and_persists_chat_display_style(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        for expected in [true, false] {
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                // The style toggle lives inside the Beeper `+` menu now.
                window.click("composer-plus-btn", cx);
                window.render_frame(cx);
                window.click("composer-style-btn", cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update(|cx| {
                let vm = &shell.read(cx).vm;
                assert_eq!(vm.chat_replies_fold(), expected);
                assert_eq!(
                    vm.store()
                        .get_chat_replies_fold(&vm.selected_chat().unwrap().key)
                        .unwrap(),
                    Some(expected)
                );
            });
        }
    }

    /// Opens Alice's chat with a later message after `m1` and one reply staged under `m1`.
    fn open_shell_with_staged_reply(
        cx: &mut TestAppContext,
    ) -> (WindowHandle<Root>, Entity<PostboxShell>, String) {
        let mut ctx = seeded_launch_ctx();
        let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let mut later = ctx.store.get_message(&chat, "m1").unwrap().unwrap();
        later.msg_id = "m2".into();
        later.ts = "2025-01-15T12:01:00Z".into();
        later.body = "Are you there?".into();
        ctx.store.upsert_message(&later).unwrap();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        let draft_id = cx
            .update_window(handle.into(), |_, window, cx| {
                shell.update(cx, |this, cx| {
                    assert!(this.vm.select_chat_key(&chat));
                    let source = Some("Project Agent".to_owned());
                    let text = "Friday works for us".to_owned();
                    let draft = this
                        .vm
                        .stage_reply_draft(&chat, Some("m1".into()), source, text)
                        .unwrap();
                    this.sync_after_vm_change(window, cx);
                    draft.draft_id
                })
            })
            .unwrap();
        cx.run_until_parked();
        (handle, shell, draft_id)
    }

    /// The card and both pills are gone, and nothing is left staged.
    fn assert_no_staged_reply(
        cx: &mut TestAppContext,
        handle: WindowHandle<Root>,
        shell: &Entity<PostboxShell>,
        draft_id: &str,
    ) {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let card = format!("staged-draft-{draft_id}");
            assert!(window.try_find(card).is_none());
            assert!(window.try_find("chat-staged-drafts-0").is_none());
            assert!(window.try_find("chat-header-staged-drafts-btn").is_none());
            let store = shell.read(cx).vm.store();
            assert!(store.list_staged_reply_drafts(None).unwrap().is_empty());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn staged_reply_renders_under_its_message_and_send_queues_a_quoted_reply(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell, draft_id) = open_shell_with_staged_reply(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let items = shell.read(cx).vm.timeline_items();
            let (first, next) = (row_ix(items, "m1"), row_ix(items, "m2"));
            assert_eq!(next, first + 2, "only the card sits between them");
            let card = window.find(format!("staged-draft-{draft_id}")).bounds();
            let above = window.find(format!("msg-bubble-{first}")).bounds();
            let below = window.find(format!("msg-bubble-{next}")).bounds();
            assert!(card.top() >= above.bottom() && card.bottom() <= below.top());
            assert!(window.try_find("chat-staged-drafts-0").is_some());
            assert!(window.try_find("chat-header-staged-drafts-btn").is_some());
        })
        .unwrap();

        click_and_settle(cx, handle, format!("staged-draft-send-{draft_id}"));
        assert_no_staged_reply(cx, handle, &shell, &draft_id);
        cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            let outbox = vm.store().list_outbox().unwrap();
            assert_eq!(outbox.len(), 1);
            assert_eq!(outbox[0].text_body, "Friday works for us");
            assert_eq!(outbox[0].reply_to_id.as_deref(), Some("m1"));
            let sent = row_ix(vm.timeline_items(), &outbox[0].client_id);
            assert_eq!(sent + 1, vm.timeline_items().len());
            assert_eq!(vm.selected_message_idx(), None);
        });
    }

    #[gpui_kit::test]
    fn editing_a_staged_reply_loads_the_composer_and_sending_removes_it(cx: &mut TestAppContext) {
        let (handle, shell, draft_id) = open_shell_with_staged_reply(cx);
        click_and_settle(cx, handle, format!("staged-draft-edit-{draft_id}"));
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert_eq!(this.vm.composer_text(), "Friday works for us");
                assert_eq!(this.vm.reply_to_msg_id(), Some("m1"));
                assert_eq!(this.vm.staged_reply_count_for_selected_chat(), 1);
                this.vm.set_composer_text("Friday at noon works");
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        click_and_settle(cx, handle, "composer-send-btn".to_owned());
        assert_no_staged_reply(cx, handle, &shell, &draft_id);
        cx.update(|cx| {
            let outbox = shell.read(cx).vm.store().list_outbox().unwrap();
            assert_eq!(outbox.len(), 1);
            assert_eq!(outbox[0].text_body, "Friday at noon works");
            assert_eq!(outbox[0].reply_to_id.as_deref(), Some("m1"));
        });
    }

    #[gpui_kit::test]
    fn sending_in_another_chat_keeps_the_staged_reply_being_edited(cx: &mut TestAppContext) {
        let (handle, shell, draft_id) = open_shell_with_staged_reply(cx);
        click_and_settle(cx, handle, format!("staged-draft-edit-{draft_id}"));
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                let alice = this.vm.selected_chat().unwrap().key.clone();
                let bob = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
                assert!(this.vm.select_chat_key(&bob));
                this.vm.set_composer_text("Unrelated");
                assert!(this.vm.submit_composer_message());
                assert_eq!(this.vm.staged_reply_count_for_chat(&alice), 1);

                assert!(this.vm.select_chat_key(&alice));
                assert_eq!(this.vm.composer_text(), "Friday works for us");
                assert!(this.vm.submit_composer_message());
                assert_eq!(this.vm.staged_reply_count_for_chat(&alice), 0);
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn dismissing_a_staged_reply_removes_it_without_sending(cx: &mut TestAppContext) {
        let (handle, shell, draft_id) = open_shell_with_staged_reply(cx);
        click_and_settle(cx, handle, "chat-header-staged-drafts-btn");
        click_and_settle(cx, handle, format!("staged-draft-dismiss-{draft_id}"));
        assert_no_staged_reply(cx, handle, &shell, &draft_id);
        cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            assert!(vm.store().list_outbox().unwrap().is_empty());
            assert!(vm.composer_text().is_empty());
        });
    }

    #[gpui_kit::test]
    fn dismiss_button_and_dismiss_all_header_clear_staged_replies(cx: &mut TestAppContext) {
        let (handle, shell, first_id) = open_shell_with_staged_reply(cx);
        let second_id = cx
            .update_window(handle.into(), |_, window, cx| {
                shell.update(cx, |this, cx| {
                    let chat = this.vm.selected_chat().unwrap().key.clone();
                    let draft = this
                        .vm
                        .stage_reply_draft(
                            &chat,
                            Some("m2".into()),
                            Some("Project Agent".into()),
                            "Yes, still here".into(),
                        )
                        .unwrap();
                    this.sync_after_vm_change(window, cx);
                    draft.draft_id
                })
            })
            .unwrap();
        cx.run_until_parked();

        // Dismiss the first card with the labeled action-bar Dismiss button.
        click_and_settle(cx, handle, format!("staged-draft-dismiss-btn-{first_id}"));
        cx.update(|cx| {
            assert_eq!(shell.read(cx).vm.staged_reply_count_for_selected_chat(), 1);
        });

        // Stage one more and wipe every remaining draft in one click via Dismiss all.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                let chat = this.vm.selected_chat().unwrap().key.clone();
                this.vm
                    .stage_reply_draft(&chat, None, Some("Project Agent".into()), "Extra".into())
                    .unwrap();
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        click_and_settle(cx, handle, "chat-header-staged-drafts-dismiss-all-btn");
        assert_no_staged_reply(cx, handle, &shell, &second_id);
        cx.update(|cx| {
            assert!(shell.read(cx).vm.store().list_outbox().unwrap().is_empty());
        });
    }

    #[gpui_kit::test]
    fn composer_buttons_send_text_and_finish_voice_recording(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_composer_text("Sent from the action bar");
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.click("composer-send-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            assert!(shell.read(cx).vm.composer_text().is_empty());
            assert_eq!(shell.read(cx).vm.store().list_outbox().unwrap().len(), 1);
            window.render_frame(cx);
            window.click("composer-voice-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            assert!(shell.read(cx).vm.is_voice_recording());
            window.render_frame(cx);
            assert!(window.try_find("voice-recording-strip").is_some());
            window.click("composer-send-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let commands = shell.update(cx, |this, _| this.vm.take_emitted_sync_commands());
            assert!(
                commands
                    .iter()
                    .any(|c| matches!(c, SyncCommand::VoiceRecordFinish))
            );
        });
    }

    #[gpui_kit::test]
    fn composer_dictate_and_send_buttons_arm_dictation_auto_send(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.click("composer-dictate-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let dictation = shell.read(cx).vm.live_dictation().unwrap();
            assert!(dictation.phase.is_active());
            assert!(!dictation.in_thread);
            window.render_frame(cx);
            assert!(window.try_find("dictation-mic-pill").is_some());
            window.click("composer-send-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert!(shell.read(cx).vm.live_dictation().unwrap().auto_send_armed);
            assert!(shell.read(cx).vm.store().list_outbox().unwrap().is_empty());
        });
    }

    #[gpui_kit::test]
    fn floating_composer_renders_one_idle_row_with_the_plus_menu_closed(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("composer-plus-btn").is_some());
            assert!(window.try_find("composer-dictate-btn").is_some());
            assert!(window.try_find("composer-voice-btn").is_some());
            assert!(window.try_find("composer-send-btn").is_some());
            assert!(window.try_find("composer-plus-menu").is_none());
            assert!(!shell.read(cx).composer_menu_open);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn composer_plus_menu_opens_and_closes_on_escape_and_second_click(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("composer-plus-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("composer-plus-menu").is_some());
            assert!(window.try_find("composer-gif-btn").is_some());
            assert!(window.try_find("composer-attach-btn").is_some());
            assert!(window.try_find("composer-emoji-btn").is_some());
            assert!(window.try_find("composer-style-btn").is_some());
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("composer-plus-menu").is_none());
            // Clicking `+` a second time also closes the open menu.
            window.click("composer-plus-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("composer-plus-menu").is_some());
            window.click("composer-plus-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("composer-plus-menu").is_none());
            assert!(!shell.read(cx).composer_menu_open);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn clicking_the_composer_card_closes_an_open_plus_menu(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("composer-plus-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("composer-plus-menu").is_some());
            // A click on the card, away from the `+` button and the menu, closes the menu
            // instead of falling through to the timeline behind the floating card.
            window.click("composer-container", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("composer-plus-menu").is_none());
            assert!(!shell.read(cx).composer_menu_open);
            // The `+` button still toggles the menu open again on the next click.
            window.click("composer-plus-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("composer-plus-menu").is_some());
            assert!(shell.read(cx).composer_menu_open);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn composer_plus_menu_style_item_toggles_the_chat_view_and_closes(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        for expected in [true, false] {
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                window.click("composer-plus-btn", cx);
                window.render_frame(cx);
                window.click("composer-style-btn", cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update(|cx| {
                let view = shell.read(cx);
                assert_eq!(view.vm.chat_replies_fold(), expected);
                assert!(
                    !view.composer_menu_open,
                    "selecting an item closes the menu"
                );
            });
        }
    }

    #[gpui_kit::test]
    fn composer_dictate_button_expands_the_inline_dictation_pill(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.click("composer-dictate-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let dictation = shell.read(cx).vm.live_dictation().unwrap();
            assert!(dictation.phase.is_active());
            assert!(!dictation.in_thread);
            window.render_frame(cx);
            // The inline pill replaces the idle buttons inside the composer row.
            assert!(window.try_find("dictation-mic-pill").is_some());
            assert!(window.try_find("dictation-stop-btn").is_some());
            assert!(window.try_find("dictation-elapsed").is_some());
            assert!(window.try_find("dictation-wave-bar-0").is_some());
            assert!(window.try_find("composer-dictate-btn").is_none());
            assert!(window.try_find("composer-voice-btn").is_none());
            assert!(window.try_find("dictation-cancel-btn").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn composer_voice_button_renders_the_inline_pill_and_send_finishes_it(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("composer-voice-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            assert!(shell.read(cx).vm.is_voice_recording());
            window.render_frame(cx);
            assert!(window.try_find("voice-recording-strip").is_some());
            assert!(window.try_find("composer-voice-cancel-btn").is_some());
            assert!(window.try_find("composer-dictate-btn").is_none());
            assert!(window.try_find("composer-voice-btn").is_none());
            window.click("composer-send-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let commands = shell.update(cx, |this, _| this.vm.take_emitted_sync_commands());
            assert!(
                commands
                    .iter()
                    .any(|c| matches!(c, SyncCommand::VoiceRecordFinish))
            );
        });
    }

    #[gpui_kit::test]
    fn thread_dictate_button_targets_thread_and_stops_dictation(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_index(1));
                assert!(this.vm.open_thread("1700.1"));
                this.vm.set_focus(FocusTarget::MessageList);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.click("thread-dictate-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let dictation = shell.read(cx).vm.live_dictation().unwrap();
            assert!(dictation.phase.is_active());
            assert!(dictation.in_thread);
            window.render_frame(cx);
            window.click("thread-dictate-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let commands = shell.update(cx, |this, _| this.vm.take_emitted_sync_commands());
            assert!(
                commands
                    .iter()
                    .any(|c| matches!(c, SyncCommand::DictationStop { .. }))
            );
            assert!(!shell.read(cx).vm.live_dictation().unwrap().auto_send_armed);
        });
    }

    #[gpui_kit::test]
    fn hold_ctrl_shows_and_clears_slot_badges(cx: &mut TestAppContext) {
        let (handle, _shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("ctrl-badge-1").is_none());
            window.change_modifiers(Modifiers::control(), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("ctrl-badge-1").is_some());
            window.change_modifiers(Modifiers::none(), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("ctrl-badge-1").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn hibernate_workspace_from_ctrl_k_stays_silent_and_wakes_on_timer(cx: &mut TestAppContext) {
        const FRIDAY: i64 = 1_796_396_400;
        const MONDAY: i64 = 1_796_634_000;
        let ctx = seeded_launch_ctx();
        ctx.store
            .upsert_account(&Account {
                provider: Provider::Slack,
                account_id: "T1".into(),
                label: "innebyferal.slack.com".into(),
                state: "connected".into(),
                sort_order: 2,
                last_event_at: None,
            })
            .unwrap();
        let key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        let mut message = ctx.store.get_message(&key, "1700.1").unwrap().unwrap();
        message.from_me = false;
        let notifier = postbox_platform::MemoryPlatform::default();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, _cx| this.vm.set_hibernate_clock(FRIDAY, 0));
            window.render_frame(cx);
            window.press("ctrl-k", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.input("hibernate inne", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                shell.read(cx).vm.palette_entries()[0].label,
                "Hibernate workspace: innebyferal.slack.com"
            );
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let vm = &shell.read(cx).vm;
            assert_eq!(vm.palette_mode(), PaletteMode::HibernateTime);
            assert!(vm.palette_query().is_empty());
            assert!(vm.palette_placeholder().contains("innebyferal.slack.com"));
            assert_eq!(vm.palette_entries()[0].label, "Monday morning");
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, _cx| {
                assert!(!this.vm.palette_open());
                assert!(this.vm.chats().iter().all(|chat| chat.key != key));
                assert!(
                    !this
                        .vm
                        .notify_incoming(&message, FRIDAY + 1, false, &notifier)
                );
                assert_eq!(notifier.notification_count(), 0);
                assert!(this.hibernation_wake_task.is_some());
                let saved = this.vm.store().list_active_hibernations(FRIDAY).unwrap();
                assert_eq!(saved[0].wake_at_unix, MONDAY);
            });
            window.render_frame(cx);
            assert!(window.try_find("hibernated-workspace-banner").is_none());
        })
        .unwrap();

        // Each hourly chunk must rearm, not wake a multi-day hibernation early.
        for hour in 1..=66 {
            cx.update(|cx| {
                shell.update(cx, |this, _cx| {
                    this.vm.set_hibernate_clock(FRIDAY + hour * 3_600, 0);
                });
            });
            cx.background_executor
                .advance_clock(std::time::Duration::from_secs(3_600));
            cx.run_until_parked();
            cx.update(|cx| {
                let this = shell.read(cx);
                assert_eq!(this.vm.hibernations().is_empty(), hour == 66);
                assert_eq!(this.hibernation_wake_task.is_none(), hour == 66);
            });
        }
        cx.update(|cx| {
            shell.update(cx, |this, _cx| {
                assert!(this.vm.chats().iter().any(|chat| chat.key == key));
                assert!(
                    this.vm
                        .notify_incoming(&message, MONDAY + 1, false, &notifier)
                );
                assert_eq!(notifier.notification_count(), 1);
            });
        });
    }

    #[gpui_kit::test]
    fn hibernated_workspace_banner_and_chat_menu_wake_early(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        let key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_hibernate_clock(1_796_396_400, 0);
                let target = postbox_core::hibernate::HibernateTarget::Workspace {
                    provider: Provider::Slack,
                    account: "T1".into(),
                };
                assert!(
                    this.vm
                        .hibernate_target(target, "Acme Slack".into(), 1_796_634_000)
                );
                assert!(this.vm.switch_to_view_key("slack:T1"));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("hibernated-workspace-banner").is_some());
            assert!(window.try_find("hibernated-wake-now-btn").is_some());
            window.click("hibernated-wake-now-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("hibernated-workspace-banner").is_none());
            assert!(shell.read(cx).hibernation_wake_task.is_none());
            window.right_click("chat-row-0", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(menu_label(window, "chat-menu-hibernate"), "Hibernate...");
            window.click("chat-menu-hibernate", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).vm.palette_mode(), PaletteMode::HibernateTime);
            window.input("4h", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                shell.read(cx).vm.palette_entries()[0].label,
                "Custom: Today 19:00"
            );
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(shell.read(cx).vm.is_chat_hibernated(&key));
            window.right_click("chat-row-0", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(menu_label(window, "chat-menu-hibernate"), "Wake now");
            window.click("chat-menu-hibernate", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(!shell.read(cx).vm.is_chat_hibernated(&key));
            assert!(shell.read(cx).hibernation_wake_task.is_none());
        });
    }

    #[gpui_kit::test]
    fn focusing_the_window_prunes_hibernations_after_sleep(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.activate_window();
            shell.update(cx, |this, cx| {
                this.vm.set_hibernate_clock(1_796_396_400, 0);
                let target = postbox_core::hibernate::HibernateTarget::Workspace {
                    provider: Provider::Slack,
                    account: "T1".into(),
                };
                assert!(
                    this.vm
                        .hibernate_target(target, "Acme Slack".into(), 1_796_634_000)
                );
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        let mut visual = gpui_kit::VisualTestContext::from_window(handle.into(), cx);
        visual.deactivate_window();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, _cx| {
                this.vm.set_hibernate_clock(1_796_634_000, 0)
            });
            window.activate_window();
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let this = shell.read(cx);
            assert!(this.vm.hibernations().is_empty());
            assert!(this.hibernation_wake_task.is_none());
            assert!(
                this.vm
                    .store()
                    .list_active_hibernations(0)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                this.vm
                    .chats()
                    .iter()
                    .any(|chat| chat.key.provider == Provider::Slack)
            );
        });
    }

    #[gpui_kit::test]
    fn ctrl_k_opens_palette_and_switches_theme(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-k", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("command-palette-overlay").is_some());
            window.input("Theme: Light", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("command-palette-overlay").is_none());
        })
        .unwrap();

        cx.update(|cx| {
            assert_eq!(shell.read(cx).view_model().theme(), ThemeChoice::Light);
        });
    }

    #[gpui_kit::test]
    fn f1_toggles_shortcuts_overlay_and_esc_closes(cx: &mut TestAppContext) {
        let (handle, _shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("f1", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("f1-shortcuts-modal").is_some());
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("f1-shortcuts-modal").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn f1_shortcuts_modal_clips_to_viewport_and_keeps_all_chips_inside_modal(
        cx: &mut TestAppContext,
    ) {
        let (handle, _shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("f1", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let viewport = window.viewport_size();
            let modal = window.find("f1-shortcuts-modal").bounds();
            let scroll = window.find("f1-shortcuts-scroll").bounds();
            assert!(modal.size.height <= viewport.height);
            assert!(modal.size.width <= viewport.width);
            let modal_left: f32 = modal.left().into();
            let modal_right: f32 = modal.right().into();
            let modal_bottom: f32 = modal.bottom().into();
            let scroll_right: f32 = scroll.right().into();
            let scroll_bottom: f32 = scroll.bottom().into();
            assert!(scroll_bottom <= modal_bottom + 1.0);
            assert!(scroll_right <= modal_right + 1.0);

            for (group_ix, group) in f1_shortcut_groups().iter().enumerate() {
                for item_ix in 0..group.items.len() {
                    let chip = window
                        .find(format!("f1-shortcut-key-{group_ix}-{item_ix}"))
                        .bounds();
                    let chip_left: f32 = chip.left().into();
                    let chip_right: f32 = chip.right().into();
                    assert!(
                        chip_left >= modal_left - 1.0,
                        "chip {group_ix}-{item_ix} starts left of the modal"
                    );
                    assert!(
                        chip_right <= modal_right + 1.0,
                        "chip {group_ix}-{item_ix} overflows the modal"
                    );
                }
            }

            let has_voice_note = f1_shortcut_groups()
                .iter()
                .any(|group| group.items.iter().any(|item| item.key == "Ctrl+Shift+M"));
            assert!(has_voice_note, "voice note shortcut is listed");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn font_scaling_shortcuts_update_scale_and_persist(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-=", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-=", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert_eq!(vm.font_scale().percent(), 120);
            assert_eq!(
                vm.store().load_ui_settings().unwrap().font_scale.percent(),
                120
            );
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-0", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(shell.read(cx).view_model().font_scale().percent(), 100);
        });
    }

    #[gpui_kit::test]
    fn chat_list_shortcuts_fire_in_desktop_mode(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("j", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(
                shell.read(cx).view_model().selected_chat().unwrap().title,
                "Bob"
            );
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("k", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(
                shell.read(cx).view_model().selected_chat().unwrap().title,
                "Alice"
            );
        });

        // Note: clicking/navigating to Alice marked her read (user_viewed = true).
        // Mark Alice unread again to test `u` unread filter cleanly.
        cx.update(|cx| {
            shell.update(cx, |this, cx| {
                let mut alice = this.vm.selected_chat().unwrap().clone();
                alice.unread_count = 1;
                this.vm.store().upsert_chat(&alice, 200).unwrap();
                this.vm.refresh_chats();
                cx.notify();
            });
        });
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("u", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert!(vm.unread_only());
            assert_eq!(vm.chats().len(), 1);
            assert_eq!(vm.chats()[0].title, "Alice");
        });
    }

    #[gpui_kit::test]
    fn esc_closing_palette_does_not_clear_underlying_marked_message(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update(|cx| {
            shell.update(cx, |this, cx| {
                this.vm.toggle_mark_message("m1");
                cx.notify();
            });
        });
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-k", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("command-palette-overlay").is_some());
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("command-palette-overlay").is_none());
        })
        .unwrap();

        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert!(!vm.palette_open());
            assert_eq!(vm.marked_messages_count(), 1);
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(shell.read(cx).view_model().marked_messages_count(), 0);
        });
    }

    #[gpui_kit::test]
    fn sort_views_palette_syncs_selection_and_reorders_views(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-k", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.input("Sort views", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("down", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert_eq!(vm.palette_mode(), PaletteMode::SortViews);
            assert_eq!(vm.palette_selected_index(), 1);
            assert_eq!(vm.accounts()[0].label, "WhatsApp");
            assert_eq!(vm.accounts()[1].label, "Acme Slack");
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-up", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();

        cx.update(|cx| {
            let shell_ref = shell.read(cx);
            let vm = shell_ref.view_model();
            assert_eq!(vm.accounts()[0].label, "Acme Slack");
            assert_eq!(vm.accounts()[1].label, "WhatsApp");
            assert_eq!(vm.palette_selected_index(), 0);
            assert_eq!(
                shell_ref.palette_state.read(cx).selected_index(),
                Some(IndexPath::new(0).section(0))
            );
        });
    }

    #[gpui_kit::test]
    fn alt_message_navigation_selects_latest_and_escape_clears_it(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update(|cx| {
            assert!(shell.read(cx).vm.selected_message_idx().is_none());
        });
        for key in ["alt-j", "alt-k"] {
            press_and_settle(cx, handle, key);
            cx.update(|cx| {
                let vm = &shell.read(cx).vm;
                assert_eq!(
                    vm.selected_message_idx(),
                    vm.messages().len().checked_sub(1)
                );
                assert!(vm.selected_message().is_some());
            });
            press_and_settle(cx, handle, "escape");
            cx.update(|cx| {
                assert!(shell.read(cx).vm.selected_message_idx().is_none());
            });
        }
        press_and_settle(cx, handle, "alt-k");
        press_and_settle(cx, handle, "j");
        cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            assert_eq!(vm.selected_chat().unwrap().key.provider, Provider::Slack);
            assert!(vm.selected_message_idx().is_none());
        });
    }

    #[gpui_kit::test]
    fn composer_empty_ctrl_a_up_down_override_textarea_and_nonempty_restores_input(
        cx: &mut TestAppContext,
    ) {
        let mut ctx = seeded_launch_ctx();
        // Seed a second message in Alice's chat so `up`/`down` selection is directly verifiable.
        ctx.store
            .upsert_message(&Message {
                chat: ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net"),
                msg_id: "m2".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-15T12:01:00Z".into(),
                body: "Second message from Alice".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        // Focus empty composer (`c`), press `up` / `down` -> selects previous/next message!
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("c", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert!(shell.read(cx).vm.selected_message_idx().is_none());
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("up", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(
                shell
                    .read(cx)
                    .view_model()
                    .selected_message()
                    .map(|m| m.msg_id.as_str()),
                Some("m2")
            );
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("up", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(
                shell
                    .read(cx)
                    .view_model()
                    .selected_message()
                    .map(|m| m.msg_id.as_str()),
                Some("m1")
            );
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("down", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(
                shell
                    .read(cx)
                    .view_model()
                    .selected_message()
                    .map(|m| m.msg_id.as_str()),
                Some("m2")
            );
        });

        // Press `ctrl-a` while composer is empty -> selects all visible chats!
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-a", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(shell.read(cx).view_model().bulk_selected_count(), 2);
        });

        // Clear bulk selection, type into composer so it is non-empty, press `ctrl-a`:
        // should NOT select chats (Textarea keeps Input select-all).
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("escape", cx);
            window.input("draft text", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-a", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(shell.read(cx).view_model().bulk_selected_count(), 0);
            assert_eq!(shell.read(cx).view_model().composer_text(), "draft text");
        });
    }

    #[gpui_kit::test]
    fn hub_not_configured_shows_setup_card_and_palette_status(cx: &mut TestAppContext) {
        let ctx = PostboxLaunchContext {
            store: Store::open_in_memory().unwrap(),
            keymap: Keymap::postbox_defaults(),
            version: "0.1.0".into(),
            started_at: Instant::now(),
            hub_status: HubConnectionStatus::NotConfigured {
                missing_url: true,
                missing_token: true,
                configured_url: None,
                detail: None,
            },
            sync_bridge: None,
            data_dir: std::env::temp_dir().join("postbox_desktop_test"),
            giphy_key_available: false,
            deepgram_key_available: false,
            llm_format_key_available: false,
            memory_platform: None,
            video_backend: None,
            audio_backend: None,
            video_thumb_cache: None,
            startup_link: None,
            last_exit_record: None,
            os_integration: false,
            release_source: None,
            restore_window: None,
        };
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("hub-status-card").is_some());
            assert!(window.try_find("toolbar").is_none());
            window.press("ctrl-k", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let entries = shell.read(cx).view_model().palette_entries();
            assert!(
                entries
                    .iter()
                    .any(|e| e.label.contains("Hub: Not configured"))
            );
        });
    }

    #[gpui_kit::test]
    fn slack_thread_panel_opens_toggles_broadcast_and_resets_on_send_and_esc(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell) = open_shell(cx);
        // Select Bob (Slack chat with folded thread) and open its attachment footer.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("j", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let vm = &shell.read(cx).vm;
            assert!(vm.chat_replies_fold());
            let root_ix = vm
                .timeline_items()
                .iter()
                .position(|item| {
                    matches!(item, TimelineItem::MessageRow { message, thread_reply_count: 1, .. }
                    if message.msg_id == "1700.1")
                })
                .unwrap();
            window.render_frame(cx);
            window.click(format!("msg-thread-pill-{root_ix}"), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let panel = shell.read(cx).vm.thread_panel().unwrap();
            assert_eq!(panel.root_msg_id, "1700.1");
            assert_eq!(panel.messages.len(), 2);
            window.render_frame(cx);
            assert!(window.try_find("thread-panel").is_some());
            assert!(window.try_find("thread-broadcast-wrap").is_some());
            // Typing Space inside `thread_composer` MUST insert `' '` and MUST NOT flip `broadcast`!
            window.input("Broadcast", cx);
            window.press("space", cx);
            window.input("update", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let panel = shell.read(cx).view_model().thread_panel().unwrap();
            assert_eq!(panel.composer_text, "Broadcast update");
            assert!(!panel.broadcast);
        });

        // `Tab` moves focus to `thread-broadcast-wrap`, then `Space` toggles `broadcast`!
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("tab", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("space", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert_eq!(vm.focus(), FocusTarget::ThreadBroadcast);
            assert!(vm.thread_panel().unwrap().broadcast);
        });

        cx.update(|cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.submit_thread_reply());
                let panel = this.vm.thread_panel().unwrap();
                assert!(!panel.broadcast); // IGSH-1898 auto-reset!
                this.vm.set_thread_broadcast(true);
                this.vm.handle_escape();
                assert!(this.vm.thread_panel().is_none());
                cx.notify();
            });
        });
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("thread-panel").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn sync_bridge_event_updates_sidebar_and_timeline_with_zero_polling(cx: &mut TestAppContext) {
        let (bridge, worker) = create_sync_bridge();
        let store = Store::open_shared_memory("desktop_sync_bridge_test").unwrap();
        let writer_store = Store::open_shared_memory("desktop_sync_bridge_test").unwrap();
        let ctx = PostboxLaunchContext {
            store,
            keymap: Keymap::postbox_defaults(),
            version: "0.1.0".into(),
            started_at: Instant::now(),
            hub_status: HubConnectionStatus::Connecting {
                url: "http://127.0.0.1:9999".into(),
            },
            sync_bridge: Some(bridge),
            data_dir: std::env::temp_dir().join("postbox_desktop_test"),
            giphy_key_available: false,
            deepgram_key_available: false,
            llm_format_key_available: false,
            memory_platform: None,
            video_backend: None,
            audio_backend: None,
            video_thumb_cache: None,
            startup_link: None,
            last_exit_record: None,
            os_integration: false,
            release_source: None,
            restore_window: None,
        };
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("hub-status-card").is_some());
        })
        .unwrap();

        // Background writer inserts a chat and notifies via SyncBridge.
        let chat = Chat {
            key: ChatKey::new(Provider::Whatsapp, "personal", "live@s.whatsapp.net"),
            title: "Live Sync Chat".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 1,
            last_msg_ts: "2026-11-26T12:00:00Z".into(),
            last_msg_preview: "Arrived via SSE".into(),
            avatar_hash: None,
        };
        writer_store.upsert_chat(&chat, 1_000).unwrap();
        worker
            .event_tx
            .try_send(SyncEvent::StatusChanged(HubConnectionStatus::Connected {
                url: "http://127.0.0.1:9999".into(),
                last_event_id: Some(7),
            }))
            .unwrap();
        worker
            .event_tx
            .try_send(SyncEvent::ChatsUpdated { reset: true })
            .unwrap();

        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("chat-row-0").is_some());
        })
        .unwrap();
        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert_eq!(vm.chats().len(), 1);
            assert_eq!(vm.chats()[0].title, "Live Sync Chat");
            assert!(matches!(
                vm.hub_status(),
                HubConnectionStatus::Connected {
                    last_event_id: Some(7),
                    ..
                }
            ));
        });
    }

    fn lightbox_view(cx: &mut TestAppContext, shell: &Entity<PostboxShell>) -> (u16, i32, i32) {
        cx.update(|cx| {
            let lb = shell.read(cx).vm.lightbox().expect("lightbox open");
            (lb.zoom_pct, lb.pan_x, lb.pan_y)
        })
    }

    fn lightbox_photo_message(chat: &ChatKey, msg_id: &str, ts: &str) -> Message {
        Message {
            chat: chat.clone(),
            msg_id: msg_id.into(),
            sender_id: "alice".into(),
            sender_name: "Alice".into(),
            from_me: false,
            ts: ts.into(),
            body: String::new(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind: Some(postbox_core::MediaKind::Image),
            mime_type: Some("image/png".into()),
            filename: Some(format!("{msg_id}.png")),
            file_size: Some(4096),
            reactions: vec![],
            read_status: ReadStatus::Read,
            deleted: false,
        }
    }

    /// PORU-51: the photo viewer zooms from its buttons, keys, wheel and double-click, pans by
    /// dragging, resets on the next photo, and saves the untouched original.
    #[gpui_kit::test]
    fn lightbox_zoom_pan_and_download(cx: &mut TestAppContext) {
        let mut ctx = seeded_launch_ctx();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        for (msg_id, ts) in [
            ("beach", "2025-01-15T13:00:00Z"),
            ("dunes", "2025-01-15T13:01:00Z"),
            ("pending", "2025-01-15T13:02:00Z"),
        ] {
            let message = lightbox_photo_message(&alice_key, msg_id, ts);
            ctx.store.upsert_message(&message).unwrap();
        }
        let data_dir = unique_desktop_test_dir("lightbox_zoom");
        std::fs::create_dir_all(&data_dir).unwrap();
        // Large enough that 200% overflows the 1200x800 window, so the photo can pan.
        let pixels = vec![90u8; 1200 * 800 * 4];
        let png = postbox_media::paste::encode_png(1200, 800, &pixels).unwrap();
        let photo = data_dir.join("cached-photo.png");
        std::fs::write(&photo, &png).unwrap();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);

        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                for msg_id in ["beach", "dunes"] {
                    this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                        chat: alice_key.clone(),
                        msg_id: msg_id.into(),
                        path: photo.clone(),
                        mime_type: "image/png".into(),
                        sha256: format!("lightbox-{msg_id}"),
                    });
                }
                let now = this.now_ms();
                assert!(this.vm.open_lightbox_for_message("beach", now));
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        // Feed the decoded photo straight into the LRU so the test does not depend on the
        // off-thread decode scheduler.
        let decoded = postbox_media::decode::decode_image_bytes(&png, 1792, 1792, false).unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                let key = crate::desktop_m3::lightbox_tex_key("beach", &photo);
                assert!(
                    this.gpu_textures
                        .ensure_decoded_inserted(&key, &decoded, window, cx)
                        .is_some()
                );
            });
            window.render_frame(cx);
            for id in [
                "lightbox-image",
                "lightbox-stage",
                "lightbox-controls",
                "lightbox-counter",
                "lightbox-prev",
                "lightbox-next",
            ] {
                assert!(window.try_find(id).is_some(), "{id} must render");
            }
            for (id, label) in [
                ("lightbox-zoom-out", "Zoom out"),
                ("lightbox-zoom-reset", "Reset zoom"),
                ("lightbox-zoom-in", "Zoom in"),
                ("lightbox-download", "Download photo"),
                ("lightbox-open-external", "Open externally"),
                ("lightbox-close", "Close"),
            ] {
                assert_eq!(window.find(id).label(), Some(label), "{id}");
            }
            window.click("lightbox-zoom-in", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(lightbox_view(cx, &shell), (125, 0, 0));

        // `+` zooms in. `Ctrl+=` zooms the photo, not the app font, while the viewer is open.
        for (key, expected) in [("+", 150), ("ctrl-=", 175), ("-", 150), ("ctrl--", 125)] {
            cx.update_window(handle.into(), |_, window, cx| window.press(key, cx))
                .unwrap();
            cx.run_until_parked();
            assert_eq!(lightbox_view(cx, &shell).0, expected, "after {key}");
        }
        cx.update(|cx| {
            assert_eq!(shell.read(cx).view_model().font_scale().percent(), 100);
        });

        // One wheel notch up zooms in a step, one notch down zooms back out.
        for (lines, expected) in [(3.0, 150), (-3.0, 125)] {
            cx.update_window(handle.into(), |_, window, cx| {
                let delta = gpui_kit::ScrollDelta::Lines(gpui_kit::point(0.0, lines));
                window.scroll("lightbox-stage", delta, cx);
            })
            .unwrap();
            cx.run_until_parked();
            assert_eq!(lightbox_view(cx, &shell).0, expected, "wheel {lines}");
        }

        // `0` fits the photo again; a double-click on it goes to 200% without closing.
        cx.update_window(handle.into(), |_, window, cx| window.press("0", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(lightbox_view(cx, &shell), (100, 0, 0));
        cx.update_window(handle.into(), |_, window, cx| {
            window.double_click("lightbox-image", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(lightbox_view(cx, &shell), (200, 0, 0));

        // Dragging the zoomed photo pans it and does not close the viewer.
        cx.update_window(handle.into(), |_, window, cx| {
            let from = window.find("lightbox-stage").bounds().center();
            let to = gpui_kit::point(from.x - px(100.0), from.y - px(50.0));
            window.drag(from, to, cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(lightbox_view(cx, &shell), (200, -100, -50));

        // The next photo opens fitted and centred.
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("lightbox-next", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(lightbox_view(cx, &shell), (100, 0, 0));

        // Download copies the original bytes under the sender's name and confirms in the bar.
        let downloads = data_dir.join("Downloads");
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, _| {
                let vm = &mut this.vm;
                let saved = vm.download_current_lightbox_image_to(&downloads);
                assert_eq!(saved, Ok(downloads.join("dunes.png")));
                assert_eq!(std::fs::read(downloads.join("dunes.png")).unwrap(), png);
                let again = vm.download_current_lightbox_image_to(&downloads);
                assert_eq!(again, Ok(downloads.join("dunes (1).png")));
                assert_eq!(
                    this.vm.status_notice(),
                    Some("Saved dunes (1).png to Downloads")
                );
            });
            window.render_frame(cx);
            assert!(window.try_find("lightbox-notice").is_some());
        })
        .unwrap();

        // Open externally hands the cached photo to the OS viewer and keeps the viewer open.
        // The recorder stands in for the Windows shell, so CI never starts a real app.
        let _ = crate::desktop_m6::test_launcher::take();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, _| {
                this.external_launcher = crate::desktop_m6::test_launcher::record;
            });
            window.render_frame(cx);
            window.click("lightbox-open-external", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let launched = crate::desktop_m6::test_launcher::take();
        let photo_media = crate::desktop_m6::ExternalMedia::Photo;
        assert_eq!(launched, [(photo.clone(), photo_media)]);
        cx.update(|cx| {
            let lb = shell.read(cx).vm.lightbox().expect("lightbox stays open");
            let notice = lb.notice.as_deref();
            assert_eq!(notice, Some("Opened in your photo viewer"));
        });

        // A photo that has not finished downloading says so instead of saving.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.lightbox_next());
                let result = this.vm.download_current_lightbox_image_to(&downloads);
                assert_eq!(result, Err("Image still downloading...".to_owned()));
                let notice = this.vm.status_notice();
                assert_eq!(notice, Some("Image still downloading..."));
                assert!(this.vm.clear_lightbox_notice());
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();

        // Open externally on that photo says so too, and opens nothing.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("lightbox-open-external", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(crate::desktop_m6::test_launcher::take().is_empty());
        cx.update(|cx| {
            let lb = shell.read(cx).vm.lightbox().expect("lightbox open");
            let notice = lb.notice.as_deref();
            assert_eq!(notice, Some("Image still downloading..."));
        });

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn slack_multi_image_message_renders_group_and_opens_second_image_in_lightbox(
        cx: &mut TestAppContext,
    ) {
        let mut ctx = seeded_launch_ctx();
        let bob_key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        let msg = lightbox_photo_message(&bob_key, "1700.99", "2025-01-15T12:30:00Z");
        ctx.store.upsert_message(&msg).unwrap();
        let extra_id = postbox_core::extra_media_id("1700.99", 1);
        ctx.store
            .upsert_message_extra_media(
                &bob_key,
                "1700.99",
                &[postbox_core::ExtraMediaItem {
                    media_id: extra_id.clone(),
                    file_index: 1,
                    media_kind: postbox_core::MediaKind::Image,
                    mime_type: Some("image/png".into()),
                    filename: Some("second.png".into()),
                    file_size: Some(4096),
                }],
            )
            .unwrap();

        let data_dir = unique_desktop_test_dir("multi_media");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pixels = vec![120u8; 320 * 200 * 4];
        let png = postbox_media::paste::encode_png(320, 200, &pixels).unwrap();
        let path_one = data_dir.join("shot-1.png");
        let path_two = data_dir.join("shot-2.png");
        std::fs::write(&path_one, &png).unwrap();
        std::fs::write(&path_two, &png).unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        let mut row_ix = None;
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_key(&bob_key));
                this.sync_after_vm_change(window, cx);
                row_ix = this.vm.timeline_items().iter().position(|item| {
                    matches!(
                        item,
                        TimelineItem::MessageRow { message, .. } if message.msg_id == "1700.99"
                    )
                });
            });
            window.render_frame(cx);
            let ix = row_ix.expect("multi-media message row rendered");
            for id in [
                format!("msg-media-group-{ix}"),
                format!("msg-attach-{ix}"),
                format!("msg-attach-{ix}-file-1"),
            ] {
                assert!(window.try_find(id).is_some());
            }
        })
        .unwrap();
        cx.run_until_parked();

        let ix = row_ix.expect("multi-media row index");
        let decoded = postbox_media::decode::decode_image_bytes(&png, 640, 640, false).unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                for (media_id, path, sha) in [
                    ("1700.99", &path_one, "sha-one"),
                    (extra_id.as_str(), &path_two, "sha-two"),
                ] {
                    this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                        chat: bob_key.clone(),
                        msg_id: media_id.to_owned(),
                        path: path.clone(),
                        mime_type: "image/png".into(),
                        sha256: sha.to_owned(),
                    });
                    let key = crate::desktop_m3::inline_media_tex_key(&bob_key.id, media_id, path);
                    assert!(
                        this.gpu_textures
                            .ensure_decoded_inserted(&key, &decoded, window, cx)
                            .is_some()
                    );
                }
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            for id in [
                format!("msg-media-group-{ix}"),
                format!("msg-media-{ix}"),
                format!("msg-media-{ix}-file-1"),
            ] {
                assert!(window.try_find(id).is_some());
            }
            window.click(format!("msg-media-{ix}-file-1"), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let lb = shell
                .read(cx)
                .vm
                .lightbox()
                .expect("clicking second image opens lightbox");
            assert_eq!(lb.items.len(), 2);
            assert_eq!(lb.index, 1);
            assert_eq!(
                lb.current().map(|item| item.msg_id.as_str()),
                Some(extra_id.as_str())
            );
        });

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn slack_document_cards_open_externally_for_single_extra_and_deferred_downloads(
        cx: &mut TestAppContext,
    ) {
        let mut ctx = seeded_launch_ctx();
        let bob_key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        ctx.store
            .upsert_message(&Message {
                chat: bob_key.clone(),
                msg_id: "1700.200".into(),
                sender_id: "mohsin".into(),
                sender_name: "Mohsin".into(),
                from_me: false,
                ts: "2025-01-15T12:40:00Z".into(),
                body: String::new(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: Some(postbox_core::MediaKind::Document),
                mime_type: Some("application/pdf".into()),
                filename: Some("inne-q1.pdf".into()),
                file_size: Some(167 * 1024),
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();
        let extra_id = postbox_core::extra_media_id("1700.200", 1);
        ctx.store
            .upsert_message_extra_media(
                &bob_key,
                "1700.200",
                &[postbox_core::ExtraMediaItem {
                    media_id: extra_id.clone(),
                    file_index: 1,
                    media_kind: postbox_core::MediaKind::Document,
                    mime_type: Some("application/pdf".into()),
                    filename: Some("inne-q2.pdf".into()),
                    file_size: Some(98 * 1024),
                }],
            )
            .unwrap();

        let data_dir = unique_desktop_test_dir("slack_doc_open");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pdf_one = data_dir.join("doc-1.bin.pdf");
        let pdf_two = data_dir.join("doc-2.bin.pdf");
        std::fs::write(&pdf_one, b"%PDF-1.4 one").unwrap();
        std::fs::write(&pdf_two, b"%PDF-1.4 two").unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        let _ = crate::desktop_m6::test_launcher::take();
        let mut row_ix = None;
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.external_launcher = crate::desktop_m6::test_launcher::record;
                assert!(this.vm.select_chat_key(&bob_key));
                this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                    chat: bob_key.clone(),
                    msg_id: "1700.200".into(),
                    path: pdf_one.clone(),
                    mime_type: "application/pdf".into(),
                    sha256: "sha-doc-1".into(),
                });
                this.vm.take_emitted_sync_commands();
                this.sync_after_vm_change(window, cx);
                row_ix = this.vm.timeline_items().iter().position(|item| {
                    matches!(
                        item,
                        TimelineItem::MessageRow { message, .. } if message.msg_id == "1700.200"
                    )
                });
            });
            window.render_frame(cx);
            let ix = row_ix.expect("document row rendered");
            assert!(window.try_find(format!("msg-attach-{ix}")).is_some());
            assert!(window.try_find(format!("msg-attach-{ix}-file-1")).is_some());
            // Clicking downloaded first PDF opens it externally with zero re-download.
            window.click(format!("msg-attach-{ix}"), cx);
        })
        .unwrap();
        cx.run_until_parked();

        let ix = row_ix.expect("document row index");
        let doc_media = crate::desktop_m6::ExternalMedia::Document;
        let launched = crate::desktop_m6::test_launcher::take();
        assert_eq!(launched, [(pdf_one.clone(), doc_media)]);
        cx.update(|cx| {
            shell.update(cx, |this, _| {
                assert!(this.vm.take_emitted_sync_commands().is_empty());
                assert_eq!(this.vm.status_notice(), Some("Opened inne-q1.pdf"));
            });
        });

        // Clicking NOT-yet-downloaded second PDF (?file=1) requests download and opens on arrival.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(format!("msg-attach-{ix}-file-1"), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(crate::desktop_m6::test_launcher::take().is_empty());
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                let cmds = this.vm.take_emitted_sync_commands();
                let has_dl = cmds.iter().any(|cmd| {
                    let SyncCommand::DownloadMediaExplicit { chat, target } = cmd else {
                        return false;
                    };
                    chat == &bob_key && target.msg_id == extra_id
                });
                assert!(has_dl);
                this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                    chat: bob_key.clone(),
                    msg_id: extra_id.clone(),
                    path: pdf_two.clone(),
                    mime_type: "application/pdf".into(),
                    sha256: "sha-doc-2".into(),
                });
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        let launched = crate::desktop_m6::test_launcher::take();
        assert_eq!(launched, [(pdf_two.clone(), doc_media)]);
        cx.update(|cx| {
            let notice = shell.read(cx).vm.status_notice();
            assert_eq!(notice, Some("Opened inne-q2.pdf"));
        });

        // Clicking the now-cached second PDF again opens immediately with no re-download.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, _| {
                this.vm.take_emitted_sync_commands();
            });
            window.render_frame(cx);
            window.click(format!("msg-attach-{ix}-file-1"), cx);
        })
        .unwrap();
        cx.run_until_parked();
        let launched = crate::desktop_m6::test_launcher::take();
        assert_eq!(launched, [(pdf_two.clone(), doc_media)]);
        cx.update(|cx| {
            shell.update(cx, |this, _| {
                assert!(this.vm.take_emitted_sync_commands().is_empty());
            });
        });

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn slack_external_image_unfurl_renders_inline_image_without_hub_download(
        cx: &mut TestAppContext,
    ) {
        let mut ctx = seeded_launch_ctx();
        let bob_key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        let url_body = "<https://screencast2.com/VXSby.png|screencast2.com/VXSby.png>";
        ctx.store
            .upsert_message(&Message {
                chat: bob_key.clone(),
                msg_id: "1796383609.395659".into(),
                sender_id: "valentin".into(),
                sender_name: "Valentin".into(),
                from_me: false,
                ts: "2025-01-15T12:45:00Z".into(),
                body: url_body.into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();

        let data_dir = unique_desktop_test_dir("slack_ext_img_unfurl");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pixels = vec![140u8; 240 * 160 * 4];
        let png = postbox_media::paste::encode_png(240, 160, &pixels).unwrap();
        let img_path = data_dir.join("VXSby.img");
        std::fs::write(&img_path, &png).unwrap();
        let decoded = postbox_media::decode::decode_image_bytes(&png, 640, 640, false).unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        let cls = postbox_media::unfurl::extract_first_unfurl_url(url_body, false).unwrap();
        let mut row_ix = None;
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_key(&bob_key));
                this.vm.apply_sync_event(SyncEvent::UnfurlReady {
                    target: cls.clone(),
                    card: Some(postbox_media::unfurl::UnfurlCard {
                        provider: postbox_media::unfurl::UnfurlProvider::Image,
                        id: cls.id.clone(),
                        canonical: cls.canonical.clone(),
                        site: "screencast2.com".into(),
                        title: String::new(),
                        author: String::new(),
                        description: String::new(),
                        play_url: None,
                        thumb_path: Some(img_path.clone()),
                    }),
                });
                this.sync_after_vm_change(window, cx);
                let key = crate::desktop_m3::unfurl_tex_key(
                    postbox_media::unfurl::UnfurlProvider::Image,
                    &cls.id,
                    &img_path,
                );
                assert!(
                    this.gpu_textures
                        .ensure_decoded_inserted(&key, &decoded, window, cx)
                        .is_some()
                );
                cx.notify();
                row_ix = this.vm.timeline_items().iter().position(|item| {
                    matches!(
                        item,
                        TimelineItem::MessageRow { message, .. }
                            if message.msg_id == "1796383609.395659"
                    )
                });
            });
            window.render_frame(cx);
            let ix = row_ix.expect("external image unfurl row rendered");
            assert!(window.try_find(format!("msg-unfurl-{ix}")).is_some());
            assert!(window.try_find(format!("msg-unfurl-thumb-{ix}")).is_some());
            assert!(window.try_find(format!("msg-attach-{ix}")).is_none());
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn m3_overlays_reactions_lightbox_mentions_staged_strip_and_giphy_render_cleanly(
        cx: &mut TestAppContext,
    ) {
        let mut ctx = seeded_launch_ctx();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        ctx.store
            .upsert_message(&Message {
                chat: alice_key.clone(),
                msg_id: "img_m2".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-15T12:02:00Z".into(),
                body: "Photo".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: Some(postbox_core::MediaKind::Image),
                mime_type: Some("image/png".into()),
                filename: Some("photo.png".into()),
                file_size: Some(2048),
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);

        // 1. Ctrl+R opens 8x6 reaction picker overlay and Esc dismisses it
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-r", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("emoji-picker-overlay").is_some());
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("emoji-picker-overlay").is_none());
        })
        .unwrap();

        // 2. Lightbox overlay renders with counter and closes on Esc
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                let now = this.now_ms();
                assert!(this.vm.open_lightbox_for_message("img_m2", now));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("lightbox-overlay").is_some());
            assert!(window.try_find("lightbox-counter").is_some());
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("lightbox-overlay").is_none());
        })
        .unwrap();

        // 3. Staged attachment chip strip + @mention popup + Giphy picker overlay render cleanly
        let png = postbox_media::paste::encode_png(64, 48, &vec![200u8; 64 * 48 * 4]).unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.handle_paste_clipboard_payload(
                    postbox_platform::ClipboardPayload::PngBytes(png),
                );
                this.vm.set_composer_text("hi @ali");
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("staged-attachments-strip").is_some());
            assert!(window.try_find("mention-popup").is_some());
            assert!(shell.read(cx).gpu_vram_bytes() <= postbox_media::VRAM_TEXTURE_BUDGET_BYTES);
        })
        .unwrap();

        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.open_giphy_picker());
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("giphy-picker-overlay").is_some());
        })
        .unwrap();
    }

    fn unique_desktop_test_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("postbox_ui_{tag}_{}_{nanos}", std::process::id()))
    }

    #[gpui_kit::test]
    fn startup_auto_downloads_initial_chat_media_via_sync_bridge(cx: &mut TestAppContext) {
        let data_dir = unique_desktop_test_dir("startup_dl");
        std::fs::create_dir_all(&data_dir).unwrap();
        let (bridge, worker) = create_sync_bridge();
        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        ctx.sync_bridge = Some(bridge);
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        ctx.store
            .upsert_message(&Message {
                chat: alice_key.clone(),
                msg_id: "img_m2".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-15T12:02:00Z".into(),
                body: "Photo".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: Some(postbox_core::MediaKind::Image),
                mime_type: Some("image/png".into()),
                filename: Some("photo.png".into()),
                file_size: Some(2048),
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();

        let (_handle, _shell) = open_shell_with_ctx(cx, ctx);

        let mut cmds = Vec::new();
        while let Ok(cmd) = worker.cmd_rx.try_recv() {
            cmds.push(cmd);
        }
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                SyncCommand::DownloadChatMedia { chat, items }
                    if chat == &alice_key && items.iter().any(|i| i.msg_id == "img_m2")
            )),
            "expected startup DownloadChatMedia for img_m2, got {cmds:?}"
        );
        assert!(
            cmds.iter()
                .any(|c| matches!(c, SyncCommand::FetchAvatar { chat } if chat == &alice_key)),
            "expected startup FetchAvatar for Alice, got {cmds:?}"
        );
        assert!(
            cmds.iter()
                .any(|c| matches!(c, SyncCommand::FetchWorkspaceIcon { team } if team == "T1")),
            "expected startup FetchWorkspaceIcon for Slack T1, got {cmds:?}"
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn startup_decodes_precached_disk_avatar_and_workspace_icon_without_sync_events(
        cx: &mut TestAppContext,
    ) {
        let data_dir = unique_desktop_test_dir("startup_cache");
        std::fs::create_dir_all(&data_dir).unwrap();
        let png_bytes =
            postbox_media::paste::encode_png(32, 32, &vec![180u8; 32 * 32 * 4]).unwrap();
        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let avatar_dir = data_dir.join("avatars");
        let now = crate::viewmodel::now_epoch_secs_public();
        let avatar_path = postbox_media::avatar::commit_avatar_fetch_result(
            &ctx.store,
            &avatar_dir,
            &alice_key,
            now,
            Ok(postbox_hub::AvatarFetchState::Ready(png_bytes.clone())),
        )
        .unwrap()
        .unwrap();
        let ws_path = postbox_media::avatar::commit_workspace_icon_fetch_result(
            &ctx.store,
            &avatar_dir,
            "T1",
            now,
            Ok(Some(png_bytes)),
        )
        .unwrap()
        .unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("chat-avatar-img-0").is_some(),
                "expected cached avatar decoded and rendered on startup"
            );
            assert!(window.try_find("view-tab-3").is_some());
            shell.update(cx, |this, _| {
                let keys = this.gpu_textures.resident_keys();
                assert!(
                    keys.iter().any(|key| key.starts_with("avatar:")),
                    "expected cached avatar texture resident on startup, got {keys:?}"
                );
                assert!(
                    keys.iter().any(|key| key.starts_with("wsicon:T1:")),
                    "expected cached workspace icon texture resident on startup, got {keys:?}"
                );
                assert_eq!(this.vm.avatar_path_for(&alice_key), Some(&avatar_path));
                assert_eq!(this.vm.workspace_icon_path_for("T1"), Some(&ws_path));
                assert!(
                    !this
                        .vm
                        .take_emitted_sync_commands()
                        .iter()
                        .any(|cmd| matches!(
                            cmd,
                            SyncCommand::FetchAvatar { .. }
                                | SyncCommand::FetchWorkspaceIcon { .. }
                        ))
                );
            });
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn off_ui_thread_decode_loads_inline_media_avatar_workspace_icon_slack_emoji_and_unfurl_thumb(
        cx: &mut TestAppContext,
    ) {
        let data_dir = unique_desktop_test_dir("async_decode");
        std::fs::create_dir_all(&data_dir).unwrap();
        let png_bytes =
            postbox_media::paste::encode_png(32, 32, &vec![180u8; 32 * 32 * 4]).unwrap();
        let inline_path = data_dir.join("inline.png");
        let avatar_path = data_dir.join("avatar.png");
        let ws_icon_path = data_dir.join("ws.png");
        let emoji_path = data_dir.join("shipit.png");
        let unfurl_path = data_dir.join("unfurl.png");
        for p in [
            &inline_path,
            &avatar_path,
            &ws_icon_path,
            &emoji_path,
            &unfurl_path,
        ] {
            std::fs::write(p, &png_bytes).unwrap();
        }

        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let bob_key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        ctx.store
            .upsert_message(&Message {
                chat: alice_key.clone(),
                msg_id: "img_m2".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-15T12:02:00Z".into(),
                body: "Check https://example.com/guide".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: Some(postbox_core::MediaKind::Image),
                mime_type: Some("image/png".into()),
                filename: Some("photo.png".into()),
                file_size: Some(2048),
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();
        ctx.store
            .upsert_message(&Message {
                chat: alice_key.clone(),
                msg_id: "link_m3".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-15T12:03:00Z".into(),
                body: "Read https://example.com/guide".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();
        ctx.store
            .upsert_message(&Message {
                chat: bob_key.clone(),
                msg_id: "1700.3".into(),
                sender_id: "U1".into(),
                sender_name: "Bob".into(),
                from_me: false,
                ts: "2025-01-15T11:02:00Z".into(),
                body: "Übung :shipit: ready!".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        let cls = postbox_media::unfurl::classify_url("https://example.com/guide").unwrap();

        // Deliver MediaDownloaded, AvatarReady, WorkspaceIconReady, UnfurlReady
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                    chat: alice_key.clone(),
                    msg_id: "img_m2".into(),
                    path: inline_path.clone(),
                    mime_type: "image/png".into(),
                    sha256: "test-sha-img-m2".into(),
                });
                this.vm.apply_sync_event(SyncEvent::AvatarReady {
                    chat: alice_key.clone(),
                    path: Some(avatar_path.clone()),
                });
                this.vm.apply_sync_event(SyncEvent::WorkspaceIconReady {
                    team: "T1".into(),
                    path: Some(ws_icon_path.clone()),
                });
                this.vm.apply_sync_event(SyncEvent::UnfurlReady {
                    target: cls.clone(),
                    card: Some(postbox_media::unfurl::UnfurlCard {
                        provider: postbox_media::unfurl::UnfurlProvider::Page,
                        id: cls.id.clone(),
                        canonical: cls.canonical.clone(),
                        site: "example.com".into(),
                        title: "Guide".into(),
                        author: "example.com".into(),
                        description: "Docs".into(),
                        play_url: None,
                        thumb_path: Some(unfurl_path.clone()),
                    }),
                });
                this.sync_after_vm_change(window, cx);
                // Decode jobs MUST be queued off-UI-thread (in_flight > 0 immediately before parking!)
                assert!(
                    this.gpu_textures.in_flight_count() > 0,
                    "expected off-UI-thread decode jobs in flight"
                );
            });
        })
        .unwrap();

        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("chat-avatar-img-0").is_some(),
                "expected circular chat avatar image rendered"
            );
            assert!(
                window.try_find("view-tab-3").is_some(),
                "expected Slack workspace circle rendered in view rail"
            );
            assert!(
                window.try_find("msg-media-2").is_some(),
                "expected decoded inline message image rendered"
            );
            assert!(
                window.try_find("msg-unfurl-thumb-3").is_some(),
                "expected decoded unfurl card thumbnail rendered"
            );
            assert!(shell.read(cx).gpu_vram_bytes() <= postbox_media::VRAM_TEXTURE_BUDGET_BYTES);
        })
        .unwrap();

        // Switch to Slack chat Bob and deliver Slack custom emoji index + image
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_key(&bob_key));
                let idx = postbox_media::avatar::SlackEmojiIndex {
                    team: "T1".into(),
                    fetched_at: 1000,
                    entries: std::collections::HashMap::from([(
                        "shipit".into(),
                        "https://cdn.example.invalid/shipit.png".into(),
                    )]),
                };
                this.vm.apply_sync_event(SyncEvent::SlackEmojiIndexReady {
                    team: "T1".into(),
                    index: idx,
                });
                this.vm.apply_sync_event(SyncEvent::SlackEmojiMediaReady {
                    team: "T1".into(),
                    name: "shipit".into(),
                    path: emoji_path.clone(),
                });
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();

        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // Find any rendered Slack custom emoji element across the message rows
            let found_emoji = (0..6).any(|row| {
                window
                    .try_find(SharedString::from(format!("msg-slack-emoji-{row}-0")))
                    .is_some()
            });
            assert!(
                found_emoji,
                "expected inline Slack custom emoji image rendered"
            );
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn quoted_photo_shows_a_thumbnail_and_a_click_jumps_to_the_photo(cx: &mut TestAppContext) {
        // In the loaded window, then further back than the 200 messages a chat opens with.
        for newer in [60, 260] {
            let data_dir = unique_desktop_test_dir("quote_thumb");
            std::fs::create_dir_all(&data_dir).unwrap();
            let photo_path = data_dir.join("photo.png");
            let png = postbox_media::paste::encode_png(32, 32, &vec![180u8; 32 * 32 * 4]).unwrap();
            std::fs::write(&photo_path, &png).unwrap();

            let mut ctx = seeded_launch_ctx();
            ctx.data_dir = data_dir.clone();
            let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
            let template = ctx.store.get_message(&chat, "m1").unwrap().unwrap();
            let message = |msg_id: String, ts: String| Message {
                msg_id,
                ts,
                ..template.clone()
            };
            let mut batch = Vec::new();
            for n in 0..10 {
                let ts = format!("2025-01-16T09:{n:02}:00Z");
                batch.push(message(format!("main:before-{n}"), ts));
            }
            let mut photo = message("main:PHOTO".into(), "2025-01-16T10:00:00Z".into());
            photo.media_kind = Some(postbox_core::MediaKind::Image);
            photo.mime_type = Some("image/png".into());
            batch.push(photo);
            for n in 0..newer {
                let ts = format!("2025-01-17T{:02}:{:02}:00Z", n / 60, n % 60);
                batch.push(message(format!("main:after-{n}"), ts));
            }
            let mut reply = message("main:REPLY".into(), "2025-01-18T10:00:00Z".into());
            reply.body = "> Sent image\nIs something like this possible ?".into();
            reply.reply_to_id = Some("PHOTO".into());
            batch.push(reply);
            ctx.store.upsert_messages_batch(&batch).unwrap();

            let (handle, shell) = open_shell_with_ctx(cx, ctx);
            cx.run_until_parked();
            let reply_ix = cx
                .update_window(handle.into(), |_, window, cx| {
                    window.render_frame(cx);
                    let ix = row_ix(shell.read(cx).vm.timeline_items(), "main:REPLY");
                    let placeholder = format!("msg-quote-thumb-placeholder-{ix}");
                    assert!(window.try_find(placeholder).is_some());
                    shell.update(cx, |this, cx| {
                        this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                            chat: chat.clone(),
                            msg_id: "main:PHOTO".into(),
                            path: photo_path.clone(),
                            mime_type: "image/png".into(),
                            sha256: "sha-photo".into(),
                        });
                        this.sync_after_vm_change(window, cx);
                    });
                    ix
                })
                .unwrap();
            cx.run_until_parked();

            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                let thumb = window.find(format!("msg-quote-thumb-{reply_ix}")).bounds();
                assert_eq!(thumb.size, size(px(QUOTE_THUMB_PX), px(QUOTE_THUMB_PX)));
                window.click(format!("msg-quote-{reply_ix}"), cx);
                window.render_frame(cx);

                let this = shell.read(cx);
                let selected = this.vm.selected_message().map(|m| m.msg_id.as_str());
                assert_eq!(selected, Some("main:PHOTO"), "{newer} newer messages");
                let photo_ix = row_ix(this.vm.timeline_items(), "main:PHOTO");
                let top = this.timeline_state.read(cx).logical_scroll_top();
                assert_eq!(top.item_ix, photo_ix, "{newer} newer messages");
            })
            .unwrap();
            let _ = std::fs::remove_dir_all(&data_dir);
        }
    }

    #[gpui_kit::test]
    fn per_message_reaction_controls_use_the_clicked_message(cx: &mut TestAppContext) {
        use postbox_media::emoji::EmojiPickerMode;

        for width in [1200.0, 1600.0] {
            let (bridge, worker) = create_sync_bridge();
            let mut ctx = seeded_launch_ctx();
            ctx.sync_bridge = Some(bridge);
            let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
            ctx.store
                .upsert_message(&Message {
                    chat: chat.clone(),
                    msg_id: "m2".into(),
                    sender_id: "me".into(),
                    sender_name: "You".into(),
                    from_me: true,
                    ts: "2025-01-15T12:01:00Z".into(),
                    body: "Another message".into(),
                    reply_to_id: None,
                    reply_broadcast: false,
                    media_kind: None,
                    mime_type: None,
                    filename: None,
                    file_size: None,
                    reactions: vec![],
                    read_status: ReadStatus::Read,
                    deleted: false,
                })
                .unwrap();
            let (handle, shell) = open_shell_with_ctx_at_width(cx, ctx, width);
            for slack_style in [false, true] {
                cx.update_window(handle.into(), |_, window, cx| {
                    shell.update(cx, |this, cx| {
                        this.vm.set_chat_replies_fold(slack_style);
                        this.vm.select_message_index(1);
                        this.sync_after_vm_change(window, cx);
                    });
                    window.render_frame(cx);
                    for (id, label) in [
                        ("msg-react-more-1", "Add reaction"),
                        ("msg-reply-btn-1", "Reply"),
                        ("msg-delete-2", "Delete message"),
                    ] {
                        let button = window.find(id);
                        assert_eq!(button.label(), Some(label));
                        assert_eq!(button.bounds().size.width, px(26.0));
                        assert_eq!(button.bounds().size.height, px(26.0));
                    }
                    assert!(window.try_find("msg-delete-1").is_none());
                    let (left, right, _) = edges(window, "msg-react-bar-1");
                    let (_, bubble_right, _) = edges(window, "msg-bubble-1");
                    let (pane_left, pane_right, _) = edges(window, "chat-main-column");
                    assert!(left >= pane_left && right <= pane_right);
                    let (react_left, react_right, _) = edges(window, "msg-react-bar-2");
                    assert!(react_left >= pane_left && react_right <= pane_right);
                    let pane = pane_right - pane_left;
                    let outside = if slack_style {
                        pane >= SLACK_BAR_OUTSIDE_MIN_PANE_PX
                    } else {
                        pane >= CHAT_COLUMN_MAX_WIDTH_PX
                    };
                    // Both layouts run: inside the row at 1200px, beside the message at 1600px.
                    assert_eq!(outside, width > 1500.0);
                    if slack_style && outside {
                        // Beside the message on its right, never over its top-right corner.
                        let (_, own_bubble_right, _) = edges(window, "msg-bubble-2");
                        assert!(
                            left >= bubble_right,
                            "bar at {left}px overlaps the message ending at {bubble_right}px"
                        );
                        assert!(react_left >= own_bubble_right);
                    } else if slack_style {
                        assert!((right - bubble_right).abs() < 1.5);
                    } else if outside {
                        let (bubble_left, _, _) = edges(window, "msg-bubble-2");
                        assert!((left - bubble_right - 8.0).abs() < 1.5);
                        assert!((bubble_left - react_right - 8.0).abs() < 1.5);
                    } else {
                        let inset = MESSAGE_SCROLLER_ROW_INSET_PX + 16.0;
                        assert!((pane_right - right - inset).abs() < 1.5);
                        assert!((react_left - pane_left - inset).abs() < 1.5);
                    }
                    let bar = window.find("msg-react-bar-1").bounds();
                    let bubble = window.find("msg-bubble-1").bounds();
                    let (bar_top, bubble_top) = (f32::from(bar.top()), f32::from(bubble.top()));
                    if outside {
                        // Vertically centred on the message.
                        let bar_mid = f32::from(bar.center().y);
                        assert!((bar_mid - f32::from(bubble.center().y)).abs() < 1.5);
                    } else if slack_style {
                        // Lifted onto the row's top edge, clear of the text.
                        assert!(bar_top <= bubble_top);
                    } else {
                        assert!((bar_top - bubble_top).abs() < 1.5);
                    }
                    let before = window.find("msg-bubble-1").bounds();
                    window.hover("msg-bubble-1", cx);
                    window.render_frame(cx);
                    assert_eq!(window.find("msg-bubble-1").bounds(), before);
                    while worker.cmd_rx.try_recv().is_ok() {}
                    window.click("msg-react-more-1", cx);
                })
                .unwrap();
                cx.run_until_parked();
                cx.update_window(handle.into(), |_, window, cx| {
                    window.render_frame(cx);
                    let card = window.find("emoji-picker-card").bounds();
                    let grid = window.find("emoji-picker-scroll").bounds();
                    for cell_ix in 0..postbox_media::emoji::EMOJI_GRID_COLUMNS {
                        let cell = window
                            .find(SharedString::from(format!("emoji-cell-{cell_ix}")))
                            .bounds();
                        assert!(cell.left() >= card.left() && cell.right() <= card.right());
                        assert!(cell.top() >= grid.top() && cell.bottom() <= grid.bottom());
                    }
                    // The first Recent cell is 👍, from the defaults or the last pick.
                    window.click("emoji-cell-0", cx);
                })
                .unwrap();
                cx.run_until_parked();
                cx.update(|cx| {
                    assert!(shell.read(cx).vm.emoji_picker().is_none());
                    assert_eq!(shell.read(cx).vm.selected_message_idx(), Some(1));
                });
                let mut reactions = Vec::new();
                while let Ok(cmd) = worker.cmd_rx.try_recv() {
                    if matches!(cmd, SyncCommand::ReactToMessage { .. }) {
                        reactions.push(cmd);
                    }
                }
                assert_eq!(reactions.len(), 1);
                assert!(
                    matches!(&reactions[0], SyncCommand::ReactToMessage { chat: target, msg_id, emoji, .. }
                    if target == &chat && msg_id == "m1" && emoji == "👍")
                );

                for button in ["msg-react-more-1", "msg-react-add-1"] {
                    cx.update_window(handle.into(), |_, window, cx| {
                        window.render_frame(cx);
                        assert_eq!(shell.read(cx).vm.selected_message_idx(), Some(1));
                        window.hover("msg-bubble-1", cx);
                        window.click(button, cx);
                    })
                    .unwrap();
                    cx.run_until_parked();
                    cx.update_window(handle.into(), |_, window, cx| {
                        window.render_frame(cx);
                        assert_eq!(
                            shell.read(cx).vm.emoji_picker().unwrap().mode,
                            EmojiPickerMode::React {
                                chat: chat.clone(),
                                msg_id: "m1".into(),
                            }
                        );
                        assert!(window.try_find("emoji-picker-overlay").is_some());
                        window.click("emoji-picker-close-btn", cx);
                    })
                    .unwrap();
                    cx.run_until_parked();
                }
            }
        }
    }

    #[gpui_kit::test]
    fn whatsapp_reply_renders_standard_quote_card_without_raw_id(cx: &mut TestAppContext) {
        let mut ctx = seeded_launch_ctx();
        let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        ctx.store
            .upsert_message(&Message {
                chat: chat.clone(),
                msg_id: "reply-1".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-15T12:05:00Z".into(),
                body: "> Quoted question\nyeah not hard".into(),
                reply_to_id: Some("3A9DD2049F13D55954E6".into()),
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();
        ctx.store
            .upsert_message(&Message {
                chat: chat.clone(),
                msg_id: "plain-1".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-15T12:06:00Z".into(),
                body: "> literal quote line".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&chat);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            let ix = row_ix(shell.read(cx).vm.timeline_items(), "reply-1");
            assert!(window.try_find(format!("msg-quote-{ix}")).is_some());
            let quote = window.find(format!("msg-quote-{ix}")).bounds();
            let bar = window.find(format!("msg-quote-bar-{ix}")).bounds();
            assert!(bar.left() >= quote.left());
            assert!(bar.left() < quote.right());
            assert!(bar.size.width <= px(3.0));
            assert!(bar.size.height > px(0.0));

            let quoted = window.find(format!("msg-quote-snippet-{ix}"));
            assert_eq!(quoted.label(), Some("Quoted question"));
            assert!(quoted.bounds().left() >= quote.left());
            assert!(quoted.bounds().right() <= quote.right());

            let plain_ix = row_ix(shell.read(cx).vm.timeline_items(), "plain-1");
            assert_eq!(
                window.find(format!("msg-body-{ix}")).label(),
                Some("yeah not hard"),
                "the reply body must render without its leading `> ` quote"
            );
            assert_eq!(
                window.find(format!("msg-body-{plain_ix}")).label(),
                Some("> literal quote line"),
                "a normal non-reply message keeps a leading `> ` line"
            );
            let texts = gpui_kit::base::test_support::texts(window);
            for text in &texts {
                assert!(
                    !text.text().contains("3A9DD2049F13D55954E6"),
                    "a raw message id leaked: {}",
                    text.text()
                );
            }
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn hover_reply_button_targets_the_message_and_the_preview_cancels_it(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        let click_reply = |cx: &mut TestAppContext| {
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                window.hover("msg-bubble-1", cx);
                window.click("msg-reply-btn-1", cx);
            })
            .unwrap();
            cx.run_until_parked();
        };

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let vm = &shell.read(cx).vm;
            assert_eq!(vm.selected_chat().unwrap().key.provider, Provider::Whatsapp);
            assert!(window.try_find("composer-reply-preview").is_none());
        })
        .unwrap();

        click_reply(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            let vm = &shell.read(cx).vm;
            assert_eq!(vm.reply_to_msg_id(), Some("m1"));
            assert_eq!(vm.focus(), FocusTarget::Composer);
            let (sender, snippet) = vm.reply_preview_target().unwrap();
            assert_eq!(
                (sender.as_str(), snippet.as_str()),
                ("Alice", "Hello from Alice")
            );
            window.render_frame(cx);
            assert!(window.try_find("composer-reply-preview").is_some());
            let preview = window.find("composer-reply-preview").bounds();
            let bar = window.find("composer-reply-quote-bar").bounds();
            assert!(bar.size.width <= px(3.0));
            assert!(bar.size.height > px(0.0));
            assert!(bar.left() > preview.left());
            window.click("composer-reply-cancel-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            assert_eq!(shell.read(cx).vm.reply_to_msg_id(), None);
            window.render_frame(cx);
            assert!(window.try_find("composer-reply-preview").is_none());
        })
        .unwrap();

        click_reply(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert_eq!(this.vm.reply_to_msg_id(), Some("m1"));
                this.vm.set_composer_text("Replying from the hover bar");
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.click("composer-send-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let vm = &shell.read(cx).vm;
            assert_eq!(vm.reply_to_msg_id(), None);
            let outbox = vm.store().list_outbox().unwrap();
            assert_eq!(outbox.len(), 1);
            assert_eq!(outbox[0].text_body, "Replying from the hover bar");
            assert_eq!(outbox[0].reply_to_id.as_deref(), Some("m1"));
            window.render_frame(cx);
            assert!(window.try_find("composer-reply-preview").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn hover_reply_button_opens_the_thread_in_a_folded_slack_channel(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("j", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let vm = &shell.read(cx).vm;
            assert_eq!(vm.selected_chat().unwrap().key.provider, Provider::Slack);
            assert!(vm.chat_replies_fold());
            assert!(vm.thread_panel().is_none());
            let root_ix = vm
                .timeline_items()
                .iter()
                .position(|item| {
                    matches!(item, TimelineItem::MessageRow { message, .. }
                    if message.msg_id == "1700.1")
                })
                .unwrap();
            window.render_frame(cx);
            window.hover(format!("msg-bubble-{root_ix}"), cx);
            window.click(format!("msg-reply-btn-{root_ix}"), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let vm = &shell.read(cx).vm;
            assert_eq!(vm.thread_panel().unwrap().root_msg_id, "1700.1");
            assert_eq!(vm.reply_to_msg_id(), None);
            assert_eq!(vm.focus(), FocusTarget::ThreadComposer);
            window.render_frame(cx);
            assert!(window.try_find("thread-panel").is_some());
            // The thread panel's own rows carry no Reply button.
            assert!(window.try_find("thread-reply-btn-0").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn whatsapp_grouped_and_ungrouped_bubbles_keep_tight_spacing(cx: &mut TestAppContext) {
        for width in [1200.0, 1600.0] {
            let mut ctx = seeded_launch_ctx();
            let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
            let long_body = "A long message that fills the bubble's available width. ".repeat(4);
            for (id, sender, from_me, ts, body) in [
                (
                    "m1",
                    "alice",
                    false,
                    "2025-01-15T12:00:00Z",
                    long_body.as_str(),
                ),
                (
                    "m2",
                    "alice",
                    false,
                    "2025-01-15T12:01:00Z",
                    "Grouped reply",
                ),
                ("m3", "me", true, "2025-01-15T12:02:00Z", long_body.as_str()),
            ] {
                ctx.store
                    .upsert_message(&Message {
                        chat: chat.clone(),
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
                    })
                    .unwrap();
            }
            let (handle, shell) = open_shell_with_ctx_at_width(cx, ctx, width);
            cx.update_window(handle.into(), |_, window, cx| {
                shell.update(cx, |this, cx| {
                    this.vm.set_chat_replies_fold(false);
                    this.sync_after_vm_change(window, cx);
                });
                window.render_frame(cx);
                assert!(matches!(
                    &shell.read(cx).vm.timeline_items()[2],
                    TimelineItem::MessageRow {
                        grouped_with_prev: true,
                        ..
                    }
                ));
                assert!(matches!(
                    &shell.read(cx).vm.timeline_items()[3],
                    TimelineItem::MessageRow {
                        grouped_with_prev: false,
                        ..
                    }
                ));
                let first = window.find("msg-bubble-1").bounds();
                let second = window.find("msg-bubble-2").bounds();
                let third = window.find("msg-bubble-3").bounds();
                let grouped_gap = f32::from(second.top()) - f32::from(first.bottom());
                let ungrouped_gap = f32::from(third.top()) - f32::from(second.bottom());
                assert!((0.0..=10.0).contains(&grouped_gap), "gap = {grouped_gap}px");
                assert!(
                    (0.0..=20.0).contains(&ungrouped_gap),
                    "gap = {ungrouped_gap}px"
                );
                let (pane_left, pane_right, _) = edges(window, "chat-main-column");
                for ix in [1, 3] {
                    let (left, right, _) = edges(window, format!("msg-react-bar-{ix}"));
                    assert!(left >= pane_left && right <= pane_right);
                    if pane_right - pane_left >= CHAT_COLUMN_MAX_WIDTH_PX {
                        let (bubble_left, bubble_right, _) =
                            edges(window, format!("msg-bubble-{ix}"));
                        if ix == 1 {
                            assert!((left - bubble_right - 8.0).abs() < 1.5);
                        } else {
                            assert!((bubble_left - right - 8.0).abs() < 1.5);
                        }
                    }
                }
                window.hover("msg-bubble-2", cx);
                window.render_frame(cx);
                assert_eq!(window.find("msg-bubble-1").bounds(), first);
                assert_eq!(window.find("msg-bubble-2").bounds(), second);
                assert_eq!(window.find("msg-bubble-3").bounds(), third);
            })
            .unwrap();
        }
    }

    /// PORU-94: the wheel scrolls the emoji grid from anywhere on the picker card, and the chat
    /// behind the picker stays where it was.
    #[gpui_kit::test]
    fn emoji_picker_modal_mouse_wheel_scrolls_grid_without_scrolling_timeline(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::{ScrollDelta, point};

        let mut ctx = seeded_launch_ctx();
        let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let template = ctx.store.get_message(&chat, "m1").unwrap().unwrap();
        for index in 1..60 {
            let mut message = template.clone();
            message.msg_id = format!("history-{index}");
            message.ts = format!("2025-01-15T12:00:{index:02}Z");
            message.body = format!("Message {index} behind the emoji picker");
            ctx.store.upsert_message(&message).unwrap();
        }
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.run_until_parked();
        let open_picker = |window: &mut Window, cx: &mut App| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.open_insert_emoji_picker());
                this.sync_after_vm_change(window, cx);
            });
        };

        // Park the chat mid-history, where a leaked wheel event could move it either way.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let timeline_state = shell.read(cx).timeline_state.clone();
            timeline_state.update(cx, |state, cx| {
                state.scroll_to_offset(
                    gpui_kit::ListOffset {
                        item_ix: 20,
                        offset_in_item: px(5.0),
                    },
                    cx,
                );
            });
            window.render_frame(cx);
            open_picker(window, cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let grid_y = |cx: &App| shell.read(cx).emoji_picker_scroll.offset().y;
            let chat_top = |cx: &App| shell.read(cx).timeline_state.read(cx).logical_scroll_top();
            let chat_before = chat_top(cx);
            assert!(shell.read(cx).timeline_state.read(cx).is_scrolled_up());
            let max_y = shell.read(cx).emoji_picker_scroll.max_offset().y;
            assert!(max_y > px(160.0), "grid overflows by {max_y:?}");
            assert_eq!(grid_y(cx), px(0.0));
            let cell_top = window.find("emoji-cell-0").bounds().top();

            let notch = ScrollDelta::Lines(point(0.0, -3.0));
            window.scroll("emoji-picker-scroll", notch, cx);
            window.render_frame(cx);
            let after_lines = grid_y(cx);
            assert!(after_lines < px(0.0));
            assert!(window.find("emoji-cell-0").bounds().top() < cell_top);
            assert_eq!(chat_top(cx), chat_before);

            // Over the grid the card must not scroll it a second time; over the footer the card
            // scrolls it instead. Both move by exactly the wheel distance.
            let mut previous = after_lines;
            for (id, distance) in [
                ("emoji-picker-scroll", 40.0),
                ("emoji-picker-footer", 120.0),
            ] {
                let delta = ScrollDelta::Pixels(point(px(0.0), px(-distance)));
                window.scroll(id, delta, cx);
                window.render_frame(cx);
                let moved = f32::from(previous - grid_y(cx));
                assert!((moved - distance).abs() < 1.5, "{id} moved {moved}px");
                assert_eq!(chat_top(cx), chat_before, "{id}");
                previous = grid_y(cx);
            }

            window.click("emoji-picker-close-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("emoji-picker-overlay").is_none());
            open_picker(window, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).emoji_picker_scroll.offset().y, px(0.0));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn composer_emoji_button_categories_selection_and_close_work(cx: &mut TestAppContext) {
        use postbox_media::emoji::{EmojiCategory, EmojiPickerMode};

        let (handle, shell) = open_shell_with_ctx(cx, seeded_launch_ctx());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // The emoji entry point lives inside the Beeper `+` menu (PORU-24).
            window.click("composer-plus-btn", cx);
            window.render_frame(cx);
            window.click("composer-emoji-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(matches!(
                shell.read(cx).vm.emoji_picker().unwrap().mode,
                EmojiPickerMode::InsertIntoComposer { .. }
            ));
            window.click("emoji-picker-close-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("emoji-picker-overlay").is_none());
            window.click("composer-plus-btn", cx);
            window.render_frame(cx);
            window.click("composer-emoji-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();
        // A search first, so the tabs must clear it.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_emoji_picker_query("pizza");
                this.sync_after_vm_change(window, cx);
                assert_eq!(this.emoji_search_input.read(cx).value().as_ref(), "pizza");
            });
            window.render_frame(cx);
            assert!(window.try_find("emoji-cell-0").is_some());
        })
        .unwrap();
        // Every tab shows its own emoji without typing a word into the search box. Recent comes
        // last, so the first cell below is 👍.
        for category in EmojiCategory::ALL.into_iter().rev() {
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                let tab = SharedString::from(format!("emoji-category-{}", category.id_slug()));
                window.click(tab, cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                let this = shell.read(cx);
                let picker = this.vm.emoji_picker().unwrap();
                assert_eq!(picker.active_category, category);
                assert_eq!(picker.query, "");
                assert_eq!(this.emoji_search_input.read(cx).value().as_ref(), "");
                assert!(picker.matches.len() >= 16);
                assert!(window.try_find("emoji-cell-0").is_some());
                assert!(window.try_find("emoji-picker-footer").is_some());
            })
            .unwrap();
        }
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("emoji-cell-0", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("emoji-picker-overlay").is_none());
            assert_eq!(shell.read(cx).vm.composer_text(), "👍");
            assert!(shell.read(cx).vm.messages()[0].reactions.is_empty());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn composer_gif_button_opens_with_or_without_key_and_search_and_close_work(
        cx: &mut TestAppContext,
    ) {
        use postbox_media::giphy::{GIPHY_MSG_NEEDS_KEY, GiphyStatus};

        let (bridge, worker) = create_sync_bridge();
        let mut ctx = seeded_launch_ctx();
        ctx.sync_bridge = Some(bridge);
        ctx.giphy_key_available = false;
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        for available in [false, true] {
            cx.update_window(handle.into(), |_, window, cx| {
                shell.update(cx, |this, cx| {
                    this.vm.set_giphy_key_available(available);
                    this.sync_after_vm_change(window, cx);
                });
                window.render_frame(cx);
                while worker.cmd_rx.try_recv().is_ok() {}
                // The GIF entry point lives inside the Beeper `+` menu (PORU-24).
                window.click("composer-plus-btn", cx);
                window.render_frame(cx);
                window.click("composer-gif-btn", cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("giphy-picker-overlay").is_some());
                let vm = &shell.read(cx).vm;
                assert_eq!(
                    vm.giphy_picker().status,
                    if available {
                        GiphyStatus::Loading
                    } else {
                        GiphyStatus::NeedsKey
                    }
                );
                if !available {
                    assert_eq!(vm.status_notice(), Some(GIPHY_MSG_NEEDS_KEY));
                    assert_eq!(vm.giphy_picker().empty_state_text(), GIPHY_MSG_NEEDS_KEY);
                }
                shell.update(cx, |this, cx| {
                    this.giphy_search_input
                        .update(cx, |input, cx| input.set_value("cats", window, cx));
                });
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                while worker.cmd_rx.try_recv().is_ok() {}
                window.click("giphy-search-btn", cx);
            })
            .unwrap();
            cx.run_until_parked();
            let mut searches = Vec::new();
            while let Ok(cmd) = worker.cmd_rx.try_recv() {
                if matches!(cmd, SyncCommand::SearchGiphy { .. }) {
                    searches.push(cmd);
                }
            }
            assert_eq!(searches.len(), usize::from(available));
            if available {
                assert!(
                    matches!(&searches[0], SyncCommand::SearchGiphy { query, .. } if query == "cats")
                );
            }
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                window.click("giphy-picker-close-btn", cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("giphy-picker-overlay").is_none());
                assert!(!shell.read(cx).vm.giphy_picker().is_open());
            })
            .unwrap();
        }
    }

    #[gpui_kit::test]
    fn emoji_picker_keyboard_navigation_and_stale_query_clear_from_ctrl_r_and_palette(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell) = open_shell_with_ctx(cx, seeded_launch_ctx());

        // 1. Open via Ctrl+R, set query to "fire", close with Escape
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-r", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.emoji_search_input
                    .update(cx, |inp, cx| inp.set_value("fire", window, cx));
            });
            window.render_frame(cx);
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();

        // 2. Reopen via Ctrl+R -> stale query MUST be cleared!
        cx.update_window(handle.into(), |_, window, cx| {
            window.press("ctrl-r", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                shell.read(cx).emoji_search_input.read(cx).value().as_ref(),
                ""
            );
            // Arrow navigation while emoji_search_input is focused MUST override Input bindings!
            window.press("down", cx);
            window.press("right", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            let sel = shell.read(cx).vm.emoji_picker().unwrap().selected;
            assert_eq!(sel, 9, "down (+8) + right (+1) must select index 9");
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(shell.read(cx).vm.emoji_picker().is_none());
            assert!(
                !shell.read(cx).vm.messages()[0].reactions.is_empty(),
                "Enter must activate selected emoji reaction"
            );
        })
        .unwrap();

        // 3. Open via Ctrl+K palette ("Insert emoji") after dirtying input -> MUST also clear!
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.emoji_search_input
                    .update(cx, |inp, cx| inp.set_value("stale", window, cx));
                assert!(this.vm.open_insert_emoji_picker());
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                shell.read(cx).emoji_search_input.read(cx).value().as_ref(),
                ""
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn giphy_picker_keyboard_navigation_window_scroll_and_escape(cx: &mut TestAppContext) {
        let mut ctx = seeded_launch_ctx();
        ctx.giphy_key_available = true;
        let (handle, shell) = open_shell_with_ctx(cx, ctx);

        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.giphy_search_input
                    .update(cx, |inp, cx| inp.set_value("stale", window, cx));
                assert!(this.vm.open_giphy_picker());
                let gen_id = this.vm.giphy_picker().generation;
                let target = this.vm.giphy_picker().target.clone().unwrap();
                let items: Vec<postbox_media::giphy::GiphyItem> = (0..20)
                    .map(|i| postbox_media::giphy::GiphyItem {
                        id: format!("Gif{i}"),
                        title: format!("Title {i}"),
                        preview: postbox_media::giphy::GiphyRendition {
                            url: format!("https://media1.giphy.com/media/Gif{i}/200w.gif"),
                            width: 200,
                            height: 150,
                            size: 1000,
                        },
                        original: postbox_media::giphy::GiphyRendition {
                            url: format!("https://media1.giphy.com/media/Gif{i}/giphy.gif"),
                            width: 400,
                            height: 300,
                            size: 2000,
                        },
                    })
                    .collect();
                this.vm.apply_sync_event(SyncEvent::GiphyResults {
                    generation: gen_id,
                    target,
                    page: Some(postbox_media::giphy::GiphyPage {
                        items,
                        total_count: 20,
                        offset: 0,
                    }),
                    error: None,
                });
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                shell.read(cx).giphy_search_input.read(cx).value().as_ref(),
                ""
            );
            // Navigate while giphy_search_input has focus: right (1), down x3 (5, 9, 13 -> row 3!)
            window.press("right", cx);
            window.press("down", cx);
            window.press("down", cx);
            window.press("down", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).vm.giphy_picker().selected, 13);
            assert!(
                window.try_find("giphy-tile-13").is_some(),
                "visible_slice window must scroll to render giphy-tile-13"
            );
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("giphy-picker-overlay").is_none());
            assert!(!shell.read(cx).vm.giphy_picker().is_open());
        })
        .unwrap();
    }

    /// Opens the GIF picker on `count` results and returns its search generation.
    fn open_ready_giphy_picker(shell: &mut PostboxShell, count: usize) -> u64 {
        use postbox_media::giphy::{GiphyItem, GiphyPage, GiphyRendition};

        assert!(shell.vm.open_giphy_picker());
        let generation = shell.vm.giphy_picker().generation;
        let target = shell.vm.giphy_picker().target.clone().unwrap();
        let rendition = |name: &str, i: usize| GiphyRendition {
            url: format!("https://media1.giphy.com/media/Gif{i}/{name}.gif"),
            width: 200,
            height: 150,
            size: 1000,
        };
        let items = (0..count)
            .map(|i| GiphyItem {
                id: format!("Gif{i}"),
                title: format!("Title {i}"),
                preview: rendition("200w", i),
                original: rendition("giphy", i),
            })
            .collect();
        shell.vm.apply_sync_event(SyncEvent::GiphyResults {
            generation,
            target,
            page: Some(GiphyPage {
                items,
                total_count: count as u64,
                offset: 0,
            }),
            error: None,
        });
        generation
    }

    fn animated_gif_bytes(width: u32, height: u32, frames: u8) -> Vec<u8> {
        let mut gif = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut gif);
            for shade in 0..frames {
                let color = image::Rgba([shade * 10, 0, 0, 255]);
                let pixels = image::RgbaImage::from_pixel(width, height, color);
                enc.encode_frame(image::Frame::new(pixels)).unwrap();
            }
        }
        gif
    }

    /// PORU-104: chat images behind the picker used to push most GIF tiles out of the texture
    /// budget, which left them blank.
    #[gpui_kit::test]
    fn giphy_picker_keeps_every_visible_tile_resident_and_frees_them_on_close(
        cx: &mut TestAppContext,
    ) {
        let data_dir = unique_desktop_test_dir("giphy_tiles");
        std::fs::create_dir_all(&data_dir).unwrap();
        // Three of these fill 15 MB of the 16 MiB texture budget.
        let chat_gif = data_dir.join("chat.gif");
        std::fs::write(&chat_gif, animated_gif_bytes(420, 250, 12)).unwrap();
        let tile_gif = animated_gif_bytes(248, 192, 24);
        let tile_path = |i: usize| data_dir.join(format!("Gif{i}.gif"));
        for i in 0..25 {
            std::fs::write(tile_path(i), &tile_gif).unwrap();
        }

        let mut ctx = seeded_launch_ctx();
        let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let template = ctx.store.get_message(&chat, "m1").unwrap().unwrap();
        for i in 0..3 {
            let mut message = template.clone();
            message.msg_id = format!("gif-{i}");
            message.ts = format!("2025-01-15T12:01:0{i}Z");
            message.media_kind = Some(postbox_core::MediaKind::Image);
            message.mime_type = Some("image/gif".into());
            ctx.store.upsert_message(&message).unwrap();
        }
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        let resident = |cx: &mut TestAppContext, prefix: &str| {
            cx.update(|cx| {
                let keys = shell.read(cx).gpu_textures.resident_keys();
                keys.iter().filter(|key| key.starts_with(prefix)).count()
            })
        };

        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                for i in 0..3 {
                    this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                        chat: chat.clone(),
                        msg_id: format!("gif-{i}"),
                        path: chat_gif.clone(),
                        mime_type: "image/gif".into(),
                        sha256: format!("chat-gif-{i}"),
                    });
                }
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(resident(cx, "inline:"), 3);

        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                let generation = open_ready_giphy_picker(this, 25);
                for index in 0..25 {
                    this.vm.apply_sync_event(SyncEvent::GiphyPreviewReady {
                        generation,
                        index,
                        path: tile_path(index),
                    });
                }
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let shell = shell.read(cx);
            for index in 0..12 {
                let key = crate::desktop_m3::giphy_tex_key(index, &tile_path(index));
                let tile = shell.gpu_textures.peek(&key);
                assert!(tile.is_some_and(|t| t.is_animated), "tile {index} is blank");
            }
            assert!(shell.gpu_vram_bytes() <= postbox_media::VRAM_TEXTURE_BUDGET_BYTES);
        })
        .unwrap();
        assert_eq!(resident(cx, "giphy:"), 12, "hidden tiles must not decode");

        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.close_giphy_picker();
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        assert_eq!(resident(cx, "giphy:"), 0);
        cx.run_until_parked();
        assert_eq!(resident(cx, "giphy:"), 0);
        assert_eq!(resident(cx, "inline:"), 3, "chat images come back");
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    /// PORU-104: the wheel scrolls the GIF grid and never the chat behind it, and a clicked tile
    /// reports its download, and a failure, inside the picker.
    #[gpui_kit::test]
    fn giphy_picker_wheel_scrolls_tiles_and_click_shows_download_state(cx: &mut TestAppContext) {
        use gpui_kit::{ScrollDelta, point};

        let mut ctx = seeded_launch_ctx();
        let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let template = ctx.store.get_message(&chat, "m1").unwrap().unwrap();
        for index in 1..60 {
            let mut message = template.clone();
            message.msg_id = format!("history-{index}");
            message.ts = format!("2025-01-15T12:00:{index:02}Z");
            message.body = format!("Message {index} behind the GIF picker");
            ctx.store.upsert_message(&message).unwrap();
        }
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.run_until_parked();

        // Park the chat mid-history, where a leaked wheel event could move it either way.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let timeline_state = shell.read(cx).timeline_state.clone();
            timeline_state.update(cx, |state, cx| {
                state.scroll_to_offset(
                    gpui_kit::ListOffset {
                        item_ix: 20,
                        offset_in_item: px(5.0),
                    },
                    cx,
                );
            });
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                open_ready_giphy_picker(this, 25);
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let chat_top = |cx: &App| shell.read(cx).timeline_state.read(cx).logical_scroll_top();
            let chat_before = chat_top(cx);
            assert!(window.try_find("giphy-tile-11").is_some());
            assert!(window.try_find("giphy-tile-12").is_none());

            // Short trackpad travel adds up instead of jumping a row per event.
            let nudge = ScrollDelta::Pixels(point(px(0.0), px(-15.0)));
            window.scroll("giphy-picker-card", nudge, cx);
            window.render_frame(cx);
            assert!(window.try_find("giphy-tile-12").is_none());

            let notch = ScrollDelta::Lines(point(0.0, -3.0));
            window.scroll("giphy-picker-card", notch, cx);
            window.render_frame(cx);
            for index in 4..16 {
                let id = format!("giphy-tile-{index}");
                assert!(window.try_find(id).is_some(), "tile {index}");
            }
            assert!(window.try_find("giphy-tile-3").is_none());
            assert_eq!(chat_top(cx), chat_before);
            let footer = window.find("giphy-picker-footer");
            let label = footer.label().unwrap();
            assert!(label.starts_with("Showing 5-16 of 25"), "{label}");

            let notch_up = ScrollDelta::Lines(point(0.0, 3.0));
            window.scroll("giphy-picker-card", notch_up, cx);
            window.render_frame(cx);
            assert!(window.try_find("giphy-tile-0").is_some());
            window.scroll("giphy-picker-card", notch, cx);
            window.render_frame(cx);
            assert_eq!(chat_top(cx), chat_before);
            window.click("giphy-tile-12", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("giphy-picker-footer").label(),
                Some("Downloading GIF...")
            );
            assert!(window.try_find("giphy-tile-loading-12").is_some());
            shell.update(cx, |this, cx| {
                let picker = this.vm.giphy_picker();
                assert_eq!(picker.downloading_index, Some(12));
                let failed = SyncEvent::GiphyError {
                    generation: picker.generation,
                    index: 12,
                    download_generation: picker.active_download_generation.unwrap(),
                    message: "GIF download failed".into(),
                };
                this.vm.apply_sync_event(failed);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("giphy-picker-footer").label(),
                Some("GIF download failed")
            );
            assert!(window.try_find("giphy-tile-loading-12").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn giphy_picker_enter_downloads_the_selected_gif_exactly_once(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell_with_ctx(cx, seeded_launch_ctx());
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                open_ready_giphy_picker(this, 25);
                this.sync_after_vm_change(window, cx);
                this.vm.take_emitted_sync_commands();
            });
            window.render_frame(cx);
            window.press("right", cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        shell.update(cx, |this, _| {
            // One Enter starts exactly one download.
            assert_eq!(this.vm.giphy_picker().download_generation, 1);
            let commands = this.vm.take_emitted_sync_commands();
            let downloads: Vec<usize> = commands
                .iter()
                .filter_map(|cmd| match cmd {
                    SyncCommand::DownloadGiphyGif { index, .. } => Some(*index),
                    _ => None,
                })
                .collect();
            assert_eq!(downloads, [1]);
        });
    }

    #[gpui_kit::test]
    fn composer_mention_and_shortcode_popup_arrow_tab_escape_override_input(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell) = open_shell_with_ctx(cx, seeded_launch_ctx());

        // 1. Mention popup: Tab accepts mention instead of inserting a literal tab character
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_focus(FocusTarget::Composer);
                this.vm.set_composer_text("hi @ali");
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("mention-popup").is_some());
            window.press("down", cx);
            window.press("tab", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("mention-popup").is_none());
            let txt = shell.read(cx).vm.composer_text().to_owned();
            assert!(!txt.contains('\t'), "Tab must accept popup, not insert \\t");
            assert!(
                txt.contains("@alice"),
                "expected accepted mention, got {txt:?}"
            );
        })
        .unwrap();

        // 2. Shortcode popup: Escape closes popup cleanly without blurring composer
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_composer_text("wow :thu");
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("shortcode-popup").is_some());
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("shortcode-popup").is_none());
            assert_eq!(shell.read(cx).vm.focus(), FocusTarget::Composer);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn slack_thread_composer_mention_popup_tab_enter_click_and_escape(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell_with_ctx(cx, seeded_launch_ctx());
        let type_in_thread = |text: &'static str, cx: &mut TestAppContext| {
            cx.update_window(handle.into(), |_, window, cx| {
                shell.update(cx, |this, cx| {
                    this.vm.set_thread_composer_text(text);
                    this.sync_after_vm_change(window, cx);
                });
                window.render_frame(cx);
                assert!(window.try_find("thread-mention-popup").is_some());
                assert!(window.try_find("mention-popup").is_none());
            })
            .unwrap();
        };
        let thread_text = |cx: &mut TestAppContext| {
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("thread-mention-popup").is_none());
                let vm = &shell.read(cx).vm;
                assert!(vm.thread_panel().is_some());
                assert_eq!(vm.composer_text(), "");
                vm.thread_panel().unwrap().composer_text.clone()
            })
            .unwrap()
        };

        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                let bob = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
                assert!(this.vm.select_chat_key(&bob));
                assert!(this.vm.open_thread("1700.1"));
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();

        // Tab accepts the highlighted person as a Slack `<@id>` mention.
        type_in_thread("hi @car", cx);
        cx.update_window(handle.into(), |_, window, cx| window.press("tab", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(thread_text(cx), "hi <@U2>");
        cx.update_window(handle.into(), |_, _, cx| {
            assert_eq!(shell.read(cx).vm.focus(), FocusTarget::ThreadComposer);
        })
        .unwrap();

        // Enter accepts too and sends nothing.
        type_in_thread("@car", cx);
        cx.update_window(handle.into(), |_, window, cx| window.press("enter", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(thread_text(cx), "<@U2>");
        cx.update_window(handle.into(), |_, _, cx| {
            assert!(shell.read(cx).vm.store().list_outbox().unwrap().is_empty());
        })
        .unwrap();

        // Clicking a row inserts that person.
        type_in_thread("@car", cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("thread-mention-row-0", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(thread_text(cx), "<@U2>");

        // Escape closes the popup and leaves the thread panel open.
        type_in_thread("@car", cx);
        cx.update_window(handle.into(), |_, window, cx| window.press("escape", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(thread_text(cx), "@car");
    }

    #[gpui_kit::test]
    fn wa_received_bubble_double_click_toggles_thumbs_up_and_chip_click_stops_propagation(
        cx: &mut TestAppContext,
    ) {
        let (bridge, worker) = create_sync_bridge();
        let mut ctx = seeded_launch_ctx();
        ctx.sync_bridge = Some(bridge);
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        // Drain startup commands
        while worker.cmd_rx.try_recv().is_ok() {}

        // Timeline row 0 is DateSeparator, row 1 is Alice's received WhatsApp message (`msg-bubble-1`)
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("msg-bubble-1").is_some());
            window.double_click("msg-bubble-1", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let msg = &shell.read(cx).vm.messages()[0];
            assert_eq!(msg.reactions.len(), 1);
            assert_eq!(msg.reactions[0].emoji, "👍");
            assert!(window.try_find("msg-react-1-0").is_some());
        })
        .unwrap();

        let mut saw_add = false;
        while let Ok(cmd) = worker.cmd_rx.try_recv() {
            if matches!(cmd, SyncCommand::ReactToMessage { ref emoji, .. } if emoji == "👍") {
                saw_add = true;
            }
        }
        assert!(saw_add, "double-click must emit ReactToMessage 👍");

        // Double-click again -> removes 👍
        cx.update_window(handle.into(), |_, window, cx| {
            window.double_click("msg-bubble-1", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let mut saw_remove = false;
        while let Ok(cmd) = worker.cmd_rx.try_recv() {
            if matches!(cmd, SyncCommand::ReactToMessage { ref emoji, .. } if emoji.is_empty()) {
                saw_remove = true;
            }
        }
        assert!(saw_remove, "second double-click must emit removal");

        // Re-add a non-thumbs-up reaction (🔥) and double-click the chip: stop_propagation must
        // keep bubble 👍 toggle from firing!
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                let chat = this.vm.selected_chat().unwrap().key.clone();
                this.vm.react_to_message_with_chip(&chat, "m1", "🔥", false);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        while worker.cmd_rx.try_recv().is_ok() {}

        cx.update_window(handle.into(), |_, window, cx| {
            assert!(window.try_find("msg-react-1-0").is_some());
            window.double_click("msg-react-1-0", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let mut saw_thumbs_up_leak = false;
        while let Ok(cmd) = worker.cmd_rx.try_recv() {
            if matches!(cmd, SyncCommand::ReactToMessage { ref emoji, .. } if emoji == "👍") {
                saw_thumbs_up_leak = true;
            }
        }
        assert!(
            !saw_thumbs_up_leak,
            "clicking/double-clicking a reaction chip must stop propagation to bubble 👍 toggle"
        );
    }

    #[gpui_kit::test]
    fn reaction_retry_timer_fires_at_3s_10s_30s_and_parks_at_zero_when_idle(
        cx: &mut TestAppContext,
    ) {
        let (bridge, worker) = create_sync_bridge();
        let mut ctx = seeded_launch_ctx();
        ctx.sync_bridge = Some(bridge);
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        while worker.cmd_rx.try_recv().is_ok() {}

        // Trigger reaction and record initial client_id
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(
                    this.vm
                        .react_to_message_with_chip(&alice_key, "m1", "👍", false)
                );
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        let initial_client_id = match worker.cmd_rx.try_recv().unwrap() {
            SyncCommand::ReactToMessage { client_id, .. } => client_id,
            other => panic!("expected ReactToMessage, got {other:?}"),
        };

        // Deliver transient 503 failure -> arms one-shot 3s GPUI retry timer
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.apply_sync_event(SyncEvent::ReactionSettled {
                    chat: alice_key.clone(),
                    msg_id: "m1".into(),
                    emoji: "👍".into(),
                    remove: false,
                    ok: false,
                    http_status: Some(503),
                });
                this.sync_after_vm_change(window, cx);
                assert!(
                    this.reaction_retry_task.is_some(),
                    "transient reaction failure must arm on-demand retry timer"
                );
            });
        })
        .unwrap();

        // Advance GPUI fake clock by 3s -> timer fires and retries with exact same client_id!
        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(3));
        cx.run_until_parked();

        let retry_client_id = match worker.cmd_rx.try_recv().unwrap() {
            SyncCommand::ReactToMessage { client_id, .. } => client_id,
            other => panic!("expected retry ReactToMessage, got {other:?}"),
        };
        assert_eq!(retry_client_id, initial_client_id);

        // Confirm reaction -> timer parks at None (0% idle CPU!)
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.apply_sync_event(SyncEvent::ReactionSettled {
                    chat: alice_key.clone(),
                    msg_id: "m1".into(),
                    emoji: "👍".into(),
                    remove: false,
                    ok: true,
                    http_status: Some(200),
                });
                this.sync_after_vm_change(window, cx);
                assert!(
                    this.reaction_retry_task.is_none(),
                    "idle reaction queue must park timer at None (0% idle CPU)"
                );
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn drag_and_drop_external_paths_stages_file_in_composer(cx: &mut TestAppContext) {
        let data_dir = unique_desktop_test_dir("dnd");
        std::fs::create_dir_all(&data_dir).unwrap();
        let png_path = data_dir.join("dropped.png");
        let png_bytes =
            postbox_media::paste::encode_png(48, 48, &vec![120u8; 48 * 48 * 4]).unwrap();
        std::fs::write(&png_path, &png_bytes).unwrap();

        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let pos = Point::new(px(400.0), px(400.0));
            let _ = window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Entered {
                    position: pos,
                    paths: ExternalPaths(smallvec::smallvec![png_path.clone()]),
                }),
                cx,
            );
            let _ = window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Submit {
                    position: pos,
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).vm.staged_attachments().len(), 1);
            assert!(
                window.try_find("staged-attachments-strip").is_some(),
                "drag-and-drop must render staged-attachments-strip"
            );
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn composer_file_drops_render_readable_pills_remove_and_send(cx: &mut TestAppContext) {
        let data_dir = unique_desktop_test_dir("composer_file_drop");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pdf = data_dir.join("Quarterly_Report.pdf");
        let video = data_dir.join("demo.mp4");
        std::fs::write(&pdf, b"%PDF-1.7").unwrap();
        std::fs::write(&video, b"video-bytes").unwrap();
        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let pos = window.find("composer-container").bounds().center();
            let _ = window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Entered {
                    position: pos,
                    paths: ExternalPaths(smallvec::smallvec![pdf.clone(), video.clone()]),
                }),
                cx,
            );
            window.render_frame(cx);
            let _ = window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Submit {
                    position: pos,
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).vm.staged_attachments().len(), 2);
            for id in ["staged-chip-0", "staged-chip-1"] {
                let bounds = window.find(id).bounds();
                assert!(
                    bounds.size.width > px(100.0),
                    "{id} must show a readable filename"
                );
                assert!(bounds.size.width <= px(260.0));
                assert_eq!(bounds.size.height, px(36.0));
            }
            assert_eq!(
                shell
                    .read(cx)
                    .vm
                    .staged_attachments()
                    .items()
                    .iter()
                    .map(|item| item.filename.as_str())
                    .collect::<Vec<_>>(),
                ["Quarterly_Report.pdf", "demo.mp4"]
            );
            window.click("staged-remove-0", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).vm.staged_attachments().len(), 1);
            assert_eq!(
                shell.read(cx).vm.staged_attachments().items()[0].filename,
                "demo.mp4"
            );
            assert!(window.try_find("staged-chip-1").is_none());
            let pos = window.find("composer-container").bounds().center();
            let _ = window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Entered {
                    position: pos,
                    paths: ExternalPaths(smallvec::smallvec![pdf.clone()]),
                }),
                cx,
            );
            window.render_frame(cx);
            let _ = window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Submit {
                    position: pos,
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).vm.staged_attachments().len(), 2);
            window.click("composer-send-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let vm = &shell.read(cx).vm;
            assert!(vm.staged_attachments().is_empty());
            assert!(window.try_find("staged-attachments-strip").is_none());
            assert_eq!(vm.store().list_outbox().unwrap().len(), 2);
            for (name, kind, mime) in [
                (
                    "Quarterly_Report.pdf",
                    postbox_core::MediaKind::Document,
                    "application/pdf",
                ),
                ("demo.mp4", postbox_core::MediaKind::Video, "video/mp4"),
            ] {
                let msg = vm
                    .messages()
                    .iter()
                    .find(|msg| msg.filename.as_deref() == Some(name))
                    .unwrap();
                assert_eq!(msg.media_kind, Some(kind));
                assert_eq!(msg.mime_type.as_deref(), Some(mime));
            }
        })
        .unwrap();
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn file_drops_on_sidebar_timeline_and_open_plus_menu_attach_once(cx: &mut TestAppContext) {
        let data_dir = unique_desktop_test_dir("window_file_drop");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pdf = data_dir.join("report.pdf");
        std::fs::write(&pdf, b"%PDF-1.7").unwrap();
        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        for (index, target) in ["chat-row-0", "msg-bubble-1", "composer-plus-menu"]
            .iter()
            .enumerate()
        {
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                if *target == "composer-plus-menu" {
                    window.click("composer-plus-btn", cx);
                    window.render_frame(cx);
                }
                let pos = window.find(*target).bounds().center();
                let _ = window.dispatch_event(
                    gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Entered {
                        position: pos,
                        paths: ExternalPaths(smallvec::smallvec![pdf.clone()]),
                    }),
                    cx,
                );
                window.render_frame(cx);
                let _ = window.dispatch_event(
                    gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Submit {
                        position: pos,
                    }),
                    cx,
                );
            })
            .unwrap();
            cx.run_until_parked();
            cx.update(|cx| {
                assert_eq!(shell.read(cx).vm.staged_attachments().len(), index + 1);
            });
        }
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn invalid_composer_drop_shows_dismissible_error(cx: &mut TestAppContext) {
        let data_dir = unique_desktop_test_dir("invalid_file_drop");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let pos = window.find("composer-container").bounds().center();
            let _ = window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Entered {
                    position: pos,
                    paths: ExternalPaths(smallvec::smallvec![data_dir.clone()]),
                }),
                cx,
            );
            window.render_frame(cx);
            let _ = window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(gpui_kit::FileDropEvent::Submit {
                    position: pos,
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(shell.read(cx).vm.staged_attachments().is_empty());
            assert!(window.try_find("status-card-attach-error").is_some());
            assert!(
                shell
                    .read(cx)
                    .vm
                    .status_card()
                    .unwrap()
                    .note
                    .contains("Folders cannot be attached")
            );
            window.click("status-card-close", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("status-card-attach-error").is_none());
        })
        .unwrap();
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn m4_voice_pill_top_bar_ctrl_p_and_ctrl_t_toggle(cx: &mut TestAppContext) {
        let data_dir = unique_desktop_test_dir("m4_voice_pill");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pcm: Vec<i16> = (0..24_000)
            .map(|i| {
                ((2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin() * 12_000.0)
                    as i16
            })
            .collect();
        let ogg_bytes = postbox_audio::encode_voice_note(&pcm).unwrap().ogg_bytes;
        let voice_path = data_dir.join("note1.ogg");
        std::fs::write(&voice_path, &ogg_bytes).unwrap();

        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        ctx.store
            .upsert_message(&Message {
                chat: alice_key.clone(),
                msg_id: "voice_m1".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2026-11-27T11:00:00Z".into(),
                body: String::new(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: Some(postbox_core::MediaKind::Voice),
                mime_type: Some("audio/ogg".into()),
                filename: Some("note1.ogg".into()),
                file_size: Some(ogg_bytes.len() as u64),
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // 0% idle: top playback bar is NOT rendered before playback starts.
            assert!(window.try_find("voice-playback-bar").is_none());
            assert!(window.try_find("voice-recording-strip").is_none());

            shell.update(cx, |this, cx| {
                this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                    chat: alice_key.clone(),
                    msg_id: "voice_m1".into(),
                    path: voice_path.clone(),
                    mime_type: "audio/ogg".into(),
                    sha256: "sha-voice-m1".into(),
                });
                this.vm.apply_sync_event(SyncEvent::TranscriptReady {
                    chat: alice_key.clone(),
                    msg_id: "voice_m1".into(),
                    sha256: "sha-voice-m1".into(),
                    raw_text: "Hello from Alice voice note.".into(),
                    formatted_text: None,
                    language: "en".into(),
                });
                let idx = this
                    .vm
                    .messages
                    .iter()
                    .position(|m| m.msg_id == "voice_m1")
                    .unwrap();
                this.vm.select_message_index(idx);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("voice-playback-bar").is_none());

            // Ctrl+P starts voice playback -> persistent top bar appears!
            window.press("ctrl-p", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("voice-playback-bar").is_some(),
                "voice-playback-bar must render while active"
            );
            assert!(shell.read(cx).vm.is_voice_playing());
            assert!(shell.read(cx).vm.is_voice_played(&alice_key, "voice_m1"));

            // Ctrl+T toggles transcript expansion on selected voice message.
            assert!(
                !shell
                    .read(cx)
                    .vm
                    .is_transcript_expanded(&alice_key, "voice_m1")
            );
            window.press("ctrl-t", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                shell
                    .read(cx)
                    .vm
                    .is_transcript_expanded(&alice_key, "voice_m1")
            );

            // Stop playback -> persistent top bar disappears cleanly (0% idle).
            shell.update(cx, |this, cx| {
                this.vm.stop_voice_playback();
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("voice-playback-bar").is_none());
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn m4_voice_bubble_is_one_row_and_hides_sent_audio(cx: &mut TestAppContext) {
        let data_dir = unique_desktop_test_dir("m4_voice_one_row");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pcm: Vec<i16> = (0..24_000)
            .map(|i| {
                ((2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin() * 12_000.0)
                    as i16
            })
            .collect();
        let ogg_bytes = postbox_audio::encode_voice_note(&pcm).unwrap().ogg_bytes;
        let voice_path = data_dir.join("placeholder.ogg");
        std::fs::write(&voice_path, &ogg_bytes).unwrap();

        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let notes = [
            ("v_placeholder", true, "Sent audio"),
            ("v_caption", false, "Listen to this"),
        ];
        for (n, (id, from_me, body)) in notes.into_iter().enumerate() {
            ctx.store
                .upsert_message(&Message {
                    chat: alice_key.clone(),
                    msg_id: id.into(),
                    sender_id: "alice".into(),
                    sender_name: "Alice".into(),
                    from_me,
                    ts: format!("2026-12-04T10:0{n}:00Z"),
                    body: body.into(),
                    reply_to_id: None,
                    reply_broadcast: false,
                    media_kind: Some(postbox_core::MediaKind::Voice),
                    mime_type: Some("audio/ogg".into()),
                    filename: None,
                    file_size: Some(ogg_bytes.len() as u64),
                    reactions: vec![],
                    read_status: ReadStatus::None,
                    deleted: false,
                })
                .unwrap();
        }

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.run_until_parked();
        let (p_ix, c_ix) = cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            let row = |id: &str| {
                vm.timeline_items()
                    .iter()
                    .position(|item| {
                        matches!(item, TimelineItem::MessageRow { message, .. }
                        if message.msg_id == id)
                    })
                    .unwrap()
            };
            (row("v_placeholder"), row("v_caption"))
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // "Sent audio" only repeats the pill, so it is dropped; a real caption stays.
            assert!(window.try_find(format!("msg-voice-{p_ix}")).is_some());
            assert!(window.try_find(format!("msg-body-{p_ix}")).is_none());
            assert!(window.try_find(format!("msg-voice-{c_ix}")).is_some());
            assert!(window.try_find(format!("msg-body-{c_ix}")).is_some());
            // Not downloaded yet: the round button carries the download icon.
            assert_eq!(
                window.find(format!("msg-voice-play-{p_ix}")).label(),
                Some("Download voice note")
            );
            // Play, waveform, clock and speed share one row, with no footer line under it.
            let mid_y = |id: String| window.find(id).bounds().center().y;
            let play_y = mid_y(format!("msg-voice-play-{p_ix}"));
            for part in ["wave", "clock", "speed"] {
                let y = mid_y(format!("msg-voice-{part}-{p_ix}"));
                assert!((y - play_y).abs() <= px(1.0), "{part} off row");
            }
            let pill = window.find(format!("msg-voice-{p_ix}")).bounds();
            assert!(pill.size.height < px(31.0), "pill is {pill:?}");
            let played = format!("msg-voice-played-{p_ix}");
            assert!(window.try_find(played).is_none());

            shell.update(cx, |this, cx| {
                this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                    chat: alice_key.clone(),
                    msg_id: "v_placeholder".into(),
                    path: voice_path.clone(),
                    mime_type: "audio/ogg".into(),
                    sha256: "sha-placeholder".into(),
                });
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find(format!("msg-voice-play-{p_ix}")).label(),
                Some("Play voice note")
            );
            assert!(window.try_find(format!("msg-body-{p_ix}")).is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn m4_listened_badge_marks_only_heard_own_voice_notes_in_a_group(cx: &mut TestAppContext) {
        let mut ctx = seeded_launch_ctx();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let notes = [
            ("v_incoming", false, ReadStatus::None),
            ("v_heard", true, ReadStatus::Played),
            ("v_unheard", true, ReadStatus::Read),
        ];
        for (n, (id, from_me, read_status)) in notes.into_iter().enumerate() {
            let sender = if from_me { "me" } else { "alice" };
            ctx.store
                .upsert_message(&Message {
                    chat: alice_key.clone(),
                    msg_id: id.into(),
                    sender_id: sender.into(),
                    sender_name: sender.into(),
                    from_me,
                    ts: format!("2026-12-04T10:0{n}:00Z"),
                    body: String::new(),
                    reply_to_id: None,
                    reply_broadcast: false,
                    media_kind: Some(postbox_core::MediaKind::Voice),
                    mime_type: Some("audio/ogg".into()),
                    filename: None,
                    file_size: Some(1024),
                    reactions: vec![],
                    read_status,
                    deleted: false,
                })
                .unwrap();
            // Played on this PC too: that must never pass for the recipient listening.
            ctx.store.mark_voice_played(&alice_key, id, 1).unwrap();
        }

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.run_until_parked();
        let rows = cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            notes.map(|(id, _, _)| {
                vm.timeline_items()
                    .iter()
                    .enumerate()
                    .find_map(|(ix, item)| match item {
                        TimelineItem::MessageRow {
                            message,
                            grouped_with_prev,
                            grouped_with_next,
                            ..
                        } if message.msg_id == id => {
                            Some((ix, *grouped_with_prev, *grouped_with_next))
                        }
                        _ => None,
                    })
                    .unwrap()
            })
        });
        let [
            (incoming_ix, ..),
            (heard_ix, _, heard_next),
            (unheard_ix, unheard_prev, _),
        ] = rows;
        assert!(heard_next && unheard_prev, "own notes are grouped");

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            for (ix, listened, played) in [
                (incoming_ix, false, true),
                (heard_ix, true, false),
                (unheard_ix, false, false),
            ] {
                assert!(window.try_find(format!("msg-voice-{ix}")).is_some());
                let badge = window.try_find(format!("msg-voice-listened-{ix}"));
                assert_eq!(badge.is_some(), listened, "listened badge on row {ix}");
                let local = window.try_find(format!("msg-voice-played-{ix}"));
                assert_eq!(local.is_some(), played, "played check on row {ix}");
            }

            let bounds = |part: &str| {
                let id = format!("msg-voice-{part}-{heard_ix}");
                window.find(id).bounds()
            };
            let (clock, badge, speed) = (bounds("clock"), bounds("listened"), bounds("speed"));
            assert!(clock.right() <= badge.left(), "badge covers the clock");
            assert!(badge.right() <= speed.left(), "badge covers the speed chip");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn m4_transcripts_expand_up_to_four_minutes_and_collapse_beyond(cx: &mut TestAppContext) {
        let data_dir = unique_desktop_test_dir("m4_transcript_collapse");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pcm: Vec<i16> = (0..24_000)
            .map(|i| {
                ((2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin() * 12_000.0)
                    as i16
            })
            .collect();
        let ogg_bytes = postbox_audio::encode_voice_note(&pcm).unwrap().ogg_bytes;
        let short_path = data_dir.join("short.ogg");
        std::fs::write(&short_path, &ogg_bytes).unwrap();

        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        for (id, ts) in [
            ("v_short", "2026-11-27T11:00:00Z"),
            ("v_unknown", "2026-11-27T11:01:00Z"),
            ("v_long", "2026-11-27T11:02:00Z"),
        ] {
            ctx.store
                .upsert_message(&Message {
                    chat: alice_key.clone(),
                    msg_id: id.into(),
                    sender_id: "alice".into(),
                    sender_name: "Alice".into(),
                    from_me: false,
                    ts: ts.into(),
                    body: String::new(),
                    reply_to_id: None,
                    reply_broadcast: false,
                    media_kind: Some(postbox_core::MediaKind::Voice),
                    mime_type: Some("audio/ogg".into()),
                    filename: Some(format!("{id}.ogg")),
                    file_size: Some(1024),
                    reactions: vec![],
                    read_status: ReadStatus::None,
                    deleted: false,
                })
                .unwrap();
        }
        let note_text = "word ".repeat(90);
        let unknown_text = "word ".repeat(900);
        let deliver = |vm: &mut PostboxViewModel, id: &str, text: &str| {
            vm.apply_sync_event(SyncEvent::TranscriptReady {
                chat: alice_key.clone(),
                msg_id: id.into(),
                sha256: format!("sha-{id}"),
                raw_text: text.to_owned(),
                formatted_text: Some("1. Formatted summary".into()),
                language: "en".into(),
            });
        };

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                    chat: alice_key.clone(),
                    msg_id: "v_short".into(),
                    path: short_path.clone(),
                    mime_type: "audio/ogg".into(),
                    sha256: "sha-short".into(),
                });
                let probed = this.vm.voice_duration_ms(&alice_key, "v_short");
                assert!(probed.is_some_and(|ms| ms > 0), "probed {probed:?}");
                this.vm
                    .m4
                    .voice_durations
                    .insert((alice_key.clone(), "v_short".to_owned()), 240_000);
                deliver(&mut this.vm, "v_short", &note_text);
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        // Element ids use timeline row indexes; selection uses message indexes.
        let (short_ix, unknown_ix, long_ix, long_msg_ix, short_msg_ix) = cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            let row = |id: &str| {
                vm.timeline_items()
                    .iter()
                    .position(|item| {
                        matches!(item, TimelineItem::MessageRow { message, .. }
                        if message.msg_id == id)
                    })
                    .unwrap()
            };
            let msg = |id: &str| vm.messages.iter().position(|m| m.msg_id == id).unwrap();
            (
                row("v_short"),
                row("v_unknown"),
                row("v_long"),
                msg("v_long"),
                msg("v_short"),
            )
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // 4:00 note: full raw transcript right away, no toggle clutter.
            assert!(
                window
                    .try_find(format!("msg-transcript-body-{short_ix}"))
                    .is_some()
            );
            assert!(
                window
                    .try_find(format!("msg-transcript-toggle-{short_ix}"))
                    .is_none()
            );
            shell.update(cx, |this, cx| {
                this.vm
                    .m4
                    .voice_durations
                    .insert((alice_key.clone(), "v_long".to_owned()), 241_000);
                deliver(&mut this.vm, "v_unknown", &unknown_text);
                deliver(&mut this.vm, "v_long", &note_text);
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // 4:01 note and unknown-duration 4,500-char transcript collapse behind "Show more".
            assert_eq!(
                window
                    .find(format!("msg-transcript-toggle-{long_ix}"))
                    .label(),
                Some("Show more")
            );
            assert_eq!(
                window
                    .find(format!("msg-transcript-toggle-{unknown_ix}"))
                    .label(),
                Some("Show more")
            );
            window.click(format!("msg-transcript-toggle-{long_ix}"), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                shell
                    .read(cx)
                    .vm
                    .is_transcript_expanded(&alice_key, "v_long")
            );
            assert_eq!(
                window
                    .find(format!("msg-transcript-toggle-{long_ix}"))
                    .label(),
                Some("Show less")
            );
            shell.update(cx, |this, cx| {
                this.vm.select_message_index(long_msg_ix);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.press("ctrl-t", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // Ctrl+T on the selected long note collapses it again.
            assert!(
                !shell
                    .read(cx)
                    .vm
                    .is_transcript_expanded(&alice_key, "v_long")
            );
            assert_eq!(
                window
                    .find(format!("msg-transcript-toggle-{long_ix}"))
                    .label(),
                Some("Show more")
            );
            // Copy transcript copies the raw text even when a formatted summary is cached.
            shell.update(cx, |this, cx| {
                this.vm.select_message_index(short_msg_ix);
                assert!(this.vm.copy_selected_transcript());
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, note_text);
        });

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn m4_summarized_voice_note_leads_with_headline_and_hides_full_transcript(
        cx: &mut TestAppContext,
    ) {
        let data_dir = unique_desktop_test_dir("m4_voice_summary");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pcm: Vec<i16> = (0..24_000)
            .map(|i| {
                ((2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin() * 12_000.0)
                    as i16
            })
            .collect();
        let ogg_bytes = postbox_audio::encode_voice_note(&pcm).unwrap().ogg_bytes;

        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        for (id, ts) in [
            ("v_sum", "2026-11-27T11:00:00Z"),
            ("v_plain", "2026-11-27T11:01:00Z"),
        ] {
            ctx.store
                .upsert_message(&Message {
                    chat: alice_key.clone(),
                    msg_id: id.into(),
                    sender_id: "alice".into(),
                    sender_name: "Alice".into(),
                    from_me: false,
                    ts: ts.into(),
                    body: String::new(),
                    reply_to_id: None,
                    reply_broadcast: false,
                    media_kind: Some(postbox_core::MediaKind::Voice),
                    mime_type: Some("audio/ogg".into()),
                    filename: Some(format!("{id}.ogg")),
                    file_size: Some(ogg_bytes.len() as u64),
                    reactions: vec![],
                    read_status: ReadStatus::None,
                    deleted: false,
                })
                .unwrap();
        }
        let raw_text = "so about the Berlin offer we need to confirm by Friday ".repeat(8);
        let plain_text = "Short raw note.";

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                for id in ["v_sum", "v_plain"] {
                    let path = data_dir.join(format!("{id}.ogg"));
                    std::fs::write(&path, &ogg_bytes).unwrap();
                    this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                        chat: alice_key.clone(),
                        msg_id: id.into(),
                        path,
                        mime_type: "audio/ogg".into(),
                        sha256: format!("sha-{id}"),
                    });
                }
                this.vm
                    .m4
                    .voice_durations
                    .insert((alice_key.clone(), "v_sum".to_owned()), 154_000);
                for (id, raw, formatted) in [
                    (
                        "v_sum",
                        raw_text.as_str(),
                        "Confirm the Berlin offer by Friday\n- 4,200 EUR net\n- Ada books the van",
                    ),
                    ("v_plain", plain_text, "1. Legacy numbered essay"),
                ] {
                    this.vm.apply_sync_event(SyncEvent::TranscriptReady {
                        chat: alice_key.clone(),
                        msg_id: id.into(),
                        sha256: format!("sha-{id}"),
                        raw_text: raw.to_owned(),
                        formatted_text: Some(formatted.to_owned()),
                        language: "en".into(),
                    });
                }
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        let (sum_ix, plain_ix, sum_msg_ix) = cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            let sum_msg_ix = vm.messages.iter().position(|m| m.msg_id == "v_sum");
            (
                row_ix(vm.timeline_items(), "v_sum"),
                row_ix(vm.timeline_items(), "v_plain"),
                sum_msg_ix.unwrap(),
            )
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // Summary leads, above the player, in a wider bubble; the full transcript waits.
            let headline = window.find(format!("msg-voice-summary-headline-{sum_ix}"));
            let play = window.find(format!("msg-voice-play-{sum_ix}")).bounds();
            assert!(headline.bounds().bottom() <= play.top());
            assert!(
                window
                    .try_find(format!("msg-voice-summary-{sum_ix}"))
                    .is_some()
            );
            assert!(
                window
                    .try_find(format!("msg-transcript-body-{sum_ix}"))
                    .is_none()
            );
            assert_eq!(
                window
                    .find(format!("msg-transcript-toggle-{sum_ix}"))
                    .label(),
                Some("Show full transcript (2:34)")
            );
            let width = |ix: usize| window.find(format!("msg-voice-{ix}")).bounds().size.width;
            assert!(
                width(sum_ix) > width(plain_ix),
                "the summary widens the bubble"
            );

            // A legacy essay is no summary: the raw transcript sits right under the player.
            assert!(
                window
                    .try_find(format!("msg-voice-summary-{plain_ix}"))
                    .is_none()
            );
            let plain_play = window.find(format!("msg-voice-play-{plain_ix}")).bounds();
            let plain_body = window
                .find(format!("msg-transcript-body-{plain_ix}"))
                .bounds();
            assert!(plain_play.bottom() <= plain_body.top());
        })
        .unwrap();

        // Right-click Copy copies the verbatim transcript, never the summary.
        right_click_message(cx, handle, &shell, "v_sum");
        click_message_menu_item(cx, handle, "msg-menu-copy");
        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, raw_text);
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(format!("msg-transcript-toggle-{sum_ix}"), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // Expanded: the verbatim transcript renders under the toggle, below the player.
            assert!(
                shell
                    .read(cx)
                    .vm
                    .is_transcript_expanded(&alice_key, "v_sum")
            );
            assert_eq!(
                window
                    .find(format!("msg-transcript-toggle-{sum_ix}"))
                    .label(),
                Some("Hide full transcript")
            );
            let play = window.find(format!("msg-voice-play-{sum_ix}")).bounds();
            let body = window
                .find(format!("msg-transcript-body-{sum_ix}"))
                .bounds();
            assert!(play.bottom() <= body.top());
            window.click(format!("msg-transcript-toggle-{sum_ix}"), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find(format!("msg-transcript-body-{sum_ix}"))
                    .is_none()
            );
            // Ctrl+T on the selected note opens it again.
            shell.update(cx, |this, cx| {
                this.vm.select_message_index(sum_msg_ix);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.press("ctrl-t", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find(format!("msg-transcript-body-{sum_ix}"))
                    .is_some()
            );
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn m4_voice_bar_controls_work_from_another_chat(cx: &mut TestAppContext) {
        use postbox_core::voice::VoicePlaybackStatus;

        let data_dir = unique_desktop_test_dir("m4_voice_bar_controls");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pcm: Vec<i16> = (0..96_000)
            .map(|i| {
                ((2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin() * 12_000.0)
                    as i16
            })
            .collect();
        let ogg_bytes = postbox_audio::encode_voice_note(&pcm).unwrap().ogg_bytes;
        let voice_path = data_dir.join("note_bar.ogg");
        std::fs::write(&voice_path, &ogg_bytes).unwrap();

        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let bob_key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        ctx.store
            .upsert_message(&Message {
                chat: alice_key.clone(),
                msg_id: "voice_bar_m1".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2026-11-27T11:00:00Z".into(),
                body: String::new(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: Some(postbox_core::MediaKind::Voice),
                mime_type: Some("audio/ogg".into()),
                filename: Some("note_bar.ogg".into()),
                file_size: Some(ogg_bytes.len() as u64),
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_key(&alice_key));
                this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                    chat: alice_key.clone(),
                    msg_id: "voice_bar_m1".into(),
                    path: voice_path.clone(),
                    mime_type: "audio/ogg".into(),
                    sha256: "sha-voice-bar-m1".into(),
                });
                assert!(this.vm.start_voice_playback(&alice_key, "voice_bar_m1"));
                // Leave Chat A: the bar must keep working from Chat B.
                assert!(this.vm.select_chat_key(&bob_key));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(
                window.try_find("voice-playback-bar").is_some(),
                "voice-playback-bar must stay visible after switching chats"
            );
            assert!(window.try_find("voice-bar-scrubber").is_some());
            assert_eq!(
                shell.read(cx).vm.selected_chat().map(|c| c.key.clone()),
                Some(bob_key.clone())
            );
            assert!(shell.read(cx).vm.is_voice_playing());

            window.click("voice-bar-toggle", cx);
            assert_eq!(
                shell.read(cx).vm.voice_playback().map(|pb| pb.status),
                Some(VoicePlaybackStatus::Paused)
            );
            window.render_frame(cx);
            window.click("voice-bar-toggle", cx);
            assert_eq!(
                shell.read(cx).vm.voice_playback().map(|pb| pb.status),
                Some(VoicePlaybackStatus::Playing)
            );
            window.render_frame(cx);

            let dur_ms = shell.read(cx).vm.voice_playback().unwrap().dur_ms;
            assert!(dur_ms > 0, "voice note duration must be known");
            window.click("voice-bar-scrub-16", cx);
            let pb = shell.read(cx).vm.voice_playback().unwrap().clone();
            assert_eq!(pb.pos_ms, dur_ms * 16 / 32);
            assert_eq!(pb.status, VoicePlaybackStatus::Playing);
            window.render_frame(cx);

            window.click("voice-bar-stop", cx);
            assert!(shell.read(cx).vm.voice_playback().is_none());
            window.render_frame(cx);
            assert!(window.try_find("voice-playback-bar").is_none());
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    /// `Ctrl+Shift+M` and `Ctrl+D` must stay off the GPUI action path.
    ///
    /// An action binding fires before the root `capture_key_down` guard, so it cannot see
    /// `is_held` (held-repeat guard) or `window.is_window_active()` (inactive-window guard),
    /// and would start the microphone from a background window. Both keys dispatch from the
    /// keystroke guard only.
    #[gpui_kit::test]
    fn voice_and_dictation_keys_are_not_bound_as_gpui_actions(cx: &mut TestAppContext) {
        let (_handle, _shell) = open_shell(cx);
        let guarded = [
            gpui_action_for(PbAction::ToggleVoiceRecord).unwrap(),
            gpui_action_for(PbAction::ToggleDictation).unwrap(),
        ];
        cx.update(|cx| {
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            let bound: Vec<&'static str> = keymap
                .bindings()
                .map(|binding| binding.action().name())
                .collect();
            for action in &guarded {
                assert!(
                    !bound.contains(&action.name()),
                    "{} must be dispatched by the keystroke guard, not a GPUI action binding",
                    action.name()
                );
            }
            // Sanity: ordinary actions still bind, so the loop above is not checking an empty map.
            assert!(
                bound.contains(&OpenPalette.name()),
                "Ctrl+K must still be bound as a GPUI action"
            );
        });
    }

    /// The `ToggleVoiceRecord` / `ToggleDictation` actions are the non-keystroke entry points, so
    /// they must honour the same inactive-window guard the keystroke path applies.
    #[gpui_kit::test]
    fn voice_and_dictation_actions_respect_the_inactive_window_guard(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(!window.is_window_active());
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_index(0));
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
                this.dispatch_vm_action(PbAction::ToggleVoiceRecord, window, cx);
                this.dispatch_vm_action(PbAction::ToggleDictation, window, cx);
            });
            window.render_frame(cx);
            assert!(
                !shell.read(cx).vm.is_voice_recording(),
                "ToggleVoiceRecord must not start recording on an inactive window"
            );
            assert!(
                !shell.read(cx).vm.is_dictation_active(),
                "ToggleDictation must not start dictation on an inactive window"
            );
            window.activate_window();
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.is_window_active());
            shell.update(cx, |this, cx| {
                this.dispatch_vm_action(PbAction::ToggleVoiceRecord, window, cx);
            });
            window.render_frame(cx);
            assert!(
                shell.read(cx).vm.is_voice_recording(),
                "ToggleVoiceRecord must start recording on an active window"
            );
            let generation = shell.read(cx).vm.active_record_generation();
            shell.update(cx, |this, _| {
                let _ = this.vm.take_emitted_sync_commands();
            });
            shell.update(cx, |this, cx| {
                this.dispatch_vm_action(PbAction::ToggleVoiceRecord, window, cx);
            });
            window.render_frame(cx);
            let cmds = shell.update(cx, |this, _| this.vm.take_emitted_sync_commands());
            assert!(
                cmds.iter()
                    .any(|cmd| matches!(cmd, SyncCommand::VoiceRecordFinish)),
                "ToggleVoiceRecord must finish recording on an active window"
            );
            assert_eq!(shell.read(cx).vm.active_record_generation(), generation);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn m4_recording_strip_repeat_guard_enter_esc_and_thread_composer_block(
        cx: &mut TestAppContext,
    ) {
        let data_dir = unique_desktop_test_dir("m4_rec");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let (handle, shell) = open_shell_with_ctx(cx, ctx);

        // 0. Blocked while window is inactive (`TestWindow::is_active` starts false).
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(!window.is_window_active());
            shell.update(cx, |this, cx| {
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
                // Start clean so the assertions below prove nothing was emitted.
                let _ = this.vm.take_emitted_sync_commands();
            });
            window.press("ctrl-shift-m", cx);
            window.press("ctrl-d", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                !shell.read(cx).vm.is_voice_recording(),
                "Ctrl+Shift+M must not start recording while window is inactive"
            );
            assert!(
                !shell.read(cx).vm.is_dictation_active(),
                "Ctrl+D must not start dictation while window is inactive"
            );
            assert!(
                !shell
                    .update(cx, |this, _| this.vm.take_emitted_sync_commands())
                    .iter()
                    .any(|cmd| matches!(
                        cmd,
                        SyncCommand::VoiceRecordStart { .. } | SyncCommand::DictationStart { .. }
                    )),
                "an inactive window must never ask the audio backend to capture"
            );
            assert!(window.try_find("voice-recording-strip").is_none());
            assert!(window.try_find("dictation-mic-pill").is_none());
            // Bring headless test window to foreground so active-window recording paths run.
            window.activate_window();
        })
        .unwrap();
        cx.run_until_parked();

        // 0b. The same keystroke works once the window is genuinely active, then is undone so the
        // rest of the scenario starts from a clean recording state.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.is_window_active());
            assert_eq!(shell.read(cx).vm.focus(), FocusTarget::Composer);
            window.press("ctrl-shift-m", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                shell.read(cx).vm.is_voice_recording(),
                "Ctrl+Shift+M must start recording once the window is active"
            );
            shell.update(cx, |this, cx| {
                assert!(this.vm.cancel_voice_recording("test cleanup"));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(!shell.read(cx).vm.is_voice_recording());
        })
        .unwrap();
        cx.run_until_parked();

        // 1. Blocked when ThreadComposer is focused inside an active window.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.is_window_active());
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_index(1));
                assert!(this.vm.open_thread("1700.1"));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert_eq!(shell.read(cx).vm.focus(), FocusTarget::ThreadComposer);
            assert!(window.try_find("thread-panel").is_some());
            window.press("ctrl-shift-m", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(!shell.read(cx).vm.is_voice_recording());
            assert!(window.try_find("voice-recording-strip").is_none());

            // 2. Close thread panel, focus main Composer, and press Ctrl+Shift+M -> starts recording strip.
            shell.update(cx, |this, cx| {
                this.vm.close_thread_panel();
                assert!(this.vm.select_chat_index(0));
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(
                shell
                    .read(cx)
                    .composer
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
                "Composer must have GPUI focus before Ctrl+Shift+M"
            );
            window.press("ctrl-shift-m", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(shell.read(cx).vm.is_voice_recording());
            assert_eq!(
                shell.read(cx).vm.focus(),
                FocusTarget::Composer,
                "starting voice recording from Composer must not clobber vm.focus on composer blur"
            );
            assert!(
                shell.read(cx).voice_record_focus.is_focused(window),
                "voice_record_focus must hold GPUI focus while recording"
            );
            assert!(
                window.try_find("voice-recording-strip").is_some(),
                "voice-recording-strip must render while recording"
            );

            // 2b. Opening an M3 modal (EmojiPicker) while recording must NOT lose focus on 100ms VoiceRecordTick.
            let generation = shell.read(cx).vm.active_record_generation();
            shell.update(cx, |this, cx| {
                assert!(this.vm.open_insert_emoji_picker());
                this.sync_after_vm_change(window, cx);
                this.apply_sync_events(
                    vec![SyncEvent::VoiceRecordTick {
                        generation,
                        elapsed_ms: 400,
                        bars: vec![40, 80],
                    }],
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert!(
                shell
                    .read(cx)
                    .emoji_search_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
                "VoiceRecordTick must not steal GPUI focus from open EmojiPicker modal"
            );
            assert!(!shell.read(cx).voice_record_focus.is_focused(window));

            // Closing EmojiPicker via real Esc must close ONLY the picker and return GPUI focus to voice_record_focus.
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                shell.read(cx).vm.emoji_picker().is_none(),
                "Esc must close EmojiPicker overlay"
            );
            assert!(
                shell.read(cx).vm.is_voice_recording(),
                "Esc closing EmojiPicker must NOT cancel active voice recording"
            );
            assert!(shell.read(cx).voice_record_focus.is_focused(window));
            assert_eq!(shell.read(cx).vm.focus(), FocusTarget::Composer);

            // 2c. Opening F1 ShortcutsOverlay while recording and pressing real Esc must close ONLY the modal.
            window.press("f1", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                shell.read(cx).vm.shortcuts_open(),
                "F1 must open ShortcutsOverlay while recording"
            );
            assert!(window.try_find("f1-shortcuts-modal").is_some());
            assert!(shell.read(cx).vm.is_voice_recording());
            assert!(
                !shell.read(cx).voice_record_focus.is_focused(window),
                "ShortcutsOverlay must hold focus instead of voice_record_focus while open"
            );
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                !shell.read(cx).vm.shortcuts_open(),
                "Esc must close F1 ShortcutsOverlay"
            );
            assert!(window.try_find("f1-shortcuts-modal").is_none());
            assert!(
                shell.read(cx).vm.is_voice_recording(),
                "Esc closing F1 ShortcutsOverlay must NOT cancel active voice recording"
            );
            assert!(
                shell.read(cx).voice_record_focus.is_focused(window),
                "voice_record_focus must regain GPUI focus after closing F1 ShortcutsOverlay"
            );
            assert_eq!(
                shell.read(cx).vm.focus(),
                FocusTarget::Composer,
                "closing F1 ShortcutsOverlay must preserve Composer focus target"
            );

            // 3. Held key-repeat of Ctrl+Shift+M MUST be consumed without finishing!
            let _ = window.dispatch_event(
                gpui_kit::PlatformInput::KeyDown(gpui_kit::KeyDownEvent {
                    keystroke: gpui_kit::Keystroke::parse("ctrl-shift-m").unwrap(),
                    is_held: true,
                    prefer_character_input: false,
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                shell.read(cx).vm.is_voice_recording(),
                "held repeat of Ctrl+Shift+M must NOT finish recording"
            );
            // 4. Esc cancels recording and removes recording strip.
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(!shell.read(cx).vm.is_voice_recording());
            assert!(window.try_find("voice-recording-strip").is_none());
            assert_eq!(
                shell.read(cx).vm.focus(),
                FocusTarget::Composer,
                "Esc cancelling recording must preserve FocusTarget::Composer"
            );
            assert!(
                shell
                    .read(cx)
                    .composer
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
                "Composer must regain GPUI focus after Esc cancels recording"
            );
            assert!(
                !shell.read(cx).sidebar_focus.is_focused(window),
                "sidebar_focus must NOT gain focus after Esc cancels recording"
            );

            // 5. Start again from Composer and press Enter -> routes via voice_record_focus to VoiceRecordFinish!
            window.press("ctrl-shift-m", cx);
        })
        .unwrap();
        cx.run_until_parked();

        let mut finish_generation = 0u64;
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(shell.read(cx).vm.is_voice_recording());
            assert_eq!(shell.read(cx).vm.focus(), FocusTarget::Composer);
            assert!(shell.read(cx).voice_record_focus.is_focused(window));
            finish_generation = shell.read(cx).vm.active_record_generation();
            let _ = shell.update(cx, |this, _| this.vm.take_emitted_sync_commands());
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let cmds = shell.update(cx, |this, _| this.vm.take_emitted_sync_commands());
            assert!(
                cmds.iter()
                    .any(|c| matches!(c, SyncCommand::VoiceRecordFinish)),
                "Enter while recording must emit VoiceRecordFinish via voice_record_focus"
            );
            // 6. Completing VoiceRecordFinished returns recording to Idle and restores Composer focus!
            shell.update(cx, |this, cx| {
                this.apply_sync_events(
                    vec![SyncEvent::VoiceRecordFinished {
                        generation: finish_generation,
                        origin_chat: alice_key.clone(),
                        ogg_bytes: vec![b'O', b'g', b'g', b'S'],
                        duration_secs: 2,
                        waveform: vec![50; 32],
                    }],
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert!(!shell.read(cx).vm.voice_record_state().is_active());
            assert!(window.try_find("voice-recording-strip").is_none());
            assert_eq!(
                shell.read(cx).vm.focus(),
                FocusTarget::Composer,
                "VoiceRecordFinished returning to Idle must keep FocusTarget::Composer"
            );
            assert!(
                shell
                    .read(cx)
                    .composer
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
                "Composer must regain GPUI focus after VoiceRecordFinished"
            );
            assert!(
                !shell.read(cx).sidebar_focus.is_focused(window),
                "sidebar_focus must NOT gain focus after VoiceRecordFinished"
            );
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn m4_copy_transcript_and_copy_all_marked_writes_clipboard(cx: &mut TestAppContext) {
        let data_dir = unique_desktop_test_dir("m4_clip");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        for (id, ts) in [
            ("vc_1", "2026-11-27T11:01:00Z"),
            ("vc_2", "2026-11-27T11:02:00Z"),
        ] {
            ctx.store
                .upsert_message(&Message {
                    chat: alice_key.clone(),
                    msg_id: id.into(),
                    sender_id: "alice".into(),
                    sender_name: "Alice".into(),
                    from_me: false,
                    ts: ts.into(),
                    body: String::new(),
                    reply_to_id: None,
                    reply_broadcast: false,
                    media_kind: Some(postbox_core::MediaKind::Voice),
                    mime_type: Some("audio/ogg".into()),
                    filename: Some(format!("{id}.ogg")),
                    file_size: Some(1024),
                    reactions: vec![],
                    read_status: ReadStatus::None,
                    deleted: false,
                })
                .unwrap();
        }

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                this.vm.apply_sync_event(SyncEvent::TranscriptReady {
                    chat: alice_key.clone(),
                    msg_id: "vc_1".into(),
                    sha256: "sha-vc1".into(),
                    raw_text: "Older raw note".into(),
                    formatted_text: Some("1. Formatted older".into()),
                    language: "en".into(),
                });
                this.vm.apply_sync_event(SyncEvent::TranscriptReady {
                    chat: alice_key.clone(),
                    msg_id: "vc_2".into(),
                    sha256: "sha-vc2".into(),
                    raw_text: "Newer raw note".into(),
                    formatted_text: None,
                    language: "en".into(),
                });
                // 1. Single Copy transcript writes the raw text, never a cached formatted one.
                let vc1_idx = this
                    .vm
                    .messages
                    .iter()
                    .position(|m| m.msg_id == "vc_1")
                    .unwrap();
                this.vm.select_message_index(vc1_idx);
                assert!(this.vm.copy_selected_transcript());
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, "Older raw note");
        });

        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                // 2. Mark in reverse order to verify oldest-first `\r\n\r\n` raw clipboard export!
                this.vm.toggle_mark_message("vc_2");
                this.vm.toggle_mark_message("vc_1");
                assert!(this.vm.copy_all_marked_transcripts());
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, "Older raw note\r\n\r\nNewer raw note");
        });

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    // -------------------------------------------------------------------------
    // M5.5 RAM diet: active-chat-only timeline, chat-switch eviction, idle trim.
    // -------------------------------------------------------------------------

    /// Records every working-set trim and reports fixed memory counters.
    #[derive(Default)]
    struct TestMemoryPlatform {
        trims: std::sync::atomic::AtomicUsize,
        stats: postbox_platform::ProcessMemoryStats,
    }

    impl postbox_platform::MemoryPressure for TestMemoryPlatform {
        fn trim_process_working_set(&self) -> Result<(), postbox_platform::PlatformError> {
            self.trims
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }

        fn read_process_memory_stats(
            &self,
        ) -> Result<postbox_platform::ProcessMemoryStats, postbox_platform::PlatformError> {
            Ok(self.stats)
        }
    }

    #[gpui_kit::test]
    fn idle_and_minimize_trim_purges_transient_textures_and_reports_memory_counters(
        cx: &mut TestAppContext,
    ) {
        let mut launch_ctx = seeded_launch_ctx();
        let platform = std::sync::Arc::new(TestMemoryPlatform {
            trims: std::sync::atomic::AtomicUsize::new(0),
            stats: postbox_platform::ProcessMemoryStats {
                working_set_bytes: 61 * 1024 * 1024,
                private_usage_bytes: 54 * 1024 * 1024,
            },
        });
        launch_ctx.memory_platform = Some(platform.clone());
        let (handle, shell) = open_shell_with_ctx(cx, launch_ctx);
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");

        // Populate the texture LRU with two transient inline images so the idle trim has
        // something to purge and we can count exactly what it released.
        let data_dir = unique_desktop_test_dir("ram_diet_trim");
        std::fs::create_dir_all(&data_dir).unwrap();
        let png = postbox_media::paste::encode_png(16, 16, &vec![200u8; 16 * 16 * 4]).unwrap();
        let inline_one = data_dir.join("inline_one.png");
        let inline_two = data_dir.join("inline_two.png");
        std::fs::write(&inline_one, &png).unwrap();
        std::fs::write(&inline_two, &png).unwrap();

        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                for (msg_id, path, sha) in [
                    ("img_m2", &inline_one, "ram-diet-inline-1"),
                    ("img_m3", &inline_two, "ram-diet-inline-2"),
                ] {
                    this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                        chat: alice_key.clone(),
                        msg_id: msg_id.into(),
                        path: path.clone(),
                        mime_type: "image/png".into(),
                        sha256: sha.into(),
                    });
                }
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        // Feed the decoded textures straight into the LRU: this test is about the trim hook, and
        // driving the real decode queue would make it depend on the off-thread scheduler.
        let decoded = cx.update(|_| {
            postbox_media::decode::decode_image_bytes(&png, 64, 64, false)
                .expect("test PNG decodes")
        });
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                for (msg_id, path) in [("img_m2", &inline_one), ("img_m3", &inline_two)] {
                    let key = crate::desktop_m3::inline_media_tex_key(&alice_key.id, msg_id, path);
                    assert!(
                        this.gpu_textures
                            .ensure_decoded_inserted(&key, &decoded, window, cx)
                            .is_some()
                    );
                }
            });
        })
        .unwrap();

        let before = cx.update(|cx| shell.read(cx).gpu_textures.resident_count());
        assert!(
            before >= 2,
            "expected resident inline textures, got {before}"
        );

        // The idle/minimize hook drops transient media, keeps small persistent icons, releases
        // SQLite pages, and asks the OS to trim the working set.
        let dropped = cx
            .update_window(handle.into(), |_, window, cx| {
                shell.update(cx, |this, cx| this.trim_memory_for_idle(window, cx))
            })
            .unwrap();
        assert!(dropped >= 1, "the transient inline images must be purged");
        assert_eq!(platform.trims.load(std::sync::atomic::Ordering::Relaxed), 1);

        cx.update(|cx| {
            let this = shell.read(cx);
            assert_eq!(this.memory_trim_count, 1);
            assert!(
                this.gpu_textures
                    .resident_keys()
                    .iter()
                    .all(|k| !k.starts_with(crate::desktop_m3::INLINE_MEDIA_KEY_PREFIX)),
                "inline media must be purged on idle"
            );
            let counters = this.telemetry_counters();
            assert_eq!(counters.working_set_kb, 61 * 1024);
            assert_eq!(counters.private_usage_kb, 54 * 1024);
            assert_eq!(counters.gpu_texture_bytes, this.gpu_vram_bytes() as u64);
        });

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn switching_chats_evicts_previous_chat_media_and_keeps_only_active_timeline(
        cx: &mut TestAppContext,
    ) {
        let data_dir = unique_desktop_test_dir("ram_diet_chat_switch");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut launch_ctx = seeded_launch_ctx();
        launch_ctx.data_dir = data_dir.clone();

        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let bob_key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        let png = postbox_media::paste::encode_png(20, 20, &vec![90u8; 20 * 20 * 4]).unwrap();
        let alice_img = data_dir.join("alice.png");
        let bob_img = data_dir.join("bob.png");
        std::fs::write(&alice_img, &png).unwrap();
        std::fs::write(&bob_img, &png).unwrap();

        let mut media_seeds: Vec<(ChatKey, String, std::path::PathBuf)> = Vec::new();
        for (chat, msg_id, path) in [
            (&alice_key, "alice_img", &alice_img),
            (&bob_key, "bob_img", &bob_img),
        ] {
            launch_ctx
                .store
                .upsert_message(&Message {
                    chat: chat.clone(),
                    msg_id: msg_id.into(),
                    sender_id: "u1".into(),
                    sender_name: "Peer".into(),
                    from_me: false,
                    ts: "2025-01-15T12:05:00Z".into(),
                    body: String::new(),
                    reply_to_id: None,
                    reply_broadcast: false,
                    media_kind: Some(postbox_core::MediaKind::Image),
                    mime_type: Some("image/png".into()),
                    filename: Some(format!("{msg_id}.png")),
                    file_size: Some(1024),
                    reactions: vec![],
                    read_status: ReadStatus::Read,
                    deleted: false,
                })
                .unwrap();
            media_seeds.push((chat.clone(), msg_id.to_string(), path.clone()));
        }

        let (handle, shell) = open_shell_with_ctx(cx, launch_ctx);

        // Load Alice (chat 0), decode her inline image.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                for (chat, msg_id, path) in media_seeds.iter() {
                    this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                        chat: chat.clone(),
                        msg_id: msg_id.clone(),
                        path: path.clone(),
                        mime_type: "image/png".into(),
                        sha256: format!("sha-{msg_id}"),
                    });
                }
                assert!(this.vm.select_chat_index(0));
                this.vm.refresh_messages();
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.refresh_visible_gpu_textures(window, cx));
        })
        .unwrap();
        cx.run_until_parked();

        let alice_inline: Vec<String> = cx.update(|cx| {
            shell
                .read(cx)
                .gpu_textures
                .resident_keys()
                .into_iter()
                .filter(|k| k.starts_with(crate::desktop_m3::INLINE_MEDIA_KEY_PREFIX))
                .collect()
        });
        assert!(
            alice_inline.iter().any(|k| k.contains("alice_img")),
            "Alice's inline image should be resident: {alice_inline:?}"
        );

        // Switch to Bob: Alice's media goes, Bob's timeline replaces hers in RAM.
        let alice_msgs_before = cx.update(|cx| shell.read(cx).vm.messages().len());
        let dropped = cx
            .update_window(handle.into(), |_, window, cx| {
                shell.update(cx, |this, cx| {
                    assert!(this.vm.select_chat_index(1));
                    this.vm.refresh_messages();
                    let dropped = this.evict_previous_chat_media(window, cx);
                    this.sync_after_vm_change(window, cx);
                    dropped
                })
            })
            .unwrap();
        assert_eq!(
            dropped, 1,
            "Alice's inline image must be evicted exactly once"
        );
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.refresh_visible_gpu_textures(window, cx));
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let this = shell.read(cx);
            let keys = this.gpu_textures.resident_keys();
            assert!(
                !keys.iter().any(|k| k.contains("alice_img")),
                "Alice's media must be gone after switching to Bob: {keys:?}"
            );
            // Active-chat-only timeline: Bob's messages replaced Alice's, no accumulation.
            assert!(alice_msgs_before >= 1);
            let bob_msgs = this.vm.messages();
            assert!(!bob_msgs.is_empty());
            assert!(bob_msgs.iter().all(|m| m.chat == bob_key));
            assert!(!bob_msgs.iter().any(|m| m.chat == alice_key));
            assert_eq!(this.resident_chat_id.as_deref(), Some(bob_key.id.as_str()));
        });

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    // -----------------------------------------------------------------------
    // Milestone 7: automatic update check, background staging and the restart card
    // -----------------------------------------------------------------------

    /// Records the relaunch instead of spawning, so no test starts a real Postbox.
    struct RecordingRelauncher {
        calls: std::sync::Mutex<Vec<(std::path::PathBuf, Vec<String>)>>,
        /// When set, `relaunch` fails with this reason instead of succeeding.
        failure: std::sync::Mutex<Option<String>>,
    }

    impl Default for RecordingRelauncher {
        fn default() -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
                failure: std::sync::Mutex::new(None),
            }
        }
    }

    impl RecordingRelauncher {
        fn calls(&self) -> Vec<(std::path::PathBuf, Vec<String>)> {
            self.calls
                .lock()
                .map(|calls| calls.clone())
                .unwrap_or_default()
        }

        /// Makes the next launches fail, so a test can check the shell says so on screen.
        fn fail_with(&self, reason: &str) {
            if let Ok(mut failure) = self.failure.lock() {
                *failure = Some(reason.to_owned());
            }
        }
    }

    impl postbox_platform::Relauncher for RecordingRelauncher {
        fn relaunch(
            &self,
            exe: &std::path::Path,
            args: &[String],
        ) -> Result<(), postbox_platform::PlatformError> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push((exe.to_path_buf(), args.to_vec()));
            }
            let reason = self.failure.lock().ok().and_then(|failure| failure.clone());
            match reason {
                Some(reason) => Err(postbox_platform::PlatformError::Io(std::io::Error::other(
                    reason,
                ))),
                None => Ok(()),
            }
        }
    }

    /// A release source that answers with a fixed manifest and archive, and counts requests.
    struct FixedRelease {
        manifest: postbox_core::update::UpdateManifest,
        archive: Vec<u8>,
        downloads: std::sync::atomic::AtomicUsize,
        checks: std::sync::atomic::AtomicUsize,
    }

    impl postbox_platform::ReleaseSource for FixedRelease {
        fn fetch_manifest(
            &self,
        ) -> Result<postbox_core::update::UpdateManifest, postbox_platform::UpdateError> {
            self.checks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self.manifest.clone())
        }

        fn download(
            &self,
            asset: &postbox_core::update::UpdateAsset,
        ) -> Result<Vec<u8>, postbox_platform::UpdateError> {
            self.downloads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            postbox_platform::verify_download(&self.archive, asset)?;
            Ok(self.archive.clone())
        }
    }

    /// A source whose published release changes, like GitHub after a new tag ships.
    struct MovingRelease {
        manifest: std::sync::Mutex<postbox_core::update::UpdateManifest>,
        archive: std::sync::Mutex<Vec<u8>>,
        downloads: std::sync::atomic::AtomicUsize,
        checks: std::sync::atomic::AtomicUsize,
    }

    impl MovingRelease {
        fn new(tag: &str, archive: &[u8]) -> Self {
            Self {
                manifest: std::sync::Mutex::new(release_manifest(tag, archive)),
                archive: std::sync::Mutex::new(archive.to_vec()),
                downloads: std::sync::atomic::AtomicUsize::new(0),
                checks: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        /// Publishes a newer release, exactly as a new CI tag would.
        fn publish(&self, tag: &str, archive: &[u8]) {
            *self.manifest.lock().unwrap() = release_manifest(tag, archive);
            *self.archive.lock().unwrap() = archive.to_vec();
        }

        fn downloads(&self) -> usize {
            self.downloads.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl postbox_platform::ReleaseSource for MovingRelease {
        fn fetch_manifest(
            &self,
        ) -> Result<postbox_core::update::UpdateManifest, postbox_platform::UpdateError> {
            self.checks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self.manifest.lock().unwrap().clone())
        }

        fn download(
            &self,
            asset: &postbox_core::update::UpdateAsset,
        ) -> Result<Vec<u8>, postbox_platform::UpdateError> {
            self.downloads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let archive = self.archive.lock().unwrap().clone();
            postbox_platform::verify_download(&archive, asset)?;
            Ok(archive)
        }
    }

    /// A source that always fails, like an offline machine.
    struct OfflineRelease {
        attempts: std::sync::atomic::AtomicUsize,
    }

    impl postbox_platform::ReleaseSource for OfflineRelease {
        fn fetch_manifest(
            &self,
        ) -> Result<postbox_core::update::UpdateManifest, postbox_platform::UpdateError> {
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err(postbox_platform::UpdateError::Io(
                "dns lookup failed".to_owned(),
            ))
        }

        fn download(
            &self,
            _asset: &postbox_core::update::UpdateAsset,
        ) -> Result<Vec<u8>, postbox_platform::UpdateError> {
            Err(postbox_platform::UpdateError::Io(
                "dns lookup failed".to_owned(),
            ))
        }
    }

    fn release_manifest(tag: &str, archive: &[u8]) -> postbox_core::update::UpdateManifest {
        let body = format!(
            r#"{{"tag":"{tag}","asset":"postbox-windows-x64.zip","sha256":"{}","size":{},"body":"- Restarting keeps your window where it is","assets":[{{"name":"postbox-windows-x64.zip","browser_download_url":"https://example.invalid/postbox-windows-x64.zip","size":{}}}]}}"#,
            postbox_core::update::digest_hex(archive),
            archive.len(),
            archive.len()
        );
        postbox_core::update::UpdateManifest::parse(&body).expect("manifest parses")
    }

    fn update_launch_ctx(
        data_dir: &std::path::Path,
        source: std::sync::Arc<dyn postbox_platform::ReleaseSource>,
    ) -> PostboxLaunchContext {
        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.to_path_buf();
        ctx.release_source = Some(source);
        ctx
    }

    /// Opens a shell whose install directory is a temp folder holding a fake live binary.
    fn open_update_shell(
        cx: &mut TestAppContext,
        launch_ctx: PostboxLaunchContext,
        install_dir: std::path::PathBuf,
    ) -> (
        WindowHandle<Root>,
        Entity<PostboxShell>,
        std::sync::Arc<RecordingRelauncher>,
    ) {
        open_update_shell_with_relauncher(
            cx,
            launch_ctx,
            install_dir,
            std::sync::Arc::new(RecordingRelauncher::default()),
        )
    }

    /// The same shell with a relauncher the test chose, so a failure can be injected.
    fn open_update_shell_with_relauncher(
        cx: &mut TestAppContext,
        launch_ctx: PostboxLaunchContext,
        install_dir: std::path::PathBuf,
        relauncher: std::sync::Arc<RecordingRelauncher>,
    ) -> (
        WindowHandle<Root>,
        Entity<PostboxShell>,
        std::sync::Arc<RecordingRelauncher>,
    ) {
        let keymap = launch_ctx.keymap.clone();
        cx.update(|cx| {
            gpui_kit::init(cx);
            register_bundled_fonts(cx);
            bind_postbox_keys(cx, &keymap);
            apply_postbox_theme(cx, ThemeChoice::ZincDark, FontScale::default());
        });
        cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(1200.0), px(800.0)),
            };
            let recorder = relauncher.clone();
            let (window, shell) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        PostboxShell::new(launch_ctx, window, cx)
                            .with_install_dir(install_dir)
                            .with_relauncher(relauncher)
                    })
                },
            )
            .expect("open Postbox test window");
            (
                window.downcast::<Root>().expect("Base Root"),
                shell,
                recorder,
            )
        })
    }

    fn install_fixture(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = unique_desktop_test_dir(tag);
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join(postbox_platform::updater::EXE_ASSET_NAME);
        std::fs::write(&live, b"installed build").unwrap();
        (dir, live)
    }

    /// Runs the executor until the updater leaves its in-flight phases.
    ///
    /// The manifest check, the download and the staging run on a background thread, so one
    /// `run_until_parked()` can return before that thread's result reaches the shell. Polling
    /// the phase instead of sleeping a fixed time keeps the wait bounded and gives the same
    /// answer on a fast Linux disk and a slow Windows CI disk.
    fn settle_update_cycle(cx: &mut TestAppContext, shell: &Entity<PostboxShell>) {
        for _ in 0..600 {
            cx.run_until_parked();
            let settled = cx.update(|cx| !shell.read(cx).vm.m7().busy());
            if settled {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        cx.update(|cx| {
            panic!(
                "the update cycle never settled, still {:?}: {:?}",
                shell.read(cx).vm.m7().update_phase,
                shell.read(cx).vm.m7().update_note
            )
        });
    }

    #[gpui_kit::test]
    fn focus_checks_respect_cold_start_busy_state_and_the_cooldown(cx: &mut TestAppContext) {
        use crate::desktop_m7::{UPDATE_FIRST_CHECK_DELAY_MS, UPDATE_FOCUS_COOLDOWN_MS};
        use std::time::Duration;

        let (install_dir, _live) = install_fixture("update_focus");
        let data_dir = unique_desktop_test_dir("update_focus_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let source = std::sync::Arc::new(OfflineRelease {
            attempts: std::sync::atomic::AtomicUsize::new(0),
        });
        let launch_ctx = update_launch_ctx(&data_dir, source.clone());
        let (_handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        cx.update(|cx| {
            shell.update(cx, |this, cx| {
                this.started_at = Instant::now();
                assert!(
                    !this.maybe_check_updates_on_focus(cx),
                    "cold start stays clear"
                );
                assert!(this.last_update_check.is_none());
                this.started_at -= Duration::from_millis(UPDATE_FIRST_CHECK_DELAY_MS + 1);
                let source = this.release_source.take();
                assert!(
                    !this.maybe_check_updates_on_focus(cx),
                    "no source, no check"
                );
                this.release_source = source;
                assert!(
                    this.maybe_check_updates_on_focus(cx),
                    "first eligible focus checks"
                );
                assert!(this.last_update_check.is_some());
                // Even an expired cooldown cannot start a second in-flight check.
                this.last_update_check =
                    Some(Instant::now() - Duration::from_millis(UPDATE_FOCUS_COOLDOWN_MS + 1));
                assert!(!this.maybe_check_updates_on_focus(cx), "already busy");
            });
        });
        settle_update_cycle(cx, &shell);
        assert_eq!(
            source.attempts.load(std::sync::atomic::Ordering::Relaxed),
            1
        );

        cx.update(|cx| {
            shell.update(cx, |this, cx| {
                this.last_update_check = Some(Instant::now());
                assert!(!this.maybe_check_updates_on_focus(cx), "inside cooldown");
                this.last_update_check =
                    Some(Instant::now() - Duration::from_millis(UPDATE_FOCUS_COOLDOWN_MS + 1));
                assert!(this.maybe_check_updates_on_focus(cx), "cooldown elapsed");
            });
        });
        settle_update_cycle(cx, &shell);
        assert_eq!(
            source.attempts.load(std::sync::atomic::Ordering::Relaxed),
            2
        );
        cx.update(|cx| {
            shell.update(cx, |this, cx| {
                assert!(
                    !this.maybe_check_updates_on_focus(cx),
                    "the new check resets cooldown"
                );
            });
        });

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn the_header_pill_survives_escape_and_later_and_restarts_the_update(cx: &mut TestAppContext) {
        let (install_dir, live) = install_fixture("update_pill");
        let data_dir = unique_desktop_test_dir("update_pill_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let archive = b"release installed from header".to_vec();
        let source = std::sync::Arc::new(MovingRelease::new("v0.2.0", &archive));
        let launch_ctx = update_launch_ctx(&data_dir, source);
        let (handle, shell, recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("header-update-pill").is_none());
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("header-update-pill").label(),
                Some("Update v0.2.0")
            );
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("update-ready-card").is_some(),
                "Esc keeps the offer"
            );
            assert!(window.try_find("header-update-pill").is_some());
            window.click("update-ready-later", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("update-ready-card").is_none());
            assert!(
                window.try_find("header-update-pill").is_some(),
                "Later keeps the pill"
            );
            assert_eq!(std::fs::read(&live).unwrap(), b"installed build");
            window.click("header-update-pill", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(std::fs::read(&live).unwrap(), archive);
        let calls = recorder.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, live);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("header-update-pill").is_none(),
                "installed, no pill"
            );
        })
        .unwrap();
        let log = std::fs::read_to_string(data_dir.join("updater.log")).unwrap();
        assert!(
            log.contains("check manual=false current=0.1.0 -> staged(v0.2.0)"),
            "{log}"
        );
        assert!(log.contains("commit(v0.2.0) -> ok"), "{log}");
        assert!(log.contains("relaunch -> ok"), "{log}");

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn a_missing_staged_executable_logs_the_commit_failure(cx: &mut TestAppContext) {
        let (install_dir, live) = install_fixture("update_commit_log");
        let data_dir = unique_desktop_test_dir("update_commit_log_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let source = std::sync::Arc::new(MovingRelease::new("v0.2.0", b"new build"));
        let launch_ctx = update_launch_ctx(&data_dir, source);
        let (handle, shell, recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();
        cx.update(|cx| {
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        });
        settle_update_cycle(cx, &shell);
        std::fs::remove_file(install_dir.join("postbox.exe.staged.exe")).unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("header-update-pill", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(std::fs::read(&live).unwrap(), b"installed build");
        assert!(recorder.calls().is_empty());
        let log = std::fs::read_to_string(data_dir.join("updater.log")).unwrap();
        assert!(log.contains("commit(v0.2.0) -> failed("), "{log}");
        assert!(!log.contains("relaunch ->"), "{log}");

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn auto_check_stages_the_download_and_offers_the_restart_card(cx: &mut TestAppContext) {
        let (install_dir, live) = install_fixture("update_auto");
        let data_dir = unique_desktop_test_dir("update_auto_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let archive = b"new release archive".to_vec();
        let source = std::sync::Arc::new(FixedRelease {
            manifest: release_manifest("v0.2.0", &archive),
            archive: archive.clone(),
            downloads: std::sync::atomic::AtomicUsize::new(0),
            checks: std::sync::atomic::AtomicUsize::new(0),
        });
        let launch_ctx = update_launch_ctx(&data_dir, source.clone());
        let (handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        // One automatic cycle, exactly as the deferred scheduler runs it.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        cx.update(|cx| {
            let this = shell.read(cx);
            assert_eq!(
                this.vm.m7().update_phase,
                crate::m7::UpdatePhase::Ready,
                "the auto check stages and offers"
            );
            assert_eq!(
                this.vm.font_scale().percent(),
                100,
                "the card obeys the same font scale contract"
            );
            let prompt = this
                .vm
                .update_prompt()
                .expect("the restart card is offered");
            assert_eq!(prompt.headline(), "Postbox v0.2.0 is ready");
            assert!(prompt.notes.contains("window"), "{}", prompt.notes);
            assert_eq!(this.vm.update_command_label(), "Check for updates now");
            assert_eq!(
                this.vm.m7().restart_label(),
                Some("Restart to install update"),
                "Ctrl+K offers the restart while a staged update waits"
            );
        });
        // Staged beside the live binary, never swapped without the click.
        assert_eq!(
            std::fs::read(&live).unwrap(),
            b"installed build",
            "the running binary is untouched until the restart click"
        );
        assert!(
            std::fs::read(install_dir.join("postbox-windows-x64.zip.staged")).unwrap() == archive,
            "the verified release archive waits beside the live binary"
        );
        assert_eq!(
            source.downloads.load(std::sync::atomic::Ordering::Relaxed),
            1
        );

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("update-ready-card").is_some(),
                "the non-modal card is painted"
            );
            assert!(window.try_find("update-ready-restart").is_some());
            assert!(window.try_find("update-ready-later").is_some());
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn later_hides_the_card_for_that_version_and_a_newer_one_re_prompts(cx: &mut TestAppContext) {
        let (install_dir, live) = install_fixture("update_later");
        let data_dir = unique_desktop_test_dir("update_later_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let archive = b"release archive v2".to_vec();
        let source = std::sync::Arc::new(FixedRelease {
            manifest: release_manifest("v0.2.0", &archive),
            archive: archive.clone(),
            downloads: std::sync::atomic::AtomicUsize::new(0),
            checks: std::sync::atomic::AtomicUsize::new(0),
        });
        let launch_ctx = update_launch_ctx(&data_dir, source);
        let (handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        // Clicking Later hides the card and changes nothing on disk.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("update-ready-later", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("update-ready-card").is_none(),
                "Later hides the card"
            );
        })
        .unwrap();
        cx.update(|cx| {
            let this = shell.read(cx);
            assert!(this.vm.update_prompt().is_none());
            assert_eq!(this.vm.m7().staged_tag(), Some("v0.2.0"), "still staged");
            assert!(this.staged_update.is_some());
        });
        assert_eq!(std::fs::read(&live).unwrap(), b"installed build");

        let archive_before = install_dir.join("postbox-windows-x64.zip.staged");
        assert!(archive_before.exists(), "the first download is staged");

        // A newer release re-prompts on its own, with no extra click.
        let newer = b"release archive v3".to_vec();
        cx.update(|cx| {
            shell.update(cx, |this, cx| {
                let asset = release_manifest("v0.3.0", &newer)
                    .select_asset()
                    .expect("the newer asset");
                assert!(this.vm.m7_mut().offer(asset, false));
                this.vm.m7_mut().mark_staged("v0.3.0", "- Newer notes", 10);
                cx.notify();
            });
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("update-ready-card").is_some(),
                "a newer version brings the card back"
            );
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn restart_to_update_swaps_the_binary_atomically_and_relaunches(cx: &mut TestAppContext) {
        let (install_dir, live) = install_fixture("update_restart");
        let data_dir = unique_desktop_test_dir("update_restart_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let archive = b"brand new release".to_vec();
        let source = std::sync::Arc::new(FixedRelease {
            manifest: release_manifest("v0.2.0", &archive),
            archive: archive.clone(),
            downloads: std::sync::atomic::AtomicUsize::new(0),
            checks: std::sync::atomic::AtomicUsize::new(0),
        });
        let launch_ctx = update_launch_ctx(&data_dir, source);
        let (handle, shell, recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("update-ready-restart", cx);
        })
        .unwrap();
        cx.run_until_parked();

        assert_eq!(
            std::fs::read(&live).unwrap(),
            archive,
            "the staged build is installed in one atomic replace"
        );
        assert!(
            install_dir.join("postbox.exe.old").exists(),
            "the previous build is kept for a rollback"
        );
        assert!(
            !install_dir.join("postbox.exe.staged.exe").exists(),
            "the pending executable was moved, not copied"
        );
        cx.update(|cx| {
            let this = shell.read(cx);
            assert_eq!(this.vm.m7().update_phase, crate::m7::UpdatePhase::UpToDate);
            assert!(this.vm.update_prompt().is_none());
            let _ = this;
            let calls = recorder.calls();
            assert_eq!(calls.len(), 1, "the new build is launched exactly once");
            assert_eq!(calls[0].0, live, "the installed binary is relaunched");
            assert!(
                calls[0].1.iter().any(|arg| arg == "--update-relaunch"),
                "the relaunch flags itself: {:?}",
                calls[0].1
            );
            assert!(
                calls[0].1.iter().any(|arg| arg == "--window-state"),
                "the relaunch carries the window geometry: {:?}",
                calls[0].1
            );
        });

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn a_bad_sha256_fails_closed_without_showing_the_ready_card(cx: &mut TestAppContext) {
        let (install_dir, live) = install_fixture("update_badhash");
        let data_dir = unique_desktop_test_dir("update_badhash_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let real = b"the real release bytes".to_vec();
        let mut manifest = release_manifest("v0.2.0", &real);
        // The published digest no longer matches the served archive.
        manifest.sha256 = Some(postbox_core::update::digest_hex(b"something else entirely"));
        let source = std::sync::Arc::new(FixedRelease {
            manifest,
            archive: b"tampered release byte".to_vec(),
            downloads: std::sync::atomic::AtomicUsize::new(0),
            checks: std::sync::atomic::AtomicUsize::new(0),
        });
        let launch_ctx = update_launch_ctx(&data_dir, source);
        let (handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        // A manual check reports the failure; the card never appears.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, true));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("update-ready-card").is_none(),
                "a bad digest never offers a restart"
            );
        })
        .unwrap();
        cx.update(|cx| {
            let this = shell.read(cx);
            assert_eq!(this.vm.m7().update_phase, crate::m7::UpdatePhase::Failed);
            assert!(this.vm.update_prompt().is_none());
            assert!(this.staged_update.is_none(), "nothing was staged");
            let note = this.vm.m7().update_note.clone().unwrap_or_default();
            assert!(note.contains("untouched"), "{note}");
        });
        assert_eq!(std::fs::read(&live).unwrap(), b"installed build");
        assert!(
            !install_dir.join("postbox.exe.staged.exe").exists(),
            "no pending executable was written"
        );

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn an_offline_background_check_fails_quietly(cx: &mut TestAppContext) {
        let (install_dir, live) = install_fixture("update_offline");
        let data_dir = unique_desktop_test_dir("update_offline_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let source = std::sync::Arc::new(OfflineRelease {
            attempts: std::sync::atomic::AtomicUsize::new(0),
        });
        let launch_ctx = update_launch_ctx(&data_dir, source.clone());
        let (handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        cx.update(|cx| {
            let this = shell.read(cx);
            assert_eq!(
                this.vm.m7().update_phase,
                crate::m7::UpdatePhase::Idle,
                "a background failure leaves the updater idle, ready for the next interval"
            );
            assert!(this.vm.m7().update_note.is_none(), "no nagging status line");
            assert!(this.vm.status_notice().is_none(), "and no toast either");
            assert_eq!(
                source.attempts.load(std::sync::atomic::Ordering::Relaxed),
                1
            );
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("update-ready-card").is_none());
        })
        .unwrap();
        assert_eq!(std::fs::read(&live).unwrap(), b"installed build");

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn the_scheduler_checks_after_the_first_frame_and_not_before(cx: &mut TestAppContext) {
        let (install_dir, _live) = install_fixture("update_schedule");
        let data_dir = unique_desktop_test_dir("update_schedule_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let source = std::sync::Arc::new(OfflineRelease {
            attempts: std::sync::atomic::AtomicUsize::new(0),
        });
        let launch_ctx = update_launch_ctx(&data_dir, source.clone());
        let (handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                assert!(
                    this.start_update_scheduler(window, cx).is_some(),
                    "the scheduler arms when a release source exists"
                );
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            source.attempts.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "cold start touches no network"
        );

        // Past the deferred first check: exactly one cycle runs, then the loop waits.
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(
                crate::desktop_m7::UPDATE_FIRST_CHECK_DELAY_MS + 1_000,
            ));
        cx.run_until_parked();
        assert_eq!(
            source.attempts.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "one automatic check after the first frame"
        );
        // It failed quietly, so the loop is idle-ready rather than spamming.
        cx.update(|cx| {
            let this = shell.read(cx);
            assert_eq!(this.vm.m7().update_phase, crate::m7::UpdatePhase::Idle);
            assert!(this.vm.status_notice().is_none());
        });

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    // --- PORU-26: sidebar chat right-click menu and Archive forever -------------------------

    /// Right-clicks row `ix` and leaves the menu on screen.
    fn open_chat_menu(cx: &mut TestAppContext, handle: WindowHandle<Root>, ix: usize) {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.right_click(SharedString::from(format!("chat-row-{ix}")), cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// The accessible label a menu row shows, empty when the row is absent.
    fn menu_label(window: &Window, id: &'static str) -> String {
        window
            .try_find(id)
            .and_then(|snapshot| snapshot.label().map(str::to_owned))
            .unwrap_or_default()
    }

    /// The menu's rows in order, read from their accessible labels.
    fn menu_labels(window: &Window) -> String {
        [
            "chat-menu-pin",
            "chat-menu-archive",
            "chat-menu-archive-forever",
            "chat-menu-hibernate",
        ]
        .iter()
        .map(|id| menu_label(window, id))
        .collect::<Vec<_>>()
        .join(" | ")
    }

    #[gpui_kit::test]
    fn right_clicking_a_chat_opens_a_menu_with_pin_archive_and_archive_forever(
        cx: &mut TestAppContext,
    ) {
        let (handle, _shell) = open_shell(cx);
        open_chat_menu(cx, handle, 0);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("chat-context-menu").is_some(),
                "right-clicking a sidebar chat row opens chat-context-menu"
            );
            assert_eq!(
                menu_labels(window),
                "Pin chat to top | Archive | Archive forever | Hibernate...",
                "the menu offers pin, archive and archive forever"
            );
            let menu = window.find("chat-context-menu").bounds();
            let row = window.find("chat-row-0").bounds();
            assert!(
                menu.origin.x >= px(0.0) && menu.origin.y >= px(0.0),
                "the popover is clamped inside the window: {menu:?}"
            );
            assert!(
                menu.origin.y >= row.origin.y,
                "the popover opens near the row it was right-clicked on"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn chat_menu_archive_forever_keeps_the_chat_archived_through_new_messages(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell) = open_shell(cx);
        let alice = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        open_chat_menu(cx, handle, 0);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("chat-menu-archive-forever", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let this = shell.read(cx);
            assert!(
                this.vm.is_chat_kept_archived(&alice),
                "the chat is kept archived after Archive forever"
            );
            assert!(
                !this.vm.chats().iter().any(|c| c.key == alice),
                "a kept-archived chat leaves the active inbox list"
            );
            assert!(this.chat_menu.is_none(), "choosing an item closes the menu");
            assert_eq!(
                this.vm.archive_table().status(&alice, false).label(),
                Some("Kept archived")
            );
            assert!(
                this.vm
                    .store()
                    .load_archive_table()
                    .unwrap()
                    .is_kept(&alice),
                "the keep flag reaches SQLite, not just memory"
            );
        });

        // A later message arrives: the kept chat must NOT resurface.
        cx.update(|cx| {
            let this = shell.read(cx);
            let mut table = this.vm.store().load_archive_table().unwrap();
            table.set_baseline(&alice, "2025-01-15T12:00:00Z");
            let resurfaces = table.apply_incoming_probe(
                &alice,
                "2025-01-16T09:00:00Z",
                &[postbox_core::archive::IncomingProbeMessage {
                    from_me: false,
                    is_reaction: false,
                    ts: "2025-01-16T09:00:00Z",
                }],
            );
            assert!(!resurfaces, "a kept chat never resurfaces on new messages");
            assert!(
                table.is_archived(&alice, false),
                "the kept chat is still archived after the probe"
            );
        });

        // The same probe DOES resurface a plainly archived chat, so the two differ.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                let bob = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
                this.vm.toggle_chat_archive(&bob);
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let this = shell.read(cx);
            let bob = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
            let mut table = this.vm.store().load_archive_table().unwrap();
            table.set_baseline(&bob, "2025-01-15T11:00:00Z");
            assert!(
                table.observe_local(&bob, "2025-01-16T09:00:00Z"),
                "a plain archive comes back when newer messages land"
            );
        });
    }

    #[gpui_kit::test]
    fn chat_menu_archive_archives_normally_and_offers_unarchive_in_the_archived_view(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell) = open_shell(cx);
        let alice = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        open_chat_menu(cx, handle, 0);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("chat-menu-archive", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let this = shell.read(cx);
            assert!(
                !this.vm.is_chat_kept_archived(&alice),
                "plain Archive does not keep the chat archived"
            );
            assert!(
                this.vm.archive_table().status(&alice, false).is_archived(),
                "plain Archive still archives the chat"
            );
        });

        // The archived view offers Unarchive for the same row.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.toggle_archived_only();
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.right_click("chat-row-0", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                menu_label(window, "chat-menu-archive"),
                "Unarchive",
                "the archived view offers Unarchive"
            );
            assert_eq!(
                menu_label(window, "chat-menu-archive-forever"),
                "Archive forever",
                "a plain archive can still be turned into a forever archive"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn chat_menu_pin_toggles_the_right_clicked_chat(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        let alice = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        open_chat_menu(cx, handle, 0);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("chat-menu-pin", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let this = shell.read(cx);
            assert!(this.vm.is_chat_pinned(&alice), "Pin chat to top pins it");
            assert!(this.chat_menu.is_none());
        });

        open_chat_menu(cx, handle, 0);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                menu_label(window, "chat-menu-pin"),
                "Unpin selected chat",
                "a pinned chat offers Unpin selected chat"
            );
            window.click("chat-menu-pin", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            assert!(
                !shell.read(cx).vm.is_chat_pinned(&alice),
                "Unpin selected chat unpins it"
            );
        });
    }

    #[gpui_kit::test]
    fn escape_and_outside_clicks_dismiss_the_chat_menu(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);

        // A click far from the menu dismisses it through the backdrop.
        open_chat_menu(cx, handle, 0);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("chat-context-menu").is_some());
            // Click a point far from the popover, inside the message column.
            let away = Point::new(px(900.0), px(120.0));
            window.pointer_down(away, MouseButton::Left, cx);
            window.pointer_up(away, MouseButton::Left, cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("chat-context-menu-backdrop").is_none(),
                "an outside click dismisses the chat menu"
            );
        })
        .unwrap();

        // `Esc` reaches the workspace whenever a modal owns the focus, and closes the menu then.
        open_chat_menu(cx, handle, 0);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("chat-context-menu").is_some());
            shell.update(cx, |this, cx| {
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("chat-context-menu-backdrop").is_none(),
                "Esc dismisses the chat menu"
            );
        })
        .unwrap();

        // Opening the command palette also drops the menu.
        open_chat_menu(cx, handle, 0);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("chat-context-menu").is_some());
            window.press("ctrl-k", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("chat-context-menu-backdrop").is_none(),
                "opening the palette dismisses the chat menu"
            );
        })
        .unwrap();
    }

    // --- PORU-62: right-click message menu -------------------------------------------------

    /// The seeded workspace plus, in Alice's chat, your own confirmed message, your own unsent
    /// `local:` row and a deleted message.
    fn message_menu_launch_ctx() -> PostboxLaunchContext {
        let mut ctx = seeded_launch_ctx();
        let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let template = ctx.store.get_message(&chat, "m1").unwrap().unwrap();
        for (id, ts, body, from_me, deleted) in [
            (
                "mine",
                "2025-01-15T12:01:00Z",
                "My confirmed message",
                true,
                false,
            ),
            (
                "local:unsent",
                "2025-01-15T12:02:00Z",
                "Still sending",
                true,
                false,
            ),
            ("gone", "2025-01-15T12:03:00Z", "", false, true),
        ] {
            let mut message = template.clone();
            message.msg_id = id.into();
            message.ts = ts.into();
            message.body = body.into();
            message.from_me = from_me;
            message.deleted = deleted;
            message.read_status = ReadStatus::Read;
            ctx.store.upsert_message(&message).unwrap();
        }
        ctx
    }

    /// Right-clicks the bubble that carries `msg_id`.
    fn right_click_message(
        cx: &mut TestAppContext,
        handle: WindowHandle<Root>,
        shell: &Entity<PostboxShell>,
        msg_id: &str,
    ) {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let ix = row_ix(shell.read(cx).vm.timeline_items(), msg_id);
            window.right_click(SharedString::from(format!("msg-bubble-{ix}")), cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// Clicks one message menu row.
    fn click_message_menu_item(cx: &mut TestAppContext, handle: WindowHandle<Root>, id: &str) {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id.to_owned(), cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn right_clicking_a_message_opens_its_menu_without_selecting_it(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell_with_ctx(cx, message_menu_launch_ctx());
        right_click_message(cx, handle, &shell, "m1");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let this = shell.read(cx);
            let menu = this.message_menu.as_ref().expect("menu open");
            assert_eq!(menu.msg_id, "m1");
            assert_eq!(
                this.vm.selected_message_idx(),
                None,
                "the menu never leaves a selection ring behind"
            );
            assert_eq!(
                [
                    "msg-menu-reply",
                    "msg-menu-react",
                    "msg-menu-copy",
                    "msg-menu-delete",
                    "msg-menu-timestamp",
                ]
                .map(|id| menu_label(window, id)),
                [
                    "Reply",
                    "React...",
                    "Copy",
                    "",
                    "Received Jan 15, 2025, 12:00",
                ],
                "an incoming message offers Reply, React and Copy, never Delete"
            );
            let card = window.find("message-context-menu").bounds();
            assert!(card.origin.x >= px(0.0) && card.origin.y >= px(0.0));
            assert!(card.right() <= px(1200.0) && card.bottom() <= px(800.0));
            assert!(
                f32::from(card.size.height) <= menu.estimated_height() + 1.0,
                "the clamp never underestimates the card: {card:?}"
            );
        })
        .unwrap();

        // `Esc` closes the menu before any other escape step.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert!(shell.read(cx).message_menu.is_none(), "Esc closes it"));

        // A left or a right click outside the card closes it through the backdrop.
        for button in [MouseButton::Left, MouseButton::Right] {
            right_click_message(cx, handle, &shell, "m1");
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("message-context-menu").is_some());
                // Empty sidebar space below the two chat rows.
                let away = Point::new(px(200.0), px(600.0));
                window.pointer_down(away, button, cx);
                window.pointer_up(away, button, cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                assert!(
                    window.try_find("message-context-menu-backdrop").is_none(),
                    "an outside {button:?} click closes the message menu"
                );
                assert_eq!(shell.read(cx).vm.selected_message_idx(), None);
            })
            .unwrap();
        }

        // A deleted message has nothing to act on, so it opens no menu.
        right_click_message(cx, handle, &shell, "gone");
        cx.update(|cx| assert!(shell.read(cx).message_menu.is_none()));
    }

    #[gpui_kit::test]
    fn message_menu_copy_copies_the_right_clicked_message(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell_with_ctx(cx, message_menu_launch_ctx());
        right_click_message(cx, handle, &shell, "mine");
        click_message_menu_item(cx, handle, "msg-menu-copy");

        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, "My confirmed message");
            let this = shell.read(cx);
            assert!(this.message_menu.is_none(), "Copy closes the menu");
            assert_eq!(this.vm.selected_message_idx(), None);
            assert_eq!(this.vm.status_notice(), Some("Message copied"));
        });
    }

    #[gpui_kit::test]
    fn message_menu_reply_and_react_target_the_right_clicked_message(cx: &mut TestAppContext) {
        use postbox_media::emoji::EmojiPickerMode;

        let (handle, shell) = open_shell_with_ctx(cx, message_menu_launch_ctx());
        let alice = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");

        right_click_message(cx, handle, &shell, "m1");
        click_message_menu_item(cx, handle, "msg-menu-reply");
        cx.update(|cx| {
            let this = shell.read(cx);
            assert_eq!(this.vm.reply_to_msg_id(), Some("m1"));
            assert_eq!(this.vm.focus(), FocusTarget::Composer);
            assert!(this.message_menu.is_none());
        });

        right_click_message(cx, handle, &shell, "mine");
        click_message_menu_item(cx, handle, "msg-menu-react");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let this = shell.read(cx);
            assert_eq!(
                this.vm.emoji_picker().unwrap().mode,
                EmojiPickerMode::React {
                    chat: alice.clone(),
                    msg_id: "mine".into(),
                }
            );
            assert!(this.message_menu.is_none());
            assert!(window.try_find("message-context-menu").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn message_menu_delete_shows_only_on_your_own_confirmed_messages(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell_with_ctx(cx, message_menu_launch_ctx());
        let alice = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");

        for msg_id in ["m1", "local:unsent"] {
            right_click_message(cx, handle, &shell, msg_id);
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("message-context-menu").is_some());
                assert!(
                    window.try_find("msg-menu-delete").is_none(),
                    "{msg_id} must not offer Delete"
                );
                shell.update(cx, |this, cx| this.close_message_menu(cx));
            })
            .unwrap();
            cx.run_until_parked();
        }

        right_click_message(cx, handle, &shell, "mine");
        cx.update(|cx| {
            shell.update(cx, |this, _| this.vm.take_emitted_sync_commands());
        });
        click_message_menu_item(cx, handle, "msg-menu-delete");
        cx.update(|cx| {
            let commands = shell.update(cx, |this, _| this.vm.take_emitted_sync_commands());
            assert_eq!(
                delete_targets(commands),
                vec![(alice.clone(), "mine".to_owned())]
            );
            assert!(shell.read(cx).message_menu.is_none());
        });
    }

    #[gpui_kit::test]
    fn message_menu_and_thread_header_copy_slack_links_for_slack_messages_only(
        cx: &mut TestAppContext,
    ) {
        let mut ctx = seeded_launch_ctx();
        let slack_chat = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        ctx.store
            .set_account_workspace_url(Provider::Slack, "T1", "https://acme.slack.com")
            .unwrap();
        let root_id = "1700000100.000100";
        let reply_id = "1700000101.000200";
        ctx.store
            .upsert_message(&Message {
                chat: slack_chat.clone(),
                msg_id: root_id.into(),
                sender_id: "U1".into(),
                sender_name: "Bob".into(),
                from_me: false,
                ts: "2025-01-15T11:10:00Z".into(),
                body: "Slack thread root".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();
        ctx.store
            .upsert_message(&Message {
                chat: slack_chat,
                msg_id: reply_id.into(),
                sender_id: "U2".into(),
                sender_name: "Carol".into(),
                from_me: false,
                ts: "2025-01-15T11:11:00Z".into(),
                body: "Slack thread reply".into(),
                reply_to_id: Some(root_id.into()),
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);

        // Non-Slack messages must never offer `Copy Slack link`.
        right_click_message(cx, handle, &shell, "m1");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("message-context-menu").is_some());
            assert!(window.try_find("msg-menu-copy-slack-link").is_none());
            shell.update(cx, |this, cx| this.close_message_menu(cx));
        })
        .unwrap();
        cx.run_until_parked();

        // Switch to the Slack chat and right-click the confirmed root message.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_index(1));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        right_click_message(cx, handle, &shell, root_id);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                menu_label(window, "msg-menu-copy-slack-link"),
                "Copy Slack link"
            );
        })
        .unwrap();
        click_message_menu_item(cx, handle, "msg-menu-copy-slack-link");
        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(
                clip,
                "https://acme.slack.com/archives/C-bob/p1700000100000100"
            );
            let this = shell.read(cx);
            assert!(this.message_menu.is_none());
            assert_eq!(this.vm.status_notice(), Some("Slack link copied"));
        });

        // Open the thread panel, right-click the reply, and click the header button.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.open_thread(root_id));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            let copy_btn = window.find("thread-copy-link-btn");
            assert_eq!(copy_btn.label(), Some("Copy Slack thread link"));
            let reply_ix = row_ix(
                &shell.read(cx).vm.thread_panel().unwrap().timeline_items,
                reply_id,
            );
            window.right_click(SharedString::from(format!("thread-bubble-{reply_ix}")), cx);
        })
        .unwrap();
        cx.run_until_parked();

        click_message_menu_item(cx, handle, "msg-menu-copy-slack-link");
        let expected_reply_url = concat!(
            "https://acme.slack.com/archives/C-bob/p1700000101000200",
            "?thread_ts=1700000100.000100&cid=C-bob"
        );
        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, expected_reply_url);
            assert_eq!(shell.read(cx).vm.status_notice(), Some("Slack link copied"));
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("thread-copy-link-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(
                clip,
                "https://acme.slack.com/archives/C-bob/p1700000100000100"
            );
            assert_eq!(shell.read(cx).vm.status_notice(), Some("Slack link copied"));
        });
    }

    fn assert_clipboard_has_png(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let item = cx
                .read_from_clipboard()
                .expect("clipboard should contain an image");
            let has_png = item.entries().iter().any(|entry| {
                matches!(
                    entry,
                    gpui_kit::ClipboardEntry::Image(img)
                        if img.format() == gpui_kit::ImageFormat::Png
                            && img.bytes().starts_with(b"\x89PNG\r\n\x1a\n")
                )
            });
            assert!(has_png, "expected PNG ClipboardEntry::Image, got {item:?}");
        });
    }

    /// PORU-70: right-clicking the lightbox never leaks to chat messages behind it, opens the
    /// lightbox menu instead, and copying via menu, toolbar, Ctrl+C or the chat message menu
    /// writes a valid PNG image to the clipboard.
    #[gpui_kit::test]
    fn lightbox_and_message_menu_copy_image_without_right_click_leak(cx: &mut TestAppContext) {
        let mut ctx = seeded_launch_ctx();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let photo_msg = lightbox_photo_message(&alice_key, "beach", "2025-01-15T13:00:00Z");
        ctx.store.upsert_message(&photo_msg).unwrap();
        let data_dir = unique_desktop_test_dir("poru70_copy_image");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pixels = vec![120u8; 64 * 48 * 4];
        let png = postbox_media::paste::encode_png(64, 48, &pixels).unwrap();
        let photo_path = data_dir.join("beach.png");
        std::fs::write(&photo_path, &png).unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                    chat: alice_key.clone(),
                    msg_id: "beach".into(),
                    path: photo_path.clone(),
                    mime_type: "image/png".into(),
                    sha256: "poru70-beach".into(),
                });
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        // 1. Text message right-click does not offer `Copy image`.
        right_click_message(cx, handle, &shell, "m1");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("message-context-menu").is_some());
            assert!(window.try_find("msg-menu-copy-image").is_none());
            shell.update(cx, |this, cx| this.close_message_menu(cx));
        })
        .unwrap();
        cx.run_until_parked();

        // 2. Downloaded image message offers `Copy image` and writes a PNG to the clipboard.
        right_click_message(cx, handle, &shell, "beach");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(menu_label(window, "msg-menu-copy-image"), "Copy image");
        })
        .unwrap();
        click_message_menu_item(cx, handle, "msg-menu-copy-image");
        assert_clipboard_has_png(cx);
        cx.update(|cx| {
            assert_eq!(shell.read(cx).vm.status_notice(), Some("Image copied"));
        });

        // 3. Opening the lightbox clears any open message menu and renders the Copy button.
        right_click_message(cx, handle, &shell, "m1");
        let decoded = postbox_media::decode::decode_image_bytes(&png, 1792, 1792, false).unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                let now = this.now_ms();
                assert!(this.vm.open_lightbox_for_message("beach", now));
                let key = crate::desktop_m3::lightbox_tex_key("beach", &photo_path);
                assert!(
                    this.gpu_textures
                        .ensure_decoded_inserted(&key, &decoded, window, cx)
                        .is_some()
                );
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("lightbox-overlay").is_some());
            assert!(window.try_find("message-context-menu").is_none());
            assert_eq!(window.find("lightbox-copy").label(), Some("Copy"));
        })
        .unwrap();
        cx.run_until_parked();

        // 4. Right-clicking inside the lightbox opens `lightbox-context-menu`, never the chat
        // message menu behind it, and the first `Esc` closes only the menu.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.right_click("lightbox-image", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("message-context-menu").is_none());
            assert!(window.try_find("lightbox-context-menu").is_some());
            assert_eq!(menu_label(window, "lightbox-menu-copy"), "Copy image");
            assert_eq!(menu_label(window, "lightbox-menu-download"), "Download");
            assert_eq!(
                menu_label(window, "lightbox-menu-open-external"),
                "Open externally"
            );
            assert!(window.try_find("lightbox-menu-copy-slack-link").is_none());
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("lightbox-context-menu").is_none());
            assert!(window.try_find("lightbox-overlay").is_some());
        })
        .unwrap();

        // 5. Clicking `lightbox-menu-copy` writes the PNG image to clipboard.
        cx.update(|cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("sentinel".into()));
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.right_click("lightbox-stage", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("lightbox-menu-copy", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_clipboard_has_png(cx);
        cx.update(|cx| {
            let lb = shell.read(cx).vm.lightbox().expect("lightbox open");
            assert_eq!(lb.notice.as_deref(), Some("Image copied"));
            assert!(shell.read(cx).lightbox_menu.is_none());
        });

        // 6. Clicking `lightbox-copy` in the toolbar writes the PNG image to clipboard.
        cx.update(|cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("sentinel".into()));
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("lightbox-copy", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_clipboard_has_png(cx);

        // 7. Pressing `Ctrl+C` while the lightbox is open writes the PNG image to clipboard.
        cx.update(|cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("sentinel".into()));
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-c", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_clipboard_has_png(cx);

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn slack_figma_message_renders_clean_link_and_copies_clean_url(cx: &mut TestAppContext) {
        let mut ctx = seeded_launch_ctx();
        let slack_chat = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        let raw_figma = concat!(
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
        let msg_id = "1700000200.000100";
        ctx.store
            .upsert_message(&Message {
                chat: slack_chat,
                msg_id: msg_id.into(),
                sender_id: "U3".into(),
                sender_name: "Franziska".into(),
                from_me: false,
                ts: "2025-01-15T11:12:00Z".into(),
                body: raw_figma.into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);

        // Messages without URLs must not offer `Copy link`.
        right_click_message(cx, handle, &shell, "m1");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("msg-menu-copy-url").is_none());
            shell.update(cx, |this, cx| this.close_message_menu(cx));
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_index(1));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            let ix = row_ix(shell.read(cx).vm.timeline_items(), msg_id);
            // The link flows inside its paragraph line, which shows only the clean label.
            let line_id = format!("msg-md-{ix}-0-0");
            let shown = line_text(window, &line_id);
            assert!(shown.starts_with("figma.com/design/"), "{shown}");
            assert!(!shown.contains('<') && !shown.contains("&amp;"), "{shown}");
            // A press on the first glyph lands on the link.
            window.click_at(line_id, gpui_kit::point(px(4.0), px(4.0)), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some(expected_url));

        right_click_message(cx, handle, &shell, msg_id);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(menu_label(window, "msg-menu-copy-url"), "Copy link");
        })
        .unwrap();
        click_message_menu_item(cx, handle, "msg-menu-copy-url");
        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, expected_url);
            assert_eq!(shell.read(cx).vm.status_notice(), Some("Link copied"));
        });

        right_click_message(cx, handle, &shell, msg_id);
        click_message_menu_item(cx, handle, "msg-menu-copy");
        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, expected_url);
            assert_eq!(shell.read(cx).vm.status_notice(), Some("Message copied"));
        });
    }

    #[gpui_kit::test]
    fn dragging_across_message_text_selects_substring_and_ctrl_c_copies_it(
        cx: &mut TestAppContext,
    ) {
        let mut ctx = seeded_launch_ctx();
        let alice = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let full_body = "Alpha Bravo Charlie Delta Echo";
        ctx.store
            .upsert_message(&Message {
                chat: alice,
                msg_id: "sel-1".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-15T12:05:00Z".into(),
                body: full_body.into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        let selected = cx
            .update_window(handle.into(), |_, window, cx| {
                shell.update(cx, |this, cx| {
                    this.vm.set_focus(FocusTarget::MessageList);
                    this.sync_after_vm_change(window, cx);
                });
                window.render_frame(cx);
                let ix = row_ix(shell.read(cx).vm.timeline_items(), "sel-1");
                let body = window.find(format!("msg-body-{ix}")).bounds();
                let start = Point::new(body.origin.x + px(2.0), body.center().y);
                let end = Point::new(
                    body.origin.x + px(f32::from(body.size.width) * 0.35),
                    body.center().y,
                );
                window.pointer_down(start, MouseButton::Left, cx);
                window.pointer_move(end, Some(MouseButton::Left), cx);
                window.pointer_up(end, MouseButton::Left, cx);
                window.render_frame(cx);
                let text = gpui_kit::base::TextSelection::selected_text(window, cx);
                assert!(
                    !text.is_empty(),
                    "drag must select text from SelectableText"
                );
                assert_ne!(text, full_body, "drag must select a substring, not all");
                assert!(
                    full_body.contains(&text),
                    "selected {text:?} should come from {full_body:?}"
                );
                window.press("ctrl-c", cx);
                text
            })
            .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, selected);
            assert_eq!(shell.read(cx).vm.status_notice(), Some("Selection copied"));
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(String::new()));
        });

        right_click_message(cx, handle, &shell, "sel-1");
        click_message_menu_item(cx, handle, "msg-menu-copy");
        cx.update(|cx| {
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, selected);
            assert_eq!(shell.read(cx).vm.status_notice(), Some("Selection copied"));
        });
    }

    #[gpui_kit::test]
    fn ctrl_shift_e_archives_the_selected_chat_forever(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell(cx);
        let alice = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_index(0));
                this.vm.set_focus(FocusTarget::ChatList);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.press("ctrl-shift-e", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let this = shell.read(cx);
            assert!(
                this.vm.is_chat_kept_archived(&alice),
                "Ctrl+Shift+E keeps the selected chat archived"
            );
            assert!(
                !this.vm.chats().iter().any(|c| c.key == alice),
                "Ctrl+Shift+E removes the chat from the active inbox list"
            );
        });
    }

    #[gpui_kit::test]
    fn a_manual_check_of_a_staged_update_reuses_the_download(cx: &mut TestAppContext) {
        let (install_dir, _live) = install_fixture("update_manual");
        let data_dir = unique_desktop_test_dir("update_manual_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let archive = b"release to stage once".to_vec();
        let source = std::sync::Arc::new(FixedRelease {
            manifest: release_manifest("v0.2.0", &archive),
            archive: archive.clone(),
            downloads: std::sync::atomic::AtomicUsize::new(0),
            checks: std::sync::atomic::AtomicUsize::new(0),
        });
        let launch_ctx = update_launch_ctx(&data_dir, source.clone());
        let (handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("update-ready-later", cx);
        })
        .unwrap();
        cx.run_until_parked();

        // `Ctrl+K` asks for a check: the staged version is surfaced, not downloaded again.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, true));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        cx.update(|cx| {
            let this = shell.read(cx);
            assert!(this.vm.update_prompt().is_some(), "the card is back");
            assert_eq!(this.vm.m7().update_phase, crate::m7::UpdatePhase::Ready);
        });
        assert_eq!(
            source.downloads.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the staged bytes are reused instead of downloaded twice"
        );

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn a_newer_release_after_a_dismissed_one_is_fetched_and_shown(cx: &mut TestAppContext) {
        let (install_dir, live) = install_fixture("update_newer_tag");
        let data_dir = unique_desktop_test_dir("update_newer_tag_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let older = b"release archive 109".to_vec();
        let newer = b"release archive 111".to_vec();
        let source = std::sync::Arc::new(MovingRelease::new("v0.1.109", &older));
        let launch_ctx = update_launch_ctx(&data_dir, source.clone());
        let (handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        // 109 is staged, then dismissed with Later.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("update-ready-later", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            source.downloads(),
            1,
            "the first release was downloaded once"
        );

        // 111 ships. A manual check must reach GitHub instead of trusting the staged 109.
        source.publish("v0.1.111", &newer);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, true));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        cx.update(|cx| {
            let this = shell.read(cx);
            assert_eq!(
                this.vm.m7().staged_tag(),
                Some("v0.1.111"),
                "the newer release replaced the staged one"
            );
            assert_eq!(this.vm.m7().update_phase, crate::m7::UpdatePhase::Ready);
            assert_eq!(
                this.vm.update_prompt().map(|p| p.headline()),
                Some("Postbox v0.1.111 is ready".to_owned()),
                "the card offers the newer tag"
            );
            assert_eq!(
                this.staged_update.as_ref().map(|s| s.tag.as_str()),
                Some("v0.1.111"),
                "the shell holds the newer staged release, not the dismissed one"
            );
        });
        assert_eq!(source.downloads(), 2, "the newer archive was downloaded");
        assert_eq!(
            std::fs::read(install_dir.join("postbox-windows-x64.zip.staged")).unwrap(),
            newer,
            "the staged archive holds the newer release, not the dismissed one"
        );
        assert_eq!(
            std::fs::read(install_dir.join("postbox.exe.staged.exe")).unwrap(),
            newer,
            "and so does the pending executable"
        );
        assert_eq!(
            std::fs::read(&live).unwrap(),
            b"installed build",
            "the running binary is untouched"
        );
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("update-ready-card").is_some(),
                "the newer release brings the card back"
            );
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn a_background_check_never_downloads_the_same_staged_tag_again(cx: &mut TestAppContext) {
        let (install_dir, _live) = install_fixture("update_no_redownload");
        let data_dir = unique_desktop_test_dir("update_no_redownload_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let archive = b"the only release".to_vec();
        let source = std::sync::Arc::new(MovingRelease::new("v0.2.0", &archive));
        let launch_ctx = update_launch_ctx(&data_dir, source.clone());
        let (handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("update-ready-later", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(source.downloads(), 1);

        // The next 2 minute tick sees the same tag: it must not move 12.8 MB again, and a
        // dismissed card stays dismissed.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        assert_eq!(
            source.downloads(),
            1,
            "the same tag is never downloaded twice"
        );
        cx.update(|cx| {
            let this = shell.read(cx);
            assert_eq!(this.vm.m7().update_phase, crate::m7::UpdatePhase::Ready);
            assert!(
                this.vm.update_prompt().is_none(),
                "a background tick does not un-dismiss the card"
            );
            assert!(this.vm.m7().update_note.is_none(), "and never nags");
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("update-ready-card").is_none(),
                "the dismissed card stays hidden"
            );
        })
        .unwrap();

        let log = std::fs::read_to_string(data_dir.join("updater.log")).unwrap();
        assert!(
            log.contains("check manual=false current=0.1.0 -> already_staged"),
            "{log}"
        );

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn a_failed_manual_check_shows_a_visible_error_card(cx: &mut TestAppContext) {
        let (install_dir, _live) = install_fixture("update_error_card");
        let data_dir = unique_desktop_test_dir("update_error_card_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let source = std::sync::Arc::new(OfflineRelease {
            attempts: std::sync::atomic::AtomicUsize::new(0),
        });
        let launch_ctx = update_launch_ctx(&data_dir, source);
        let (handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, true));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let card = window
                .try_find("status-card-update-error")
                .expect("a failed manual check cards on screen");
            assert_eq!(card.label(), Some("Update failed"));
            let note = window
                .find("status-card-note-update-error")
                .label()
                .unwrap_or_default()
                .to_owned();
            assert!(
                note.contains("dns lookup failed"),
                "the card shows the real reason, got {note:?}"
            );
        })
        .unwrap();
        cx.update(|cx| {
            let card = shell
                .read(cx)
                .vm
                .status_card()
                .cloned()
                .expect("the card is state, not just paint");
            assert_eq!(card.id, "update-error");
            assert!(card.is_error(), "it draws in the destructive colour");
            assert!(card.note.contains("dns lookup failed"), "{}", card.note);
        });

        let log = std::fs::read_to_string(data_dir.join("updater.log")).unwrap();
        assert!(
            log.contains("check manual=true current=0.1.0 -> failed(dns lookup failed)"),
            "{log}"
        );

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn a_manual_check_with_nothing_newer_says_so_on_screen(cx: &mut TestAppContext) {
        let (install_dir, _live) = install_fixture("update_uptodate_card");
        let data_dir = unique_desktop_test_dir("update_uptodate_card_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let archive = b"already installed".to_vec();
        let source = std::sync::Arc::new(MovingRelease::new("v0.0.1", &archive));
        let launch_ctx = update_launch_ctx(&data_dir, source);
        let (handle, shell, _recorder) = open_update_shell(cx, launch_ctx, install_dir.clone());
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, true));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let card = window
                .try_find("status-card-update-status")
                .expect("an up-to-date manual check says so");
            assert_eq!(card.label(), Some("Postbox is up to date"));
            let note = window
                .find("status-card-note-update-status")
                .label()
                .unwrap_or_default()
                .to_owned();
            assert!(
                note.contains("newest version"),
                "the card says the build is current, got {note:?}"
            );
        })
        .unwrap();
        cx.update(|cx| {
            let card = shell.read(cx).vm.status_card().cloned().unwrap();
            assert!(!card.is_error(), "nothing failed, so no destructive border");
            assert!(card.note.contains("newest version"), "{}", card.note);
        });

        let log = std::fs::read_to_string(data_dir.join("updater.log")).unwrap();
        assert!(
            log.contains("check manual=true current=0.1.0 -> up_to_date"),
            "{log}"
        );

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[gpui_kit::test]
    fn a_relaunch_that_fails_shows_a_visible_error_card(cx: &mut TestAppContext) {
        let (install_dir, live) = install_fixture("update_relaunch_error");
        let data_dir = unique_desktop_test_dir("update_relaunch_error_data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let archive = b"a build that will not start".to_vec();
        let source = std::sync::Arc::new(FixedRelease {
            manifest: release_manifest("v0.2.0", &archive),
            archive: archive.clone(),
            downloads: std::sync::atomic::AtomicUsize::new(0),
            checks: std::sync::atomic::AtomicUsize::new(0),
        });
        let launch_ctx = update_launch_ctx(&data_dir, source);
        let relauncher = std::sync::Arc::new(RecordingRelauncher::default());
        relauncher.fail_with("process creation was denied");
        let (handle, shell, _recorder) =
            open_update_shell_with_relauncher(cx, launch_ctx, install_dir.clone(), relauncher);
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| this.start_update_cycle(cx, false));
        })
        .unwrap();
        settle_update_cycle(cx, &shell);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("update-ready-restart", cx);
        })
        .unwrap();
        cx.run_until_parked();

        // The install itself succeeded; only the relaunch failed, and the user must see it.
        assert_eq!(std::fs::read(&live).unwrap(), archive);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let card = window
                .try_find("status-card-update-error")
                .expect("a failed relaunch is not just a status line");
            assert_eq!(card.label(), Some("Update failed"));
            let note = window
                .find("status-card-note-update-error")
                .label()
                .unwrap_or_default()
                .to_owned();
            assert!(
                note.contains("process creation was denied"),
                "the card reports the real relaunch error, got {note:?}"
            );
        })
        .unwrap();
        cx.update(|cx| {
            let card = shell.read(cx).vm.status_card().cloned().unwrap();
            assert_eq!(card.id, "update-error");
            assert!(
                card.note.contains("process creation was denied"),
                "{}",
                card.note
            );
        });

        let log = std::fs::read_to_string(data_dir.join("updater.log")).unwrap();
        assert!(
            log.contains("relaunch -> failed(") && log.contains("process creation was denied"),
            "{log}"
        );

        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    /// A WhatsApp chat holding one news digest: long paragraphs, blank lines and links, like
    /// the PORU-42 screenshot.
    fn whatsapp_long_links_launch_ctx() -> (PostboxLaunchContext, ChatKey) {
        let mut ctx = seeded_launch_ctx();
        let chat = Chat {
            key: ChatKey::new(Provider::Whatsapp, "main", "news@s.whatsapp.net"),
            title: "News digest".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2026-11-30T08:00:00Z".into(),
            last_msg_preview: "Morning news".into(),
            avatar_hash: None,
        };
        ctx.store.upsert_chat(&chat, 300).unwrap();
        let body = "Morning news, 30 November\n\n\
            1. The city council approved the new tram line through the old town after a long \
            debate that ran well past midnight, with the final vote split along party lines and \
            construction now due to start in spring \
            https://news.example.com/2026/11/30/council-approves-tram-line and more details at \
            https://news.example.com/live\n\n\
            2. Weather: a cold front moves in from the north tonight, bringing snow to the hills \
            and strong winds along the coast, so drivers should allow extra time tomorrow \
            morning and check https://weather.example.com/alerts before setting off.\n\
            3. Short item without a link.";
        ctx.store
            .upsert_message(&Message {
                chat: chat.key.clone(),
                msg_id: "news-1".into(),
                sender_id: "news".into(),
                sender_name: "News".into(),
                from_me: false,
                ts: "2026-11-30T08:00:00Z".into(),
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
            })
            .unwrap();
        (ctx, chat.key)
    }

    #[gpui_kit::test]
    fn long_whatsapp_text_with_links_wraps_inside_the_bubble(cx: &mut TestAppContext) {
        let (ctx, chat) = whatsapp_long_links_launch_ctx();
        let (handle, shell) = open_shell_with_ctx_at_width(cx, ctx, 1600.0);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&chat);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);

            let (bubble_left, bubble_right, _) = edges(window, "msg-bubble-1");
            assert!(
                bubble_right - bubble_left <= 620.5,
                "the bubble is {}px wide, past its 620px cap",
                bubble_right - bubble_left
            );
            let (_, body_right, _) = edges(window, "msg-body-1");
            assert!(
                body_right <= bubble_right + 1.0,
                "the body ends at {body_right}px, past the {bubble_right}px bubble edge"
            );

            let inside = window.within("msg-bubble-1").elements();
            let texts = inside
                .iter()
                .filter(|el| format!("{:?}", el.path()).contains("msg-text-news-1-"))
                .count();
            let links = inside
                .iter()
                .filter(|el| format!("{:?}", el.path()).contains("msg-link-news-1-"))
                .count();
            assert!(
                texts >= 4,
                "expected the paragraph runs inside the bubble, got {texts}"
            );
            assert_eq!(links, 3, "every URL stays its own clickable span");
            for el in &inside {
                let left: f32 = el.bounds().origin.x.into();
                let right = left + f32::from(el.bounds().size.width);
                assert!(
                    right <= bubble_right + 1.0,
                    "{:?} ends at {right}px, past the {bubble_right}px bubble edge",
                    el.path()
                );
                assert!(
                    left >= bubble_left - 1.0,
                    "{:?} starts at {left}px, before the {bubble_left}px bubble edge",
                    el.path()
                );
            }
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("msg-link-news-1-1", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://news.example.com/2026/11/30/council-approves-tram-line"),
            "a wrapped link still opens on click"
        );
    }

    #[gpui_kit::test]
    fn message_links_render_as_blue_clickable_spans(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell_with_ctx(cx, seeded_launch_ctx_with_links());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("msg-link-link-1-1").is_some(),
                "a message body URL still renders as its own clickable span"
            );
            window.click("msg-link-link-1-1", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://www.instagram.com/reel/Cxyz123/"),
            "clicking an inline link opens it in the browser"
        );
        // The link color is the approved accessible blue, checked against the bubble.
        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            let p = crate::theme::ShadcnPalette::for_choice(vm.theme());
            assert_eq!(p.link, crate::theme::LINK_ON_DARK);
            assert!(
                crate::theme::contrast_ratio(p.link_color(p.bubble_incoming), p.bubble_incoming)
                    >= 4.5
            );
        });
    }

    #[gpui_kit::test]
    fn ctrl_o_from_the_composer_opens_the_open_palette_and_enter_opens_the_link(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell) = open_shell_with_ctx(cx, seeded_launch_ctx_with_links());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                this.vm.set_focus(FocusTarget::Composer);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.press("ctrl-o", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert!(
                vm.palette_open(),
                "Ctrl+O opens the palette from the composer"
            );
            assert_eq!(vm.palette_mode(), PaletteMode::Links);
            assert_eq!(vm.palette_placeholder(), "Filter links & attachments...");
            let labels: Vec<&str> = vm
                .palette_entries()
                .iter()
                .map(|e| e.label.as_str())
                .collect();
            assert!(
                labels.contains(&"https://www.instagram.com/reel/Cxyz123/"),
                "links from every message are listed, got {labels:?}"
            );
            assert!(labels.contains(&"https://postbox.example/docs?knvt=MWdqcz=="));
            assert!(labels.contains(&"https://www.hetzner.com/support"));
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("open-palette-header").is_some());
            window.input("hetzner", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert_eq!(vm.palette_entries().len(), 1);
            assert_eq!(
                vm.palette_entries()[0].label,
                "https://www.hetzner.com/support"
            );
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert!(!vm.palette_open(), "Enter closes the Open palette");
            assert_eq!(
                vm.status_notice(),
                Some("Opened https://www.hetzner.com/support")
            );
        });
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://www.hetzner.com/support"),
            "Enter hands the URL to the browser"
        );
    }

    #[gpui_kit::test]
    fn ctrl_o_escape_closes_without_opening_anything(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell_with_ctx(cx, seeded_launch_ctx_with_links());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-o", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("open-palette-header").is_some());
            window.press("ctrl-j", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert_eq!(vm.palette_selected_index(), 1);
            assert!(vm.palette_open());
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-k", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(shell.read(cx).view_model().palette_selected_index(), 0);
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert!(!vm.palette_open());
            assert!(vm.status_notice().is_none());
        });
    }

    #[gpui_kit::test]
    fn bare_j_and_k_in_ctrl_k_palette_do_not_hijack_typing(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell_with_ctx(cx, seeded_launch_ctx_with_links());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-k", cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Ctrl+J and Ctrl+K navigate the palette list without stealing bare letters.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-j", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(shell.read(cx).view_model().palette_selected_index(), 1);
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-k", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(shell.read(cx).view_model().palette_selected_index(), 0);
        });

        // Pressing bare `k` and `j` types straight into the search box instead of navigating.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            for key in ["k", "a", "r", "i", "n", "j"] {
                window.press(key, cx);
            }
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let vm = shell.read(cx).view_model();
            assert!(vm.palette_open());
            assert_eq!(vm.palette_query(), "karinj");
            assert_eq!(vm.palette_selected_index(), 0);
        });
    }

    /// Seeded shell with one Slack channel plus the geometry a flat timeline is checked against.
    fn slack_message_launch_ctx() -> (PostboxLaunchContext, ChatKey, ChatKey) {
        let mut ctx = seeded_launch_ctx();
        let channel = Chat {
            key: ChatKey::new(Provider::Slack, "T1", "slack:T1:C-team"),
            title: "# team-hearts".into(),
            is_group: true,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2026-11-28T15:38:00Z".into(),
            last_msg_preview: "Daily".into(),
            avatar_hash: None,
        };
        let dm = Chat {
            key: ChatKey::new(Provider::Slack, "T1", "slack:T1:C-zulal"),
            title: "Zulal".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2026-11-25T16:05:00Z".into(),
            last_msg_preview: "shorts".into(),
            avatar_hash: None,
        };
        ctx.store.upsert_chat(&channel, 200).unwrap();
        ctx.store.upsert_chat(&dm, 150).unwrap();
        ctx.store
            .upsert_message(&Message {
                chat: channel.key.clone(),
                msg_id: "2000.1".into(),
                sender_id: "B9".into(),
                sender_name: "inne Growth Bot".into(),
                from_me: false,
                ts: "2026-11-28T15:38:00Z".into(),
                body: "*Key points: GATE Weekly* <!here> FYI :rocket:\n> TRAFFIC *1,287* sessions\n• 22 creators on TikTok\nsee <mailto:eirini@inne.io|eirini@inne.io>".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![Reaction {
                    emoji: ":rocket:".into(),
                    count: 2,
                    from_me: false,
                    senders: vec!["Paul Belaj".into(), "Markus Dallapiazza".into()],
                }],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();
        ctx.store
            .upsert_message(&Message {
                chat: dm.key.clone(),
                msg_id: "2100.1".into(),
                sender_id: "U2".into(),
                sender_name: "Zulal".into(),
                from_me: false,
                ts: "2026-11-25T16:05:00Z".into(),
                body: "I think there are no long horizontal videos yet".into(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();
        let channel_key = channel.key.clone();
        let dm_key = dm.key.clone();
        (ctx, channel_key, dm_key)
    }

    /// The text a rendered mrkdwn line reports, without its zero-width wrap hints.
    fn line_text(window: &gpui_kit::Window, id: &str) -> String {
        let line = window.find(id.to_owned());
        line.label().unwrap_or_default().replace('\u{200B}', "")
    }

    /// Left edge, right edge and height of a rendered element, in window pixels.
    fn edges(window: &mut gpui_kit::Window, id: impl Into<gpui_kit::ElementId>) -> (f32, f32, f32) {
        let bounds = window.find(id).bounds();
        let left: f32 = bounds.origin.x.into();
        let right = left + f32::from(bounds.size.width);
        (left, right, f32::from(bounds.size.height))
    }

    #[gpui_kit::test]
    fn slack_rows_render_flat_on_one_gutter_with_a_readable_date(cx: &mut TestAppContext) {
        let (ctx, channel, _dm) = slack_message_launch_ctx();
        // A wide window, so the main pane is wider than the chat column and the row can show
        // whether it centres or stretches.
        let (handle, shell) = open_shell_with_ctx_at_width(cx, ctx, 1600.0);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&channel);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);

            // The divider names a calendar day, never the raw ISO string.
            let label = match &shell.read(cx).vm.timeline_items()[0] {
                TimelineItem::DateDivider { date_label } => date_label.clone(),
                other => panic!("expected a date divider, got {other:?}"),
            };
            assert!(!label.contains('-'), "{label} still looks like an ISO day");
            assert!(label.contains("Nov 2"), "{label}");
            assert!(window.try_find("msg-date-0").is_some());

            // A Slack row shares the composer's centred 920px column instead of running the
            // full pane width.
            let (pane_left, pane_right, _) = edges(window, "chat-main-column");
            assert!(
                pane_right - pane_left > CHAT_COLUMN_MAX_WIDTH_PX,
                "the pane is {}px wide, too narrow to tell a centred row from a full one",
                pane_right - pane_left
            );
            let (row_left, row_right, _) = edges(window, "msg-bubble-1");
            let (composer_left, composer_right, _) = edges(window, "composer-container");
            assert!(
                (row_left - composer_left).abs() < 1.5,
                "row starts at {row_left}px, the composer at {composer_left}px"
            );
            assert!(
                (row_right - composer_right).abs() < 1.5,
                "row ends at {row_right}px, the composer at {composer_right}px"
            );
            assert!(
                (row_right - row_left - (composer_right - composer_left)).abs() < 1.5,
                "row is {}px wide, the composer is {}px wide",
                row_right - row_left,
                composer_right - composer_left
            );
            assert!(
                row_right - row_left <= CHAT_COLUMN_MAX_WIDTH_PX
                    && row_right - row_left >= CHAT_COLUMN_MAX_WIDTH_PX - 40.0,
                "row is {}px wide, expected between {} and {CHAT_COLUMN_MAX_WIDTH_PX}",
                row_right - row_left,
                CHAT_COLUMN_MAX_WIDTH_PX - 40.0
            );
            assert!(
                row_right < pane_right - 100.0,
                "row ends at {row_right}px, near the {pane_right}px pane edge"
            );
            let (avatar_left, avatar_right, avatar_height) = edges(window, "msg-sender-avatar-1");
            assert!(
                (avatar_left - row_left).abs() < 1.0,
                "avatar starts at {avatar_left}px, expected the row edge at {row_left}px"
            );
            assert!(
                (avatar_right - avatar_left - SLACK_AVATAR_PX).abs() < 1.0,
                "avatar is {}px wide, expected {SLACK_AVATAR_PX}px",
                avatar_right - avatar_left
            );
            assert!(
                (avatar_height - SLACK_AVATAR_PX).abs() < 1.0,
                "avatar is {avatar_height}px tall, expected {SLACK_AVATAR_PX}px"
            );
            assert!(
                row_right > avatar_right + 200.0,
                "the message column should run wide, row ends at {row_right}px"
            );
            // The body sits on the text column beside the avatar, never under it.
            let (body_left, _, _) = edges(window, "msg-md-1-0-0");
            assert!(
                body_left > avatar_right,
                "body text starts at {body_left}px, inside the avatar column"
            );
            // The time sits right beside the sender name and badge, never out at the far edge.
            let (_, name_right, _) = edges(window, "msg-sender-name-1");
            let (time_left, time_right, _) = edges(window, "msg-time-1");
            assert!(
                time_left > name_right && time_left - name_right < 80.0,
                "the time starts {}px after the name",
                time_left - name_right
            );
            assert!(
                time_right < row_right - 200.0,
                "the time ends at {time_right}px, near the {row_right}px row edge"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn slack_mrkdwn_bodies_paint_styled_parts_and_leak_no_raw_tokens(cx: &mut TestAppContext) {
        let (ctx, channel, _dm) = slack_message_launch_ctx();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&channel);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);

            // Each line is one flowing run: the here-mention, the bold heading and the mailto
            // label sit inside their line's text, with no raw token or marker left.
            for (id, expected) in [
                ("msg-md-1-0-0", "Key points: GATE Weekly @here FYI 🚀"),
                ("msg-md-1-1-0", "TRAFFIC 1,287 sessions"),
                ("msg-md-1-2-0", "22 creators on TikTok"),
                ("msg-md-1-3-0", "see eirini@inne.io"),
            ] {
                assert_eq!(line_text(window, id), expected);
            }
            // No span renders as a separate element that could wrap onto its own line.
            assert!(window.try_find("msg-md-1-0-0-2").is_none());
            // The rocket reaction is a chip with its Unicode emoji.
            assert!(
                window.try_find("msg-react-1-0").is_some(),
                "the rocket reaction should render as a chip"
            );

            // The chip carries the Unicode emoji, not the raw shortcode.
            let chip = window.find("msg-react-1-0");
            assert!(
                chip.label().is_none_or(|label| !label.contains(":rocket:")),
                "the reaction chip still shows the raw shortcode"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn hovering_a_reaction_chip_lists_who_reacted(cx: &mut TestAppContext) {
        let (ctx, channel, _dm) = slack_message_launch_ctx();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&channel);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.hover("msg-react-1-0", cx);
            window.render_frame(cx);
            assert!(window.try_find("reaction-tooltip").is_none());
        })
        .unwrap();
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // `:rocket:` and two names, 16px each, plus the card's padding: nothing wrapped.
            let (_, _, height) = edges(window, "reaction-tooltip");
            assert!(height > 56.0, "the tooltip is {height}px tall");
            assert!(height < 80.0, "the tooltip is {height}px tall");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn hovering_a_reaction_chip_without_names_shows_its_shortcode(cx: &mut TestAppContext) {
        let (ctx, channel) = slack_grouped_launch_ctx();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&channel);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.hover("msg-react-1-0", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let (_, _, height) = edges(window, "reaction-tooltip");
            assert!(height < 40.0, "the tooltip is {height}px tall");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn hovering_an_emoji_picker_cell_shows_its_shortcode(cx: &mut TestAppContext) {
        let (handle, shell) = open_shell_with_ctx(cx, seeded_launch_ctx());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                assert!(this.vm.open_insert_emoji_picker());
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.hover("emoji-cell-0", cx);
            window.render_frame(cx);
            assert!(window.try_find("emoji-shortcode-tooltip").is_none());
        })
        .unwrap();
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // `:thumbsup:` over `thumbs up` is about 46px; one wrapped line would pass 56px.
            let (_, _, height) = edges(window, "emoji-shortcode-tooltip");
            assert!(height < 56.0, "the tooltip is {height}px tall");
        })
        .unwrap();
    }

    /// One Slack message in the geometry fixture below.
    #[allow(clippy::too_many_arguments)]
    fn slack_grid_message(
        chat: &ChatKey,
        msg_id: &str,
        sender_id: &str,
        sender_name: &str,
        ts: &str,
        body: &str,
        reply_to_id: Option<&str>,
        reply_broadcast: bool,
        reactions: Vec<Reaction>,
    ) -> Message {
        Message {
            chat: chat.clone(),
            msg_id: msg_id.into(),
            sender_id: sender_id.into(),
            sender_name: sender_name.into(),
            from_me: false,
            ts: ts.into(),
            body: body.into(),
            reply_to_id: reply_to_id.map(str::to_owned),
            reply_broadcast,
            media_kind: None,
            mime_type: None,
            filename: None,
            file_size: None,
            reactions,
            read_status: ReadStatus::None,
            deleted: false,
        }
    }

    /// One Slack channel with an ungrouped head, a grouped line that owns a thread, and a
    /// broadcast reply, so every strip hangs off the same text column.
    fn slack_grouped_launch_ctx() -> (PostboxLaunchContext, ChatKey) {
        let mut ctx = seeded_launch_ctx();
        let channel = Chat {
            key: ChatKey::new(Provider::Slack, "T1", "slack:T1:C-grid"),
            title: "#gridlines".into(),
            is_group: true,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2026-11-28T10:03:00Z".into(),
            last_msg_preview: "Broadcast note".into(),
            avatar_hash: None,
        };
        ctx.store.upsert_chat(&channel, 300).unwrap();
        ctx.store
            .upsert_message(&slack_grid_message(
                &channel.key,
                "4000.1",
                "U1",
                "Zulal",
                "2026-11-28T10:00:00Z",
                "First line of the group",
                None,
                false,
                vec![Reaction {
                    emoji: ":rocket:".into(),
                    count: 2,
                    from_me: false,
                    senders: Vec::new(),
                }],
            ))
            .unwrap();
        ctx.store
            .upsert_message(&slack_grid_message(
                &channel.key,
                "4000.2",
                "U1",
                "Zulal",
                "2026-11-28T10:01:00Z",
                "Grouped body text",
                None,
                false,
                vec![],
            ))
            .unwrap();
        ctx.store
            .upsert_message(&slack_grid_message(
                &channel.key,
                "4000.3",
                "U2",
                "Eirini",
                "2026-11-28T10:02:00Z",
                "Folded reply text",
                Some("4000.2"),
                false,
                vec![],
            ))
            .unwrap();
        ctx.store
            .upsert_message(&slack_grid_message(
                &channel.key,
                "4000.4",
                "U3",
                "Inne Bot",
                "2026-11-28T10:03:00Z",
                "Broadcast note",
                Some("4000.1"),
                true,
                vec![],
            ))
            .unwrap();
        let key = channel.key;
        (ctx, key)
    }

    #[gpui_kit::test]
    fn slack_grouped_and_strip_rows_share_the_text_column(cx: &mut TestAppContext) {
        let (ctx, channel) = slack_grouped_launch_ctx();
        // A wide window, so the rows sit inside the centred column rather than the pane.
        let (handle, shell) = open_shell_with_ctx_at_width(cx, ctx, 1600.0);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&channel);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);

            // Every Slack line hangs off the bubble's own text column inside the centred row.
            let (row_left, row_right, _) = edges(window, "msg-bubble-1");
            let (composer_left, composer_right, _) = edges(window, "composer-container");
            assert!(
                (row_left - composer_left).abs() < 1.5,
                "row starts at {row_left}px, the composer at {composer_left}px"
            );
            let column = row_left + SLACK_AVATAR_GUTTER_PX;
            let on_column = |left: f32, what: &str| {
                assert!(
                    (left - column).abs() < 1.5,
                    "{what} starts at {left}px, the text column at {column}px"
                );
            };
            // Timeline row 0 is the date divider; row 1 heads the group, row 2 is grouped under
            // it, and row 3 is the broadcast reply.
            let (head_left, _, _) = edges(window, "msg-body-1");
            let (grouped_left, _, _) = edges(window, "msg-body-2");
            let (chip_left, _, _) = edges(window, "msg-react-1-0");
            on_column(head_left, "the head body");
            assert!(
                (grouped_left - head_left).abs() < 1.5,
                "the grouped body starts at {grouped_left}px, the head body at {head_left}px"
            );
            on_column(grouped_left, "the grouped body");
            assert!(
                (chip_left - grouped_left).abs() < 1.5,
                "the reaction chip sits at {chip_left}px, the grouped body at {grouped_left}px"
            );

            // A thread hairline and a quoted-reply strip hand on the same column instead of
            // indenting a second time.
            let (thread_left, _, _) = edges(window, "msg-thread-pill-2");
            on_column(thread_left, "the grouped thread strip");
            let (quote_left, _, _) = edges(window, "msg-quote-3");
            on_column(quote_left, "the quoted-reply strip");

            // The date label sits on the message text column, not 12px further in, and its
            // hairline stops at the right edge of the centred column.
            let (date_left, date_right, _) = edges(window, "msg-date-label-0");
            on_column(date_left, "the date label");
            assert!(
                date_right <= row_right + 1.5 && date_right <= composer_right + 1.5,
                "the date label ends at {date_right}px, past the {row_right}px column"
            );
            let (divider_left, divider_right, _) = edges(window, "msg-date-0");
            assert!(
                (divider_left - (row_left - 16.0)).abs() < 1.5,
                "the date divider starts at {divider_left}px, the column edge at {}px",
                row_left - 16.0
            );
            // The hairline runs the full width of the centred column, so it stops at the
            // column's trailing edge rather than the bubble's inner padding.
            let column_right = row_left - 16.0 + CHAT_COLUMN_MAX_WIDTH_PX;
            assert!(
                (divider_right - column_right).abs() < 1.5,
                "the date divider ends at {divider_right}px, the column at {column_right}px"
            );
            assert!(composer_right < column_right);
        })
        .unwrap();
    }

    /// A Slack channel whose thread root carries a long unbroken URL and a wide reply body.
    fn slack_thread_launch_ctx() -> (PostboxLaunchContext, ChatKey) {
        let mut ctx = seeded_launch_ctx();
        let channel = Chat {
            key: ChatKey::new(Provider::Slack, "T1", "slack:T1:C-thread"),
            title: "# team-hearts".into(),
            is_group: true,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2026-11-28T16:10:00Z".into(),
            last_msg_preview: "Thread root".into(),
            avatar_hash: None,
        };
        ctx.store.upsert_chat(&channel, 300).unwrap();
        let long_url = "https://example.com/very/long/path/with/many/segments/and/a/trailing/file-name-that-keeps/going/for/a/while";
        for (id, sender, name, ts, body, reply_to) in [
            ("1700.1", "U1", "Zulal", "1700000000.123456", long_url, None),
            (
                "1700.2",
                "U2",
                "Gianluca",
                "1700000060.123456",
                "Du bist richtig @Zulal and this reply is long enough to need wrapping inside the narrow thread panel column",
                Some("1700.1"),
            ),
            (
                "1700.3",
                "U3",
                "Jacky",
                "1700000120.123456",
                "short",
                Some("1700.1"),
            ),
        ] {
            ctx.store
                .upsert_message(&Message {
                    chat: channel.key.clone(),
                    msg_id: id.into(),
                    sender_id: sender.into(),
                    sender_name: name.into(),
                    from_me: false,
                    ts: ts.into(),
                    body: body.into(),
                    reply_to_id: reply_to.map(str::to_owned),
                    reply_broadcast: false,
                    media_kind: None,
                    mime_type: None,
                    filename: None,
                    file_size: None,
                    reactions: vec![],
                    read_status: ReadStatus::None,
                    deleted: false,
                })
                .unwrap();
        }
        (ctx, channel.key)
    }

    #[gpui_kit::test]
    fn thread_broadcast_row_sits_above_the_dock_seam(cx: &mut TestAppContext) {
        let (ctx, channel) = slack_thread_launch_ctx();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&channel);
                assert!(this.vm.open_thread("1700.1"));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);

            // PORU-24 floats the main composer over the timeline, so the thread panel's own
            // docked footer is the only seam left; the broadcast row rides above it.
            let dock = window.find("thread-dock").bounds();
            let dock_top: f32 = dock.top().into();

            // The broadcast row rides above that seam, never inside the dock.
            let broadcast = window.find("thread-broadcast-wrap").bounds();
            let broadcast_bottom: f32 = broadcast.bottom().into();
            assert!(
                broadcast_bottom <= dock_top + 0.5,
                "the broadcast row ends at {broadcast_bottom}px, below the {dock_top}px seam"
            );
            assert!(
                window.try_find("thread-broadcast-checkbox").is_some(),
                "the broadcast checkbox keeps its own id"
            );
            assert!(window.try_find("thread-composer-card").is_some());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_long_url_and_a_wide_reply_stay_inside_the_thread_panel(cx: &mut TestAppContext) {
        let (ctx, channel) = slack_thread_launch_ctx();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&channel);
                assert!(this.vm.open_thread("1700.1"));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);

            let (panel_left, panel_right, _) = edges(window, "thread-panel");
            assert!(
                (panel_right - panel_left - THREAD_PANEL_WIDTH_PX).abs() < 1.0,
                "the thread panel is {}px wide, expected {THREAD_PANEL_WIDTH_PX}px",
                panel_right - panel_left
            );

            // The unbroken URL renders as the root's one link line inside the thread.
            let url_line = line_text(window, "thread-md-1-0-0");
            assert!(url_line.starts_with("https://"), "{url_line}");

            let (react_left, react_right, _) = edges(window, "thread-react-bar-1");
            let (_, bubble_right, _) = edges(window, "thread-bubble-1");
            assert!((react_right - bubble_right).abs() < 1.5);
            assert!(react_left >= panel_left && react_right <= panel_right);
            let before = window.find("thread-bubble-1").bounds();
            let bar = window.find("thread-react-bar-1").bounds();
            let bar_top = f32::from(bar.top());
            let bubble_top = f32::from(before.top());
            assert!(
                bar_top <= bubble_top + 1.5 && bar_top >= bubble_top - 12.0,
                "thread hover pill at {bar_top}px vs bubble top {bubble_top}px"
            );
            window.hover("thread-bubble-1", cx);
            window.render_frame(cx);
            assert_eq!(window.find("thread-bubble-1").bounds(), before);

            // Every element the thread panel registers stops at its trailing edge.
            let mut widest = panel_left;
            for el in window.within("thread-panel").elements() {
                let right: f32 = el.bounds().right().into();
                if right > widest {
                    widest = right;
                }
            }
            assert!(
                widest <= panel_right + 0.5,
                "a thread element reaches {widest}px, past the {panel_right}px panel edge"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn slack_thread_rows_stay_flat_and_never_show_a_raw_epoch(cx: &mut TestAppContext) {
        let (ctx, channel) = slack_thread_launch_ctx();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&channel);
                assert!(this.vm.open_thread("1700.1"));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);

            // A Slack thread keeps its 28px circular avatar.
            let (_, _, avatar_h) = edges(window, "thread-sender-avatar-1");
            assert!(
                (avatar_h - SLACK_AVATAR_PX).abs() < 1.0,
                "the thread avatar is {avatar_h}px, expected {SLACK_AVATAR_PX}px"
            );
            // A separator answers the reply count on the root row's text column.
            let panel = shell.read(cx).vm.thread_panel().unwrap();
            let root_ix = panel
                .timeline_items
                .iter()
                .position(|it| {
                    matches!(it, TimelineItem::MessageRow { message, .. } if message.msg_id == "1700.1")
                })
                .expect("the thread should hold its root row");
            assert!(
                window
                    .try_find(format!("thread-reply-sep-{root_ix}"))
                    .is_some(),
                "the root row should carry an `N replies` separator"
            );

            // No visible text is a run of epoch digits.
            for text in gpui_kit::base::test_support::texts(window) {
                let shown = text.text();
                assert!(
                    !shown.starts_with("1700"),
                    "a raw epoch timestamp leaked: {shown}"
                );
            }
        })
        .unwrap();
    }

    // --- PORU-49: thread replies drop the pinned-root quote; your own rows offer Delete --------

    /// The Slack thread fixture plus your own broadcast reply to its root.
    fn slack_thread_with_my_broadcast_ctx() -> (PostboxLaunchContext, ChatKey) {
        let (mut ctx, channel) = slack_thread_launch_ctx();
        let mut mine = slack_grid_message(
            &channel,
            "1700.4",
            "U-me",
            "Me",
            "1700000180.123456",
            "Shipping it now",
            Some("1700.1"),
            true,
            vec![],
        );
        mine.from_me = true;
        mine.read_status = ReadStatus::Sent;
        ctx.store.upsert_message(&mine).unwrap();
        (ctx, channel)
    }

    /// Timeline index of the row that carries `msg_id`.
    fn row_ix(items: &[TimelineItem], msg_id: &str) -> usize {
        items
            .iter()
            .position(|item| {
                matches!(item, TimelineItem::MessageRow { message, .. } if message.msg_id == msg_id)
            })
            .unwrap_or_else(|| panic!("no timeline row for {msg_id}"))
    }

    /// The `(chat, msg_id)` of every delete in `commands`.
    fn delete_targets(commands: Vec<SyncCommand>) -> Vec<(ChatKey, String)> {
        commands
            .into_iter()
            .filter_map(|cmd| match cmd {
                SyncCommand::DeleteMessage { chat, msg_id, .. } => Some((chat, msg_id)),
                _ => None,
            })
            .collect()
    }

    #[gpui_kit::test]
    fn thread_replies_to_the_pinned_root_drop_the_quote_strip(cx: &mut TestAppContext) {
        let (ctx, channel) = slack_thread_with_my_broadcast_ctx();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&channel);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);

            // The main timeline still names what a broadcast reply answers.
            let main_ix = row_ix(shell.read(cx).vm.timeline_items(), "1700.4");
            assert!(
                window.try_find(format!("msg-quote-{main_ix}")).is_some(),
                "the main timeline keeps the broadcast reply's quote strip"
            );

            shell.update(cx, |this, cx| {
                assert!(this.vm.open_thread("1700.1"));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);

            // The root is pinned at the top of the panel, so no reply quotes it again.
            let rows = &shell.read(cx).vm.thread_panel().unwrap().timeline_items;
            let (reply, mine) = (row_ix(rows, "1700.2"), row_ix(rows, "1700.4"));
            for ix in 0..rows.len() {
                assert!(
                    window.try_find(format!("thread-quote-{ix}")).is_none(),
                    "thread row {ix} repeats the pinned root as a quote"
                );
            }
            assert!(window.try_find(format!("thread-body-{reply}")).is_some());
            assert!(
                window
                    .try_find(format!("thread-broadcast-{reply}"))
                    .is_none(),
                "a plain thread reply carries no broadcast note"
            );
            assert!(
                window
                    .try_find(format!("thread-broadcast-{mine}"))
                    .is_some(),
                "a broadcast reply keeps a muted note in the thread"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn your_own_rows_offer_delete_in_the_timeline_and_the_thread(cx: &mut TestAppContext) {
        let (ctx, channel) = slack_thread_with_my_broadcast_ctx();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.select_chat_key(&channel);
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            let items = shell.read(cx).vm.timeline_items();
            let (mine, root) = (row_ix(items, "1700.4"), row_ix(items, "1700.1"));
            assert!(
                window.try_find(format!("msg-delete-{root}")).is_none(),
                "another person's message never offers Delete"
            );
            window.hover(format!("msg-bubble-{mine}"), cx);
            window.click(format!("msg-delete-{mine}"), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let commands = shell.update(cx, |this, _| this.vm.take_emitted_sync_commands());
            assert_eq!(
                delete_targets(commands),
                vec![(channel.clone(), "1700.4".to_owned())]
            );

            shell.update(cx, |this, cx| {
                assert!(this.vm.open_thread("1700.1"));
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            let rows = &shell.read(cx).vm.thread_panel().unwrap().timeline_items;
            let (mine, reply) = (row_ix(rows, "1700.4"), row_ix(rows, "1700.2"));
            assert!(
                window.try_find(format!("thread-delete-{reply}")).is_none(),
                "another person's thread reply never offers Delete"
            );
            window.hover(format!("thread-bubble-{mine}"), cx);
            window.click(format!("thread-delete-{mine}"), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, _, cx| {
            let commands = shell.update(cx, |this, _| this.vm.take_emitted_sync_commands());
            assert_eq!(
                delete_targets(commands),
                vec![(channel.clone(), "1700.4".to_owned())]
            );
        })
        .unwrap();
    }

    // --- PORU-45: every chat switch leaves the caret in the composer ---------------------------

    /// Clicks `id` on a fresh frame, then lets the focus and blur events settle.
    fn click_and_settle(
        cx: &mut TestAppContext,
        handle: WindowHandle<Root>,
        id: impl Into<SharedString>,
    ) {
        let id = id.into();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// The composer must hold real GPUI focus, not only `FocusTarget::Composer` in the vm.
    fn assert_composer_has_focus(
        shell: &Entity<PostboxShell>,
        window: &Window,
        cx: &App,
        how: &str,
    ) {
        let this = shell.read(cx);
        assert_eq!(
            this.vm.focus(),
            FocusTarget::Composer,
            "{how}: the view model points focus at the composer"
        );
        assert!(
            this.composer.read(cx).focus_handle(cx).is_focused(window),
            "{how}: the composer holds GPUI focus"
        );
        assert!(
            !this.sidebar_focus.is_focused(window),
            "{how}: the sidebar must not keep focus"
        );
    }

    fn open_active_shell(cx: &mut TestAppContext) -> (WindowHandle<Root>, Entity<PostboxShell>) {
        let (handle, shell) = open_shell(cx);
        cx.update_window(handle.into(), |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        (handle, shell)
    }

    #[gpui_kit::test]
    fn clicking_chat_rows_leaves_the_caret_at_the_end_of_each_draft(cx: &mut TestAppContext) {
        let (handle, shell) = open_active_shell(cx);
        cx.update(|cx| {
            assert_eq!(
                shell.read(cx).vm.focus(),
                FocusTarget::ChatList,
                "boot focus stays on the chat list"
            );
        });

        click_and_settle(cx, handle, "chat-row-0");
        let first = cx.update(|cx| shell.read(cx).vm.selected_chat().unwrap().key.clone());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_composer_has_focus(&shell, window, cx, "clicking chat-row-0");
            window.input("draft", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(shell.read(cx).vm.composer_text(), "draft"));

        click_and_settle(cx, handle, "chat-row-1");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let selected = shell.read(cx).vm.selected_chat().unwrap().key.clone();
            assert_ne!(selected, first, "chat-row-1 opens the other chat");
            assert_composer_has_focus(&shell, window, cx, "clicking chat-row-1");
            assert_eq!(shell.read(cx).composer.read(cx).value().as_ref(), "");
        })
        .unwrap();

        let back = cx.update(|cx| {
            let chats = shell.read(cx).vm.chats();
            chats.iter().position(|c| c.key == first).unwrap()
        });
        click_and_settle(cx, handle, format!("chat-row-{back}"));
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_composer_has_focus(&shell, window, cx, "clicking back to the first chat");
            let composer = shell.read(cx).composer.read(cx);
            assert_eq!(composer.value().as_ref(), "draft");
            assert_eq!(
                composer.selected_range(),
                5..5,
                "the caret sits after the draft"
            );
            window.input("X", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                shell.read(cx).vm.composer_text(),
                "draftX",
                "typing right after the switch continues the draft"
            );
        });
    }

    #[gpui_kit::test]
    fn clicking_a_view_tab_leaves_the_caret_in_the_composer(cx: &mut TestAppContext) {
        let (handle, shell) = open_active_shell(cx);
        for tab in ["view-tab-2", "view-tab-inbox"] {
            click_and_settle(cx, handle, tab);
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                assert!(
                    shell.read(cx).vm.selected_chat().is_some(),
                    "{tab} shows a chat"
                );
                assert_composer_has_focus(&shell, window, cx, tab);
            })
            .unwrap();
        }
    }

    #[gpui_kit::test]
    fn ctrl_k_chat_pick_leaves_the_caret_in_the_composer(cx: &mut TestAppContext) {
        let (handle, shell) = open_active_shell(cx);
        let target = cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            let selected = vm.selected_chat().unwrap().key.clone();
            let other = vm.chats().iter().find(|c| c.key != selected);
            other.unwrap().clone()
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-k", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.input(&target.title, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("command-palette-overlay").is_none());
            let selected = shell.read(cx).vm.selected_chat().unwrap().key.clone();
            assert_eq!(selected, target.key, "Ctrl+K opens the picked chat");
            assert_composer_has_focus(&shell, window, cx, "picking a chat with Ctrl+K");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn voice_bar_jump_leaves_the_caret_in_the_composer(cx: &mut TestAppContext) {
        let data_dir = unique_desktop_test_dir("poru45_voice_bar_jump");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pcm: Vec<i16> = (0..48_000)
            .map(|i| ((i as f32 / 48_000.0 * 2_640.0).sin() * 12_000.0) as i16)
            .collect();
        let ogg_bytes = postbox_audio::encode_voice_note(&pcm).unwrap().ogg_bytes;
        let voice_path = data_dir.join("note_jump.ogg");
        std::fs::write(&voice_path, &ogg_bytes).unwrap();

        let mut ctx = seeded_launch_ctx();
        ctx.data_dir = data_dir.clone();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let bob_key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
        ctx.store
            .upsert_message(&Message {
                chat: alice_key.clone(),
                msg_id: "voice_jump_m1".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2026-11-27T11:00:00Z".into(),
                body: String::new(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: Some(postbox_core::MediaKind::Voice),
                mime_type: Some("audio/ogg".into()),
                filename: Some("note_jump.ogg".into()),
                file_size: Some(ogg_bytes.len() as u64),
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_key(&alice_key));
                this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                    chat: alice_key.clone(),
                    msg_id: "voice_jump_m1".into(),
                    path: voice_path.clone(),
                    mime_type: "audio/ogg".into(),
                    sha256: "sha-voice-jump-m1".into(),
                });
                assert!(this.vm.start_voice_playback(&alice_key, "voice_jump_m1"));
                assert!(this.vm.select_chat_key(&bob_key));
                this.vm.set_focus(FocusTarget::ChatList);
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        click_and_settle(cx, handle, "voice-bar-jump");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let selected = shell.read(cx).vm.selected_chat().unwrap().key.clone();
            assert_eq!(selected, alice_key, "the bar jumps to the playing chat");
            assert_composer_has_focus(&shell, window, cx, "jumping from the voice bar");
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    // --- PORU-67: the caret stays in the composer while a sent message is in flight -----------

    fn open_chat_key(shell: &Entity<PostboxShell>, cx: &App) -> ChatKey {
        shell.read(cx).vm.selected_chat().unwrap().key.clone()
    }

    fn outbox_bodies(shell: &Entity<PostboxShell>, cx: &App) -> Vec<String> {
        let outbox = shell.read(cx).vm.store().list_outbox().unwrap();
        outbox.into_iter().map(|row| row.text_body).collect()
    }

    /// `u` toggles `Unread only` in the chat list, so it shows where the keys went: it must type
    /// into the composer, and the open chat must stay open.
    fn assert_u_types_into_the_composer(
        cx: &mut TestAppContext,
        handle: WindowHandle<Root>,
        shell: &Entity<PostboxShell>,
        chat: &ChatKey,
    ) {
        press_and_settle(cx, handle, "u");
        cx.update(|cx| {
            let vm = &shell.read(cx).vm;
            assert!(!vm.unread_only(), "u must not toggle Unread only");
            assert_eq!(&open_chat_key(shell, cx), chat, "the open chat stays open");
            assert_eq!(vm.composer_text(), "u", "u types into the composer");
        });
    }

    #[gpui_kit::test]
    fn clicking_send_keeps_the_caret_in_the_composer(cx: &mut TestAppContext) {
        let (handle, shell) = open_active_shell(cx);
        click_and_settle(cx, handle, "chat-row-0");
        let chat = cx.update(|cx| open_chat_key(&shell, cx));
        cx.update_window(handle.into(), |_, window, cx| window.input("first", cx))
            .unwrap();
        cx.run_until_parked();

        click_and_settle(cx, handle, "composer-send-btn");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(outbox_bodies(&shell, cx), ["first"]);
            assert_composer_has_focus(&shell, window, cx, "clicking send");
            let padding = Point {
                x: px(3.0),
                y: px(3.0),
            };
            window.click_at("composer-container", padding, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_composer_has_focus(&shell, window, cx, "clicking the composer card padding");
        })
        .unwrap();

        assert_u_types_into_the_composer(cx, handle, &shell, &chat);
    }

    #[gpui_kit::test]
    fn leaving_the_window_while_a_send_is_in_flight_keeps_the_caret_in_the_composer(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell) = open_active_shell(cx);
        click_and_settle(cx, handle, "chat-row-0");
        let chat = cx.update(|cx| open_chat_key(&shell, cx));
        cx.update_window(handle.into(), |_, window, cx| window.input("msg 1", cx))
            .unwrap();
        cx.run_until_parked();
        press_and_settle(cx, handle, "enter");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(outbox_bodies(&shell, cx), ["msg 1"]);
            assert!(shell.read(cx).vm.lightbox().is_none());
            assert_composer_has_focus(&shell, window, cx, "sending with Enter");
        })
        .unwrap();

        // Alt+Tab or a Windows toast: GPUI blurs the composer once the window is inactive.
        let mut visual = gpui_kit::VisualTestContext::from_window(handle.into(), cx);
        visual.deactivate_window();
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(!window.is_window_active());
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        // The send round-trip lands while the user is away.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert_eq!(
                    this.vm.focus(),
                    FocusTarget::Composer,
                    "the inactive-window blur keeps the composer"
                );
                this.apply_sync_events(
                    vec![
                        SyncEvent::OutboxUpdated {
                            chat: chat.clone(),
                            notice: None,
                        },
                        SyncEvent::MessagesUpdated {
                            chat: chat.clone(),
                            prepended: 0,
                            exhausted: false,
                        },
                        SyncEvent::ChatsUpdated { reset: false },
                    ],
                    window,
                    cx,
                );
                assert_eq!(
                    this.vm.focus(),
                    FocusTarget::Composer,
                    "background sync keeps the composer"
                );
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_composer_has_focus(&shell, window, cx, "returning to the window");
        })
        .unwrap();

        assert_u_types_into_the_composer(cx, handle, &shell, &chat);
    }

    #[gpui_kit::test]
    fn cancelling_a_reply_keeps_the_caret_in_the_composer(cx: &mut TestAppContext) {
        let (handle, shell) = open_active_shell(cx);
        let chat = cx.update(|cx| open_chat_key(&shell, cx));
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.hover("msg-bubble-1", cx);
            window.click("msg-reply-btn-1", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).vm.reply_to_msg_id(), Some("m1"));
            assert_composer_has_focus(&shell, window, cx, "starting a reply");
        })
        .unwrap();

        click_and_settle(cx, handle, "composer-reply-cancel-btn");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).vm.reply_to_msg_id(), None);
            assert_composer_has_focus(&shell, window, cx, "cancelling the reply");
        })
        .unwrap();

        assert_u_types_into_the_composer(cx, handle, &shell, &chat);
    }

    // --- PORU-47: archiving opens the next chat down, and Ctrl+Z / Z takes it back ----------

    fn inbox_chat(key: ChatKey, title: &str, last_msg_ts: &str) -> Chat {
        Chat {
            key,
            title: title.into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: last_msg_ts.into(),
            last_msg_preview: format!("Hello from {title}"),
            avatar_hash: None,
        }
    }

    fn carol_key() -> ChatKey {
        ChatKey::new(Provider::Whatsapp, "main", "carol@s.whatsapp.net")
    }

    /// The seeded inbox plus Carol (WhatsApp, saved draft "saved") and Dan (Slack): the list
    /// reads Alice, Bob, Carol, Dan, and focus starts on the chat list.
    fn open_inbox_shell(cx: &mut TestAppContext) -> (WindowHandle<Root>, Entity<PostboxShell>) {
        let ctx = seeded_launch_ctx();
        let carol = inbox_chat(carol_key(), "Carol", "2025-01-15T10:00:00Z");
        let dan_key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-dan");
        let dan = inbox_chat(dan_key, "Dan", "2025-01-15T09:00:00Z");
        ctx.store.upsert_chat(&carol, 80).unwrap();
        ctx.store.upsert_chat(&dan, 70).unwrap();
        let draft = postbox_core::Draft {
            chat: carol.key,
            text_body: "saved".into(),
            reply_to_id: None,
            staged_image_path: None,
            updated_at: 100,
        };
        ctx.store.save_draft(&draft).unwrap();
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(chat_titles(&shell, cx), ["Alice", "Bob", "Carol", "Dan"]);
        });
        (handle, shell)
    }

    fn chat_titles(shell: &Entity<PostboxShell>, cx: &App) -> Vec<String> {
        let vm = &shell.read(cx).vm;
        vm.chats().iter().map(|c| c.title.clone()).collect()
    }

    fn open_title(shell: &Entity<PostboxShell>, cx: &App) -> String {
        shell.read(cx).vm.selected_chat().unwrap().title.clone()
    }

    fn composer_value(shell: &Entity<PostboxShell>, cx: &App) -> String {
        shell.read(cx).composer.read(cx).value().to_string()
    }

    fn press_and_settle(cx: &mut TestAppContext, handle: WindowHandle<Root>, key: &str) {
        cx.update_window(handle.into(), |_, window, cx| window.press(key, cx))
            .unwrap();
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn ctrl_e_in_the_composer_opens_the_next_chat_down_and_ctrl_z_brings_the_chat_back(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell) = open_inbox_shell(cx);
        click_and_settle(cx, handle, "chat-row-2");
        cx.update(|cx| assert_eq!(open_title(&shell, cx), "Carol"));

        press_and_settle(cx, handle, "ctrl-e");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(chat_titles(&shell, cx), ["Alice", "Bob", "Dan"]);
            assert_eq!(
                open_title(&shell, cx),
                "Dan",
                "the next chat down opens, not the first row"
            );
            assert_eq!(shell.read(cx).vm.selected_chat_idx(), Some(2));
            assert_eq!(composer_value(&shell, cx), "");
            assert_composer_has_focus(&shell, window, cx, "archiving with Ctrl+E");
        })
        .unwrap();

        press_and_settle(cx, handle, "ctrl-z");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(chat_titles(&shell, cx), ["Alice", "Bob", "Carol", "Dan"]);
            assert_eq!(open_title(&shell, cx), "Carol");
            assert_eq!(composer_value(&shell, cx), "saved", "the draft survives");
            assert_eq!(shell.read(cx).vm.status_notice(), Some("Restored Carol"));
            assert_composer_has_focus(&shell, window, cx, "undoing with Ctrl+Z");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn e_in_the_chat_list_opens_the_next_chat_down_and_z_restores_the_chat(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell) = open_inbox_shell(cx);
        press_and_settle(cx, handle, "j");
        cx.update(|cx| assert_eq!(open_title(&shell, cx), "Bob"));

        press_and_settle(cx, handle, "e");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let this = shell.read(cx);
            assert_eq!(chat_titles(&shell, cx), ["Alice", "Carol", "Dan"]);
            assert_eq!(open_title(&shell, cx), "Carol");
            assert_eq!(this.vm.focus(), FocusTarget::ChatList);
            assert!(
                this.sidebar_focus.is_focused(window),
                "the chat list keeps focus"
            );
        })
        .unwrap();

        press_and_settle(cx, handle, "z");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let this = shell.read(cx);
            assert_eq!(chat_titles(&shell, cx), ["Alice", "Bob", "Carol", "Dan"]);
            assert_eq!(open_title(&shell, cx), "Bob");
            assert!(this.sidebar_focus.is_focused(window));
            assert_eq!(
                composer_value(&shell, cx),
                "",
                "z never reaches the composer"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn ctrl_z_in_the_composer_undoes_the_archive_only_until_the_user_types(
        cx: &mut TestAppContext,
    ) {
        let (handle, shell) = open_inbox_shell(cx);
        click_and_settle(cx, handle, "chat-row-1");
        press_and_settle(cx, handle, "ctrl-e");
        cx.update(|cx| {
            assert_eq!(open_title(&shell, cx), "Carol");
            assert_eq!(composer_value(&shell, cx), "saved");
        });

        // Carol's saved draft is untouched, so Ctrl+Z still undoes the archive.
        press_and_settle(cx, handle, "ctrl-z");
        cx.update(|cx| {
            assert_eq!(chat_titles(&shell, cx), ["Alice", "Bob", "Carol", "Dan"]);
            assert_eq!(open_title(&shell, cx), "Bob");
            let vm = &shell.read(cx).vm;
            assert_eq!(vm.draft_for_chat(&carol_key()).unwrap().text_body, "saved");
        });

        // Once the user edits the draft, `z` types and Ctrl+Z is the text box's own undo.
        press_and_settle(cx, handle, "ctrl-e");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.input("hello", cx);
        })
        .unwrap();
        cx.run_until_parked();
        press_and_settle(cx, handle, "z");
        cx.update(|cx| {
            assert_eq!(composer_value(&shell, cx), "savedhelloz");
            assert_eq!(shell.read(cx).vm.composer_text(), "savedhelloz");
            assert_eq!(chat_titles(&shell, cx), ["Alice", "Carol", "Dan"]);
        });

        press_and_settle(cx, handle, "ctrl-z");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                chat_titles(&shell, cx),
                ["Alice", "Carol", "Dan"],
                "Bob stays archived"
            );
            let text = composer_value(&shell, cx);
            assert_ne!(text, "savedhelloz", "the text box undid the typing");
            assert!(text.starts_with("saved"));
            assert_composer_has_focus(&shell, window, cx, "text undo");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn smart_markdown_paste_converts_per_provider_and_ctrl_shift_v_pastes_raw(
        cx: &mut TestAppContext,
    ) {
        let md = "\
**Five things left on Matt's side to finish and launch Click Blades.**

- **Spot-check live car pages** Test 3 to 5 cars on [Click Blades Storefront](https://click-blades-v0qnjz9h.myshopify.com) (password `clickshades`).";
        let expected_wa = "\
*Five things left on Matt's side to finish and launch Click Blades.*

- *Spot-check live car pages* Test 3 to 5 cars on Click Blades Storefront (https://click-blades-v0qnjz9h.myshopify.com) (password `clickshades`).";
        let expected_slack = "\
*Five things left on Matt's side to finish and launch Click Blades.*

- *Spot-check live car pages* Test 3 to 5 cars on <https://click-blades-v0qnjz9h.myshopify.com|Click Blades Storefront> (password `clickshades`).";

        let (handle, shell) = open_inbox_shell(cx);
        click_and_settle(cx, handle, "chat-row-0");
        cx.update(|cx| {
            assert_eq!(open_title(&shell, cx), "Alice");
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(md.to_owned()));
        });

        // Ctrl+V in a WhatsApp chat converts Markdown to native WhatsApp formatting.
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-v", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(composer_value(&shell, cx), expected_wa);
            assert_eq!(shell.read(cx).vm.composer_text(), expected_wa);
        });

        // Ctrl+Shift+V pastes the original unformatted Markdown verbatim.
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm.set_composer_text("");
                this.sync_after_vm_change(window, cx);
            });
            window.render_frame(cx);
            window.press("ctrl-shift-v", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(composer_value(&shell, cx), md);
            assert_eq!(shell.read(cx).vm.composer_text(), md);
        });

        // Ctrl+V in a Slack chat converts links to `<url|Label>` and bold to `*...*`.
        click_and_settle(cx, handle, "chat-row-3");
        cx.update(|cx| assert_eq!(open_title(&shell, cx), "Dan"));
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("ctrl-v", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(composer_value(&shell, cx), expected_slack);
            assert_eq!(shell.read(cx).vm.composer_text(), expected_slack);
        });
    }

    #[gpui_kit::test]
    fn whatsapp_rich_message_renders_formatted_blocks_and_clickable_link(cx: &mut TestAppContext) {
        let mut ctx = seeded_launch_ctx();
        let alice = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let body = concat!(
            "*Five things left on Matt's side.*\n\n",
            "- *Rename photos* in Drive (password `clickshades`)\n",
            "- https://click-blades-v0qnjz9h.myshopify.com"
        );
        ctx.store
            .upsert_message(&Message {
                chat: alice,
                msg_id: "rich-wa-1".into(),
                sender_id: "me".into(),
                sender_name: "Me".into(),
                from_me: true,
                ts: "2025-01-15T12:10:00Z".into(),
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
            })
            .unwrap();

        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let ix = row_ix(shell.read(cx).vm.timeline_items(), "rich-wa-1");
            assert_eq!(
                line_text(window, &format!("msg-md-{ix}-0-0")),
                "Five things left on Matt's side."
            );
            assert_eq!(
                line_text(window, &format!("msg-md-{ix}-1-0")),
                "Rename photos in Drive (password clickshades)"
            );
            let url_line_id = format!("msg-md-{ix}-2-0");
            assert_eq!(
                line_text(window, &url_line_id),
                "https://click-blades-v0qnjz9h.myshopify.com"
            );
            window.click_at(url_line_id, gpui_kit::point(px(4.0), px(4.0)), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://click-blades-v0qnjz9h.myshopify.com")
        );
    }

    /// PORU-105: advances the OS pump by whole ticks and lets the window settle.
    fn run_pump_ticks(cx: &mut TestAppContext, ticks: usize) {
        let tick = std::time::Duration::from_millis(crate::desktop_m7::CONTROL_POLL_MS);
        for _ in 0..ticks {
            cx.background_executor.advance_clock(tick);
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn the_os_pump_paints_only_when_something_on_screen_changed(cx: &mut TestAppContext) {
        use crate::desktop_m7::{ControlReply, OsJob, OsRuntime};
        use postbox_core::control::ControlRequest;

        let (handle, shell) = open_shell(cx);
        let os = OsRuntime::disabled(&std::env::temp_dir());
        let queue = os.queue.clone();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |this, cx| {
                this.os_runtime = Some(os);
                this.os_pump_task = this.start_os_pump(window, cx);
                assert!(this.os_pump_task.is_some());
            });
        })
        .unwrap();
        cx.run_until_parked();

        // An idle window paints nothing.
        let idle = cx.update(|cx| shell.read(cx).frames_rendered);
        run_pump_ticks(cx, 4);
        assert_eq!(cx.update(|cx| shell.read(cx).frames_rendered), idle);

        // A status poll is answered without a frame.
        let status = ControlReply::default();
        let status_job = OsJob::control(ControlRequest::Status, status.clone());
        assert!(queue.push(status_job));
        run_pump_ticks(cx, 1);
        let line = status.take().expect("the status request is answered");
        assert!(line.contains("frames_rendered"), "{line}");
        assert_eq!(cx.update(|cx| shell.read(cx).frames_rendered), idle);

        // A request that changes the shell does paint.
        let font = ControlReply::default();
        let font_job = OsJob::control(ControlRequest::Font { percent: 110 }, font.clone());
        assert!(queue.push(font_job));
        run_pump_ticks(cx, 1);
        assert!(font.take().is_some());
        let after_font = cx.update(|cx| shell.read(cx).frames_rendered);
        assert!(after_font > idle, "a font change must repaint");

        // An expired status card still folds away with nothing else painting.
        cx.update(|cx| {
            shell.update(cx, |this, _| {
                this.vm.m7_mut().card = Some(crate::m7::StatusCard::update_status("done", 0));
            });
        });
        run_pump_ticks(cx, 1);
        cx.update(|cx| {
            let this = shell.read(cx);
            assert!(this.vm.m7().card.is_none(), "the card folds while idle");
            assert!(this.frames_rendered > after_font);
        });
    }

    #[gpui_kit::test]
    fn typing_updates_only_the_open_chats_draft_line(cx: &mut TestAppContext) {
        let (_handle, shell) = open_shell(cx);
        cx.update(|cx| {
            shell.update(cx, |this, _| {
                assert!(this.vm.select_chat_index(0));
                this.sync_sidebar_cache();
                let sizes = this.sidebar_item_sizes.clone();
                let other_row = this.sidebar_rows_cache[1].clone();

                this.vm.set_composer_text("hello");
                assert!(this.update_selected_sidebar_draft_preview());
                assert_eq!(
                    this.sidebar_rows_cache[0].draft_preview.as_deref(),
                    Some("DRAFT: hello")
                );
                assert!(!this.update_selected_sidebar_draft_preview());

                // Past the preview's length limit, more typing leaves the sidebar alone.
                this.vm.set_composer_text("x".repeat(200));
                assert!(this.update_selected_sidebar_draft_preview());
                this.vm.set_composer_text("x".repeat(201));
                assert!(!this.update_selected_sidebar_draft_preview());

                this.vm.set_composer_text("");
                assert!(this.update_selected_sidebar_draft_preview());
                assert_eq!(this.sidebar_rows_cache[0].draft_preview, None);

                assert_eq!(this.sidebar_rows_cache[1], other_row);
                assert!(Rc::ptr_eq(&sizes, &this.sidebar_item_sizes));
            });
        });
    }

    /// PORU-105: more photos and avatars than the texture budget holds. The newest photos stay
    /// resident, the queues stay capped, and scrolling still loads what it brings on screen.
    #[gpui_kit::test]
    fn newest_photos_stay_resident_in_a_photo_heavy_chat(cx: &mut TestAppContext) {
        use crate::desktop_m3::{
            AVATAR_KEY_PREFIX, INLINE_MEDIA_KEY_PREFIX, MAX_PRIORITY_NEWEST_INLINE_IMAGES,
            MAX_QUEUED_INLINE_IMAGES, MAX_QUEUED_SIDEBAR_AVATARS,
        };
        const PHOTOS: usize = 45;
        const EXTRA_CHATS: usize = 60;
        fn count(keys: &[String], prefix: &str) -> usize {
            keys.iter().filter(|key| key.starts_with(prefix)).count()
        }

        let (width, height) = (postbox_media::PREVIEW_MAX_W, postbox_media::PREVIEW_MAX_H);
        let photo_bytes = (width * height * 4) as usize;

        let data_dir = unique_desktop_test_dir("texture_thrash");
        std::fs::create_dir_all(&data_dir).unwrap();
        let png =
            postbox_media::paste::encode_png(width, height, &vec![120u8; photo_bytes]).unwrap();
        let image_path = data_dir.join("photo.png");
        std::fs::write(&image_path, &png).unwrap();

        let mut ctx = seeded_launch_ctx();
        let alice_key = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        let photo_ids: Vec<String> = (0..PHOTOS).map(|ix| format!("photo-{ix:02}")).collect();
        assert!(photo_ids.len() * photo_bytes > postbox_media::VRAM_TEXTURE_BUDGET_BYTES);
        for (ix, msg_id) in photo_ids.iter().enumerate() {
            let ts = format!("2025-01-15T13:{ix:02}:00Z");
            ctx.store
                .upsert_message(&lightbox_photo_message(&alice_key, msg_id, &ts))
                .unwrap();
        }
        for ix in 0..EXTRA_CHATS {
            let chat = Chat {
                key: ChatKey::new(Provider::Whatsapp, "main", format!("peer-{ix}")),
                title: format!("Peer {ix}"),
                is_group: false,
                archived_local: false,
                archived_remote: false,
                pinned: false,
                unread_count: 0,
                last_msg_ts: format!("2025-01-14T10:{:02}:00Z", 59 - ix),
                last_msg_preview: "Hi".into(),
                avatar_hash: None,
            };
            ctx.store.upsert_chat(&chat, 10).unwrap();
        }

        let photo_key = |msg_id: &str| inline_media_tex_key(&alice_key.id, msg_id, &image_path);
        let (handle, shell) = open_shell_with_ctx(cx, ctx);
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                assert!(this.vm.select_chat_key(&alice_key));
                for msg_id in &photo_ids {
                    this.vm.apply_sync_event(SyncEvent::MediaDownloaded {
                        chat: alice_key.clone(),
                        msg_id: msg_id.clone(),
                        path: image_path.clone(),
                        mime_type: "image/png".into(),
                        sha256: format!("sha-{msg_id}"),
                    });
                }
                let chats: Vec<ChatKey> = this.vm.chats().iter().map(|c| c.key.clone()).collect();
                assert!(chats.len() > MAX_QUEUED_SIDEBAR_AVATARS);
                for chat in chats {
                    this.vm.apply_sync_event(SyncEvent::AvatarReady {
                        chat,
                        path: Some(image_path.clone()),
                    });
                }
                assert_eq!(this.vm.selected_message_idx(), None);
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        let resident = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let this = shell.read(cx);
                assert!(this.gpu_vram_bytes() <= postbox_media::VRAM_TEXTURE_BUDGET_BYTES);
                this.gpu_textures.resident_keys()
            })
        };
        let newest: Vec<String> = photo_ids
            .iter()
            .rev()
            .take(MAX_PRIORITY_NEWEST_INLINE_IMAGES)
            .map(|msg_id| photo_key(msg_id))
            .collect();

        let keys = resident(cx);
        assert!(newest.iter().all(|key| keys.contains(key)), "{keys:?}");
        assert!(count(&keys, INLINE_MEDIA_KEY_PREFIX) <= MAX_QUEUED_INLINE_IMAGES);
        assert!(count(&keys, AVATAR_KEY_PREFIX) <= MAX_QUEUED_SIDEBAR_AVATARS);
        assert!(count(&keys, AVATAR_KEY_PREFIX) > 0);
        cx.update(|cx| {
            let priority = shell.read(cx).gpu_textures.priority_keys();
            assert!(newest.iter().all(|key| priority.contains(key)));
            assert!(priority.len() <= MAX_QUEUED_INLINE_IMAGES);
        });

        // Scrolling up decodes the old photos it reaches and keeps the newest ones.
        let oldest = photo_key(&photo_ids[0]);
        assert!(!keys.contains(&oldest), "old photos are not decoded early");
        cx.update(|cx| {
            let timeline = shell.read(cx).timeline_state.clone();
            timeline.update(cx, |state, cx| assert!(state.scroll_to_item(1, cx)));
        });
        cx.run_until_parked();
        let keys = resident(cx);
        assert!(keys.contains(&oldest), "a scrolled-to photo loads");
        assert!(newest.iter().all(|key| keys.contains(key)), "{keys:?}");

        // Scrolling the sidebar decodes the avatars it reaches.
        let far_row = 45;
        let far_avatar = cx.update(|cx| {
            let key = &shell.read(cx).sidebar_rows_cache[far_row].chat.key;
            avatar_tex_key(key, &image_path)
        });
        assert!(!keys.contains(&far_avatar));
        cx.update(|cx| {
            shell.update(cx, |this, cx| {
                this.sidebar_scroll
                    .scroll_to_item(far_row, ScrollStrategy::Top);
                cx.notify();
            });
        });
        cx.run_until_parked();
        assert!(
            resident(cx).contains(&far_avatar),
            "a scrolled-to avatar loads"
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
