//! Milestone 3 view-model state and controller methods for `PostboxViewModel`:
//! - #18 Auto-download on chat open (newest-first, 100 MiB cap, `410` gone persistence)
//! - #19 Inline image/WebP/GIF state
//! - #20 Avatars, workspace icons & Slack custom emoji
//! - #21 Clipboard paste-to-attach (`Ctrl+V`/`Shift+Insert`) & drag-and-drop staging (cap 16)
//! - #22 Image lightbox gallery navigation & extension-allowlisted external fallback
//! - #23 `Ctrl+R` 8×6 reaction picker, clickable reaction chips, WA bubble double-click 👍, `:shortcode:` popup
//! - #24 `@mention` autocomplete (takes priority over `:shortcode:`)
//! - #25 SSRF-safe link unfurl cards
//! - #26 Giphy 4×3 picker with 5-field target race guard

use crate::m7::StatusCard;
use crate::sync_bridge::{MediaDownloadTarget, SyncCommand};
use crate::viewmodel::{
    FocusTarget, PostboxViewModel, new_client_id_public, now_epoch_millis_public,
    now_epoch_secs_public,
};
use postbox_core::outbox::OutboxRecord;
use postbox_core::{ChatKey, ExtraMediaItem, MediaKind, Message, Provider, Reaction, ReadStatus};
use postbox_media::avatar::{
    AvatarCacheLookup, SlackEmojiIndex, chat_avatar_enabled, resolve_avatar_cache_or_seed,
    resolve_workspace_icon_cache, workspace_avatar_key,
};
use postbox_media::drain::{
    AttachmentState, MediaItemStatus, attachment_label, is_downloadable_message, is_oversized,
    media_cache_key,
};
use postbox_media::emoji::{
    DoubleClickDecision, EmojiCatalog, EmojiCategory, EmojiPickerMode, EmojiPickerState,
    PendingReaction, PendingReactionQueue, ReactionAttempt, ReactionSettleOutcome, ShortcodeMatch,
    ShortcodeTyping, decide_bubble_double_click, detect_shortcode_at_caret, push_recent,
    replace_shortcode_token, same_emoji,
};
use postbox_media::giphy::{
    GIPHY_MSG_ATTACH_FAILED, GIPHY_MSG_DOWNLOADING, GIPHY_MSG_NEEDS_KEY, GIPHY_MSG_SAVE_FAILED,
    GiphyPickerState, GiphyStatus, GiphyTarget,
};
use postbox_media::lightbox::{
    LightboxState, default_downloads_dir, external_preview_allowed, is_viewer_image,
    save_lightbox_image_to_dir,
};
use postbox_media::mention::{
    MAX_MENTION_POPUP_ROWS, MentionCandidate, MentionMatch, MentionSpan, detect_mention_at_caret,
    format_mention_insertion, format_mention_status, rank_mentions, replace_mention_token,
    roster_from_messages,
};
use postbox_media::paste::{PasteStageResult, SendCapability, StagedAttachments};
use postbox_media::unfurl::{
    ClassifiedUrl, UnfurlCard, UnfurlProvider, UnfurlRingCache, extract_first_unfurl_url,
};
use postbox_platform::{ClipboardPayload, PlatformError, open_external_image};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The text box a composer popup completes into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerTarget {
    Main,
    Thread,
}

/// How many workspace senders a Slack mention roster keeps.
const MAX_WORKSPACE_MENTION_SENDERS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionPopupState {
    pub target: ComposerTarget,
    pub span: MentionSpan,
    pub matches: Vec<MentionMatch>,
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcodePopupState {
    pub target: ComposerTarget,
    pub typing: ShortcodeTyping,
    pub matches: Vec<ShortcodeMatch>,
    pub selected: usize,
}

/// Consolidated Milestone 3 UI state owned by `PostboxViewModel`.
#[derive(Debug)]
pub struct M3State {
    pub data_dir: PathBuf,
    pub giphy_key_available: bool,
    pub media_paths: HashMap<(ChatKey, String), PathBuf>,
    pub media_statuses: HashMap<(ChatKey, String), MediaItemStatus>,
    pub extra_media: HashMap<(ChatKey, String), Vec<ExtraMediaItem>>,
    pub avatar_paths: HashMap<ChatKey, Option<PathBuf>>,
    pub avatar_requested: HashSet<ChatKey>,
    pub workspace_icon_paths: HashMap<String, Option<PathBuf>>,
    pub workspace_icon_requested: HashSet<String>,
    pub slack_emoji_indices: HashMap<String, SlackEmojiIndex>,
    pub slack_emoji_index_requested: HashSet<String>,
    pub slack_emoji_paths: HashMap<(String, String), PathBuf>,
    pub slack_emoji_media_requested: HashSet<(String, String)>,
    pub staged_attachments: StagedAttachments,
    pub lightbox: Option<LightboxState>,
    pub emoji_recents: Vec<usize>,
    /// Saved emoji strings from SQLite, untranslated until the emoji catalog is first needed.
    pub pending_emoji_recents: Vec<String>,
    pub emoji_picker: Option<EmojiPickerState>,
    pub pending_reactions: PendingReactionQueue,
    pub mention_popup: Option<MentionPopupState>,
    pub shortcode_popup: Option<ShortcodePopupState>,
    /// Senders from every chat of the open Slack workspace, loaded once per chat.
    pub workspace_mention_roster: Option<(ChatKey, Vec<MentionCandidate>)>,
    pub unfurl_ring: UnfurlRingCache,
    pub unfurl_in_flight: HashSet<(UnfurlProvider, String)>,
    pub giphy_picker: GiphyPickerState,
    pub giphy_preview_paths: HashMap<usize, PathBuf>,
    /// Where Download saves photos and videos: the user's `Downloads` folder.
    pub downloads_dir: PathBuf,
}

impl Default for M3State {
    fn default() -> Self {
        Self {
            data_dir: std::env::temp_dir().join("postbox-media-runtime"),
            giphy_key_available: false,
            media_paths: HashMap::new(),
            media_statuses: HashMap::new(),
            extra_media: HashMap::new(),
            avatar_paths: HashMap::new(),
            avatar_requested: HashSet::new(),
            workspace_icon_paths: HashMap::new(),
            workspace_icon_requested: HashSet::new(),
            slack_emoji_indices: HashMap::new(),
            slack_emoji_index_requested: HashSet::new(),
            slack_emoji_paths: HashMap::new(),
            slack_emoji_media_requested: HashSet::new(),
            staged_attachments: StagedAttachments::new(),
            lightbox: None,
            emoji_recents: Vec::new(),
            pending_emoji_recents: Vec::new(),
            emoji_picker: None,
            pending_reactions: PendingReactionQueue::new(),
            mention_popup: None,
            shortcode_popup: None,
            workspace_mention_roster: None,
            unfurl_ring: UnfurlRingCache::new(),
            unfurl_in_flight: HashSet::new(),
            giphy_picker: GiphyPickerState::default(),
            giphy_preview_paths: HashMap::new(),
            downloads_dir: default_downloads_dir(),
        }
    }
}

impl M3State {
    pub fn paste_dir(&self) -> PathBuf {
        self.data_dir.join("paste")
    }

    pub fn hub_media_dir(&self) -> PathBuf {
        self.data_dir.join("hub-media")
    }
}

/// Last path component for a status line, e.g. `photo (1).jpg` or `Downloads`.
pub(crate) fn display_file_name(path: &Path) -> String {
    match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => path.display().to_string(),
    }
}

impl PostboxViewModel {
    pub fn with_data_dir(mut self, data_dir: PathBuf) -> Self {
        self.m3.data_dir = data_dir;
        self
    }

    pub fn with_giphy_key_available(mut self, available: bool) -> Self {
        self.m3.giphy_key_available = available;
        self
    }

    pub fn giphy_key_available(&self) -> bool {
        self.m3.giphy_key_available
    }

    pub fn set_giphy_key_available(&mut self, available: bool) {
        self.m3.giphy_key_available = available;
    }

    pub fn m3(&self) -> &M3State {
        &self.m3
    }

    pub fn data_dir(&self) -> &Path {
        &self.m3.data_dir
    }

    // -------------------------------------------------------------------------
    // #18 Auto-Download Media on Chat Open + Statuses
    // -------------------------------------------------------------------------

    pub fn media_path_for(&self, chat: &ChatKey, msg_id: &str) -> Option<&PathBuf> {
        self.m3.media_paths.get(&(chat.clone(), msg_id.to_owned()))
    }

    pub fn extra_media_for(&self, chat: &ChatKey, msg_id: &str) -> &[ExtraMediaItem] {
        self.m3
            .extra_media
            .get(&(chat.clone(), msg_id.to_owned()))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn media_status_for(&self, chat: &ChatKey, msg_id: &str) -> MediaItemStatus {
        let key = (chat.clone(), msg_id.to_owned());
        if let Some(p) = self.m3.media_paths.get(&key) {
            return MediaItemStatus::Ready(p.clone());
        }
        self.m3
            .media_statuses
            .get(&key)
            .cloned()
            .unwrap_or(MediaItemStatus::Idle)
    }

    pub fn attachment_display_label_for_item(
        &self,
        chat: &ChatKey,
        media_id: &str,
        media_kind: MediaKind,
        filename: Option<&str>,
        file_size: Option<u64>,
    ) -> String {
        let name = filename
            .filter(|s| !s.is_empty())
            .unwrap_or(match media_kind {
                MediaKind::Voice => "Voice message",
                MediaKind::Audio => "Audio",
                MediaKind::Image => "Image",
                MediaKind::Gif => "GIF",
                MediaKind::Sticker => "Sticker",
                MediaKind::Video => "Video",
                MediaKind::Document => "Attachment",
            });
        let status = self.media_status_for(chat, media_id);
        let state = if matches!(status, MediaItemStatus::Idle) {
            if file_size.is_some_and(is_oversized) {
                AttachmentState::Oversized
            } else {
                AttachmentState::Downloading
            }
        } else {
            status.to_attachment_state()
        };
        attachment_label(name, file_size.unwrap_or(0), state)
    }

    pub fn attachment_display_label(&self, msg: &Message) -> String {
        self.attachment_display_label_for_item(
            &msg.chat,
            &msg.msg_id,
            msg.media_kind.unwrap_or(MediaKind::Document),
            msg.filename.as_deref(),
            msg.file_size,
        )
    }

    pub(crate) fn reload_extra_media_for_chat(&mut self, chat_key: &ChatKey) {
        self.m3.extra_media.retain(|(k, _), _| k != chat_key);
        if let Ok(map) = self.store.list_extra_media_for_chat(chat_key) {
            for (msg_id, items) in map {
                if !items.is_empty() {
                    let key = (chat_key.clone(), msg_id);
                    self.m3.extra_media.insert(key, items);
                }
            }
        }
    }

    fn resolve_or_queue_media_item(
        &mut self,
        chat_key: &ChatKey,
        target: MediaDownloadTarget,
        gone_ids: &HashSet<String>,
        hub_media_dir: &Path,
        download_targets: &mut Vec<MediaDownloadTarget>,
    ) {
        if target.msg_id.is_empty() {
            return;
        }
        let pair = (chat_key.clone(), target.msg_id.clone());
        if gone_ids.contains(&target.msg_id) {
            self.m3.media_statuses.insert(pair, MediaItemStatus::Gone);
        } else if let Some(entry) = self
            .store
            .get_media_cache(&media_cache_key(chat_key, &target.msg_id))
            .ok()
            .flatten()
        {
            let full = hub_media_dir.join(&entry.rel_path);
            if full.is_file() {
                let cache_key = media_cache_key(chat_key, &target.msg_id);
                let _ = self
                    .store
                    .touch_media_cache(&cache_key, now_epoch_secs_public());
                postbox_media::age::touch_file_mtime(&full);
                self.m3.media_paths.insert(pair.clone(), full.clone());
                if !entry.sha256.is_empty() {
                    self.m4.media_sha256.insert(pair.clone(), entry.sha256);
                }
                self.m3
                    .media_statuses
                    .insert(pair, MediaItemStatus::Ready(full));
            } else if target.file_size.is_some_and(is_oversized) {
                self.m3
                    .media_statuses
                    .insert(pair, MediaItemStatus::Oversized);
            } else {
                self.m3
                    .media_statuses
                    .insert(pair, MediaItemStatus::Downloading);
                download_targets.push(target);
            }
        } else if self.m3.media_paths.contains_key(&pair) {
            // Already in memory
        } else if target.file_size.is_some_and(is_oversized) {
            self.m3
                .media_statuses
                .insert(pair, MediaItemStatus::Oversized);
        } else {
            let existing = self.m3.media_statuses.get(&pair);
            if !matches!(
                existing,
                Some(
                    MediaItemStatus::Downloading
                        | MediaItemStatus::Unavailable
                        | MediaItemStatus::Gone
                )
            ) {
                self.m3
                    .media_statuses
                    .insert(pair, MediaItemStatus::Downloading);
                download_targets.push(target);
            }
        }
    }

    fn collect_media_candidates_for_messages(
        &self,
        chat_key: &ChatKey,
        messages: &[Message],
        seen_msg_ids: &mut HashSet<String>,
        out: &mut Vec<MediaDownloadTarget>,
    ) {
        for msg in messages.iter().rev() {
            if !seen_msg_ids.insert(msg.msg_id.clone()) {
                continue;
            }
            if is_downloadable_message(msg) && !msg.msg_id.is_empty() {
                out.push(MediaDownloadTarget {
                    msg_id: msg.msg_id.clone(),
                    filename: msg.filename.clone(),
                    mime_type: msg.mime_type.clone(),
                    media_kind: msg.media_kind,
                    file_size: msg.file_size,
                });
            }
            if !msg.deleted {
                for extra in self.extra_media_for(chat_key, &msg.msg_id) {
                    if extra.media_kind.is_downloadable() && !extra.media_id.is_empty() {
                        out.push(MediaDownloadTarget {
                            msg_id: extra.media_id.clone(),
                            filename: extra.filename.clone(),
                            mime_type: extra.mime_type.clone(),
                            media_kind: Some(extra.media_kind),
                            file_size: extra.file_size,
                        });
                    }
                }
            }
        }
    }

    pub(crate) fn sync_media_for_thread_panel(&mut self) {
        let Some((chat_key, thread_msgs)) = self
            .thread_panel
            .as_ref()
            .map(|p| (p.chat.clone(), p.messages.clone()))
        else {
            return;
        };
        self.reload_extra_media_for_chat(&chat_key);
        let gone_ids: HashSet<String> = self
            .store
            .list_gone_media_for_chat(&chat_key)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let hub_media_dir = self.m3.hub_media_dir();
        let quoted_msgs: Vec<Message> = self
            .quoted_messages
            .values()
            .filter(|m| m.chat == chat_key)
            .cloned()
            .collect();
        let mut seen_msg_ids = HashSet::new();
        let mut candidates = Vec::new();
        self.collect_media_candidates_for_messages(
            &chat_key,
            &quoted_msgs,
            &mut seen_msg_ids,
            &mut candidates,
        );
        self.collect_media_candidates_for_messages(
            &chat_key,
            &thread_msgs,
            &mut seen_msg_ids,
            &mut candidates,
        );
        let mut download_targets = Vec::new();
        for target in candidates {
            self.resolve_or_queue_media_item(
                &chat_key,
                target,
                &gone_ids,
                &hub_media_dir,
                &mut download_targets,
            );
        }
        if !download_targets.is_empty() {
            self.emit_sync_command(SyncCommand::DownloadChatMedia {
                chat: chat_key,
                items: download_targets,
            });
        }
        let mut unfurl_targets = Vec::new();
        for msg in thread_msgs.iter().rev() {
            if !msg.deleted
                && let Some(cls) = extract_first_unfurl_url(&msg.body, msg.media_kind.is_some())
            {
                let key = (cls.provider, cls.id.clone());
                if self.m3.unfurl_ring.get(cls.provider, &cls.id).is_none()
                    && self.m3.unfurl_in_flight.insert(key)
                {
                    unfurl_targets.push(cls);
                }
            }
        }
        for target in unfurl_targets {
            self.emit_sync_command(SyncCommand::UnfurlUrl { target });
        }
    }

    /// Product invariant (#18): immediately triggers auto-download newest-first for all
    /// uncached downloadable media (`<= 100 MiB`) whenever a chat is opened or refreshed,
    /// plus queues avatars, workspace icons, Slack custom emoji, and link unfurls.
    pub(crate) fn trigger_open_chat_media_and_metadata(&mut self) {
        let Some(chat) = self.selected_chat().cloned() else {
            return;
        };

        // 1. Chat avatar (WA / TG) or Slack workspace icon
        let now = now_epoch_secs_public();
        if chat_avatar_enabled(chat.key.provider)
            && self.preload_cached_avatar(&chat.key, now)
            && !self.m3.avatar_requested.contains(&chat.key)
            && self.sync_cmd_tx.is_some()
            && self.emit_sync_command(SyncCommand::FetchAvatar {
                chat: chat.key.clone(),
            })
        {
            self.m3.avatar_requested.insert(chat.key.clone());
        }
        if chat.key.provider == Provider::Slack
            && let Some(ws_key) = workspace_avatar_key(&chat.key.id)
        {
            let team = ws_key
                .trim_start_matches("slack:")
                .trim_end_matches(':')
                .to_owned();
            if self.preload_cached_workspace_icon(&team, now)
                && !self.m3.workspace_icon_requested.contains(&team)
                && self.sync_cmd_tx.is_some()
                && self.emit_sync_command(SyncCommand::FetchWorkspaceIcon { team: team.clone() })
            {
                self.m3.workspace_icon_requested.insert(team.clone());
            }
            if self.m3.slack_emoji_index_requested.insert(team.clone()) {
                self.emit_sync_command(SyncCommand::EnsureSlackEmojiIndex { team: team.clone() });
            } else if let Some(index) = self.m3.slack_emoji_indices.get(&team).cloned() {
                let mut media_cmds = Vec::new();
                for msg in &self.messages {
                    if msg.chat.provider != Provider::Slack {
                        continue;
                    }
                    for name in index.referenced_custom_names(&msg.body) {
                        if let Some(postbox_media::avatar::ResolvedSlackEmoji::Custom {
                            name: resolved_name,
                            url,
                        }) = index.resolve(&name)
                            && self
                                .m3
                                .slack_emoji_media_requested
                                .insert((team.clone(), resolved_name.clone()))
                        {
                            media_cmds.push(SyncCommand::FetchSlackEmojiMedia {
                                team: team.clone(),
                                name: resolved_name,
                                url,
                            });
                        }
                    }
                }
                for cmd in media_cmds {
                    self.emit_sync_command(cmd);
                }
            }
        }

        // 2. Load SQLite `message_media` + `gone_media`, resolve existing `media_cache` hits,
        //    and collect newest-first downloads for both primary and extra attachments.
        self.reload_extra_media_for_chat(&chat.key);
        let gone_ids: HashSet<String> = self
            .store
            .list_gone_media_for_chat(&chat.key)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let hub_media_dir = self.m3.hub_media_dir();
        let mut download_targets = Vec::new();
        let mut unfurl_targets = Vec::new();

        let thread_msgs: Vec<Message> = self
            .thread_panel
            .as_ref()
            .filter(|panel| panel.chat == chat.key)
            .map(|panel| panel.messages.clone())
            .unwrap_or_default();
        let quoted_msgs: Vec<Message> = self.quoted_messages.values().cloned().collect();
        let mut seen_msg_ids = HashSet::new();
        let mut candidates = Vec::new();
        self.collect_media_candidates_for_messages(
            &chat.key,
            &quoted_msgs,
            &mut seen_msg_ids,
            &mut candidates,
        );
        self.collect_media_candidates_for_messages(
            &chat.key,
            &self.messages,
            &mut seen_msg_ids,
            &mut candidates,
        );
        self.collect_media_candidates_for_messages(
            &chat.key,
            &thread_msgs,
            &mut seen_msg_ids,
            &mut candidates,
        );
        for target in candidates {
            self.resolve_or_queue_media_item(
                &chat.key,
                target,
                &gone_ids,
                &hub_media_dir,
                &mut download_targets,
            );
        }

        // 3. Collect link unfurl targets for messages containing URLs
        for msg in self.messages.iter().rev() {
            if !msg.deleted
                && let Some(cls) = extract_first_unfurl_url(&msg.body, msg.media_kind.is_some())
            {
                let key = (cls.provider, cls.id.clone());
                if self.m3.unfurl_ring.get(cls.provider, &cls.id).is_none()
                    && self.m3.unfurl_in_flight.insert(key)
                {
                    unfurl_targets.push(cls);
                }
            }
        }

        if !download_targets.is_empty() {
            self.emit_sync_command(SyncCommand::DownloadChatMedia {
                chat: chat.key.clone(),
                items: download_targets,
            });
        }
        for target in unfurl_targets {
            self.emit_sync_command(SyncCommand::UnfurlUrl { target });
        }
    }

    /// Queues an explicit user-initiated media download (overrides oversized/unavailable/failed).
    pub fn request_explicit_media_download(&mut self, msg_id: &str) -> bool {
        let primary = self
            .messages
            .iter()
            .chain(self.thread_panel.iter().flat_map(|p| p.messages.iter()))
            .find(|m| m.msg_id == msg_id)
            .cloned();
        let (chat, target) = if let Some(msg) = primary {
            (
                msg.chat,
                MediaDownloadTarget {
                    msg_id: msg.msg_id,
                    filename: msg.filename,
                    mime_type: msg.mime_type,
                    media_kind: msg.media_kind,
                    file_size: msg.file_size,
                },
            )
        } else {
            let selected_chat = self.selected_chat().map(|c| c.key.clone());
            let thread_chat = self.thread_panel.as_ref().map(|p| p.chat.clone());
            let mut found = None;
            for ((chat, _), items) in &self.m3.extra_media {
                if selected_chat.as_ref() != Some(chat) && thread_chat.as_ref() != Some(chat) {
                    continue;
                }
                if let Some(item) = items.iter().find(|item| item.media_id == msg_id) {
                    found = Some((
                        chat.clone(),
                        MediaDownloadTarget {
                            msg_id: item.media_id.clone(),
                            filename: item.filename.clone(),
                            mime_type: item.mime_type.clone(),
                            media_kind: Some(item.media_kind),
                            file_size: item.file_size,
                        },
                    ));
                    break;
                }
            }
            let Some(hit) = found else {
                return false;
            };
            hit
        };
        let pair = (chat.clone(), target.msg_id.clone());
        self.m3
            .media_statuses
            .insert(pair, MediaItemStatus::Downloading);
        self.emit_sync_command(SyncCommand::DownloadMediaExplicit { chat, target });
        true
    }

    // -------------------------------------------------------------------------
    // #20 Avatars, Workspace Icons & Slack Custom Emoji
    // -------------------------------------------------------------------------

    /// Populates `workspace_icon_paths` from the local disk cache. Returns `true` when a Hub
    /// fetch is still needed (missing or stale cache).
    pub(crate) fn preload_cached_workspace_icon(&mut self, team: &str, now_unix: i64) -> bool {
        let avatar_dir = self.m3.data_dir.join("avatars");
        match resolve_workspace_icon_cache(&self.store, &avatar_dir, team, now_unix) {
            Ok(AvatarCacheLookup::Ready(path)) => {
                self.m3
                    .workspace_icon_paths
                    .insert(team.to_owned(), Some(path));
                false
            }
            Ok(AvatarCacheLookup::Missing) => {
                self.m3.workspace_icon_paths.insert(team.to_owned(), None);
                false
            }
            Ok(AvatarCacheLookup::NeedsFetch { fallback_path }) => {
                if let Some(path) = fallback_path {
                    self.m3
                        .workspace_icon_paths
                        .insert(team.to_owned(), Some(path));
                }
                true
            }
            Err(_) => true,
        }
    }

    /// Populates `avatar_paths` from the local disk cache. Returns `true` when a Hub fetch is
    /// still needed (missing or stale cache).
    pub(crate) fn preload_cached_avatar(&mut self, chat: &ChatKey, now_unix: i64) -> bool {
        let avatar_dir = self.m3.data_dir.join("avatars");
        match resolve_avatar_cache_or_seed(&self.store, &avatar_dir, None, chat, now_unix) {
            Ok(AvatarCacheLookup::Ready(path)) => {
                self.m3.avatar_paths.insert(chat.clone(), Some(path));
                false
            }
            Ok(AvatarCacheLookup::Missing) => {
                self.m3.avatar_paths.insert(chat.clone(), None);
                false
            }
            Ok(AvatarCacheLookup::NeedsFetch { fallback_path }) => {
                if let Some(path) = fallback_path {
                    self.m3.avatar_paths.insert(chat.clone(), Some(path));
                }
                true
            }
            Err(_) => true,
        }
    }

    pub fn avatar_path_for(&self, chat: &ChatKey) -> Option<&PathBuf> {
        self.m3.avatar_paths.get(chat).and_then(Option::as_ref)
    }

    pub fn workspace_icon_path_for(&self, team: &str) -> Option<&PathBuf> {
        self.m3
            .workspace_icon_paths
            .get(team)
            .and_then(Option::as_ref)
    }

    pub fn slack_emoji_path_for(&self, team: &str, name: &str) -> Option<&PathBuf> {
        self.m3
            .slack_emoji_paths
            .get(&(team.to_owned(), name.to_owned()))
    }

    pub fn render_message_text_with_slack_emoji(&self, msg: &Message) -> String {
        if msg.chat.provider != Provider::Slack {
            return msg.body.clone();
        }
        let team = msg.chat.account.as_str();
        if let Some(index) = self.m3.slack_emoji_indices.get(team) {
            index.replace_text(&msg.body, |custom_name| Some(format!(":{custom_name}:")))
        } else {
            let empty = SlackEmojiIndex::default();
            empty.replace_text(&msg.body, |_| None)
        }
    }

    // -------------------------------------------------------------------------
    // #21 Paste-to-Attach & Drag-and-Drop Staging (Capacity 16)
    // -------------------------------------------------------------------------

    pub fn staged_attachments(&self) -> &StagedAttachments {
        &self.m3.staged_attachments
    }

    /// Handles `Ctrl+V` / `Ctrl+Shift+V` / `Shift+Insert` clipboard payload.
    /// Returns `PasteStageResult::PropagateTextPaste` when clipboard holds text so normal text
    /// paste is never hijacked!
    pub fn handle_paste_clipboard_payload(
        &mut self,
        payload: ClipboardPayload,
    ) -> PasteStageResult {
        if matches!(payload, ClipboardPayload::Text) {
            return PasteStageResult::PropagateTextPaste;
        }
        let Some(chat_key) = self.selected_chat().map(|c| c.key.clone()) else {
            self.set_status_notice("Select a chat first");
            return PasteStageResult::NoImage {
                notice: "Select a chat first",
            };
        };
        let paste_dir = self.m3.paste_dir();
        let res = self
            .m3
            .staged_attachments
            .apply_clipboard_payload(&chat_key, &paste_dir, payload);
        match &res {
            PasteStageResult::PropagateTextPaste => {}
            PasteStageResult::NoImage { notice }
            | PasteStageResult::RejectedExtension { notice } => {
                self.set_status_notice(*notice);
            }
            PasteStageResult::Staged { notice, .. } => {
                self.set_status_notice(*notice);
                self.observe_dictation_context();
            }
        }
        res
    }

    pub fn stage_dropped_files(&mut self, paths: &[PathBuf]) -> usize {
        let Some(chat_key) = self.selected_chat().map(|c| c.key.clone()) else {
            self.set_status_notice("Select a chat first");
            self.m7.card = Some(StatusCard::new(
                "attach-error",
                "Could not attach file",
                "Select a chat first",
                now_epoch_millis_public().max(0) as u64,
            ));
            return 0;
        };
        let paste_dir = self.m3.paste_dir();
        let mut staged = 0usize;
        let mut failures = Vec::new();
        for path in paths {
            match self
                .m3
                .staged_attachments
                .stage_disk_file(&chat_key, &paste_dir, path)
            {
                Ok(_) => staged += 1,
                Err(error) => {
                    let reason = match error {
                        postbox_media::MediaError::FileTooLarge => {
                            "File exceeds the 64 MB limit".to_owned()
                        }
                        postbox_media::MediaError::NotAFile => {
                            "Folders cannot be attached".to_owned()
                        }
                        postbox_media::MediaError::CapacityFull => {
                            "Attachment limit (16) reached".to_owned()
                        }
                        _ => format!("Could not read or save file: {error}"),
                    };
                    let name = path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy();
                    failures.push(format!("{reason}: {name}"));
                }
            }
        }
        if staged > 0 {
            self.set_status_notice("File attached - Enter sends, Esc discards");
            self.observe_dictation_context();
        }
        if !failures.is_empty() {
            let reason = failures.join("; ");
            self.set_status_notice(reason.clone());
            self.m7.card = Some(StatusCard::new(
                "attach-error",
                "Could not attach file",
                reason,
                now_epoch_millis_public().max(0) as u64,
            ));
        } else if self
            .m7
            .card
            .as_ref()
            .is_some_and(|card| card.id == "attach-error")
        {
            self.m7.card = None;
        }
        staged
    }

    pub fn remove_staged_attachment(&mut self, index: usize) -> bool {
        let removed = self.m3.staged_attachments.remove(index, true).is_some();
        if removed {
            self.observe_dictation_context();
        }
        removed
    }

    pub fn discard_staged_attachments(&mut self) -> bool {
        if self.m3.staged_attachments.is_empty() {
            return false;
        }
        self.m3.staged_attachments.discard_all();
        self.set_status_notice("Pasted image discarded");
        self.observe_dictation_context();
        true
    }

    /// Submits staged attachments (with optional caption on first file per `SendCapability::SingleFile`)
    /// into the durable M2 SQLite outbox (`OutboxRecord::new_file`).
    pub(crate) fn submit_staged_attachments_to_outbox(
        &mut self,
        chat_key: &ChatKey,
        caption: &str,
        reply_to: Option<String>,
    ) -> bool {
        if !self.m3.staged_attachments.guard_chat_match(chat_key) {
            self.set_status_notice("Pasted image discarded");
            return false;
        }
        let plan = self
            .m3
            .staged_attachments
            .send_plan(caption, SendCapability::SingleFile);
        if plan.is_empty() {
            return false;
        }
        let items = self.m3.staged_attachments.take_for_outbox();
        let now_ms = now_epoch_millis_public();
        let now_s = now_epoch_secs_public();
        let ts = crate::viewmodel::format_utc_rfc3339_public(now_s);

        let mut enqueued = 0usize;
        for step in plan {
            let Some(item) = items.get(step.first_index) else {
                continue;
            };
            let client_id = new_client_id_public(&mut self.local_send_seq);
            let rec = OutboxRecord::new_file(
                client_id.clone(),
                chat_key.clone(),
                step.caption.clone(),
                if step.first_index == 0 {
                    reply_to.clone()
                } else {
                    None
                },
                item.path.to_string_lossy().into_owned(),
                item.filename.clone(),
                item.sha256,
                item.byte_size,
                now_ms,
            );
            if self.store.enqueue_outbox(&rec).is_err() {
                self.set_status_notice("Outbox full; retry or discard failed sends");
                break;
            }
            let mime_type = postbox_core::mime::mime_type_for_filename(&item.filename);
            let media_kind = if item.is_image {
                MediaKind::Image
            } else if mime_type.starts_with("video/") {
                MediaKind::Video
            } else if mime_type.starts_with("audio/") {
                MediaKind::Audio
            } else {
                MediaKind::Document
            };
            let optimistic = Message {
                chat: chat_key.clone(),
                msg_id: client_id,
                sender_id: "me".into(),
                sender_name: "You".into(),
                from_me: true,
                ts: ts.clone(),
                body: step.caption,
                reply_to_id: if step.first_index == 0 {
                    reply_to.clone()
                } else {
                    None
                },
                reply_broadcast: false,
                media_kind: Some(media_kind),
                mime_type: Some(mime_type.to_owned()),
                filename: Some(item.filename.clone()),
                file_size: Some(item.byte_size),
                reactions: Vec::new(),
                read_status: ReadStatus::Sending,
                deleted: false,
            };
            let _ = self.store.upsert_message(&optimistic);
            enqueued += 1;
        }
        if enqueued > 0 {
            if let Ok(Some(mut chat)) = self.store.get_chat(chat_key)
                && self.auto_unarchive_chat_on_send(&mut chat, now_ms)
            {
                let _ = self.store.upsert_chat(&chat, now_s);
            }
            self.emit_sync_command(SyncCommand::WakeOutbox);
            self.refresh_chats_after_send(chat_key);
            self.scroll_to_latest_pending = true;
            true
        } else {
            false
        }
    }

    // -------------------------------------------------------------------------
    // #22 Full-Window Image Lightbox & Chat Gallery Navigation
    // -------------------------------------------------------------------------

    pub fn lightbox(&self) -> Option<&LightboxState> {
        self.m3.lightbox.as_ref()
    }

    pub fn open_lightbox_for_message(&mut self, msg_id: &str, now_ms: u64) -> bool {
        let Some(chat) = self.selected_chat().cloned() else {
            return false;
        };
        let mut paths = HashMap::new();
        for ((k, id), p) in &self.m3.media_paths {
            if *k == chat.key {
                paths.insert(id.clone(), p.clone());
            }
        }
        let mut extra_map: HashMap<String, Vec<ExtraMediaItem>> = HashMap::new();
        for ((k, parent_msg_id), items) in &self.m3.extra_media {
            if *k == chat.key {
                extra_map.insert(parent_msg_id.clone(), items.clone());
            }
        }
        let mut gallery = self.messages.clone();
        if let Some(panel) = self
            .thread_panel
            .as_ref()
            .filter(|panel| panel.chat == chat.key)
        {
            let mut seen: HashSet<String> = gallery.iter().map(|m| m.msg_id.clone()).collect();
            let mut added_any = false;
            for tm in &panel.messages {
                if seen.insert(tm.msg_id.clone()) {
                    gallery.push(tm.clone());
                    added_any = true;
                }
            }
            if added_any {
                gallery.sort_by(|a, b| {
                    postbox_core::views::compare_message_order(&a.ts, &a.msg_id, &b.ts, &b.msg_id)
                });
            }
        }
        let Some(lb) = LightboxState::open_for_message_with_extras(
            &chat.key, &gallery, &extra_map, msg_id, &paths, now_ms,
        ) else {
            return false;
        };
        let needs_dl = lb
            .current()
            .filter(|c| c.local_path.is_none())
            .map(|c| c.msg_id.clone());
        self.dismiss_all_modals();
        self.m3.lightbox = Some(lb);
        self.set_focus_raw(FocusTarget::Lightbox);
        if let Some(dl_id) = needs_dl {
            self.request_explicit_media_download(&dl_id);
        }
        true
    }

    pub fn open_selected_image_lightbox(&mut self, now_ms: u64) -> bool {
        let Some(msg) = self.selected_message().cloned() else {
            return false;
        };
        if is_viewer_image(&msg) {
            return self.open_lightbox_for_message(&msg.msg_id, now_ms);
        }
        if let Some(extra) = self
            .extra_media_for(&msg.chat, &msg.msg_id)
            .iter()
            .find(|e| e.media_kind.is_viewer_image())
            .cloned()
        {
            return self.open_lightbox_for_message(&extra.media_id, now_ms);
        }
        false
    }

    pub fn lightbox_prev(&mut self) -> bool {
        let moved_id = if let Some(lb) = &mut self.m3.lightbox {
            if lb.step_prev() {
                lb.current()
                    .filter(|c| c.local_path.is_none())
                    .map(|c| c.msg_id.clone())
            } else {
                return false;
            }
        } else {
            return false;
        };
        if let Some(id) = moved_id {
            self.request_explicit_media_download(&id);
        }
        true
    }

    pub fn lightbox_next(&mut self) -> bool {
        let moved_id = if let Some(lb) = &mut self.m3.lightbox {
            if lb.step_next() {
                lb.current()
                    .filter(|c| c.local_path.is_none())
                    .map(|c| c.msg_id.clone())
            } else {
                return false;
            }
        } else {
            return false;
        };
        if let Some(id) = moved_id {
            self.request_explicit_media_download(&id);
        }
        true
    }

    pub fn close_lightbox(&mut self) {
        if self.m3.lightbox.take().is_some() {
            self.set_focus_raw(FocusTarget::MessageList);
        }
    }

    pub fn close_lightbox_on_click(&mut self, now_ms: u64) -> bool {
        if let Some(lb) = &self.m3.lightbox
            && lb.should_close_on_click(now_ms)
        {
            self.close_lightbox();
            true
        } else {
            false
        }
    }

    fn with_lightbox(&mut self, f: impl FnOnce(&mut LightboxState) -> bool) -> bool {
        self.m3.lightbox.as_mut().is_some_and(f)
    }

    pub fn lightbox_zoom_in(&mut self) -> bool {
        self.with_lightbox(LightboxState::zoom_in)
    }

    pub fn lightbox_zoom_out(&mut self) -> bool {
        self.with_lightbox(LightboxState::zoom_out)
    }

    pub fn lightbox_reset_zoom(&mut self) -> bool {
        self.with_lightbox(LightboxState::reset_zoom)
    }

    pub fn lightbox_toggle_zoom(&mut self) -> bool {
        self.with_lightbox(LightboxState::toggle_zoom)
    }

    pub fn lightbox_pan_by(&mut self, dx: i32, dy: i32, max_x: i32, max_y: i32) -> bool {
        self.with_lightbox(|lb| lb.pan_by(dx, dy, max_x, max_y))
    }

    /// Hides the save confirmation chip in the lightbox control bar.
    pub fn clear_lightbox_notice(&mut self) -> bool {
        self.with_lightbox(|lb| lb.notice.take().is_some())
    }

    /// Shows a short confirmation or error chip in the lightbox control bar when open.
    pub fn set_lightbox_notice(&mut self, notice: impl Into<String>) {
        if let Some(lb) = self.m3.lightbox.as_mut() {
            lb.notice = Some(notice.into());
        }
    }

    /// Queues the photo open in the lightbox for the OS clipboard and reports the outcome in
    /// both the status line and the lightbox control bar.
    pub fn copy_lightbox_image(&mut self) -> bool {
        let path = self
            .m3
            .lightbox
            .as_ref()
            .and_then(|lb| lb.current())
            .and_then(|cur| cur.local_path.clone())
            .filter(|path| path.is_file());
        let Some(path) = path else {
            self.set_status_notice("Image not downloaded yet");
            self.set_lightbox_notice("Image not downloaded yet");
            return false;
        };
        self.m4.pending_clipboard_image = Some(path);
        self.set_status_notice("Image copied");
        self.set_lightbox_notice("Image copied");
        true
    }

    /// Copies the photo open in the lightbox into the user's `Downloads` folder.
    pub fn download_current_lightbox_image(&mut self) -> Result<PathBuf, String> {
        let dir = self.m3.downloads_dir.clone();
        self.download_current_lightbox_image_to(&dir)
    }

    /// Copies the original bytes of the open photo into `dir` without overwriting anything,
    /// then reports the outcome in the status line and in a chip in the lightbox control bar.
    pub fn download_current_lightbox_image_to(&mut self, dir: &Path) -> Result<PathBuf, String> {
        let item = self.m3.lightbox.as_ref().and_then(|lb| lb.current());
        let Some(item) = item.cloned() else {
            return Err("No photo open".to_owned());
        };
        let outcome = match &item.local_path {
            Some(src) => {
                let name = item.filename.as_deref();
                save_lightbox_image_to_dir(src, name, &item.msg_id, dir)
                    .map_err(|err| format!("Could not save photo: {err}"))
            }
            None => Err("Image still downloading...".to_owned()),
        };
        let folder = display_file_name(dir);
        let status = match &outcome {
            Ok(path) => format!("Saved {} to {folder}", display_file_name(path)),
            Err(err) => err.clone(),
        };
        let chip = match &outcome {
            Ok(_) => format!("Saved to {folder}"),
            Err(err) => err.clone(),
        };
        self.set_status_notice(status);
        if let Some(lb) = self.m3.lightbox.as_mut() {
            lb.notice = Some(chip);
        }
        outcome
    }

    /// Hands the open photo's cached file to the OS photo viewer through `launch` and reports
    /// the outcome in the lightbox bar. The lightbox stays open.
    pub fn open_lightbox_photo_externally(
        &mut self,
        launch: impl FnOnce(&Path) -> Result<(), PlatformError>,
    ) -> bool {
        let item = self.m3.lightbox.as_ref().and_then(|lb| lb.current());
        let Some(item) = item.cloned() else {
            return false;
        };
        let (opened, notice) = match item.local_path {
            None => (false, "Image still downloading..."),
            Some(path) if external_preview_allowed(&path) => match launch(&path) {
                Ok(()) => (true, "Opened in your photo viewer"),
                Err(_) => (false, "Windows could not open the photo"),
            },
            Some(_) => (false, "This file type cannot open outside Postbox"),
        };
        self.set_status_notice(notice);
        if let Some(lb) = self.m3.lightbox.as_mut() {
            lb.notice = Some(notice.to_owned());
        }
        opened
    }

    pub fn open_selected_image_externally(&mut self) -> bool {
        let path = self
            .m3
            .lightbox
            .as_ref()
            .and_then(|lb| lb.current())
            .and_then(|c| c.local_path.clone())
            .or_else(|| {
                self.selected_message()
                    .and_then(|m| self.media_path_for(&m.chat, &m.msg_id).cloned())
            });
        let Some(p) = path else {
            self.set_status_notice("No downloaded image selected");
            return false;
        };
        if !external_preview_allowed(&p) {
            self.set_status_notice("External preview blocked for unsafe file extension");
            return false;
        }
        match open_external_image(&p) {
            Ok(()) => {
                self.close_lightbox();
                true
            }
            Err(_) => {
                self.set_status_notice("Windows could not open the attachment");
                false
            }
        }
    }

    // -------------------------------------------------------------------------
    // #23 Reaction Picker (Ctrl+R), Reaction Chips, WA Double-Click & Shortcodes
    // -------------------------------------------------------------------------

    pub fn emoji_picker(&self) -> Option<&EmojiPickerState> {
        self.m3.emoji_picker.as_ref()
    }

    pub fn emoji_recents(&self) -> &[usize] {
        &self.m3.emoji_recents
    }

    /// Resolves the saved emoji strings to catalog indices. This is the only place the emoji
    /// catalog is built for recents, and it runs on first emoji use, never at startup
    /// (M5.5 RAM diet).
    fn resolve_emoji_recents_if_needed(&mut self) {
        if self.m3.pending_emoji_recents.is_empty() {
            return;
        }
        let joined = std::mem::take(&mut self.m3.pending_emoji_recents).join(",");
        self.m3.emoji_recents = EmojiCatalog::global().parse_recents(&joined);
    }

    pub fn is_reaction_pending(&self, chat: &ChatKey, msg_id: &str) -> bool {
        self.m3.pending_reactions.is_pending(chat, msg_id)
    }

    pub fn open_reaction_picker(&mut self) -> bool {
        let Some(chat) = self.selected_chat().cloned() else {
            return false;
        };
        if self.messages.is_empty() {
            return false;
        }
        self.resolve_emoji_recents_if_needed();
        let target_msg_id = if let Some(msg) = self.selected_message() {
            msg.msg_id.clone()
        } else if let Some(incoming) = self.messages.iter().rev().find(|m| !m.from_me) {
            incoming.msg_id.clone()
        } else {
            self.set_status_notice("No incoming message to react to");
            return false;
        };
        self.dismiss_all_modals();
        self.m3.emoji_picker = Some(EmojiPickerState::open(
            EmojiPickerMode::React {
                chat: chat.key,
                msg_id: target_msg_id,
            },
            &self.m3.emoji_recents,
        ));
        self.set_focus_raw(FocusTarget::EmojiPicker);
        true
    }

    pub fn open_reaction_picker_for_message(&mut self, chat: &ChatKey, msg_id: &str) -> bool {
        self.resolve_emoji_recents_if_needed();
        self.dismiss_all_modals();
        self.m3.emoji_picker = Some(EmojiPickerState::open(
            EmojiPickerMode::React {
                chat: chat.clone(),
                msg_id: msg_id.to_owned(),
            },
            &self.m3.emoji_recents,
        ));
        self.set_focus_raw(FocusTarget::EmojiPicker);
        true
    }

    pub fn open_insert_emoji_picker(&mut self) -> bool {
        self.dismiss_all_modals();
        self.resolve_emoji_recents_if_needed();
        let origin_chat = self.selected_chat().map(|c| c.key.clone());
        self.m3.emoji_picker = Some(EmojiPickerState::open(
            EmojiPickerMode::InsertIntoComposer { origin_chat },
            &self.m3.emoji_recents,
        ));
        self.set_focus_raw(FocusTarget::EmojiPicker);
        true
    }

    pub fn close_emoji_picker(&mut self) {
        if self.m3.emoji_picker.take().is_some() {
            self.set_focus_raw(FocusTarget::Composer);
        }
    }

    pub fn set_emoji_picker_query(&mut self, query: impl Into<String>) {
        if let Some(picker) = &mut self.m3.emoji_picker {
            picker.set_query(query.into(), &self.m3.emoji_recents);
        }
    }

    /// Switches the picker tab and clears its search.
    pub fn set_emoji_picker_category(&mut self, category: EmojiCategory) {
        self.resolve_emoji_recents_if_needed();
        if let Some(picker) = &mut self.m3.emoji_picker {
            picker.set_category(category, &self.m3.emoji_recents);
        }
    }

    pub fn move_emoji_picker(&mut self, delta_rows: isize, delta_cols: isize) {
        if let Some(picker) = &mut self.m3.emoji_picker {
            picker.move_grid(delta_rows, delta_cols);
        }
    }

    pub fn activate_emoji_picker_index(&mut self, match_index: usize) -> bool {
        if let Some(picker) = &mut self.m3.emoji_picker
            && match_index < picker.matches.len()
        {
            picker.selected = match_index;
        }
        self.activate_emoji_picker()
    }

    pub fn activate_emoji_picker(&mut self) -> bool {
        let Some(picker) = self.m3.emoji_picker.take() else {
            return false;
        };
        let Some(entry) = picker.selected_entry() else {
            self.set_focus_raw(FocusTarget::Composer);
            return false;
        };
        let emoji = entry.emoji.to_owned();
        self.record_emoji_recent(entry.index);

        match picker.mode {
            EmojiPickerMode::React { chat, msg_id } => {
                self.set_focus_raw(FocusTarget::MessageList);
                self.react_to_message_with_chip(&chat, &msg_id, &emoji, false)
            }
            EmojiPickerMode::InsertIntoComposer { origin_chat } => {
                let current_chat = self.selected_chat().map(|c| c.key.clone());
                if let Some(orig) = origin_chat
                    && current_chat.as_ref() != Some(&orig)
                {
                    self.append_to_chat_draft(&orig, &emoji);
                    self.set_focus_raw(FocusTarget::Composer);
                    return true;
                }
                let mut text = self.composer_text().to_owned();
                text.push_str(&emoji);
                self.set_composer_text(text);
                self.set_focus_raw(FocusTarget::Composer);
                true
            }
        }
    }

    fn record_emoji_recent(&mut self, catalog_index: usize) {
        self.resolve_emoji_recents_if_needed();
        push_recent(&mut self.m3.emoji_recents, catalog_index);
        let formatted = EmojiCatalog::global().format_recents(&self.m3.emoji_recents);
        let _ = self.store.save_emoji_recents(&formatted);
    }

    /// Reacts from the picker, a quick reaction or a double-click: adds `emoji`, or removes your
    /// reaction when `emoji` is empty. On Slack, picking an emoji you already reacted with takes
    /// it off, as Slack's own picker does. Whether your reactions stack is up to the provider
    /// (Slack does), so `_preserve_chip` is only kept for existing callers.
    pub fn react_to_message_with_chip(
        &mut self,
        chat: &ChatKey,
        msg_id: &str,
        emoji: &str,
        _preserve_chip: bool,
    ) -> bool {
        let held = chat.provider == Provider::Slack && self.holds_reaction(chat, msg_id, emoji);
        self.react_to_message_toggle(chat, msg_id, emoji, emoji.is_empty() || held)
    }

    /// Whether your reactions on `msg_id` already include `emoji`.
    fn holds_reaction(&self, chat: &ChatKey, msg_id: &str, emoji: &str) -> bool {
        let Some(msg) = self.find_loaded_message(msg_id) else {
            return false;
        };
        let mine = |r: &Reaction| r.from_me && same_emoji(&r.emoji, emoji);
        !emoji.is_empty() && &msg.chat == chat && msg.reactions.iter().any(mine)
    }

    /// Adds your `emoji` reaction, or with `remove` takes it off, on a message in the timeline or
    /// in the open thread panel. Applies it optimistically, enqueues it in
    /// `PendingReactionQueue` and dispatches `SyncCommand::ReactToMessage`.
    ///
    /// Slack keeps your other reactions and removes by naming the emoji (`remove: true`). The
    /// other providers hold one reaction per person and remove with an empty emoji.
    pub fn react_to_message_toggle(
        &mut self,
        chat: &ChatKey,
        msg_id: &str,
        emoji: &str,
        remove: bool,
    ) -> bool {
        let in_view = self.selected_chat().is_some_and(|c| &c.key == chat)
            || self.thread_panel.as_ref().is_some_and(|p| &p.chat == chat);
        if !in_view {
            self.set_status_notice("The chat changed; reaction not sent");
            return false;
        }
        let loaded = self.find_loaded_message(msg_id);
        let Some(msg) = loaded.filter(|m| &m.chat == chat) else {
            self.set_status_notice("That message is no longer loaded");
            return false;
        };
        let prev_reactions = msg.reactions.clone();
        let allow_multiple = chat.provider == Provider::Slack;
        let remove = remove || emoji.is_empty();
        let wire_emoji = if !remove {
            emoji.to_owned()
        } else if !allow_multiple {
            String::new()
        } else if !emoji.is_empty() {
            emoji.to_owned()
        } else if let Some(mine) = prev_reactions.iter().find(|r| r.from_me) {
            mine.emoji.clone()
        } else {
            self.set_status_notice("No reaction of yours to remove");
            return false;
        };
        let wire_remove = remove && allow_multiple;
        let client_id = new_client_id_public(&mut self.local_send_seq);
        let op = PendingReaction {
            remove: wire_remove,
            allow_multiple,
            ..PendingReaction::new(
                chat.clone(),
                msg_id.to_owned(),
                wire_emoji.clone(),
                client_id.clone(),
                prev_reactions.clone(),
            )
        };
        let next_reactions = match self.m3.pending_reactions.enqueue(op) {
            // Slack reactions stack on what is shown. A single-reaction provider recomputes from
            // the chips before its first pending reaction, so superseding never drifts counts.
            Ok(entry) if allow_multiple => entry.apply_to(&prev_reactions),
            Ok(entry) => entry.apply_to(&entry.previous_reactions),
            Err(err_msg) => {
                self.set_status_notice(err_msg);
                return false;
            }
        };
        let adding = !remove;
        if adding && let Some(idx) = EmojiCatalog::global().index_of(emoji) {
            self.record_emoji_recent(idx);
        }
        for msg in &mut self.messages {
            if &msg.chat == chat && msg.msg_id == msg_id {
                msg.reactions = next_reactions.clone();
            }
        }
        let _ = self
            .store
            .update_message_reactions(chat, msg_id, &next_reactions);
        self.advance_read_watermark_now(chat);
        self.rebuild_timeline_public();
        self.refresh_thread_panel_if_chat(chat);

        self.set_status_notice(if remove {
            "Removing reaction..."
        } else {
            "Reacting..."
        });
        self.emit_sync_command(SyncCommand::ReactToMessage {
            chat: chat.clone(),
            msg_id: msg_id.to_owned(),
            emoji: wire_emoji,
            remove: wire_remove,
            client_id,
        });
        true
    }

    /// A message shown in the timeline, else in the open thread panel.
    fn find_loaded_message(&self, msg_id: &str) -> Option<&Message> {
        let by_id = |m: &&Message| m.msg_id == msg_id;
        if let Some(msg) = self.messages.iter().find(by_id) {
            return Some(msg);
        }
        self.thread_panel.as_ref()?.messages.iter().find(by_id)
    }

    fn stored_reactions(&self, chat: &ChatKey, msg_id: &str) -> Vec<Reaction> {
        let stored = self.store.get_message_reactions(chat, msg_id);
        stored.ok().flatten().unwrap_or_default()
    }

    /// Slack-style chip click, in the timeline or the thread panel: your own reaction comes off,
    /// someone else's reaction gets yours added.
    pub fn click_reaction_chip(&mut self, msg_id: &str, segment_index: usize) -> bool {
        let Some(msg) = self.find_loaded_message(msg_id) else {
            return false;
        };
        let Some(clicked) = msg.reactions.get(segment_index) else {
            return false;
        };
        let (chat, emoji, remove) = (msg.chat.clone(), clicked.emoji.clone(), clicked.from_me);
        self.react_to_message_toggle(&chat, msg_id, &emoji, remove)
    }

    pub fn double_click_message_bubble(&mut self, msg_id: &str) -> bool {
        let Some(msg) = self.messages.iter().find(|m| m.msg_id == msg_id).cloned() else {
            return false;
        };
        let my_reaction = msg
            .reactions
            .iter()
            .find(|r| r.from_me)
            .map(|r| r.emoji.as_str())
            .unwrap_or("");
        match decide_bubble_double_click(msg.chat.provider, msg.from_me, my_reaction) {
            DoubleClickDecision::Ignore => false,
            DoubleClickDecision::AddThumbsUp => {
                self.react_to_message_with_chip(&msg.chat, &msg.msg_id, "👍", false)
            }
            DoubleClickDecision::RemoveThumbsUp => {
                self.react_to_message_with_chip(&msg.chat, &msg.msg_id, "", false)
            }
        }
    }

    pub fn settle_reaction_event(
        &mut self,
        chat: &ChatKey,
        msg_id: &str,
        emoji: &str,
        ok: bool,
        http_status: Option<u16>,
        now_ms: u64,
    ) {
        let attempt = ReactionAttempt {
            chat,
            msg_id,
            emoji,
            remove: false,
        };
        self.settle_reaction_attempt(attempt, ok, http_status, now_ms);
    }

    /// Settles the Hub's reply to a reaction (`main.zig:12939-12987`). A reply for anything but
    /// the latest `(emoji, remove)` of that reaction is stale and ignored.
    pub fn settle_reaction_attempt(
        &mut self,
        attempt: ReactionAttempt<'_>,
        ok: bool,
        http_status: Option<u16>,
        now_ms: u64,
    ) {
        let ReactionAttempt { chat, msg_id, .. } = attempt;
        let queue = &mut self.m3.pending_reactions;
        let pending = queue.get(attempt).cloned();
        let outcome = queue.settle_attempt(attempt, ok, http_status, now_ms);
        match outcome {
            ReactionSettleOutcome::IgnoredStale => {}
            ReactionSettleOutcome::Confirmed { notice }
            | ReactionSettleOutcome::UnknownDelivery409 { notice } => {
                if let Some(msg) = self
                    .messages
                    .iter()
                    .find(|m| &m.chat == chat && m.msg_id == msg_id)
                {
                    let reactions = msg.reactions.clone();
                    let _ = self
                        .store
                        .update_message_reactions(chat, msg_id, &reactions);
                } else if let Some(op) = &pending {
                    // Another chat: apply it to the stored chips. Reactions are idempotent, so
                    // a Hub snapshot that already has it stays as it is.
                    let stored = self.stored_reactions(chat, msg_id);
                    let next = op.apply_to(&stored);
                    if next != stored {
                        let _ = self.store.update_message_reactions(chat, msg_id, &next);
                    }
                }
                self.set_status_notice(notice);
                self.refresh_thread_panel_if_chat(chat);
            }
            ReactionSettleOutcome::RetryScheduled { notice, .. } => {
                self.set_status_notice(notice);
                self.refresh_thread_panel_if_chat(chat);
            }
            ReactionSettleOutcome::RevertedTerminal { previous, notice } => {
                // Slack takes back only this reaction. A single-reaction provider restores the
                // chips from before its first pending reaction.
                let restored = match &pending {
                    Some(op) if op.allow_multiple => {
                        let current = match self.find_loaded_message(msg_id) {
                            Some(msg) if &msg.chat == chat => msg.reactions.clone(),
                            _ => self.stored_reactions(chat, msg_id),
                        };
                        op.revert_on(&current)
                    }
                    _ => previous,
                };
                for msg in &mut self.messages {
                    if &msg.chat == chat && msg.msg_id == msg_id {
                        msg.reactions = restored.clone();
                    }
                }
                let _ = self.store.update_message_reactions(chat, msg_id, &restored);
                self.rebuild_timeline_public();
                self.refresh_thread_panel_if_chat(chat);
                self.set_status_notice(notice);
            }
        }
    }

    pub fn retry_due_reactions(&mut self, now_ms: u64) {
        let due = self.m3.pending_reactions.due_retries(now_ms);
        for entry in due {
            self.emit_sync_command(SyncCommand::ReactToMessage {
                chat: entry.chat,
                msg_id: entry.msg_id,
                emoji: entry.emoji,
                remove: entry.remove,
                client_id: entry.client_id,
            });
        }
    }

    pub fn next_reaction_retry_at_ms(&self) -> Option<u64> {
        self.m3.pending_reactions.next_retry_at_ms()
    }

    pub fn next_reaction_retry_delay_ms(&self, now_ms: u64) -> Option<u64> {
        self.next_reaction_retry_at_ms()
            .map(|at| at.saturating_sub(now_ms))
    }

    /// Re-applies active in-flight / retry-scheduled optimistic reactions onto freshly loaded
    /// messages (`IGSH-674`, `main.zig:9649, 12979-12987`). Safe & idempotent on repeated calls.
    pub(crate) fn reapply_pending_reactions(&mut self, chat: &ChatKey) {
        if self.m3.pending_reactions.is_empty() {
            return;
        }
        for pending in self.m3.pending_reactions.entries() {
            if &pending.chat != chat {
                continue;
            }
            if let Some(msg) = self
                .messages
                .iter_mut()
                .find(|m| m.msg_id == pending.msg_id)
            {
                msg.reactions = pending.apply_to(&msg.reactions);
            }
        }
    }

    // -------------------------------------------------------------------------
    // #23 & #24 Composer `@mention` & `:shortcode:` Popups (`@mention` takes priority!)
    // -------------------------------------------------------------------------

    pub fn mention_popup(&self) -> Option<&MentionPopupState> {
        self.m3.mention_popup.as_ref()
    }

    pub fn shortcode_popup(&self) -> Option<&ShortcodePopupState> {
        self.m3.shortcode_popup.as_ref()
    }

    pub fn has_composer_popup(&self) -> bool {
        self.composer_popup_target().is_some()
    }

    /// The text box the open `@mention` or `:shortcode:` popup belongs to.
    pub fn composer_popup_target(&self) -> Option<ComposerTarget> {
        self.m3
            .mention_popup
            .as_ref()
            .map(|m| m.target)
            .or_else(|| self.m3.shortcode_popup.as_ref().map(|s| s.target))
    }

    pub fn has_composer_popup_for(&self, target: ComposerTarget) -> bool {
        self.composer_popup_target() == Some(target)
    }

    fn popup_text(&self, target: ComposerTarget) -> String {
        match target {
            ComposerTarget::Main => self.composer_text().to_owned(),
            ComposerTarget::Thread => self
                .thread_panel
                .as_ref()
                .map(|p| p.composer_text.clone())
                .unwrap_or_default(),
        }
    }

    fn popup_chat(&self, target: ComposerTarget) -> Option<ChatKey> {
        match target {
            ComposerTarget::Main => self.selected_chat().map(|c| c.key.clone()),
            ComposerTarget::Thread => self.thread_panel.as_ref().map(|p| p.chat.clone()),
        }
    }

    /// Writes a completed popup back into its text box and puts the caret after it.
    fn set_popup_text(&mut self, target: ComposerTarget, text: String, caret: usize) {
        match target {
            ComposerTarget::Main => self.set_composer_text_no_popup_recursion(text),
            ComposerTarget::Thread => {
                self.set_thread_composer_text_no_popup_recursion(text);
                self.m5.pending_thread_selection = Some(caret..caret);
            }
        }
    }

    /// People to offer after `@`: recent senders in this chat first, then, in Slack, anyone
    /// who has posted anywhere in the workspace.
    fn mention_roster(&mut self, chat: Option<&ChatKey>) -> Vec<MentionCandidate> {
        let mut roster = roster_from_messages(&self.messages);
        let Some(chat) = chat.filter(|c| c.provider == Provider::Slack) else {
            return roster;
        };
        let cached = self
            .m3
            .workspace_mention_roster
            .as_ref()
            .is_some_and(|(key, _)| key == chat);
        if !cached {
            let senders = self
                .store
                .list_account_senders(chat.provider, &chat.account, MAX_WORKSPACE_MENTION_SENDERS)
                .unwrap_or_default();
            let workspace = senders
                .into_iter()
                .map(|s| MentionCandidate {
                    display_name: if s.sender_name.is_empty() {
                        s.sender_id.clone()
                    } else {
                        s.sender_name
                    },
                    handle: s.sender_id,
                    in_chat: false,
                    online: false,
                    active: true,
                })
                .collect();
            self.m3.workspace_mention_roster = Some((chat.clone(), workspace));
        }
        if let Some((_, workspace)) = &self.m3.workspace_mention_roster {
            for person in workspace {
                if !roster.iter().any(|r| r.handle == person.handle) {
                    roster.push(person.clone());
                }
            }
        }
        roster
    }

    /// Evaluates the main composer's `@mention` and `:shortcode:` popups at `caret_byte`.
    pub fn update_composer_popups_at_caret(&mut self, caret_byte: usize) {
        self.update_popups_at_caret(ComposerTarget::Main, caret_byte);
    }

    /// Evaluates `@mention` (priority 1) and `:shortcode:` (priority 2) popups for `target` at
    /// `caret_byte`. Closed `:code:` shortcodes auto-replace immediately (`main.zig:13041-13050`).
    pub fn update_popups_at_caret(&mut self, target: ComposerTarget, caret_byte: usize) {
        let text = self.popup_text(target);
        let chat = self.popup_chat(target);
        let provider = chat.as_ref().map_or(Provider::Whatsapp, |c| c.provider);

        // Priority 1: @mention autocomplete
        if let Some(span) = detect_mention_at_caret(&text, caret_byte) {
            self.m3.shortcode_popup = None;
            let roster = self.mention_roster(chat.as_ref());
            let mut matches = rank_mentions(&span.query, &roster, provider);
            matches.truncate(MAX_MENTION_POPUP_ROWS);
            if matches.is_empty() {
                self.m3.mention_popup = None;
            } else {
                let status = format_mention_status(&matches);
                self.set_status_notice(status);
                self.m3.mention_popup = Some(MentionPopupState {
                    target,
                    span,
                    matches,
                    selected: 0,
                });
            }
            return;
        }
        self.m3.mention_popup = None;

        // Priority 2: :shortcode: autocomplete
        if let Some(typing) = detect_shortcode_at_caret(&text, caret_byte) {
            let catalog = EmojiCatalog::global();
            if typing.closed {
                self.m3.shortcode_popup = None;
                if let Some(emoji) = catalog.resolve_shortcode(&typing.query) {
                    let (replaced, new_caret) = replace_shortcode_token(&text, &typing, emoji);
                    self.set_popup_text(target, replaced, new_caret);
                    if let Some(idx) = catalog.index_of(emoji) {
                        self.record_emoji_recent(idx);
                    }
                }
                return;
            }
            let matches = catalog.match_shortcodes(&typing.query);
            if matches.is_empty() {
                self.m3.shortcode_popup = None;
            } else {
                self.m3.shortcode_popup = Some(ShortcodePopupState {
                    target,
                    typing,
                    matches,
                    selected: 0,
                });
            }
        } else {
            self.m3.shortcode_popup = None;
        }
    }

    pub fn composer_popup_prev(&mut self) -> bool {
        if let Some(m) = &mut self.m3.mention_popup {
            let len = m.matches.len();
            if len > 0 {
                m.selected = (m.selected + len - 1) % len;
            }
            return true;
        }
        if let Some(s) = &mut self.m3.shortcode_popup {
            let len = s.matches.len();
            if len > 0 {
                s.selected = (s.selected + len - 1) % len;
            }
            return true;
        }
        false
    }

    pub fn composer_popup_next(&mut self) -> bool {
        if let Some(m) = &mut self.m3.mention_popup {
            let len = m.matches.len();
            if len > 0 {
                m.selected = (m.selected + 1) % len;
            }
            return true;
        }
        if let Some(s) = &mut self.m3.shortcode_popup {
            let len = s.matches.len();
            if len > 0 {
                s.selected = (s.selected + 1) % len;
            }
            return true;
        }
        false
    }

    /// Inserts the highlighted suggestion into the text box the popup belongs to.
    pub fn accept_composer_popup(&mut self) -> bool {
        if let Some(popup) = self.m3.mention_popup.take()
            && let Some(chosen) = popup.matches.get(popup.selected)
        {
            let provider = self
                .popup_chat(popup.target)
                .map_or(Provider::Whatsapp, |c| c.provider);
            let replacement = format_mention_insertion(provider, chosen);
            let text = self.popup_text(popup.target);
            let (replaced, caret) = replace_mention_token(&text, &popup.span, &replacement);
            self.set_popup_text(popup.target, replaced, caret);
            self.set_status_notice("Mention added");
            return true;
        }
        if let Some(popup) = self.m3.shortcode_popup.take()
            && let Some(chosen) = popup.matches.get(popup.selected)
        {
            let text = self.popup_text(popup.target);
            let (replaced, caret) = replace_shortcode_token(&text, &popup.typing, chosen.emoji);
            self.set_popup_text(popup.target, replaced, caret);
            if let Some(idx) = EmojiCatalog::global().index_of(chosen.emoji) {
                self.record_emoji_recent(idx);
            }
            return true;
        }
        false
    }

    pub fn close_composer_popup(&mut self) -> bool {
        let had = self.m3.mention_popup.is_some() || self.m3.shortcode_popup.is_some();
        self.m3.mention_popup = None;
        self.m3.shortcode_popup = None;
        had
    }

    // -------------------------------------------------------------------------
    // #25 Link Unfurl Cards
    // -------------------------------------------------------------------------

    pub fn unfurl_card_for_message(&self, msg: &Message) -> Option<(&UnfurlCard, ClassifiedUrl)> {
        if msg.deleted {
            return None;
        }
        let cls = extract_first_unfurl_url(&msg.body, msg.media_kind.is_some())?;
        let card = self.m3.unfurl_ring.get(cls.provider, &cls.id)?;
        if cls.provider == UnfurlProvider::Image && card.thumb_path.is_none() {
            return None;
        }
        Some((card, cls))
    }

    // -------------------------------------------------------------------------
    // #26 Giphy Picker (`Ctrl+K > Send a GIF`, 4×3 grid + 5-field target guard)
    // -------------------------------------------------------------------------

    pub fn giphy_picker(&self) -> &GiphyPickerState {
        &self.m3.giphy_picker
    }

    pub fn giphy_preview_path(&self, index: usize) -> Option<&PathBuf> {
        self.m3.giphy_preview_paths.get(&index)
    }

    pub fn current_giphy_target(&self) -> Option<GiphyTarget> {
        let chat = self.selected_chat()?.key.clone();
        let reply_id = self.reply_to_msg_id();
        let reply_sender = reply_id.and_then(|id| {
            self.messages
                .iter()
                .find(|m| m.msg_id == id)
                .map(|m| m.sender_name.as_str())
        });
        Some(GiphyTarget::new(chat, reply_id, reply_sender))
    }

    pub fn open_giphy_picker(&mut self) -> bool {
        let Some(target) = self.current_giphy_target() else {
            self.set_status_notice("Select a chat first");
            return false;
        };
        if !self.m3.giphy_key_available {
            self.dismiss_all_modals();
            self.m3.giphy_preview_paths.clear();
            self.m3.giphy_picker.begin(target, false, String::new());
            self.set_focus_raw(FocusTarget::GiphyPicker);
            self.set_status_notice(GIPHY_MSG_NEEDS_KEY);
            return true;
        }
        self.dismiss_all_modals();
        self.m3.giphy_preview_paths.clear();
        let gen_id = self
            .m3
            .giphy_picker
            .begin(target.clone(), true, String::new());
        self.set_focus_raw(FocusTarget::GiphyPicker);
        self.emit_sync_command(SyncCommand::SearchGiphy {
            query: String::new(),
            offset: 0,
            generation: gen_id,
            target,
        });
        true
    }

    pub fn set_giphy_query(&mut self, query: impl Into<String>) {
        // Typing in Giphy search box does NOT fire a network call on every keystroke (`main.zig:13472`).
        self.m3.giphy_picker.query = query.into();
    }

    pub fn submit_giphy_search(&mut self) -> bool {
        let Some(target) = self.current_giphy_target() else {
            return false;
        };
        let q = self.m3.giphy_picker.query.trim_matches(' ').to_owned();
        self.m3.giphy_preview_paths.clear();
        let gen_id =
            self.m3
                .giphy_picker
                .begin(target.clone(), self.m3.giphy_key_available, q.clone());
        if self.m3.giphy_picker.status == GiphyStatus::Loading {
            self.emit_sync_command(SyncCommand::SearchGiphy {
                query: q,
                offset: 0,
                generation: gen_id,
                target,
            });
            true
        } else {
            false
        }
    }

    pub fn activate_giphy_enter(&mut self) -> bool {
        if self.m3.giphy_picker.enter_should_search() {
            return self.submit_giphy_search();
        }
        let idx = self.m3.giphy_picker.selected;
        self.request_giphy_tile_download(idx)
    }

    pub fn request_giphy_tile_download(&mut self, index: usize) -> bool {
        if self.m3.giphy_picker.status != GiphyStatus::Ready {
            return false;
        }
        let Some(item) = self.m3.giphy_picker.items.get(index).cloned() else {
            return false;
        };
        let Some(target) = self.m3.giphy_picker.target.clone() else {
            return false;
        };
        // A repeated click or Enter must not restart the download already running.
        if self.m3.giphy_picker.downloading_index == Some(index) {
            return true;
        }
        let Some(download_generation) = self.m3.giphy_picker.begin_download(index) else {
            return false;
        };
        let gen_id = self.m3.giphy_picker.generation;
        self.set_status_notice(GIPHY_MSG_DOWNLOADING);
        self.emit_sync_command(SyncCommand::DownloadGiphyGif {
            url: item.attach_url().to_owned(),
            gif_id: item.id,
            index,
            generation: gen_id,
            download_generation,
            target,
        });
        true
    }

    pub fn move_giphy_picker(&mut self, delta_rows: isize, delta_cols: isize) {
        self.m3.giphy_picker.move_grid(delta_rows, delta_cols);
    }

    /// Scrolls the visible tiles by whole rows. Returns `false` at either end.
    pub fn scroll_giphy_picker(&mut self, delta_rows: isize) -> bool {
        self.m3.giphy_picker.scroll_rows(delta_rows)
    }

    pub fn close_giphy_picker(&mut self) {
        if self.m3.giphy_picker.is_open() {
            let gen_id = self.m3.giphy_picker.generation;
            self.m3.giphy_picker.cancel();
            self.m3.giphy_preview_paths.clear();
            self.emit_sync_command(SyncCommand::CancelGiphy { generation: gen_id });
            self.set_focus_raw(FocusTarget::Composer);
        }
    }

    /// Completes a downloaded GIPHY GIF with the 5-field target race guard (`main.zig:13943-13980`).
    pub(crate) fn apply_giphy_download_ready(
        &mut self,
        generation: u64,
        download_generation: u64,
        reply_target: &GiphyTarget,
        index: usize,
        gif_id: &str,
        bytes: &[u8],
    ) {
        // Silently drop stale callbacks when picker is closed or generation moved on.
        if !self.m3.giphy_picker.is_open() || self.m3.giphy_picker.generation != generation {
            return;
        }
        let live_target = self.current_giphy_target();
        if live_target.as_ref() != Some(reply_target) {
            self.m3.giphy_picker.cancel();
            self.m3.giphy_preview_paths.clear();
            self.set_focus_raw(FocusTarget::Composer);
            self.set_status_notice(postbox_media::giphy::GIPHY_MSG_TARGET_CHANGED);
            return;
        }
        // Drop superseded, ABA, or unsolicited download callbacks (e.g., rapid tile 0 -> tile 2
        // or tile 0 -> tile 2 -> tile 0).
        if !self
            .m3
            .giphy_picker
            .is_active_download(generation, index, download_generation)
        {
            return;
        }
        match self
            .m3
            .giphy_picker
            .select_for_staging(generation, live_target.as_ref(), index)
        {
            Err(notice) => {
                self.m3.giphy_picker.cancel();
                self.m3.giphy_preview_paths.clear();
                self.set_focus_raw(FocusTarget::Composer);
                self.set_status_notice(notice);
            }
            Ok(_chosen) => {
                let Some(chat) = self.selected_chat().map(|c| c.key.clone()) else {
                    self.m3.giphy_picker.cancel();
                    self.m3.giphy_preview_paths.clear();
                    self.set_focus_raw(FocusTarget::Composer);
                    self.set_status_notice(GIPHY_MSG_SAVE_FAILED);
                    return;
                };
                let paste_dir = self.m3.paste_dir();
                let filename = format!("{gif_id}.gif");
                match self
                    .m3
                    .staged_attachments
                    .stage_bytes(&chat, &paste_dir, &filename, "gif", bytes)
                {
                    Ok(_) => {
                        self.m3.giphy_picker.cancel();
                        self.m3.giphy_preview_paths.clear();
                        self.set_focus_raw(FocusTarget::Composer);
                        self.set_status_notice("Image ready... Enter sends, Esc discards");
                    }
                    Err(postbox_media::MediaError::CapacityFull) => {
                        self.m3.giphy_picker.cancel();
                        self.m3.giphy_preview_paths.clear();
                        self.set_focus_raw(FocusTarget::Composer);
                        self.set_status_notice(GIPHY_MSG_ATTACH_FAILED);
                    }
                    Err(_) => {
                        self.m3.giphy_picker.cancel();
                        self.m3.giphy_preview_paths.clear();
                        self.set_focus_raw(FocusTarget::Composer);
                        self.set_status_notice(GIPHY_MSG_SAVE_FAILED);
                    }
                }
            }
        }
    }
}
