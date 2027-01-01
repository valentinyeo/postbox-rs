pub mod control;
pub mod geometry;
pub mod m3;
pub mod m4;
pub mod m5;
pub mod m6;
pub mod m7;
pub mod palette;
pub mod rich_text;
pub mod sync_bridge;
pub mod theme;
pub mod timeline;
pub mod viewmodel;

#[cfg(feature = "desktop")]
pub mod desktop;
#[cfg(feature = "desktop")]
mod desktop_composer;
#[cfg(feature = "desktop")]
mod desktop_m3;
#[cfg(feature = "desktop")]
mod desktop_m4;
#[cfg(feature = "desktop")]
mod desktop_m5;
#[cfg(feature = "desktop")]
mod desktop_m6;
#[cfg(feature = "desktop")]
pub mod desktop_m7;
#[cfg(feature = "desktop")]
mod desktop_message_menu;

pub use control::{LiveTelemetry, handle as handle_control, resolve_chat, status_report};
pub use geometry::RowGeometry;
pub use m3::{ComposerTarget, M3State, MentionPopupState, ShortcodePopupState};
pub use m4::M4State;
pub use m5::{
    DICTATION_METER_BARS, DICTATION_METER_TICK_MS, DictationContextSnapshot, DictationPhase,
    LiveDictationUiState, M5State, compute_dictation_padding,
};
pub use m6::{
    M6State, MAX_VIDEO_FRAME_BYTES, VIDEO_PLAYER_TICK_MS, VideoEscapeOutcome, VideoPlayRequest,
    VideoPlayerUiState, VideoThumbReady, VideoThumbState, av_sync_position_ms,
};
/// `true` when `note` is the "chat not found" copy for `provider`.
pub fn deep_link_note_matches(provider: postbox_core::Provider, note: &str) -> bool {
    postbox_core::deep_link::missing_chat_note(provider) == note
}

/// `postbox://` URL for a link target, used to hand a startup URL to the shell.
pub fn toast_launch_url(target: &postbox_core::deep_link::DeepLinkTarget) -> String {
    postbox_core::toast::launch_url(&target.chat, target.message.as_deref())
}

pub use m7::{CARD_DISMISS_AFTER_MS, LinkAction, M7State, StatusCard, UpdatePhase};
pub use palette::{
    PaletteCommand, PaletteEntry, PaletteEntryKind, PaletteGroupKind, PaletteMode, PaletteSection,
};
pub use sync_bridge::{
    HubConnectionStatus, MediaDownloadTarget, SyncBridge, SyncCommand, SyncEvent, SyncWorkerHandle,
    create_sync_bridge,
};
pub use theme::{
    ARCHIVED_ROW_FOREGROUND_WEIGHT, LINK_ON_DARK, LINK_ON_LIGHT, ShadcnPalette, archived_row_color,
    archived_text_color, contrast_ratio, relative_luminance,
};
pub use timeline::{
    OutboxBadge, ReadTickDisplay, TextSegment, TimelineItem, TimelineOptions, build_timeline_items,
    build_timeline_items_with_options, extract_links, extract_links_and_media, format_time_hm,
    interleave_staged_reply_drafts, is_safe_link_target, split_text_and_links,
};
pub use viewmodel::{
    FocusTarget, PostboxLaunchContext, PostboxViewModel, SidebarChatRow, ThreadPanelState,
};

pub const FONT_SANS: &str = "IBM Plex Sans";
pub const FONT_MONO: &str = "IBM Plex Mono";
pub const BASE_FONT_PX: f32 = 15.0;

pub fn scaled_px(base_px: f32, scale_percent: u16) -> f32 {
    (base_px * f32::from(scale_percent)) / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use postbox_core::{FontScale, ThemeChoice};

    #[test]
    fn font_scaling_matches_percent_contract() {
        assert!((scaled_px(BASE_FONT_PX, FontScale::DEFAULT) - 15.0).abs() < f32::EPSILON);
        assert!((scaled_px(BASE_FONT_PX, FontScale::clamped(120).percent()) - 18.0).abs() < 1e-4);
    }

    #[test]
    fn themes_expose_distinct_shadcn_backgrounds() {
        let zinc = theme::ShadcnPalette::for_choice(ThemeChoice::ZincDark);
        let amoled = theme::ShadcnPalette::for_choice(ThemeChoice::Amoled);
        let light = theme::ShadcnPalette::for_choice(ThemeChoice::Light);
        assert_eq!(amoled.background, 0x000000);
        assert_ne!(zinc.background, amoled.background);
        assert_ne!(zinc.background, light.background);
    }
}
