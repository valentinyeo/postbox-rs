mod archive_undo;
mod hibernate;
mod keep_open_chat;

use crate::geometry::RowGeometry;
use crate::m3::{ComposerTarget, M3State};
use crate::m4::M4State;
use crate::m5::M5State;
use crate::m6::M6State;
use crate::palette::{
    PaletteCatalogContext, PaletteCommand, PaletteEntry, PaletteEntryKind, PaletteFilterInput,
    PaletteMode, PaletteSection, PaletteState, build_palette_items, filter_palette,
};
use crate::sync_bridge::{HubConnectionStatus, SyncBridge, SyncCommand, SyncEvent};
use crate::timeline::{
    TimelineItem, TimelineOptions, build_timeline_items_with_options, extract_links_and_media,
    interleave_staged_reply_drafts, is_safe_link_target,
};
use postbox_core::archive::{
    ArchiveStatus, ArchiveTable, PendingArchiveIntent, archive_baseline, unix_seconds,
};
use postbox_core::deep_link::DeepLinkTarget;
use postbox_core::dictation::DictationLanguage;
use postbox_core::drafts::validate_draft_text;
use postbox_core::hibernate::{HibernateRule, HibernateTarget};
use postbox_core::outbox::{OutboxRecord, generate_client_id};
use postbox_core::read::{PendingReadQueue, ReadState, should_auto_mark_read};
use postbox_core::threads::{can_broadcast, in_thread, local_thread_root, replies_fold};
use postbox_core::views::{merge_order, save_order};
use postbox_core::{
    Account, Chat, ChatKey, Draft, FontScale, Message, Provider, ReadStatus, StagedReplyDraft,
    ThemeChoice, UiSettings, ViewTab,
};
use postbox_keymap::{
    Action, CtrlBadgeState, InboxChord, Keymap, LatestChord, LatestChordOutcome,
    ctrl_a_selects_chats,
};
use postbox_media::drain::MediaItemStatus;
use postbox_store::{MessageCursor, Store, StoreError};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_CHATS_QUERY: usize = 500;
const MAX_MESSAGES_QUERY: usize = 200;
const MAX_FTS_HITS: usize = 20;
const PAGE_STEP_CHATS: usize = 10;
const PAGE_STEP_MESSAGES: usize = 10;
const OLDER_PAGE_LIMIT: usize = 80;
const MAX_HISTORY_MESSAGES: usize = 1000;
/// Most local history a jump to a quoted message may load.
const MAX_JUMP_HISTORY_MESSAGES: usize = 5_000;
/// Older messages loaded above a jump target, so it never opens on the very first row.
const JUMP_CONTEXT_MESSAGES: usize = 20;

/// Launch bundle passed from `postbox-app` to either desktop GPUI or headless mode.
pub struct PostboxLaunchContext {
    pub store: Store,
    pub keymap: Keymap,
    pub version: String,
    pub started_at: Instant,
    pub hub_status: HubConnectionStatus,
    pub sync_bridge: Option<SyncBridge>,
    pub data_dir: PathBuf,
    pub giphy_key_available: bool,
    pub deepgram_key_available: bool,
    pub llm_format_key_available: bool,
    /// M5.5 RAM diet: working-set trim + `GetProcessMemoryInfo` telemetry. `None` in tests that
    /// do not exercise the OS hook; the shell falls back to a no-op trim.
    pub memory_platform: Option<std::sync::Arc<dyn postbox_platform::MemoryPressure>>,
    /// Milestone 6: Windows Media Foundation + Intel Arc DXVA (mock on Linux/tests).
    pub video_backend: Option<std::sync::Arc<dyn postbox_platform::VideoBackend>>,
    /// Milestone 6: WASAPI render stream that clocks inline video playback.
    pub audio_backend: Option<std::sync::Arc<dyn postbox_platform::AudioBackend>>,
    /// Milestone 6: disk cache for video thumbnails (keyed by video content SHA-256).
    pub video_thumb_cache: Option<postbox_media::VideoThumbnailCache>,
    /// Milestone 7: `postbox://` URL this launch should open.
    pub startup_link: Option<String>,
    /// Milestone 7: the previous run's exit record, so a crash can be reported.
    pub last_exit_record: Option<postbox_core::crash::ExitRecord>,
    /// Milestone 7: `false` in tests and in CI, so no registry, mutex or pipe is touched.
    pub os_integration: bool,
    /// Milestone 7: manifest/archive source for "Check for updates". `None` keeps the shell
    /// offline; the app injects the GitHub Releases source.
    pub release_source: Option<std::sync::Arc<dyn postbox_platform::ReleaseSource>>,
    /// Milestone 7: window geometry the updater relaunch should restore, so the new build
    /// opens maximized on the same monitor.
    pub restore_window: Option<postbox_platform::WindowState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    ChatList,
    MessageList,
    Composer,
    ThreadComposer,
    ThreadBroadcast,
    Palette,
    ShortcutsOverlay,
    EmojiPicker,
    Lightbox,
    GiphyPicker,
    VideoPlayer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarChatRow {
    pub chat: Chat,
    pub archive_status: ArchiveStatus,
    pub draft_preview: Option<String>,
    pub bulk_selected: bool,
    pub active: bool,
    pub slot_badge: Option<u8>,
    pub staged_reply_count: usize,
}

#[derive(Debug, Clone)]
pub struct ThreadPanelState {
    pub chat: ChatKey,
    pub root_msg_id: String,
    pub messages: Vec<Message>,
    pub timeline_items: Vec<TimelineItem>,
    pub composer_text: String,
    pub broadcast: bool,
    pub focus_on_broadcast: bool,
    pub exhausted: bool,
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Appends every link target in `items` that is not already in `out`.
fn push_unique(out: &mut Vec<String>, items: Vec<String>) {
    for item in items {
        if !out.iter().any(|existing| existing == &item) {
            out.push(item);
        }
    }
}

fn now_epoch_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Formats a Unix epoch timestamp (seconds) as UTC RFC3339 (`YYYY-MM-DDTHH:MM:SSZ`)
/// using Howard Hinnant's civil-from-days algorithm without external dependencies.
fn format_utc_rfc3339(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs_of_day = epoch_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn new_client_id(seq: &mut u64) -> String {
    *seq = seq.saturating_add(1);
    if let Ok(cid) = generate_client_id() {
        return cid;
    }
    let now = now_epoch_millis() as u64;
    format!("{now:016x}{:016x}", *seq)
}

pub(crate) fn now_epoch_secs_public() -> i64 {
    now_epoch_secs()
}

pub(crate) fn now_epoch_millis_public() -> i64 {
    now_epoch_millis()
}

pub(crate) fn format_utc_rfc3339_public(epoch_secs: i64) -> String {
    format_utc_rfc3339(epoch_secs)
}

pub(crate) fn new_client_id_public(seq: &mut u64) -> String {
    new_client_id(seq)
}

/// Index of `msg_id` in `messages`: the exact id first, then ignoring account prefixes.
pub(crate) fn position_by_msg_id(messages: &[Message], msg_id: &str) -> Option<usize> {
    if let Some(idx) = messages.iter().position(|m| m.msg_id == msg_id) {
        return Some(idx);
    }
    let bare = strip_msg_account_prefix(msg_id);
    if bare.is_empty() {
        return None;
    }
    messages
        .iter()
        .position(|m| strip_msg_account_prefix(&m.msg_id) == bare)
}

/// Timeline row that shows the message at `msg_idx`, or `None` when it is folded away.
pub(crate) fn timeline_row_ix(items: &[TimelineItem], msg_idx: usize) -> Option<usize> {
    items.iter().position(
        |item| matches!(item, TimelineItem::MessageRow { index, .. } if *index == msg_idx),
    )
}

/// Longest quoted snippet, in chars, the reply preview shows before it adds an ellipsis.
const REPLY_SNIPPET_MAX_CHARS: usize = 80;

/// Strips a bridge's account prefix (`business:3A9DD...`) from a message id so a reply's
/// unprefixed `quoted_msg_id` still resolves the loaded message. Bare ids and Slack
/// timestamps stay untouched.
fn strip_msg_account_prefix(id: &str) -> &str {
    let Some((prefix, suffix)) = id.split_once(':') else {
        return id;
    };
    let valid_prefix = !prefix.is_empty()
        && prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if valid_prefix && !suffix.is_empty() {
        suffix
    } else {
        id
    }
}

/// Drops a leading `> quoted` block from a reply body, so a nested reply's snippet starts
/// with what was actually said rather than the previous quote lines.
fn strip_leading_quote_block(body: &str) -> &str {
    let mut cursor = body;
    while let Some((line, rest)) = cursor.split_once('\n') {
        let trimmed = line.trim_start();
        if trimmed == ">" || trimmed.starts_with("> ") {
            cursor = rest;
        } else {
            break;
        }
    }
    if cursor == body {
        return body;
    }
    if let Some((line, rest)) = cursor.split_once('\n')
        && line.trim().is_empty()
    {
        return rest;
    }
    cursor
}

/// One line of a quoted message: whitespace runs collapse to single spaces and long text
/// ends in an ellipsis. A message with no text shows its filename, or `[Media]`.
fn reply_snippet(msg: &Message) -> String {
    let body = if msg.reply_to_id.is_some() {
        let stripped = strip_leading_quote_block(&msg.body);
        if stripped.trim().is_empty() {
            msg.body.as_str()
        } else {
            stripped
        }
    } else {
        msg.body.as_str()
    };
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return msg
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("[Media]")
            .to_owned();
    }
    match collapsed.char_indices().nth(REPLY_SNIPPET_MAX_CHARS) {
        Some((cut, _)) => format!("{}…", collapsed[..cut].trim_end()),
        None => collapsed,
    }
}

#[derive(Debug, Clone)]
struct AttachmentTarget {
    chat: ChatKey,
    media_id: String,
    media_kind: postbox_core::MediaKind,
    filename: Option<String>,
    file_size: Option<u64>,
}

/// Pure headless view-model/controller driving Postbox UI state from `Store` and `Keymap`.
/// Compiles and executes without GPU on both Linux and Windows.
pub struct PostboxViewModel {
    pub(crate) store: Store,
    keymap: Keymap,
    version: String,

    hub_status: HubConnectionStatus,
    pub(crate) sync_cmd_tx: Option<async_channel::Sender<SyncCommand>>,
    emitted_sync_commands: Vec<SyncCommand>,

    theme: ThemeChoice,
    font_scale: FontScale,
    view_order: Vec<String>,
    /// The app owner's display name, persisted in `ui.owner_name`, so voice note summaries
    /// address the user directly instead of talking about "the reader".
    owner_name: Option<String>,
    show_archived_by_view: BTreeMap<String, bool>,
    view_selected_chat: BTreeMap<String, ChatKey>,
    pub(crate) dictation_language: DictationLanguage,
    pub(crate) playback_speed_pct: u16,
    slack_threads_by_account: BTreeMap<String, bool>,
    replies_fold_by_chat: BTreeMap<ChatKey, bool>,

    pub(crate) archive_table: ArchiveTable,
    /// PORU-47: archives `Ctrl+Z` / `Z` can take back, newest last.
    archive_undo_stack: Vec<archive_undo::ArchiveUndoEntry>,
    read_state: ReadState,
    pending_reads: PendingReadQueue,
    user_viewed: bool,

    active_view: Option<ViewTab>,
    accounts: Vec<Account>,
    show_archived_only: bool,
    unread_only: bool,
    search_filter: String,

    pub(crate) chats: Vec<Chat>,
    selected_chat_idx: Option<usize>,
    last_fetched_chat_ts: HashMap<ChatKey, String>,
    bulk_selected: BTreeSet<ChatKey>,
    pub(crate) drafts: BTreeMap<ChatKey, Draft>,
    staged_reply_drafts: HashMap<ChatKey, Vec<StagedReplyDraft>>,
    staged_reply_revision: u64,
    staged_reply_seq: u64,
    /// The staged reply loaded into its chat's composer by Edit.
    editing_staged_reply_id: Option<String>,
    /// Last staged reply id jumped to from the header pill, so repeated clicks cycle cleanly.
    staged_reply_jump_cursor: Option<String>,

    pub(crate) messages: Vec<Message>,
    /// Parents of loaded replies that sit outside the loaded history, by the reply's quoted id.
    pub(crate) quoted_messages: HashMap<String, Message>,
    loaded_message_limit: usize,
    pub(crate) outbox_for_chat: Vec<OutboxRecord>,
    timeline_items: Vec<TimelineItem>,
    pub(crate) selected_message_idx: Option<usize>,
    pub(crate) marked_messages: BTreeSet<String>,
    pub(crate) reply_to_msg_id: Option<String>,
    exhausted_chats: BTreeSet<ChatKey>,

    pub(crate) thread_panel: Option<ThreadPanelState>,

    pub(crate) composer_text: String,
    pub(crate) focus: FocusTarget,
    pub(crate) palette: PaletteState,
    shortcuts_open: bool,
    shortcuts_return_focus: FocusTarget,
    ctrl_badges: CtrlBadgeState,
    inbox_chord: InboxChord,
    latest_chord: LatestChord,

    pub(crate) status_notice: Option<String>,
    pub(crate) title_notice: Option<String>,
    quit_requested: bool,
    sync_requested: bool,
    pending_attachment_picker: Option<ChatKey>,
    pending_external_video: Option<(ChatKey, String)>,
    pending_external_document: Option<(ChatKey, String, String)>,
    pending_external_url: Option<String>,
    pub(crate) scroll_to_latest_pending: bool,
    scroll_to_timeline_index_pending: Option<usize>,
    scroll_to_thread_timeline_index_pending: Option<usize>,
    refresh_count: u64,
    pub(crate) local_send_seq: u64,
    pub(crate) m3: M3State,
    pub(crate) m4: M4State,
    pub(crate) m5: M5State,
    pub(crate) m6: M6State,
    /// Milestone 7: deep links, the "Chat not found" card and the updater state.
    pub(crate) m7: crate::m7::M7State,
    /// Milestone 7: per-chat high-water mark so a replayed page never toasts twice.
    pub(crate) notification_gate: postbox_core::toast::NotificationGate,
    /// Milestone 7: set by the palette command, cleared by whoever starts the real check.
    pub(crate) update_check_requested: bool,
    /// Milestone 7: set by the "Restart to install update" palette entry.
    pub(crate) update_restart_requested: bool,
    /// PORU-59: hibernated chats and workspaces in force, soonest wake first.
    hibernations: Vec<HibernateRule>,
    /// PORU-59: the chat or workspace the open wake-time picker will hibernate.
    hibernate_pending: Option<(HibernateTarget, String)>,
    /// PORU-59: the sidebar lists only hibernated chats.
    show_hibernated_only: bool,
    /// PORU-59: test clock `(now_unix, tz_offset_secs)`; `None` reads the OS clock.
    hibernate_clock_override: Option<(i64, i32)>,
}

impl PostboxViewModel {
    /// Creates a ViewModel before any view is active (`window_title() == "Postbox v<ver>"`).
    pub fn new_uninitialized(store: Store, keymap: Keymap, version: impl Into<String>) -> Self {
        let settings = store.load_ui_settings().unwrap_or_default();
        let archive_table = store.load_archive_table().unwrap_or_default();
        let read_state = store.load_read_state().unwrap_or_default();
        let pending_reads = store.load_pending_reads().unwrap_or_default();
        let _ = store.prune_expired_hibernations(now_epoch_secs());
        let hibernations = store
            .list_active_hibernations(now_epoch_secs())
            .unwrap_or_default();
        let mut drafts = BTreeMap::new();
        if let Ok(loaded) = store.list_drafts() {
            for draft in loaded {
                if !draft.text_body.is_empty() || draft.staged_image_path.is_some() {
                    drafts.insert(draft.chat.clone(), draft);
                }
            }
        }
        let mut staged_reply_drafts: HashMap<ChatKey, Vec<StagedReplyDraft>> = HashMap::new();
        for draft in store.list_staged_reply_drafts(None).unwrap_or_default() {
            staged_reply_drafts
                .entry(draft.chat.clone())
                .or_default()
                .push(draft);
        }
        let mut show_archived_by_view = BTreeMap::new();
        if settings.show_archived {
            show_archived_by_view.insert("all".to_owned(), true);
        }
        let mut m3 = M3State::default();
        if let Ok(saved_recents) = store.load_emoji_recents() {
            // M5.5 RAM diet: keep the saved emoji strings and only resolve them to catalog
            // indices the first time the user reacts or opens the picker. Startup never builds
            // the 1,923-entry emoji table for a session that never uses emoji.
            m3.pending_emoji_recents = saved_recents;
        }
        let saved_speed = store
            .load_playback_speed()
            .unwrap_or(postbox_core::voice::PlaybackSpeed::X1);
        let saved_dictation_lang = store
            .load_dictation_language()
            .unwrap_or(DictationLanguage::Automatic);
        let m4 = M4State {
            playback_speed: saved_speed,
            played_keys: store.list_played_voice_keys().unwrap_or_default(),
            resume_positions: store.load_all_voice_positions().unwrap_or_default(),
            selected_microphone: store.load_microphone_preference().ok().flatten(),
            ..M4State::default()
        };

        Self {
            store,
            keymap,
            version: version.into(),
            hub_status: HubConnectionStatus::default(),
            sync_cmd_tx: None,
            emitted_sync_commands: Vec::new(),
            theme: settings.theme,
            font_scale: settings.font_scale,
            view_order: settings.view_order,
            owner_name: settings.owner_name,
            show_archived_by_view,
            view_selected_chat: BTreeMap::new(),
            dictation_language: saved_dictation_lang,
            playback_speed_pct: saved_speed.percent(),
            slack_threads_by_account: BTreeMap::new(),
            replies_fold_by_chat: BTreeMap::new(),
            archive_table,
            archive_undo_stack: Vec::new(),
            read_state,
            pending_reads,
            user_viewed: false,
            active_view: None,
            accounts: Vec::new(),
            show_archived_only: false,
            unread_only: false,
            search_filter: String::new(),
            chats: Vec::new(),
            selected_chat_idx: None,
            last_fetched_chat_ts: HashMap::new(),
            bulk_selected: BTreeSet::new(),
            drafts,
            staged_reply_drafts,
            staged_reply_revision: 0,
            staged_reply_seq: 0,
            editing_staged_reply_id: None,
            staged_reply_jump_cursor: None,
            messages: Vec::new(),
            quoted_messages: HashMap::new(),
            loaded_message_limit: MAX_MESSAGES_QUERY,
            outbox_for_chat: Vec::new(),
            timeline_items: Vec::new(),
            selected_message_idx: None,
            marked_messages: BTreeSet::new(),
            reply_to_msg_id: None,
            exhausted_chats: BTreeSet::new(),
            thread_panel: None,
            composer_text: String::new(),
            focus: FocusTarget::ChatList,
            palette: PaletteState::default(),
            shortcuts_open: false,
            shortcuts_return_focus: FocusTarget::ChatList,
            ctrl_badges: CtrlBadgeState::default(),
            inbox_chord: InboxChord::default(),
            latest_chord: LatestChord::default(),
            status_notice: None,
            title_notice: None,
            quit_requested: false,
            sync_requested: false,
            pending_attachment_picker: None,
            pending_external_video: None,
            pending_external_document: None,
            pending_external_url: None,
            scroll_to_latest_pending: false,
            scroll_to_timeline_index_pending: None,
            scroll_to_thread_timeline_index_pending: None,
            refresh_count: 0,
            local_send_seq: 0,
            m3,
            m4,
            m5: M5State::default(),
            m6: M6State::default(),
            m7: crate::m7::M7State::default(),
            notification_gate: postbox_core::toast::NotificationGate::new(),
            update_check_requested: false,
            update_restart_requested: false,
            hibernations,
            hibernate_pending: None,
            show_hibernated_only: false,
            hibernate_clock_override: None,
        }
    }

    /// Activates `CombinedInbox` and loads accounts, chats, messages, and initial M3
    /// auto-download/avatar/unfurl triggers. Call AFTER `with_hub_status`, `with_data_dir`,
    /// `with_giphy_key_available`, and `attach_sync_sender` when starting from `new_uninitialized`.
    pub fn initialize(&mut self) {
        self.active_view = Some(ViewTab::CombinedInbox);
        self.refresh_all();
    }

    /// Creates a fully initialized ViewModel with `CombinedInbox` active, accounts ordered,
    /// chats loaded, and initial chat messages populated (`user_viewed` remains `false`).
    pub fn new(store: Store, keymap: Keymap, version: impl Into<String>) -> Self {
        let mut vm = Self::new_uninitialized(store, keymap, version);
        vm.initialize();
        vm
    }

    pub fn with_hub_status(mut self, status: HubConnectionStatus) -> Self {
        self.set_hub_status(status);
        self
    }

    pub fn attach_sync_sender(&mut self, tx: async_channel::Sender<SyncCommand>) {
        self.sync_cmd_tx = Some(tx);
    }

    pub fn take_emitted_sync_commands(&mut self) -> Vec<SyncCommand> {
        std::mem::take(&mut self.emitted_sync_commands)
    }

    pub(crate) fn emit_sync_command(&mut self, cmd: SyncCommand) -> bool {
        let sent = self
            .sync_cmd_tx
            .as_ref()
            .is_none_or(|tx| tx.try_send(cmd.clone()).is_ok());
        if self.emitted_sync_commands.len() >= 128 {
            self.emitted_sync_commands.remove(0);
        }
        self.emitted_sync_commands.push(cmd);
        sent
    }

    pub fn hub_status(&self) -> &HubConnectionStatus {
        &self.hub_status
    }

    pub fn set_hub_status(&mut self, status: HubConnectionStatus) {
        self.hub_status = status;
        if self.palette.open {
            self.rebuild_palette_entries();
        }
    }

    /// Applies a `SyncEvent` pushed from the background Tokio Hub worker.
    /// Returns the number of prepended timeline items (for scroll anchor preservation) when applicable.
    pub fn apply_sync_event(&mut self, event: SyncEvent) -> usize {
        match event {
            SyncEvent::StatusChanged(status) => {
                self.set_hub_status(status);
                0
            }
            SyncEvent::ChatsUpdated { .. } => {
                // Reload persisted archive rules and read watermarks written by the sync worker.
                if let Ok(table) = self.store.load_archive_table() {
                    self.archive_table = table;
                }
                if let Ok(rs) = self.store.load_read_state() {
                    self.read_state = rs;
                }
                // Background refresh MUST NOT trigger user_viewed auto mark-read!
                let prev_user_viewed = self.user_viewed;
                self.user_viewed = false;
                self.refresh_accounts();
                self.refresh_chats();
                self.user_viewed = prev_user_viewed;
                if self.palette.open {
                    self.rebuild_palette_entries();
                }
                0
            }
            SyncEvent::MessagesUpdated {
                chat,
                prepended,
                exhausted,
            } => {
                if exhausted {
                    self.exhausted_chats.insert(chat.clone());
                }
                let is_open = self.selected_chat().is_some_and(|c| c.key == chat);
                let mut timeline_prepended = 0usize;
                if is_open {
                    if prepended > 0 {
                        // A jump may already have loaded more than the paging cap; keep it.
                        let cap = self.loaded_message_limit.max(MAX_HISTORY_MESSAGES);
                        let grown = self.loaded_message_limit.saturating_add(prepended);
                        self.loaded_message_limit = grown.min(cap);
                    }
                    let old_len = self.timeline_items.len();
                    self.refresh_messages();
                    self.drop_references_to_wiped_messages(&chat);
                    if prepended > 0 && self.timeline_items.len() > old_len {
                        timeline_prepended = self.timeline_items.len() - old_len;
                    }
                    if self.user_viewed {
                        self.maybe_mark_selected_chat_read();
                    }
                }
                if self.thread_panel.as_ref().is_some_and(|p| p.chat == chat) {
                    if let Some(panel) = &mut self.thread_panel {
                        panel.exhausted |= exhausted;
                    }
                    self.refresh_thread_panel_messages();
                }
                timeline_prepended
            }
            SyncEvent::MessagesFetchFailed { chat } => {
                self.last_fetched_chat_ts.remove(&chat);
                0
            }
            SyncEvent::OutboxUpdated { chat, notice } => {
                if let Some(n) = notice {
                    self.status_notice = Some(n);
                }
                if self.selected_chat().is_some_and(|c| c.key == chat) {
                    self.refresh_messages();
                }
                if self.thread_panel.as_ref().is_some_and(|p| p.chat == chat) {
                    self.refresh_thread_panel_messages();
                }
                0
            }
            SyncEvent::MediaDownloaded {
                chat,
                msg_id,
                path,
                sha256,
                ..
            } => {
                let pair = (chat.clone(), msg_id.clone());
                if matches!(
                    self.m6.thumbnails.get(&pair),
                    Some(crate::m6::VideoThumbState::Failed { .. })
                ) {
                    self.m6.thumbnails.remove(&pair);
                }
                self.m6.video_hashes.remove(&pair);
                self.m3.media_paths.insert(pair.clone(), path.clone());
                self.m3
                    .media_statuses
                    .insert(pair, MediaItemStatus::Ready(path.clone()));
                if let Some(lb) = &mut self.m3.lightbox
                    && lb.chat == chat
                {
                    lb.update_local_path(&msg_id, path.clone());
                }
                self.on_voice_media_downloaded(&chat, &msg_id, sha256);
                0
            }
            SyncEvent::MediaStatusChanged {
                chat,
                msg_id,
                status,
            } => {
                let pair = (chat.clone(), msg_id.clone());
                if let MediaItemStatus::Ready(ref path) = status {
                    self.m3.media_paths.insert(pair.clone(), path.clone());
                }
                if matches!(status, MediaItemStatus::Unavailable | MediaItemStatus::Gone) {
                    if self.pending_external_video.as_ref() == Some(&pair) {
                        self.pending_external_video = None;
                        self.status_notice = Some("Could not download the video".into());
                    }
                    if self
                        .pending_external_document
                        .as_ref()
                        .is_some_and(|(c, id, _)| c == &chat && id == &msg_id)
                    {
                        self.pending_external_document = None;
                        self.status_notice = Some("Could not download the attachment".into());
                    }
                    if self.m4.pending_auto_advance.as_ref() == Some(&pair) {
                        self.m4.pending_auto_advance = None;
                    }
                    if let Some(lb) = &mut self.m3.lightbox
                        && lb.chat == chat
                    {
                        let _ = lb.mark_failed_and_check_external(&msg_id);
                    }
                }
                self.m3.media_statuses.insert(pair, status);
                0
            }
            SyncEvent::AvatarReady { chat, path } => {
                self.m3.avatar_paths.insert(chat, path);
                0
            }
            SyncEvent::WorkspaceIconReady { team, path } => {
                self.m3.workspace_icon_paths.insert(team, path);
                0
            }
            SyncEvent::SlackEmojiIndexReady { team, index } => {
                let mut to_fetch = Vec::new();
                for msg in &self.messages {
                    if msg.chat.provider == Provider::Slack && msg.chat.account == team {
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
                                to_fetch.push((resolved_name, url));
                            }
                        }
                    }
                }
                self.m3.slack_emoji_indices.insert(team.clone(), index);
                for (name, url) in to_fetch {
                    self.emit_sync_command(SyncCommand::FetchSlackEmojiMedia {
                        team: team.clone(),
                        name,
                        url,
                    });
                }
                0
            }
            SyncEvent::SlackEmojiMediaReady { team, name, path } => {
                self.m3.slack_emoji_paths.insert((team, name), path);
                0
            }
            SyncEvent::ReactionSettled {
                chat,
                msg_id,
                emoji,
                remove,
                ok,
                http_status,
            } => {
                let attempt = postbox_media::emoji::ReactionAttempt {
                    chat: &chat,
                    msg_id: &msg_id,
                    emoji: &emoji,
                    remove,
                };
                self.settle_reaction_attempt(attempt, ok, http_status, now_epoch_millis() as u64);
                0
            }
            SyncEvent::UnfurlReady { target, card } => {
                self.m3
                    .unfurl_in_flight
                    .remove(&(target.provider, target.id.clone()));
                if let Some(c) = card {
                    self.m3.unfurl_ring.insert(c);
                }
                0
            }
            SyncEvent::GiphyResults {
                generation,
                target,
                page,
                error,
            } => {
                if let Some(p) = page {
                    self.m3.giphy_picker.accept(generation, &target, p);
                } else if let Some(msg) = error
                    && self.m3.giphy_picker.fail(generation, &target, msg.clone())
                {
                    self.status_notice = Some(msg);
                }
                0
            }
            SyncEvent::GiphyPreviewReady {
                generation,
                index,
                path,
            } => {
                if self.m3.giphy_picker.generation == generation
                    && self.m3.giphy_picker.status == postbox_media::giphy::GiphyStatus::Ready
                {
                    self.m3.giphy_preview_paths.insert(index, path);
                }
                0
            }
            SyncEvent::GiphyDownloadReady {
                generation,
                download_generation,
                target,
                index,
                gif_id,
                bytes,
            } => {
                self.apply_giphy_download_ready(
                    generation,
                    download_generation,
                    &target,
                    index,
                    &gif_id,
                    &bytes,
                );
                0
            }
            SyncEvent::GiphyError {
                generation,
                index,
                download_generation,
                message,
            } => {
                let picker = &mut self.m3.giphy_picker;
                if picker.fail_download(generation, index, download_generation, message.clone()) {
                    self.status_notice = Some(message);
                }
                0
            }
            SyncEvent::TranscriptReady {
                chat,
                msg_id,
                sha256,
                raw_text,
                formatted_text,
                language,
            } => {
                self.handle_transcript_ready(
                    chat,
                    msg_id,
                    sha256,
                    raw_text,
                    formatted_text,
                    language,
                );
                0
            }
            SyncEvent::TranscriptFailed {
                chat,
                msg_id,
                error,
            } => {
                self.handle_transcript_failed(chat, msg_id, error);
                0
            }
            SyncEvent::TranscriptFormatted {
                chat,
                msg_id,
                sha256,
                formatted_text,
            } => {
                self.handle_transcript_formatted(chat, msg_id, sha256, formatted_text);
                0
            }
            SyncEvent::VoicePlaybackProgress {
                chat,
                msg_id,
                pos_ms,
                dur_ms,
                waveform,
                playing,
            } => {
                self.handle_voice_playback_progress(
                    chat, msg_id, pos_ms, dur_ms, waveform, playing,
                );
                0
            }
            SyncEvent::VoicePlaybackEnded { chat, msg_id } => {
                self.handle_voice_playback_ended(chat, msg_id);
                0
            }
            SyncEvent::VoicePlaybackFailed {
                chat,
                msg_id,
                message,
            } => {
                self.handle_voice_playback_failed(chat, msg_id, message);
                0
            }
            SyncEvent::VoiceRecordTick {
                generation,
                elapsed_ms,
                bars,
            } => {
                self.handle_voice_record_tick(generation, elapsed_ms, bars);
                0
            }
            SyncEvent::VoiceRecordFinished {
                generation,
                origin_chat,
                ogg_bytes,
                duration_secs,
                waveform,
            } => {
                self.handle_voice_record_finished(
                    generation,
                    origin_chat,
                    ogg_bytes,
                    duration_secs,
                    waveform,
                );
                0
            }
            SyncEvent::VoiceRecordFailed {
                generation,
                message,
            } => {
                self.handle_voice_record_failed(generation, message);
                0
            }
            SyncEvent::MicrophonesUpdated(devices) => {
                self.set_microphones(devices);
                0
            }
            SyncEvent::DictationConnected { generation } => {
                self.handle_dictation_connected(generation);
                0
            }
            SyncEvent::DictationInterim {
                generation,
                revision,
                text,
            } => {
                self.handle_dictation_interim(generation, revision, text);
                0
            }
            SyncEvent::DictationLevel { generation, level } => {
                self.handle_dictation_level(generation, level);
                0
            }
            SyncEvent::DictationDraining { generation } => {
                self.handle_dictation_draining(generation);
                0
            }
            SyncEvent::DictationFinal { generation, text } => {
                self.handle_dictation_final(generation, text);
                0
            }
            SyncEvent::DictationFailed {
                generation,
                message,
            } => {
                self.handle_dictation_failed(generation, message);
                0
            }
            SyncEvent::Notice(msg) => {
                self.status_notice = Some(msg);
                0
            }
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    /// M5.5 RAM diet: releases the SQLite page cache after bulk syncs and on idle/minimize.
    pub fn shrink_store_memory(&self) -> Result<(), postbox_store::StoreError> {
        self.store.shrink_memory()
    }

    pub fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn theme(&self) -> ThemeChoice {
        self.theme
    }

    pub fn font_scale(&self) -> FontScale {
        self.font_scale
    }

    pub fn row_geometry(&self) -> RowGeometry {
        RowGeometry::for_font_scale(self.font_scale)
    }

    pub fn active_view(&self) -> Option<&ViewTab> {
        self.active_view.as_ref()
    }

    pub fn active_view_key(&self) -> String {
        self.active_view
            .as_ref()
            .map(ViewTab::view_key)
            .unwrap_or_else(|| "all".to_owned())
    }

    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    pub fn view_order(&self) -> &[String] {
        &self.view_order
    }

    pub fn chats(&self) -> &[Chat] {
        &self.chats
    }

    pub fn selected_chat_idx(&self) -> Option<usize> {
        self.selected_chat_idx
    }

    pub fn selected_chat(&self) -> Option<&Chat> {
        self.selected_chat_idx.and_then(|idx| self.chats.get(idx))
    }

    /// Label of the account that owns the active chat, for the main header tag.
    pub fn selected_chat_account_label(&self) -> Option<&str> {
        let account_id = self.selected_chat()?.key.account.as_str();
        self.accounts
            .iter()
            .find(|account| account.account_id == account_id)
            .map(|account| account.label.as_str())
            .filter(|label| !label.trim().is_empty())
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn outbox_for_chat(&self) -> &[OutboxRecord] {
        &self.outbox_for_chat
    }

    pub fn timeline_items(&self) -> &[TimelineItem] {
        &self.timeline_items
    }

    pub fn selected_message_idx(&self) -> Option<usize> {
        self.selected_message_idx
    }

    pub fn selected_message(&self) -> Option<&Message> {
        self.selected_message_idx
            .and_then(|idx| self.messages.get(idx))
    }

    pub fn thread_panel(&self) -> Option<&ThreadPanelState> {
        self.thread_panel.as_ref()
    }

    pub fn archive_table(&self) -> &ArchiveTable {
        &self.archive_table
    }

    pub fn read_state(&self) -> &ReadState {
        &self.read_state
    }

    pub fn pending_reads(&self) -> &PendingReadQueue {
        &self.pending_reads
    }

    pub fn user_viewed(&self) -> bool {
        self.user_viewed
    }

    pub fn focus(&self) -> FocusTarget {
        self.focus
    }

    pub fn set_focus(&mut self, focus: FocusTarget) {
        self.focus = focus;
        if let Some(panel) = &mut self.thread_panel {
            match focus {
                FocusTarget::ThreadComposer => panel.focus_on_broadcast = false,
                FocusTarget::ThreadBroadcast => panel.focus_on_broadcast = true,
                _ => {}
            }
        }
        if focus == FocusTarget::Composer {
            self.user_viewed = true;
            self.maybe_mark_selected_chat_read();
        }
    }

    pub fn composer_focused(&self) -> bool {
        self.focus == FocusTarget::Composer
    }

    pub fn set_composer_focused(&mut self, focused: bool) {
        if focused {
            self.focus = FocusTarget::Composer;
            self.user_viewed = true;
            self.maybe_mark_selected_chat_read();
        } else if self.focus == FocusTarget::Composer {
            self.focus = FocusTarget::ChatList;
        }
    }

    pub fn composer_text(&self) -> &str {
        &self.composer_text
    }

    pub(crate) fn set_focus_raw(&mut self, focus: FocusTarget) {
        self.focus = focus;
    }

    pub(crate) fn set_status_notice(&mut self, notice: impl Into<String>) {
        self.status_notice = Some(notice.into());
    }

    pub(crate) fn rebuild_timeline_public(&mut self) {
        self.rebuild_timeline();
    }

    pub(crate) fn refresh_thread_panel_if_chat(&mut self, chat: &ChatKey) {
        if self.thread_panel.as_ref().is_some_and(|p| &p.chat == chat) {
            self.refresh_thread_panel_messages();
        }
    }

    pub(crate) fn set_composer_text_no_popup_recursion(&mut self, text: impl Into<String>) {
        let mut next = text.into();
        if next.as_bytes().contains(&0) {
            next = next.replace('\0', "");
        }
        if validate_draft_text(&next).is_err() {
            let mut end = postbox_core::drafts::MAX_DRAFT_TEXT_BYTES.min(next.len());
            while end > 0 && !next.is_char_boundary(end) {
                end -= 1;
            }
            next.truncate(end);
        }
        self.composer_text = next;
        if self.composer_text.is_empty()
            && let Some(chat) = self.selected_chat().map(|c| c.key.clone())
        {
            // An emptied composer no longer holds the staged reply, so its card must survive.
            self.take_edited_staged_reply(&chat);
        }
        self.persist_active_draft();
        let current = self.composer_text.clone();
        self.on_composer_user_edit(false, &current);
    }

    pub fn set_composer_text(&mut self, text: impl Into<String>) {
        self.set_composer_text_no_popup_recursion(text);
        let caret = self.composer_text.len();
        self.update_composer_popups_at_caret(caret);
    }

    pub fn set_composer_text_with_caret(&mut self, text: impl Into<String>, caret_byte: usize) {
        self.set_composer_text_no_popup_recursion(text);
        let clamped = caret_byte.min(self.composer_text.len());
        self.update_composer_popups_at_caret(clamped);
    }

    /// Origin-scoped async text append (`drafts.zig:89-100`): appends text to `origin_chat`
    /// without ever leaking into another chat if the user has switched away.
    /// Returns `true` if `origin_chat` is currently open and live `composer_text` was updated.
    pub fn append_to_chat_draft(&mut self, origin_chat: &ChatKey, text: &str) -> bool {
        let is_open = self.selected_chat().is_some_and(|c| &c.key == origin_chat);
        let prev = if is_open {
            self.composer_text.clone()
        } else {
            self.drafts
                .get(origin_chat)
                .map(|d| d.text_body.clone())
                .unwrap_or_default()
        };
        let combined = if !prev.is_empty() && !text.is_empty() {
            format!("{prev} {text}")
        } else {
            format!("{prev}{text}")
        };
        if validate_draft_text(&combined).is_err() {
            return false;
        }
        let draft = Draft {
            chat: origin_chat.clone(),
            text_body: combined.clone(),
            reply_to_id: self
                .drafts
                .get(origin_chat)
                .and_then(|d| d.reply_to_id.clone()),
            staged_image_path: self
                .drafts
                .get(origin_chat)
                .and_then(|d| d.staged_image_path.clone()),
            updated_at: now_epoch_secs(),
        };
        if self.store.save_draft(&draft).is_ok() {
            self.drafts.insert(origin_chat.clone(), draft);
            if is_open {
                self.composer_text = combined;
                return true;
            }
        }
        false
    }

    pub fn draft_for_chat(&self, chat: &ChatKey) -> Option<&Draft> {
        self.drafts.get(chat)
    }

    pub fn reply_to_msg_id(&self) -> Option<&str> {
        self.reply_to_msg_id.as_deref()
    }

    pub fn cancel_reply(&mut self) {
        self.reply_to_msg_id = None;
        self.persist_active_draft();
        self.observe_dictation_context();
    }

    pub fn unread_only(&self) -> bool {
        self.unread_only
    }

    pub fn show_archived_inline(&self) -> bool {
        let key = self.active_view_key();
        if let Some(&cached) = self.show_archived_by_view.get(&key) {
            return cached;
        }
        self.store.get_view_show_archived(&key).unwrap_or(false)
    }

    pub fn show_archived_only(&self) -> bool {
        self.show_archived_only
    }

    pub fn search_filter(&self) -> &str {
        &self.search_filter
    }

    pub fn bulk_selected_count(&self) -> usize {
        self.bulk_selected.len()
    }

    pub fn marked_messages_count(&self) -> usize {
        self.marked_messages.len()
    }

    pub fn status_notice(&self) -> Option<&str> {
        self.status_notice.as_deref()
    }

    pub fn set_title_notice(&mut self, notice: Option<String>) {
        self.title_notice = notice;
    }

    pub fn quit_requested(&self) -> bool {
        self.quit_requested
    }

    pub fn sync_requested(&self) -> bool {
        self.sync_requested
    }

    pub fn refresh_count(&self) -> u64 {
        self.refresh_count
    }

    pub fn take_scroll_to_latest_pending(&mut self) -> bool {
        std::mem::take(&mut self.scroll_to_latest_pending)
    }

    /// Main timeline row a jump wants at the top of the viewport.
    pub fn take_scroll_to_timeline_index_pending(&mut self) -> Option<usize> {
        self.scroll_to_timeline_index_pending.take()
    }

    /// Thread panel row a jump wants at the top of the viewport.
    pub fn take_scroll_to_thread_timeline_index_pending(&mut self) -> Option<usize> {
        self.scroll_to_thread_timeline_index_pending.take()
    }

    fn clear_quoted_state(&mut self) {
        self.quoted_messages.clear();
        self.scroll_to_timeline_index_pending = None;
        self.scroll_to_thread_timeline_index_pending = None;
    }

    pub fn window_title(&self) -> String {
        let hub_notice = self.hub_status.title_notice();
        let notice = self.title_notice.as_deref().or(hub_notice.as_deref());
        let chat_title = self.selected_chat().map(|c| c.title.as_str());
        ViewTab::window_title_with_chat(
            self.active_view.as_ref(),
            chat_title,
            &self.version,
            self.marked_messages.len(),
            notice,
        )
    }

    pub fn ctrl_badges_visible(&self) -> bool {
        self.ctrl_badges.visible()
    }

    pub fn on_ctrl_down(&mut self) -> bool {
        self.ctrl_badges.on_ctrl_down()
    }

    pub fn on_ctrl_up(&mut self) -> bool {
        self.ctrl_badges.on_ctrl_up()
    }

    pub fn on_window_blur(&mut self) -> bool {
        self.inbox_chord.reset();
        self.latest_chord.reset();
        self.ctrl_badges.on_blur()
    }

    pub fn chat_archive_status(&self, chat: &Chat) -> ArchiveStatus {
        if self.archive_table.get(&chat.key).is_some() {
            self.archive_table.status(&chat.key, chat.archived_remote)
        } else if chat.is_archived() {
            ArchiveStatus::Archived
        } else {
            ArchiveStatus::Incoming
        }
    }

    pub fn sidebar_rows(&self) -> Vec<SidebarChatRow> {
        let show_badges = self.ctrl_badges.visible();
        self.chats
            .iter()
            .enumerate()
            .map(|(idx, chat)| {
                let draft_preview = self
                    .drafts
                    .get(&chat.key)
                    .filter(|d| !d.text_body.is_empty())
                    .map(Draft::sidebar_preview);
                let archive_status = self.chat_archive_status(chat);
                SidebarChatRow {
                    chat: chat.clone(),
                    archive_status,
                    draft_preview,
                    bulk_selected: self.bulk_selected.contains(&chat.key),
                    active: self.selected_chat_idx == Some(idx),
                    slot_badge: if show_badges && idx < 9 {
                        Some((idx + 1) as u8)
                    } else {
                        None
                    },
                    staged_reply_count: self.staged_reply_count_for_chat(&chat.key),
                }
            })
            .collect()
    }

    fn persist_ui_settings(&self) {
        let settings = UiSettings {
            theme: self.theme,
            font_scale: self.font_scale,
            view_order: self.view_order.clone(),
            show_archived: self.show_archived_inline(),
            owner_name: self.owner_name.clone(),
        };
        let _ = self.store.save_ui_settings(&settings);
    }

    pub fn set_theme(&mut self, theme: ThemeChoice) {
        self.theme = theme;
        self.status_notice = Some(format!("Theme: {}", theme.label()));
        self.persist_ui_settings();
    }

    pub fn set_font_scale(&mut self, scale: FontScale) {
        self.font_scale = scale;
        self.status_notice = Some(format!("Text size: {}%", scale.percent()));
        self.persist_ui_settings();
    }

    pub fn font_larger(&mut self) {
        self.set_font_scale(self.font_scale.larger());
    }

    pub fn font_smaller(&mut self) {
        self.set_font_scale(self.font_scale.smaller());
    }

    /// The owner name the user set explicitly, if any.
    pub fn owner_name(&self) -> Option<&str> {
        self.owner_name.as_deref()
    }

    /// Sets (or clears) the owner name and saves it, so summaries address the user by name.
    pub fn set_owner_name(&mut self, name: Option<String>) {
        let name = name.map(|n| n.trim().to_owned()).filter(|n| !n.is_empty());
        self.status_notice = Some(match name.as_deref() {
            Some(name) => format!("Owner name: {name}"),
            None => "Owner name cleared".to_owned(),
        });
        self.owner_name = name;
        self.persist_ui_settings();
    }

    /// Who the app owner is, in order of confidence: the saved setting, `POSTBOX_OWNER_NAME`,
    /// then the sender name on recent synced outgoing messages. Empty when still unknown.
    pub fn resolved_owner_name(&self) -> String {
        if let Some(name) = self
            .owner_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            return name.to_owned();
        }
        if let Ok(from_env) = std::env::var("POSTBOX_OWNER_NAME") {
            let trimmed = from_env.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        self.store.infer_owner_name().unwrap_or_default()
    }

    pub fn font_reset(&mut self) {
        self.set_font_scale(self.font_scale.reset());
    }

    pub fn refresh_all(&mut self) {
        self.refresh_accounts();
        self.refresh_chats();
        self.refresh_count = self.refresh_count.saturating_add(1);
    }

    pub fn request_hub_refresh(&mut self) {
        self.refresh_all();
        let open_chat = self.selected_chat().map(|c| c.key.clone());
        self.emit_sync_command(SyncCommand::RefreshAll { open_chat });
    }

    pub fn request_restart_live_sync(&mut self) {
        self.sync_requested = true;
        self.status_notice = Some("Restarting live sync...".into());
        self.emit_sync_command(SyncCommand::RestartLiveSync);
    }

    /// Merges live accounts with `view_order`, preserving absent/drained saved accounts in exact `Alt+2..9` slots.
    pub fn refresh_accounts(&mut self) {
        let live_accounts = self.store.list_accounts().unwrap_or_default();
        self.accounts = merge_order(&self.view_order, &live_accounts);
        let slack_teams: Vec<String> = self
            .accounts
            .iter()
            .filter(|a| a.provider == Provider::Slack)
            .map(|a| a.account_id.clone())
            .collect();
        let now = now_epoch_secs();
        for team in slack_teams {
            if self.preload_cached_workspace_icon(&team, now)
                && !self.m3.workspace_icon_requested.contains(&team)
                && self.sync_cmd_tx.is_some()
                && self.emit_sync_command(SyncCommand::FetchWorkspaceIcon { team: team.clone() })
            {
                self.m3.workspace_icon_requested.insert(team);
            }
        }
    }

    pub fn refresh_chats(&mut self) {
        self.follow_open_chat_out_of_archived();
        self.refresh_chats_preferring(None);
    }

    /// Reloads the chat list. When the selected chat left the list, `preferred` is opened
    /// instead of the first row, and remembered as this view's selection.
    fn refresh_chats_preferring(&mut self, preferred: Option<ChatKey>) {
        let prev_key = self.selected_chat().map(|c| c.key.clone());
        let view = self.active_view.clone().unwrap_or(ViewTab::CombinedInbox);
        let include_archived = self.show_archived_inline();
        let mut chats = self
            .store
            .list_chats_filtered(
                &view,
                include_archived,
                self.show_archived_only,
                self.unread_only,
                MAX_CHATS_QUERY,
            )
            .unwrap_or_default();

        if !self.search_filter.trim().is_empty() {
            let needle = self.search_filter.trim().to_ascii_lowercase();
            chats.retain(|c| {
                c.title.to_ascii_lowercase().contains(&needle)
                    || c.key.id.to_ascii_lowercase().contains(&needle)
            });
        }
        self.retain_for_hibernation(&view, &mut chats);

        self.chats = chats;

        let view_key = view.view_key();
        let remembered = self
            .view_selected_chat
            .get(&view_key)
            .cloned()
            .or_else(|| self.store.get_view_selected_chat(&view_key).ok().flatten());

        let fallback = (!self.chats.is_empty()).then_some(0);
        let position = |key: &ChatKey| self.chats.iter().position(|c| &c.key == key);
        let prev_idx = prev_key.as_ref().and_then(position);
        let preferred_idx = preferred
            .as_ref()
            .and_then(position)
            .filter(|_| prev_idx.is_none());
        let new_idx = prev_idx
            .or(preferred_idx)
            .or_else(|| remembered.as_ref().and_then(position))
            .or(fallback);

        let chat_changed =
            new_idx.and_then(|i| self.chats.get(i)).map(|c| &c.key) != prev_key.as_ref();

        self.selected_chat_idx = new_idx;
        if let Some(key) = preferred.filter(|_| preferred_idx.is_some()) {
            let _ = self.store.set_view_selected_chat(&view_key, Some(&key));
            self.view_selected_chat.insert(view_key, key);
            self.scroll_to_latest_pending = true;
        }
        if chat_changed {
            self.selected_message_idx = None;
            self.cancel_voice_recording_on_chat_switch();
            self.m4.pending_auto_advance = None;
            self.begin_transcription_open();
            self.loaded_message_limit = MAX_MESSAGES_QUERY;
            self.clear_quoted_state();
            self.reply_to_msg_id = None;
            self.marked_messages.clear();
            self.m4.marked_anchor_idx = None;
            self.close_thread_panel();
            self.close_lightbox();
            self.close_composer_popup();
            if let Some(new_key) = new_idx
                .and_then(|i| self.chats.get(i))
                .map(|c| c.key.clone())
            {
                self.m3.staged_attachments.guard_chat_match(&new_key);
            } else {
                self.m3.staged_attachments.discard_all();
            }
            self.load_active_draft();
        }
        if let Some(selected) = self.selected_chat().cloned()
            && (chat_changed
                || !self.last_fetched_chat_ts.contains_key(&selected.key)
                || self.chat_has_unfetched_newer_messages(&selected))
        {
            self.emit_fetch_chat_messages(&selected);
        }
        self.refresh_messages();

        let now = now_epoch_secs();
        let avatar_keys: Vec<ChatKey> = self
            .chats
            .iter()
            .filter(|c| postbox_media::avatar::chat_avatar_enabled(c.key.provider))
            .map(|c| c.key.clone())
            .collect();
        let mut avatar_targets = Vec::new();
        for key in avatar_keys {
            if self.preload_cached_avatar(&key, now) && !self.m3.avatar_requested.contains(&key) {
                avatar_targets.push(key);
            }
        }
        avatar_targets.truncate(32);
        for chat in avatar_targets {
            if self.sync_cmd_tx.as_ref().is_some_and(|tx| tx.len() >= 128) {
                break;
            }
            if self.sync_cmd_tx.is_some()
                && self.emit_sync_command(SyncCommand::FetchAvatar { chat: chat.clone() })
            {
                self.m3.avatar_requested.insert(chat);
            }
        }
    }

    fn emit_fetch_chat_messages(&mut self, chat: &Chat) {
        if self.emit_sync_command(SyncCommand::FetchChatMessages {
            chat: chat.key.clone(),
            limit: OLDER_PAGE_LIMIT,
        }) {
            self.last_fetched_chat_ts
                .insert(chat.key.clone(), chat.last_msg_ts.clone());
        }
    }

    fn chat_has_unfetched_newer_messages(&self, chat: &Chat) -> bool {
        if chat.last_msg_ts.is_empty()
            || self
                .last_fetched_chat_ts
                .get(&chat.key)
                .is_some_and(|ts| ts == &chat.last_msg_ts)
        {
            return false;
        }
        if chat.unread_count > 0 {
            return true;
        }
        let Some(newest) = self.messages.last() else {
            return true;
        };
        postbox_core::views::compare_message_order(&chat.last_msg_ts, "", &newest.ts, "")
            == std::cmp::Ordering::Greater
    }

    fn effective_replies_fold(&self, chat: &Chat) -> bool {
        if let Some(&override_val) = self.replies_fold_by_chat.get(&chat.key) {
            return override_val;
        }
        if let Ok(Some(saved)) = self.store.get_chat_replies_fold(&chat.key) {
            return saved;
        }
        if chat.key.provider == Provider::Slack {
            let acc_enabled = self
                .slack_threads_by_account
                .get(&chat.key.account)
                .copied()
                .unwrap_or_else(|| {
                    self.store
                        .get_account_slack_threads(Provider::Slack, &chat.key.account)
                        .unwrap_or(true)
                });
            return acc_enabled;
        }
        replies_fold(None, chat.key.provider)
    }

    pub fn chat_folds_replies(&self, chat: &Chat) -> bool {
        self.effective_replies_fold(chat)
    }

    pub fn chat_replies_fold(&self) -> bool {
        self.selected_chat()
            .is_some_and(|chat| self.effective_replies_fold(chat))
    }

    pub fn set_chat_replies_fold(&mut self, slack: bool) {
        if let Some(chat) = self.selected_chat().cloned() {
            self.replies_fold_by_chat.insert(chat.key.clone(), slack);
            let _ = self.store.set_chat_replies_fold(&chat.key, Some(slack));
            self.rebuild_timeline();
        }
        self.status_notice = Some(if slack {
            "Replies: Slack style".into()
        } else {
            "Replies: WhatsApp style".into()
        });
    }

    pub fn refresh_messages(&mut self) {
        let Some(chat) = self.selected_chat().cloned() else {
            self.messages.clear();
            self.clear_quoted_state();
            self.outbox_for_chat.clear();
            self.timeline_items.clear();
            self.selected_message_idx = None;
            return;
        };

        let prev_msg_id = self.selected_message().map(|m| m.msg_id.clone());
        // M5.5 RAM diet: only the active chat's timeline lives in RAM. Clear the previous
        // chat's vec before loading, so a chat switch never holds two message lists at once.
        self.messages.clear();
        self.messages.shrink_to_fit();
        self.messages = self
            .store
            .list_messages(&chat.key, self.loaded_message_limit, None)
            .unwrap_or_default();
        self.outbox_for_chat = self
            .store
            .list_outbox_for_chat(&chat.key)
            .unwrap_or_default();

        self.selected_message_idx = prev_msg_id
            .as_deref()
            .and_then(|id| self.messages.iter().position(|m| m.msg_id == id));

        self.reapply_pending_reactions(&chat.key);
        self.apply_voice_sent_echoes();
        self.rebuild_timeline();
        self.refresh_quoted_messages();
        self.trigger_open_chat_media_and_metadata();
        self.schedule_chat_transcriptions();
    }

    /// Telegram messages can self-destruct while the photo viewer shows them or a reply quotes
    /// them. The store decides, because `messages` is only the loaded window.
    fn drop_references_to_wiped_messages(&mut self, chat: &ChatKey) {
        if chat.provider != Provider::Telegram {
            return;
        }
        let wiped = |media_id: &str| {
            let msg_id = media_id
                .split_once(":file:")
                .map_or(media_id, |(msg_id, _)| msg_id);
            matches!(self.store.get_message(chat, msg_id), Ok(None))
        };
        let drop_reply = self.reply_to_msg_id.as_deref().is_some_and(wiped);
        let mut close_viewer = false;
        if let Some(lb) = &mut self.m3.lightbox
            && lb.chat == *chat
        {
            let shown = lb.current().map(|item| item.msg_id.clone());
            lb.items.retain(|item| !wiped(&item.msg_id));
            let still_there = lb
                .items
                .iter()
                .position(|item| Some(&item.msg_id) == shown.as_ref());
            match still_there {
                Some(index) => lb.index = index,
                None => close_viewer = true,
            }
        }
        if close_viewer {
            self.close_lightbox();
        }
        if drop_reply {
            self.cancel_reply();
        }
    }

    /// Looks up the parents of loaded replies that are not loaded themselves, so their quote
    /// cards still know the sender, the text and the media.
    fn refresh_quoted_messages(&mut self) {
        self.quoted_messages.clear();
        let Some(chat_key) = self.selected_chat().map(|c| c.key.clone()) else {
            return;
        };
        let thread_msgs: &[Message] = match &self.thread_panel {
            Some(panel) if panel.chat == chat_key => panel.messages.as_slice(),
            _ => &[],
        };
        let loaded: HashSet<&str> = self
            .messages
            .iter()
            .chain(thread_msgs)
            .map(|m| strip_msg_account_prefix(&m.msg_id))
            .collect();
        let mut looked_up: HashSet<&str> = HashSet::new();
        let mut found = HashMap::new();
        for msg in self.messages.iter().chain(thread_msgs) {
            let Some(reply_id) = msg.reply_to_id.as_deref() else {
                continue;
            };
            if loaded.contains(strip_msg_account_prefix(reply_id)) || !looked_up.insert(reply_id) {
                continue;
            }
            if let Ok(Some(parent)) = self.store.find_quoted_message(&chat_key, reply_id) {
                found.insert(reply_id.to_owned(), parent);
            }
        }
        self.quoted_messages = found;
    }

    pub(crate) fn rebuild_timeline(&mut self) {
        let Some(chat) = self.selected_chat() else {
            self.timeline_items.clear();
            return;
        };
        let fold = self.effective_replies_fold(chat);
        let outbox_map: BTreeMap<String, &OutboxRecord> = self
            .outbox_for_chat
            .iter()
            .map(|r| (r.client_id.clone(), r))
            .collect();
        let mut items = build_timeline_items_with_options(
            &self.messages,
            self.selected_message_idx,
            &self.marked_messages,
            &TimelineOptions {
                provider: chat.key.provider,
                is_group: chat.is_group,
                fold_replies: fold,
                outbox_by_client_id: &outbox_map,
                now_unix: now_epoch_secs(),
            },
        );
        if let Some(drafts) = self.staged_reply_drafts.get(&chat.key) {
            interleave_staged_reply_drafts(&mut items, drafts, &self.messages);
        }
        self.timeline_items = items;
    }

    fn persist_active_draft(&mut self) {
        let Some(chat_key) = self.selected_chat().map(|c| c.key.clone()) else {
            return;
        };
        let existing_staged = self
            .drafts
            .get(&chat_key)
            .and_then(|d| d.staged_image_path.clone());
        // IGSH-497: preserve whitespace-only drafts; only delete when truly empty and no staged image.
        if self.composer_text.is_empty() && existing_staged.is_none() {
            self.drafts.remove(&chat_key);
            let _ = self.store.delete_draft(&chat_key);
        } else {
            let draft = Draft {
                chat: chat_key.clone(),
                text_body: self.composer_text.clone(),
                reply_to_id: self.reply_to_msg_id.clone(),
                staged_image_path: existing_staged,
                updated_at: now_epoch_secs(),
            };
            if self.store.save_draft(&draft).is_ok() {
                self.drafts.insert(chat_key, draft);
            }
        }
    }

    fn load_active_draft(&mut self) {
        let Some(chat_key) = self.selected_chat().map(|c| c.key.clone()) else {
            self.composer_text.clear();
            return;
        };
        if let Some(draft) = self.drafts.get(&chat_key) {
            self.composer_text = draft.text_body.clone();
            self.reply_to_msg_id = draft.reply_to_id.clone();
        } else {
            self.composer_text.clear();
        }
        // The multi-line composer resets its caret to 0 on a new value; keep typing at the end.
        let end = self.composer_text.len();
        self.m5.pending_composer_selection = Some(end..end);
    }

    pub(crate) fn advance_read_watermark_for_chat(&mut self, chat_key: &ChatKey, ts_unix: i64) {
        if self.read_state.mark_read(chat_key, ts_unix) {
            let wm = self.read_state.get(chat_key);
            let _ = self.store.upsert_read_watermark(chat_key, &wm);
        }
    }

    pub(crate) fn advance_read_watermark_now(&mut self, chat_key: &ChatKey) {
        let chat_ts = self
            .chats
            .iter()
            .find(|c| &c.key == chat_key)
            .and_then(|c| unix_seconds(&c.last_msg_ts))
            .unwrap_or(0);
        let target = now_epoch_secs().max(chat_ts);
        self.advance_read_watermark_for_chat(chat_key, target);
    }

    fn maybe_mark_selected_chat_read(&mut self) {
        let Some(mut chat) = self.selected_chat().cloned() else {
            return;
        };
        let has_unread = chat.unread_count > 0 || self.read_state.is_unread(&chat.key);
        if !should_auto_mark_read(self.user_viewed, has_unread) {
            return;
        }
        let msg_ts = self.messages.iter().rev().find_map(|m| unix_seconds(&m.ts));
        let chat_ts = unix_seconds(&chat.last_msg_ts);
        let newest_ts = match (msg_ts, chat_ts) {
            (Some(a), Some(b)) => a.max(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => now_epoch_secs(),
        };

        self.advance_read_watermark_for_chat(&chat.key, newest_ts);

        if chat.unread_count > 0 {
            chat.unread_count = 0;
            let _ = self.store.upsert_chat(&chat, now_epoch_secs());
            if let Some(idx) = self.selected_chat_idx
                && let Some(row) = self.chats.get_mut(idx)
                && row.key == chat.key
            {
                row.unread_count = 0;
            }
        }

        if self.pending_reads.enqueue(chat.key.clone()) {
            let _ = self.store.save_pending_reads(&self.pending_reads);
            self.emit_sync_command(SyncCommand::WakeMarkRead);
        }
    }

    pub fn select_chat_index(&mut self, idx: usize) -> bool {
        if idx >= self.chats.len() {
            return false;
        }
        self.user_viewed = true;
        if self.selected_chat_idx == Some(idx) {
            if let Some(chat) = self.chats.get(idx).cloned()
                && (!self.last_fetched_chat_ts.contains_key(&chat.key)
                    || self.chat_has_unfetched_newer_messages(&chat))
            {
                self.emit_fetch_chat_messages(&chat);
            }
            self.maybe_mark_selected_chat_read();
            return true;
        }
        self.persist_active_draft();
        self.cancel_voice_recording_on_chat_switch();
        self.m4.pending_auto_advance = None;
        self.selected_chat_idx = Some(idx);
        self.selected_message_idx = None;
        let key = self.chats[idx].key.clone();
        let view_key = self.active_view_key();
        self.view_selected_chat
            .insert(view_key.clone(), key.clone());
        let _ = self.store.set_view_selected_chat(&view_key, Some(&key));

        self.begin_transcription_open();
        self.loaded_message_limit = MAX_MESSAGES_QUERY;
        self.clear_quoted_state();
        self.reply_to_msg_id = None;
        self.marked_messages.clear();
        self.m4.marked_anchor_idx = None;
        self.close_thread_panel();
        self.close_lightbox();
        self.close_composer_popup();
        self.m3.staged_attachments.guard_chat_match(&key);
        self.load_active_draft();
        let chat = self.chats[idx].clone();
        self.emit_fetch_chat_messages(&chat);
        self.refresh_messages();
        self.maybe_mark_selected_chat_read();
        self.scroll_to_latest_pending = true;
        self.observe_dictation_context();
        true
    }

    pub fn select_chat_key(&mut self, key: &ChatKey) -> bool {
        if let Some(idx) = self.chats.iter().position(|c| &c.key == key) {
            return self.select_chat_index(idx);
        }
        if let Ok(Some(chat)) = self.store.get_chat(key) {
            self.active_view = Some(self.view_for_offscreen_chat(key));
            self.search_filter.clear();
            self.unread_only = false;
            self.show_hibernated_only = false;
            self.show_archived_only = chat.is_archived();
            if !chat.is_archived() && chat.unread_count == 0 && self.show_archived_inline() {
                self.show_archived_by_view.insert("all".to_owned(), false);
                let _ = self.store.set_view_show_archived("all", false);
            }
            self.refresh_chats();
            if let Some(idx) = self.chats.iter().position(|c| &c.key == key) {
                return self.select_chat_index(idx);
            }
        }
        false
    }

    pub fn open_chat_slot(&mut self, slot: u8) -> bool {
        if !(1..=9).contains(&slot) {
            return false;
        }
        let idx = (slot - 1) as usize;
        if self.select_chat_index(idx) {
            self.focus = FocusTarget::Composer;
            true
        } else {
            false
        }
    }

    pub fn next_chat(&mut self) {
        if self.chats.is_empty() {
            return;
        }
        let next = self
            .selected_chat_idx
            .map(|i| (i + 1).min(self.chats.len() - 1))
            .unwrap_or(0);
        self.select_chat_index(next);
    }

    pub fn prev_chat(&mut self) {
        if self.chats.is_empty() {
            return;
        }
        let prev = self
            .selected_chat_idx
            .map(|i| i.saturating_sub(1))
            .unwrap_or(0);
        self.select_chat_index(prev);
    }

    pub fn first_chat(&mut self) {
        if !self.chats.is_empty() {
            self.select_chat_index(0);
        }
    }

    pub fn last_chat(&mut self) {
        if let Some(last) = self.chats.len().checked_sub(1) {
            self.select_chat_index(last);
        }
    }

    pub fn page_up_chats(&mut self) {
        if self.chats.is_empty() {
            return;
        }
        let target = self
            .selected_chat_idx
            .unwrap_or(0)
            .saturating_sub(PAGE_STEP_CHATS);
        self.select_chat_index(target);
    }

    pub fn page_down_chats(&mut self) {
        if self.chats.is_empty() {
            return;
        }
        let target = self
            .selected_chat_idx
            .unwrap_or(0)
            .saturating_add(PAGE_STEP_CHATS)
            .min(self.chats.len() - 1);
        self.select_chat_index(target);
    }

    fn save_current_view_selection(&mut self) {
        let view_key = self.active_view_key();
        if let Some(chat) = self.selected_chat() {
            let key = chat.key.clone();
            self.view_selected_chat
                .insert(view_key.clone(), key.clone());
            let _ = self.store.set_view_selected_chat(&view_key, Some(&key));
        }
    }

    pub fn switch_to_combined_inbox(&mut self) {
        self.persist_active_draft();
        self.save_current_view_selection();
        self.user_viewed = false;
        self.active_view = Some(ViewTab::CombinedInbox);
        self.show_archived_only = false;
        self.show_hibernated_only = false;
        self.bulk_selected.clear();
        self.refresh_chats();
        self.observe_dictation_context();
        self.status_notice = Some("Combined inbox".into());
    }

    pub fn switch_to_account_slot(&mut self, slot: u8) -> bool {
        if !(2..=9).contains(&slot) {
            return false;
        }
        let idx = (slot - 2) as usize;
        let Some(account) = self.accounts.get(idx).cloned() else {
            return false;
        };
        self.persist_active_draft();
        self.save_current_view_selection();
        self.user_viewed = false;
        self.active_view = Some(account.to_view_tab());
        self.show_archived_only = false;
        self.show_hibernated_only = false;
        self.bulk_selected.clear();
        self.refresh_chats();
        self.observe_dictation_context();
        self.status_notice = Some(account.label);
        true
    }

    pub fn switch_to_view_key(&mut self, view_key: &str) -> bool {
        if view_key == "all" {
            self.switch_to_combined_inbox();
            return true;
        }
        let Some(account) = self
            .accounts
            .iter()
            .find(|a| a.view_key() == view_key)
            .cloned()
        else {
            return false;
        };
        self.persist_active_draft();
        self.save_current_view_selection();
        self.user_viewed = false;
        self.active_view = Some(account.to_view_tab());
        self.show_archived_only = false;
        self.show_hibernated_only = false;
        self.bulk_selected.clear();
        self.refresh_chats();
        self.observe_dictation_context();
        self.status_notice = Some(account.label);
        true
    }

    pub fn toggle_unread_only(&mut self) {
        self.unread_only = !self.unread_only;
        self.user_viewed = false;
        self.refresh_chats();
        self.observe_dictation_context();
        self.status_notice = Some(if self.unread_only {
            "Showing unread chats".into()
        } else {
            "Showing all chats".into()
        });
    }

    pub fn toggle_archived_inline(&mut self) {
        let view_key = self.active_view_key();
        let next = !self.show_archived_inline();
        self.show_archived_by_view.insert(view_key.clone(), next);
        let _ = self.store.set_view_show_archived(&view_key, next);
        self.persist_ui_settings();
        self.user_viewed = false;
        self.refresh_chats();
        self.observe_dictation_context();
        self.status_notice = Some(if next {
            "Archived chats shown in this view".into()
        } else {
            "Archived chats hidden in this view".into()
        });
    }

    pub fn toggle_archived_only(&mut self) {
        self.show_archived_only = !self.show_archived_only;
        self.user_viewed = false;
        self.refresh_chats();
        self.observe_dictation_context();
        self.status_notice = Some(if self.show_archived_only {
            "Showing archived chats".into()
        } else {
            "Showing inbox chats".into()
        });
    }

    pub fn select_all_chats(&mut self) {
        let text_focused = matches!(
            self.focus,
            FocusTarget::Composer | FocusTarget::Palette | FocusTarget::ThreadComposer
        );
        let compose_focused = self.focus == FocusTarget::Composer;
        let compose_empty = self.composer_text.is_empty();
        if !ctrl_a_selects_chats(text_focused, compose_focused, compose_empty) {
            return;
        }
        self.bulk_selected = self.chats.iter().map(|c| c.key.clone()).collect();
        self.status_notice = Some(format!(
            "{} chats selected - Ctrl+E archives, Esc cancels",
            self.bulk_selected.len()
        ));
    }

    pub fn cancel_bulk_selection(&mut self) {
        if !self.bulk_selected.is_empty() {
            self.bulk_selected.clear();
            self.status_notice = Some("Selection cleared".into());
        }
    }

    pub fn archive_selected(&mut self) {
        self.user_viewed = false;
        if !self.bulk_selected.is_empty() {
            let count = self.archive_bulk_selected(false);
            self.status_notice = Some(format!("Archived {count} chats"));
            return;
        }
        let Some(chat) = self.selected_chat().cloned() else {
            return;
        };
        self.toggle_chat_archive(&chat.key);
    }

    /// Archives or unarchives one chat by key, so the sidebar right-click menu acts on the row
    /// it was opened over even when another row is selected.
    pub fn toggle_chat_archive(&mut self, key: &ChatKey) {
        self.user_viewed = false;
        let Some(mut chat) = self.chat_by_key(key) else {
            return;
        };
        if !(self.show_archived_only || chat.is_archived()) {
            let title = chat.title.clone();
            self.archive_chats(vec![chat], false);
            self.status_notice = Some(format!("Archived {title}"));
            return;
        }

        let now_ms = now_epoch_millis();
        if chat.key.provider == Provider::Whatsapp {
            self.archive_table.return_to_inbox(&chat.key);
            if let Some(entry) = self.archive_table.get(&chat.key) {
                let _ = self.store.upsert_archive_entry(entry);
            }
            let _ = self.store.enqueue_pending_archive(
                &chat.key,
                PendingArchiveIntent::UnarchivePending,
                now_ms,
            );
            self.emit_sync_command(SyncCommand::WakeArchive);
        } else if chat.archived_remote {
            self.archive_table.set_local_unarchived(&chat.key);
            if let Some(entry) = self.archive_table.get(&chat.key) {
                let _ = self.store.upsert_archive_entry(entry);
            }
        } else {
            self.archive_table.remove(&chat.key);
            let _ = self.store.delete_archive_entry(&chat.key);
        }
        chat.archived_local = false;
        chat.archived_remote = false;

        let _ = self.store.upsert_chat(&chat, now_epoch_secs());
        // An explicit Unarchive keeps the Archived view; the chat leaves its list.
        self.refresh_chats_preferring(None);
        self.status_notice = Some(format!("Unarchived {}", chat.title));
    }

    pub fn keep_archived_selected(&mut self) {
        self.user_viewed = false;
        if !self.bulk_selected.is_empty() {
            let count = self.archive_bulk_selected(true);
            self.status_notice = Some(format!("Kept {count} chats archived"));
            return;
        }
        let Some(chat) = self.selected_chat().cloned() else {
            return;
        };
        self.keep_chat_archived(&chat.key);
    }

    /// Archives one chat forever by key: new incoming messages never resurface it.
    pub fn keep_chat_archived(&mut self, key: &ChatKey) {
        self.user_viewed = false;
        let Some(chat) = self.chat_by_key(key) else {
            return;
        };
        let title = chat.title.clone();
        self.archive_chats(vec![chat], true);
        self.status_notice = Some(format!("Kept {title} archived"));
    }

    fn chat_by_key(&self, key: &ChatKey) -> Option<Chat> {
        self.store
            .get_chat(key)
            .ok()
            .flatten()
            .or_else(|| self.chats.iter().find(|c| &c.key == key).cloned())
    }

    /// Archives every bulk-selected chat and clears the selection. Returns how many were
    /// selected.
    fn archive_bulk_selected(&mut self, keep: bool) -> usize {
        let keys = std::mem::take(&mut self.bulk_selected);
        let chats = keys
            .iter()
            .filter_map(|key| self.store.get_chat(key).ok().flatten())
            .collect();
        self.archive_chats(chats, keep);
        keys.len()
    }

    /// Archives `chats` as one undo step. When the open chat leaves the list, the next chat
    /// down opens in its place (PORU-47), never the first row.
    fn archive_chats(&mut self, chats: Vec<Chat>, keep: bool) {
        let now_s = now_epoch_secs();
        let now_ms = now_epoch_millis();
        let keys: Vec<ChatKey> = chats.iter().map(|c| c.key.clone()).collect();
        let next = self.next_chat_after_archive(&keys);
        // Undo reopens this chat, so its unsent text must survive the switch away.
        self.persist_active_draft();
        self.record_archive_undo(&chats);

        let mut wake_wa = false;
        for mut chat in chats {
            let baseline = archive_baseline(&chat.last_msg_ts, now_s);
            self.archive_table.archive(&chat.key, &baseline, keep);
            chat.archived_local = true;
            let _ = self.store.upsert_chat(&chat, now_s);
            if let Some(entry) = self.archive_table.get(&chat.key) {
                let _ = self.store.upsert_archive_entry(entry);
            }
            if chat.key.provider == Provider::Whatsapp {
                let _ = self.store.enqueue_pending_archive(
                    &chat.key,
                    PendingArchiveIntent::ArchivePending,
                    now_ms,
                );
                wake_wa = true;
            }
        }
        if wake_wa {
            self.emit_sync_command(SyncCommand::WakeArchive);
        }
        self.refresh_chats_preferring(next);
    }

    /// The chat to open when `archived` leave the list: the first remaining row at or below
    /// the open one, else the nearest remaining row above it. `None` when the open chat stays.
    fn next_chat_after_archive(&self, archived: &[ChatKey]) -> Option<ChatKey> {
        let idx = self.selected_chat_idx?;
        if !archived.contains(&self.chats.get(idx)?.key) {
            return None;
        }
        let remains = |chat: &&Chat| !archived.contains(&chat.key);
        self.chats[idx..]
            .iter()
            .find(remains)
            .or_else(|| self.chats[..idx].iter().rev().find(remains))
            .map(|chat| chat.key.clone())
    }

    pub fn toggle_pin_selected(&mut self) {
        let Some(chat) = self.selected_chat().cloned() else {
            return;
        };
        self.apply_pin_toggle(&chat);
    }

    /// Menu state for one chat, so a right-click acts on the chat it opened over even when
    /// another row is selected.
    pub fn is_chat_pinned(&self, key: &ChatKey) -> bool {
        let row_pinned = self
            .chats
            .iter()
            .find(|c| &c.key == key)
            .map(|c| c.pinned)
            .or_else(|| self.store.get_chat(key).ok().flatten().map(|c| c.pinned))
            .unwrap_or(false);
        self.store.is_pinned(key).unwrap_or(row_pinned) || row_pinned
    }

    pub fn is_chat_kept_archived(&self, key: &ChatKey) -> bool {
        self.archive_table.is_kept(key)
    }

    /// Target of a right-click: an already bulk-selected chat keeps the whole selection, so a
    /// follow-up archive hits every selected row, matching the Zig menu.
    pub fn prepare_chat_menu_target(&mut self, key: &ChatKey) -> bool {
        if self.bulk_selected.contains(key) {
            return true;
        }
        self.select_chat_key(key)
    }

    pub fn toggle_pin_chat(&mut self, key: &ChatKey) {
        let Some(chat) = self
            .store
            .get_chat(key)
            .ok()
            .flatten()
            .or_else(|| self.chats.iter().find(|c| &c.key == key).cloned())
        else {
            return;
        };
        self.apply_pin_toggle(&chat);
    }

    fn apply_pin_toggle(&mut self, chat: &Chat) {
        let currently_pinned =
            self.store.is_pinned(&chat.key).unwrap_or(chat.pinned) || chat.pinned;
        if currently_pinned {
            let _ = self.store.unpin_chat(&chat.key);
            self.refresh_chats();
            self.status_notice = Some(format!("Unpinned {}", chat.title));
        } else {
            match self.store.pin_chat(&chat.key, now_epoch_secs()) {
                Ok(_) => {
                    self.refresh_chats();
                    self.status_notice = Some(format!("Pinned {}", chat.title));
                }
                Err(StoreError::PinLimitReached) => {
                    self.status_notice = Some("Pin limit reached (16 chats)".into());
                }
                Err(_) => {
                    self.status_notice = Some("Failed to pin chat".into());
                }
            }
        }
    }

    pub fn select_message_index(&mut self, idx: usize) -> bool {
        if idx >= self.messages.len() {
            return false;
        }
        self.selected_message_idx = Some(idx);
        self.rebuild_timeline();
        true
    }

    pub fn next_message(&mut self) {
        if self.messages.is_empty() {
            return;
        }
        let next = self
            .selected_message_idx
            .map(|i| (i + 1).min(self.messages.len() - 1))
            .unwrap_or(self.messages.len() - 1);
        self.select_message_index(next);
    }

    pub fn prev_message(&mut self) {
        if self.messages.is_empty() {
            return;
        }
        let prev = self
            .selected_message_idx
            .map(|i| i.saturating_sub(1))
            .unwrap_or(self.messages.len() - 1);
        self.select_message_index(prev);
    }

    pub fn page_up_messages(&mut self) {
        if self.messages.is_empty() {
            return;
        }
        let at_top = self.selected_message_idx == Some(0);
        if at_top {
            self.request_older_messages();
            return;
        }
        let target = self
            .selected_message_idx
            .unwrap_or(self.messages.len() - 1)
            .saturating_sub(PAGE_STEP_MESSAGES);
        self.select_message_index(target);
        if target == 0 {
            self.request_older_messages();
        }
    }

    pub fn request_older_messages(&mut self) -> bool {
        let Some(chat) = self.selected_chat().map(|c| c.key.clone()) else {
            return false;
        };
        if self.exhausted_chats.contains(&chat) || self.messages.len() >= MAX_HISTORY_MESSAGES {
            return false;
        }
        let Some(oldest) = self.messages.first() else {
            return false;
        };
        let cursor = MessageCursor::from_message(oldest).to_hub_before_cursor();
        self.emit_sync_command(SyncCommand::FetchOlderMessages {
            chat,
            before_cursor: cursor,
            limit: OLDER_PAGE_LIMIT,
        });
        true
    }

    pub fn page_down_messages(&mut self) {
        if self.messages.is_empty() {
            return;
        }
        let target = self
            .selected_message_idx
            .unwrap_or(0)
            .saturating_add(PAGE_STEP_MESSAGES)
            .min(self.messages.len() - 1);
        self.select_message_index(target);
    }

    pub fn jump_to_latest(&mut self) {
        if let Some(last) = self.messages.len().checked_sub(1) {
            self.selected_message_idx = Some(last);
            self.rebuild_timeline();
        }
        self.scroll_to_latest_pending = true;
        self.status_notice = Some(LatestChord::JUMPED_STATUS.into());
    }

    pub fn toggle_mark_message(&mut self, msg_id: &str) {
        if !self.marked_messages.remove(msg_id) {
            self.marked_messages.insert(msg_id.to_owned());
        }
        if let Some(idx) = self.messages.iter().position(|m| m.msg_id == msg_id) {
            self.m4.marked_anchor_idx = Some(idx);
            self.selected_message_idx = Some(idx);
        }
        self.rebuild_timeline();
    }

    pub fn start_reply_selected(&mut self) {
        if let Some(msg) = self.selected_message().cloned() {
            if let Some(chat) = self.selected_chat()
                && self.effective_replies_fold(chat)
                && chat.key.provider == Provider::Slack
            {
                let root = local_thread_root(&self.messages, &msg, chat.key.provider)
                    .unwrap_or(msg.msg_id.as_str())
                    .to_owned();
                self.open_thread(&root);
                return;
            }
            self.reply_to_msg_id = Some(msg.msg_id);
            self.focus = FocusTarget::Composer;
            self.persist_active_draft();
            self.observe_dictation_context();
        }
    }

    /// Starts a reply to one message by id, the way the hover bar's Reply button does. A
    /// folded Slack channel opens the message's thread instead. Returns `false` when the
    /// message is not in the loaded slice or was deleted.
    pub fn start_reply_to_message(&mut self, msg_id: &str) -> bool {
        let Some(idx) = self
            .messages
            .iter()
            .position(|m| m.msg_id == msg_id && !m.deleted)
        else {
            return false;
        };
        self.select_message_index(idx);
        self.start_reply_selected();
        true
    }

    /// Parents of loaded replies that sit outside the loaded history.
    pub fn quoted_messages(&self) -> &HashMap<String, Message> {
        &self.quoted_messages
    }

    /// The message a reply quotes: the main timeline first, then the open thread panel, then the
    /// parents looked up from older history.
    pub fn resolve_quoted_message(&self, reply_id: &str) -> Option<&Message> {
        if let Some(idx) = position_by_msg_id(&self.messages, reply_id) {
            return self.messages.get(idx);
        }
        if let Some(panel) = &self.thread_panel
            && let Some(idx) = position_by_msg_id(&panel.messages, reply_id)
        {
            return panel.messages.get(idx);
        }
        self.quoted_messages.get(reply_id)
    }

    /// Media id of the image a quote card previews: the message's own, else its first extra one.
    pub fn quoted_visual_media_id(&self, quoted: &Message) -> Option<String> {
        if postbox_media::lightbox::is_viewer_image(quoted) {
            return Some(quoted.msg_id.clone());
        }
        if quoted.deleted {
            return None;
        }
        self.extra_media_for(&quoted.chat, &quoted.msg_id)
            .iter()
            .find(|item| item.media_kind.is_viewer_image())
            .map(|item| item.media_id.clone())
    }

    /// Scrolls to the message a quote card refers to, loading older local history when needed.
    /// Returns `false` when no timeline row can show it.
    pub fn jump_to_quoted_message(&mut self, reply_id: &str, prefer_thread: bool) -> bool {
        if reply_id.is_empty() {
            return false;
        }
        if prefer_thread && self.jump_within_thread(reply_id) {
            return true;
        }
        let Some(chat_key) = self.selected_chat().map(|c| c.key.clone()) else {
            return false;
        };
        if position_by_msg_id(&self.messages, reply_id).is_none() {
            self.load_history_back_to(&chat_key, reply_id);
        }
        let Some(msg_idx) = position_by_msg_id(&self.messages, reply_id) else {
            self.status_notice = Some("Original message is older than loaded history".into());
            self.request_older_messages();
            return false;
        };
        self.selected_message_idx = Some(msg_idx);
        self.scroll_to_latest_pending = false;
        self.rebuild_timeline();
        self.scroll_to_timeline_index_pending = timeline_row_ix(&self.timeline_items, msg_idx);
        self.scroll_to_timeline_index_pending.is_some()
    }

    fn jump_within_thread(&mut self, reply_id: &str) -> bool {
        let Some(panel) = &self.thread_panel else {
            return false;
        };
        let Some(msg_idx) = position_by_msg_id(&panel.messages, reply_id) else {
            return false;
        };
        let Some(row_ix) = timeline_row_ix(&panel.timeline_items, msg_idx) else {
            return false;
        };
        self.scroll_to_thread_timeline_index_pending = Some(row_ix);
        true
    }

    /// Grows the loaded slice until it reaches the locally stored message `reply_id` names.
    fn load_history_back_to(&mut self, chat_key: &ChatKey, reply_id: &str) {
        let cached = self.quoted_messages.get(reply_id).cloned();
        let target = cached.or_else(|| {
            let found = self.store.find_quoted_message(chat_key, reply_id);
            found.ok().flatten()
        });
        let Some(target) = target else {
            return;
        };
        let count = self
            .store
            .count_messages_from(chat_key, &target)
            .unwrap_or(0);
        let needed = count
            .saturating_add(JUMP_CONTEXT_MESSAGES)
            .min(MAX_JUMP_HISTORY_MESSAGES);
        if needed > self.loaded_message_limit {
            self.loaded_message_limit = needed;
            self.refresh_messages();
        }
    }

    /// `(sender, snippet)` for a quoted message, used by the reply preview and quote strips.
    pub fn reply_preview_for(&self, msg_id: &str) -> Option<(String, String)> {
        let msg = self.resolve_quoted_message(msg_id)?;
        let sender = if msg.from_me {
            "You".to_owned()
        } else {
            let name = msg.sender_name.trim();
            if name.is_empty() {
                "message".to_owned()
            } else {
                name.to_owned()
            }
        };
        Some((sender, reply_snippet(msg)))
    }

    /// `(sender, snippet)` for the composer's reply target. A target outside the loaded slice
    /// falls back to a neutral label rather than leaking the raw message id.
    pub fn reply_preview_target(&self) -> Option<(String, String)> {
        let reply_id = self.reply_to_msg_id.as_deref()?;
        let fallback = || ("Original message".to_owned(), String::new());
        Some(self.reply_preview_for(reply_id).unwrap_or_else(fallback))
    }

    // -------------------------------------------------------------------------
    // Right-Side Slack Thread Panel & Broadcast Toggle (IGSH-1898)
    // -------------------------------------------------------------------------

    pub fn open_thread_for_selected(&mut self) -> bool {
        let Some(msg) = self.selected_message().cloned() else {
            return false;
        };
        let Some(chat) = self.selected_chat().cloned() else {
            return false;
        };
        let root = local_thread_root(&self.messages, &msg, chat.key.provider)
            .unwrap_or(msg.msg_id.as_str())
            .to_owned();
        self.open_thread(&root)
    }

    pub fn open_thread(&mut self, root_msg_id: &str) -> bool {
        let Some(chat) = self.selected_chat().cloned() else {
            return false;
        };
        if root_msg_id.is_empty() {
            return false;
        }
        if self.has_composer_popup_for(ComposerTarget::Thread) {
            self.close_composer_popup();
        }
        self.scroll_to_thread_timeline_index_pending = None;
        self.thread_panel = Some(ThreadPanelState {
            chat: chat.key.clone(),
            root_msg_id: root_msg_id.to_owned(),
            messages: Vec::new(),
            timeline_items: Vec::new(),
            composer_text: String::new(),
            broadcast: false,
            focus_on_broadcast: false,
            exhausted: self.exhausted_chats.contains(&chat.key),
        });
        self.refresh_thread_panel_messages();
        self.focus = FocusTarget::ThreadComposer;
        self.observe_dictation_context();
        true
    }

    fn refresh_thread_panel_messages(&mut self) {
        let Some(panel) = self.thread_panel.as_ref() else {
            return;
        };
        let chat_key = panel.chat.clone();
        let root_id = panel.root_msg_id.clone();
        let is_group = self.selected_chat().is_some_and(|c| c.is_group);
        let all_msgs = self
            .store
            .list_messages(&chat_key, MAX_HISTORY_MESSAGES, None)
            .unwrap_or_default();
        let mut thread_msgs: Vec<Message> = all_msgs
            .iter()
            .filter(|m| {
                let parent = m.reply_to_id.as_deref().unwrap_or("");
                in_thread(&m.msg_id, parent, &root_id)
                    || local_thread_root(&all_msgs, m, chat_key.provider) == Some(root_id.as_str())
            })
            .cloned()
            .collect();
        for pending in self.m3.pending_reactions.entries() {
            if pending.chat == chat_key
                && let Some(msg) = thread_msgs.iter_mut().find(|m| m.msg_id == pending.msg_id)
            {
                msg.reactions = pending.apply_to(&msg.reactions);
            }
        }
        let outbox = self
            .store
            .list_outbox_for_chat(&chat_key)
            .unwrap_or_default();
        let outbox_map: BTreeMap<String, &OutboxRecord> =
            outbox.iter().map(|r| (r.client_id.clone(), r)).collect();
        let items = build_timeline_items_with_options(
            &thread_msgs,
            None,
            &self.marked_messages,
            &TimelineOptions {
                provider: chat_key.provider,
                is_group,
                fold_replies: false,
                outbox_by_client_id: &outbox_map,
                now_unix: now_epoch_secs(),
            },
        );
        if let Some(panel) = &mut self.thread_panel {
            panel.messages = thread_msgs;
            panel.timeline_items = items;
        }
        self.refresh_quoted_messages();
        self.sync_media_for_thread_panel();
    }

    pub fn close_thread_panel(&mut self) {
        if self.has_composer_popup_for(ComposerTarget::Thread) {
            self.close_composer_popup();
        }
        if let Some(mut panel) = self.thread_panel.take() {
            panel.broadcast = false;
            self.scroll_to_thread_timeline_index_pending = None;
            // The main timeline may quote messages only the panel had loaded.
            self.refresh_quoted_messages();
            if matches!(
                self.focus,
                FocusTarget::ThreadComposer | FocusTarget::ThreadBroadcast
            ) {
                self.focus = FocusTarget::MessageList;
            }
            self.observe_dictation_context();
        }
    }

    pub(crate) fn set_thread_composer_text_no_popup_recursion(&mut self, text: impl Into<String>) {
        let next = text.into();
        if let Some(panel) = &mut self.thread_panel {
            panel.composer_text = next.clone();
        }
        self.on_composer_user_edit(true, &next);
    }

    pub fn set_thread_composer_text(&mut self, text: impl Into<String>) {
        self.set_thread_composer_text_no_popup_recursion(text);
        let caret = self
            .thread_panel
            .as_ref()
            .map_or(0, |p| p.composer_text.len());
        self.update_popups_at_caret(ComposerTarget::Thread, caret);
    }

    pub fn set_thread_broadcast(&mut self, enabled: bool) {
        let Some(panel) = &mut self.thread_panel else {
            return;
        };
        if enabled && !can_broadcast(panel.chat.provider, Some(panel.root_msg_id.as_str()), false) {
            panel.broadcast = false;
            return;
        }
        panel.broadcast = enabled;
    }

    pub fn toggle_thread_broadcast(&mut self) {
        if let Some(panel) = &self.thread_panel {
            let next = !panel.broadcast;
            self.set_thread_broadcast(next);
        }
    }

    pub fn cycle_thread_focus(&mut self) {
        let Some(panel) = &mut self.thread_panel else {
            return;
        };
        if panel.chat.provider != Provider::Slack {
            panel.focus_on_broadcast = false;
            self.focus = FocusTarget::ThreadComposer;
            return;
        }
        panel.focus_on_broadcast = !panel.focus_on_broadcast;
        self.focus = if panel.focus_on_broadcast {
            FocusTarget::ThreadBroadcast
        } else {
            FocusTarget::ThreadComposer
        };
    }

    pub fn request_older_thread_messages(&mut self) -> bool {
        let Some(panel) = self.thread_panel.as_ref() else {
            return false;
        };
        if panel.exhausted {
            return false;
        }
        let Some(oldest) = panel.messages.first() else {
            return false;
        };
        let chat = panel.chat.clone();
        let cursor = MessageCursor::from_message(oldest).to_hub_before_cursor();
        self.emit_sync_command(SyncCommand::FetchOlderMessages {
            chat,
            before_cursor: cursor,
            limit: OLDER_PAGE_LIMIT,
        });
        true
    }

    pub fn submit_thread_reply(&mut self) -> bool {
        let (chat_key, root_msg_id, text, broadcast) = {
            let Some(panel) = self.thread_panel.as_ref() else {
                return false;
            };
            let trimmed = panel.composer_text.trim();
            if trimmed.is_empty() {
                return false;
            }
            let allow_bc = panel.broadcast
                && can_broadcast(panel.chat.provider, Some(panel.root_msg_id.as_str()), false);
            (
                panel.chat.clone(),
                panel.root_msg_id.clone(),
                trimmed.to_owned(),
                allow_bc,
            )
        };

        let ok = self.enqueue_and_optimistic_send(&chat_key, &text, Some(root_msg_id), broadcast);
        if ok {
            if let Some(panel) = &mut self.thread_panel {
                panel.composer_text.clear();
                // IGSH-1898: auto-reset broadcast toggle after send!
                panel.broadcast = false;
            }
            self.refresh_thread_panel_messages();
        }
        ok
    }

    fn enqueue_and_optimistic_send(
        &mut self,
        chat_key: &ChatKey,
        trimmed: &str,
        reply_to_id: Option<String>,
        reply_broadcast: bool,
    ) -> bool {
        let Ok(Some(mut chat)) = self.store.get_chat(chat_key) else {
            return false;
        };
        self.user_viewed = true;

        let now_ms = now_epoch_millis();
        let now_s = now_epoch_secs();
        let client_id = new_client_id(&mut self.local_send_seq);
        let ts = format_utc_rfc3339(now_s);

        let rec = OutboxRecord::new_text(
            client_id.clone(),
            chat.key.clone(),
            trimmed.to_owned(),
            reply_to_id.clone(),
            reply_broadcast,
            now_ms,
        );
        if self.store.enqueue_outbox(&rec).is_err() {
            self.status_notice = Some("Outbox full; retry or discard failed sends".into());
            return false;
        }

        let msg = Message {
            chat: chat.key.clone(),
            msg_id: client_id,
            sender_id: "me".into(),
            sender_name: "You".into(),
            from_me: true,
            ts: ts.clone(),
            body: trimmed.to_owned(),
            reply_to_id,
            reply_broadcast,
            media_kind: None,
            mime_type: None,
            filename: None,
            file_size: None,
            reactions: Vec::new(),
            read_status: ReadStatus::Sending,
            deleted: false,
        };
        let _ = self.store.upsert_message(&msg);

        self.auto_unarchive_chat_on_send(&mut chat, now_ms);
        chat.last_msg_ts = ts;
        chat.last_msg_preview = trimmed.to_owned();
        chat.unread_count = 0;
        let _ = self.store.upsert_chat(&chat, now_s);
        self.advance_read_watermark_for_chat(chat_key, now_s);
        self.emit_sync_command(SyncCommand::WakeOutbox);
        self.refresh_chats_after_send(chat_key);
        self.scroll_to_latest_pending = true;
        true
    }

    /// Submits the current composer text (and/or staged attachments) into the durable outbox and
    /// appends optimistic outgoing message(s) to SQLite so the timeline updates immediately.
    pub fn submit_composer_message(&mut self) -> bool {
        let Some(chat_key) = self.selected_chat().map(|c| c.key.clone()) else {
            return false;
        };
        let trimmed = self.composer_text.trim().to_owned();
        let reply_to = self.reply_to_msg_id.clone();

        if !self.m3.staged_attachments.is_empty() {
            if !self.m3.staged_attachments.guard_chat_match(&chat_key) {
                self.set_status_notice("Pasted image discarded");
            } else {
                if !self.submit_staged_attachments_to_outbox(&chat_key, &trimmed, reply_to) {
                    return false;
                }
                self.composer_text.clear();
                self.reply_to_msg_id = None;
                self.close_composer_popup();
                self.drafts.remove(&chat_key);
                let _ = self.store.delete_draft(&chat_key);
                self.finish_staged_reply_edit(&chat_key);
                return true;
            }
        }

        if trimmed.is_empty() {
            return false;
        }
        if !self.enqueue_and_optimistic_send(&chat_key, &trimmed, reply_to, false) {
            return false;
        }
        self.composer_text.clear();
        self.reply_to_msg_id = None;
        self.close_composer_popup();
        self.drafts.remove(&chat_key);
        let _ = self.store.delete_draft(&chat_key);
        self.finish_staged_reply_edit(&chat_key);
        true
    }

    // -------------------------------------------------------------------------
    // Staged reply drafts fed in by an external agent (PORU-106)
    // -------------------------------------------------------------------------

    /// Changes whenever a staged reply is added, edited or removed.
    pub fn staged_reply_revision(&self) -> u64 {
        self.staged_reply_revision
    }

    pub fn staged_reply_count_for_chat(&self, chat: &ChatKey) -> usize {
        self.staged_reply_drafts.get(chat).map_or(0, Vec::len)
    }

    pub fn staged_reply_count_for_selected_chat(&self) -> usize {
        self.selected_chat()
            .map_or(0, |chat| self.staged_reply_count_for_chat(&chat.key))
    }

    /// Stages a reply under `reply_to_id`, replacing the draft already staged there.
    pub fn stage_reply_draft(
        &mut self,
        chat: &ChatKey,
        reply_to_id: Option<String>,
        source: Option<String>,
        text: String,
    ) -> Result<StagedReplyDraft, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("draft text is empty".to_owned());
        }
        let now = now_epoch_secs();
        self.staged_reply_seq += 1;
        let draft = StagedReplyDraft {
            // Sorts by creation, so drafts staged within one second keep their order.
            draft_id: format!("{:x}-{:04}", now_epoch_millis(), self.staged_reply_seq),
            chat: chat.clone(),
            reply_to_id: reply_to_id.and_then(|id| self.stored_msg_id(chat, &id)),
            source: source.unwrap_or_default().trim().to_owned(),
            text_body: text.to_owned(),
            created_at: now,
            updated_at: now,
        };
        let stored = self
            .store
            .upsert_staged_reply_draft(&draft)
            .map_err(|err| err.to_string())?;
        let drafts = self.staged_reply_drafts.entry(chat.clone()).or_default();
        match drafts.iter_mut().find(|d| d.draft_id == stored.draft_id) {
            Some(existing) => *existing = stored.clone(),
            None => drafts.push(stored.clone()),
        }
        self.on_staged_replies_changed(chat);
        Ok(stored)
    }

    /// Staged replies for one chat, or every chat, oldest first.
    pub fn list_staged_reply_drafts(&self, chat: Option<&ChatKey>) -> Vec<StagedReplyDraft> {
        self.store
            .list_staged_reply_drafts(chat)
            .unwrap_or_default()
    }

    /// Removes the chat's staged replies that match every given filter and returns the count.
    pub fn clear_staged_reply_drafts(
        &mut self,
        chat: &ChatKey,
        draft_id: Option<&str>,
        reply_to_id: Option<&str>,
    ) -> usize {
        let target = reply_to_id.and_then(|id| self.stored_msg_id(chat, id));
        // A blank message id is a caller's mistake, never a request to clear the whole chat.
        if reply_to_id.is_some() && target.is_none() {
            return 0;
        }
        let matching: Vec<String> = self
            .staged_reply_drafts
            .get(chat)
            .into_iter()
            .flatten()
            .filter(|d| draft_id.is_none_or(|id| d.draft_id == id))
            .filter(|d| target.is_none() || d.reply_to_id == target)
            .map(|d| d.draft_id.clone())
            .collect();
        for id in &matching {
            self.remove_staged_reply(id);
        }
        matching.len()
    }

    /// Sends a staged reply through the durable outbox. The card stays when the send is refused.
    pub fn send_staged_reply_draft(&mut self, draft_id: &str) -> bool {
        let Some(draft) = self.staged_reply(draft_id).cloned() else {
            return false;
        };
        let text = draft.text_body.trim();
        if !self.enqueue_and_optimistic_send(&draft.chat, text, draft.reply_to_id.clone(), false) {
            return false;
        }
        // The same text may still sit in the composer after Edit; leaving it invites a double send.
        if self.editing_staged_reply_id.as_deref() == Some(draft_id)
            && self.is_selected_chat(&draft.chat)
            && self.composer_text.trim() == text
        {
            self.composer_text.clear();
            self.reply_to_msg_id = None;
            self.persist_active_draft();
        }
        self.remove_staged_reply(draft_id);
        self.status_notice = Some("Sent reply".into());
        true
    }

    /// Loads a staged reply into the composer. Its card stays until the message is sent.
    pub fn edit_staged_reply_draft(&mut self, draft_id: &str) -> bool {
        let Some(draft) = self.staged_reply(draft_id).cloned() else {
            return false;
        };
        if !self.is_selected_chat(&draft.chat) && !self.select_chat_key(&draft.chat) {
            return false;
        }
        let end = draft.text_body.len();
        self.composer_text = draft.text_body;
        self.reply_to_msg_id = draft.reply_to_id;
        self.editing_staged_reply_id = Some(draft.draft_id);
        self.focus = FocusTarget::Composer;
        self.m5.pending_composer_selection = Some(end..end);
        self.persist_active_draft();
        self.observe_dictation_context();
        true
    }

    pub fn dismiss_staged_reply_draft(&mut self, draft_id: &str) -> bool {
        self.remove_staged_reply(draft_id)
    }

    pub fn dismiss_all_staged_reply_drafts_for_selected_chat(&mut self) -> usize {
        let Some(chat) = self.selected_chat().map(|c| c.key.clone()) else {
            return 0;
        };
        let removed = self.clear_staged_reply_drafts(&chat, None, None);
        if removed > 0 {
            self.staged_reply_jump_cursor = None;
        }
        removed
    }

    /// Cycles through staged replies in the open chat from oldest to newest.
    pub fn jump_to_next_staged_reply(&mut self) -> bool {
        let rows: Vec<(usize, String)> = self
            .timeline_items
            .iter()
            .enumerate()
            .filter_map(|(ix, item)| match item {
                TimelineItem::StagedReplyDraft { draft, .. } => Some((ix, draft.draft_id.clone())),
                _ => None,
            })
            .collect();
        if rows.is_empty() {
            self.staged_reply_jump_cursor = None;
            return false;
        }
        let next_pos = self
            .staged_reply_jump_cursor
            .as_deref()
            .and_then(|last| rows.iter().position(|(_, id)| id == last))
            .map_or(0, |pos| (pos + 1) % rows.len());
        let (row, ref id) = rows[next_pos];
        self.staged_reply_jump_cursor = Some(id.clone());
        self.scroll_to_latest_pending = false;
        self.scroll_to_timeline_index_pending = Some(row);
        true
    }

    fn staged_reply(&self, draft_id: &str) -> Option<&StagedReplyDraft> {
        self.staged_reply_drafts
            .values()
            .flatten()
            .find(|d| d.draft_id == draft_id)
    }

    fn is_selected_chat(&self, chat: &ChatKey) -> bool {
        self.selected_chat().is_some_and(|c| &c.key == chat)
    }

    /// The id a message is stored under. A caller may leave off the bridge's account prefix, and
    /// both spellings must land on one draft and quote the right message.
    fn stored_msg_id(&self, chat: &ChatKey, msg_id: &str) -> Option<String> {
        let msg_id = msg_id.trim();
        if msg_id.is_empty() {
            return None;
        }
        let found = self.store.find_quoted_message(chat, msg_id).ok().flatten();
        Some(found.map_or_else(|| msg_id.to_owned(), |msg| msg.msg_id))
    }

    fn remove_staged_reply(&mut self, draft_id: &str) -> bool {
        let Some(chat) = self.staged_reply(draft_id).map(|d| d.chat.clone()) else {
            return false;
        };
        let _ = self.store.delete_staged_reply_draft(draft_id);
        if let Some(drafts) = self.staged_reply_drafts.get_mut(&chat) {
            drafts.retain(|d| d.draft_id != draft_id);
        }
        if self.editing_staged_reply_id.as_deref() == Some(draft_id) {
            self.editing_staged_reply_id = None;
        }
        self.on_staged_replies_changed(&chat);
        true
    }

    fn on_staged_replies_changed(&mut self, chat: &ChatKey) {
        self.staged_reply_revision += 1;
        if self.is_selected_chat(chat) {
            self.rebuild_timeline();
        }
    }

    /// The staged reply loaded in `chat`'s composer. Another chat's edit stays linked to it.
    fn take_edited_staged_reply(&mut self, chat: &ChatKey) -> Option<String> {
        let id = self.editing_staged_reply_id.as_deref()?;
        if self.staged_reply(id).is_some_and(|d| &d.chat != chat) {
            return None;
        }
        self.editing_staged_reply_id.take()
    }

    /// Removes the staged reply whose edited text `chat`'s composer just sent.
    fn finish_staged_reply_edit(&mut self, chat: &ChatKey) {
        if let Some(id) = self.take_edited_staged_reply(chat) {
            self.remove_staged_reply(&id);
        }
    }

    /// Explicit user retry of a failed/held outbox message: mints a fresh 32-hex `client_id`
    /// (`SendQueue.tla` `UserRetry`), updates the local optimistic row, and wakes the outbox worker.
    pub fn retry_failed_message(&mut self, old_client_id: &str) -> bool {
        let new_cid = new_client_id(&mut self.local_send_seq);
        let now_ms = now_epoch_millis();
        let Ok(updated) =
            self.store
                .user_retry_outbox_with_new_client_id(old_client_id, &new_cid, now_ms)
        else {
            return false;
        };
        let (body, media_kind, mime_type, filename, file_size) = match updated.kind {
            postbox_core::outbox::OutboxKind::Voice => (
                format!(
                    "Voice message {}",
                    postbox_core::voice::format_voice_clock(
                        u64::from(updated.voice_seconds.max(1)) * 1000
                    )
                ),
                Some(postbox_core::MediaKind::Voice),
                Some("audio/ogg".to_owned()),
                Some(if updated.wire_filename.is_empty() {
                    "voice.ogg".to_owned()
                } else {
                    updated.wire_filename.clone()
                }),
                (updated.file_bytes > 0).then_some(updated.file_bytes),
            ),
            postbox_core::outbox::OutboxKind::File => (
                updated.text_body.clone(),
                Some(postbox_core::MediaKind::Document),
                None,
                (!updated.wire_filename.is_empty()).then(|| updated.wire_filename.clone()),
                (updated.file_bytes > 0).then_some(updated.file_bytes),
            ),
            _ => (updated.text_body.clone(), None, None, None, None),
        };
        let optimistic = Message {
            chat: updated.chat.clone(),
            msg_id: new_cid.clone(),
            sender_id: "me".into(),
            sender_name: "You".into(),
            from_me: true,
            ts: format_utc_rfc3339(now_epoch_secs()),
            body,
            reply_to_id: updated.reply_to_id.clone(),
            reply_broadcast: updated.reply_broadcast,
            media_kind,
            mime_type,
            filename,
            file_size,
            reactions: Vec::new(),
            read_status: ReadStatus::Sending,
            deleted: false,
        };
        let old_pair = (updated.chat.clone(), old_client_id.to_owned());
        let new_pair = (updated.chat.clone(), new_cid);
        if let Some(p) = self.m3.media_paths.remove(&old_pair) {
            self.m3.media_paths.insert(new_pair.clone(), p);
        }
        if let Some(s) = self.m3.media_statuses.remove(&old_pair) {
            self.m3.media_statuses.insert(new_pair.clone(), s);
        }
        if let Some(h) = self.m4.media_sha256.remove(&old_pair) {
            self.m4.media_sha256.insert(new_pair.clone(), h);
        }
        if let Some(w) = self.m4.waveforms.remove(&old_pair) {
            self.m4.waveforms.insert(new_pair, w);
        }
        let _ = self
            .store
            .replace_optimistic_message(&updated.chat, old_client_id, &optimistic);
        self.emit_sync_command(SyncCommand::WakeOutbox);
        self.refresh_messages();
        self.status_notice = Some("Retrying message...".into());
        true
    }

    pub fn retry_selected_failed_message(&mut self) -> bool {
        let Some(msg) = self.selected_message().cloned() else {
            return false;
        };
        self.retry_failed_message(&msg.msg_id)
    }

    /// One loaded message by `(chat, msg_id)`: the main timeline first, then the open thread panel.
    pub fn loaded_message(&self, chat: &ChatKey, msg_id: &str) -> Option<&Message> {
        self.messages
            .iter()
            .chain(self.thread_panel.iter().flat_map(|p| p.messages.iter()))
            .find(|m| m.chat == *chat && m.msg_id == msg_id)
    }

    pub fn delete_selected_message_for_everyone(&mut self) -> bool {
        let Some(msg) = self.selected_message().cloned() else {
            return false;
        };
        self.delete_message_for_everyone(&msg.chat, &msg.msg_id)
    }

    /// Asks the Hub to delete one of your own sent messages. Another person's message, a row
    /// already deleted, and an optimistic row the Hub has not confirmed are left alone.
    pub fn delete_message_for_everyone(&mut self, chat: &ChatKey, msg_id: &str) -> bool {
        let msg = match self.loaded_message(chat, msg_id).cloned() {
            Some(msg) => msg,
            None => match self.store.get_message(chat, msg_id) {
                Ok(Some(msg)) => msg,
                _ => return false,
            },
        };
        let unsent = msg_id.starts_with("local:")
            || matches!(msg.read_status, ReadStatus::Sending | ReadStatus::Failed)
            || self.outbox_for_chat.iter().any(|r| r.client_id == msg_id);
        if !msg.from_me || msg.deleted || unsent {
            return false;
        }
        let client_id = new_client_id(&mut self.local_send_seq);
        self.emit_sync_command(SyncCommand::DeleteMessage {
            chat: chat.clone(),
            msg_id: msg_id.to_owned(),
            client_id,
        });
        self.status_notice = Some("Deleting message...".into());
        true
    }

    // -------------------------------------------------------------------------
    // Shortcuts Overlay (F1)
    // -------------------------------------------------------------------------

    pub fn shortcuts_open(&self) -> bool {
        self.shortcuts_open
    }

    /// Closes all mutually exclusive modal overlays so at most one modal can ever be open and
    /// `self.focus` always matches the active mounted overlay.
    pub(crate) fn dismiss_all_modals(&mut self) {
        if self.palette.open {
            let was_search = self.palette.mode == PaletteMode::SearchChats;
            self.palette.open = false;
            self.palette.query.clear();
            self.palette.selected_index = 0;
            if was_search && !self.search_filter.is_empty() {
                self.search_filter.clear();
                self.refresh_chats();
            }
        }
        self.close_video_player();
        self.shortcuts_open = false;
        self.shortcuts_return_focus = FocusTarget::ChatList;
        self.m3.lightbox = None;
        self.m3.emoji_picker = None;
        if self.m3.giphy_picker.is_open() {
            let gen_id = self.m3.giphy_picker.generation;
            self.m3.giphy_picker.cancel();
            self.m3.giphy_preview_paths.clear();
            self.emit_sync_command(SyncCommand::CancelGiphy { generation: gen_id });
        }
    }

    fn non_modal_focus_or_chat_list(&self) -> FocusTarget {
        match self.focus {
            FocusTarget::ChatList | FocusTarget::MessageList | FocusTarget::Composer => self.focus,
            FocusTarget::ThreadComposer | FocusTarget::ThreadBroadcast
                if self.thread_panel.is_some() =>
            {
                self.focus
            }
            _ => FocusTarget::ChatList,
        }
    }

    pub fn toggle_shortcuts(&mut self) {
        if self.shortcuts_open {
            self.close_shortcuts();
        } else {
            let return_focus = self.non_modal_focus_or_chat_list();
            self.dismiss_all_modals();
            self.shortcuts_return_focus = return_focus;
            self.shortcuts_open = true;
            self.focus = FocusTarget::ShortcutsOverlay;
        }
    }

    pub fn close_shortcuts(&mut self) {
        if self.shortcuts_open {
            self.shortcuts_open = false;
            let target = match self.shortcuts_return_focus {
                FocusTarget::ThreadComposer | FocusTarget::ThreadBroadcast
                    if self.thread_panel.is_none() =>
                {
                    FocusTarget::ChatList
                }
                other => other,
            };
            self.shortcuts_return_focus = FocusTarget::ChatList;
            self.focus = target;
        }
    }

    // -------------------------------------------------------------------------
    // Unified Ctrl+K Palette
    // -------------------------------------------------------------------------

    pub fn palette_open(&self) -> bool {
        self.palette.open
    }

    pub fn palette_mode(&self) -> PaletteMode {
        self.palette.mode
    }

    pub fn palette_query(&self) -> &str {
        &self.palette.query
    }

    pub fn palette_placeholder(&self) -> String {
        if self.palette.mode == PaletteMode::HibernateTime
            && let Some((_, label)) = &self.hibernate_pending
        {
            return format!("Hibernate {label} until... (e.g. Mon 9:00, 4h, tomorrow)");
        }
        self.palette.placeholder().to_owned()
    }

    pub fn palette_entries(&self) -> &[PaletteEntry] {
        &self.palette.entries
    }

    pub fn palette_sections(&self) -> Vec<PaletteSection> {
        self.palette.sections()
    }

    pub fn palette_selected_index(&self) -> usize {
        self.palette.selected_index
    }

    pub fn open_palette(&mut self) {
        self.open_palette_with_mode(PaletteMode::Normal);
    }

    pub fn open_search_palette(&mut self) {
        self.open_palette_with_mode(PaletteMode::SearchChats);
    }

    pub fn open_sort_views_palette(&mut self) {
        self.open_palette_with_mode(PaletteMode::SortViews);
    }

    pub fn open_links_palette(&mut self) {
        // Pressing `Ctrl+O` again inside the `Open` palette keeps the query and highlight.
        if self.palette.open && self.palette.mode == PaletteMode::Links {
            return;
        }
        self.open_palette_with_mode(PaletteMode::Links);
    }

    /// Every link and attachment in the open chat, for the `Ctrl+O` `Open` palette.
    ///
    /// The selected message comes first when it has links of its own, so `Ctrl+O` opens the
    /// thing you were just reading; the rest of the chat follows newest-first, and the open
    /// thread is included after that. Targets are de-duplicated across the whole list.
    pub fn chat_links_and_attachments(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(msg) = self.selected_message() {
            self.collect_links_and_media_for_message(msg, &mut out);
        }
        for msg in self.messages.iter().rev() {
            self.collect_links_and_media_for_message(msg, &mut out);
        }
        if let Some(panel) = self.thread_panel.as_ref() {
            for msg in panel.messages.iter().rev() {
                self.collect_links_and_media_for_message(msg, &mut out);
            }
        }
        out
    }

    fn collect_links_and_media_for_message(&self, msg: &Message, out: &mut Vec<String>) {
        push_unique(out, extract_links_and_media(msg));
        if !msg.deleted {
            let extra_names: Vec<String> = self
                .extra_media_for(&msg.chat, &msg.msg_id)
                .iter()
                .filter_map(|extra| {
                    extra
                        .filename
                        .as_deref()
                        .filter(|f| !f.is_empty())
                        .map(str::to_owned)
                })
                .collect();
            push_unique(out, extra_names);
        }
    }

    fn open_palette_with_mode(&mut self, mode: PaletteMode) {
        self.dismiss_all_modals();
        self.palette.open = true;
        self.palette.mode = mode;
        self.palette.query.clear();
        self.palette.selected_index = 0;
        self.palette.archive_snapshot = self
            .selected_chat()
            .map(|c| (c.key.clone(), c.is_archived()));
        self.focus = FocusTarget::Palette;
        if mode == PaletteMode::Normal {
            self.emit_sync_command(SyncCommand::RefreshMicrophones);
        }
        self.rebuild_palette_entries();
    }

    pub fn close_palette(&mut self) {
        if !self.palette.open {
            return;
        }
        let was_search = self.palette.mode == PaletteMode::SearchChats;
        self.palette.open = false;
        self.palette.query.clear();
        self.palette.selected_index = 0;
        self.hibernate_pending = None;
        self.focus = FocusTarget::ChatList;
        if was_search && !self.search_filter.is_empty() {
            self.search_filter.clear();
            self.refresh_chats();
        }
    }

    pub fn set_palette_query(&mut self, query: &str) {
        self.palette.query = query.to_owned();
        self.palette.selected_index = 0;
        if self.palette.mode == PaletteMode::SearchChats {
            self.user_viewed = false;
            self.search_filter = query.trim().to_owned();
            self.refresh_chats();
        }
        self.rebuild_palette_entries();
    }

    pub fn palette_next(&mut self) {
        self.palette.move_next();
    }

    pub fn palette_prev(&mut self) {
        self.palette.move_prev();
    }

    pub fn select_palette_section_row(&mut self, section: usize, row: usize) -> bool {
        if let Some(flat_idx) = self.palette.flat_index_for_section_row(section, row) {
            self.palette.selected_index = flat_idx;
            true
        } else {
            false
        }
    }

    pub fn palette_selected_section_row(&self) -> Option<(usize, usize)> {
        self.palette
            .section_row_for_flat_index(self.palette.selected_index)
    }

    pub fn palette_move_view_up(&mut self) -> bool {
        self.move_palette_view(-1)
    }

    pub fn palette_move_view_down(&mut self) -> bool {
        self.move_palette_view(1)
    }

    fn move_palette_view(&mut self, delta: isize) -> bool {
        if !self.palette.open || self.palette.mode != PaletteMode::SortViews {
            return false;
        }
        let Some(PaletteEntryKind::AccountView { view_key }) =
            self.palette.selected_entry().map(|e| &e.kind).cloned()
        else {
            return false;
        };
        let Some(pos) = self.accounts.iter().position(|a| a.view_key() == view_key) else {
            return false;
        };
        let target = pos as isize + delta;
        if target < 0 || (target as usize) >= self.accounts.len() {
            return false;
        }
        let target = target as usize;
        self.accounts.swap(pos, target);
        self.view_order = save_order(&self.view_order, &self.accounts);
        let _ = self.store.save_view_order(&self.view_order);
        self.persist_ui_settings();
        self.rebuild_palette_entries();
        if let Some(new_sel) = self.palette.entries.iter().position(|e| {
            matches!(
                &e.kind,
                PaletteEntryKind::AccountView { view_key: k } if k == &view_key
            )
        }) {
            self.palette.selected_index = new_sel;
        }
        true
    }

    pub(crate) fn rebuild_palette_entries(&mut self) {
        if self.palette.mode == PaletteMode::HibernateTime {
            self.rebuild_hibernate_time_entries();
            return;
        }
        let selected_chat = self.selected_chat();
        let slack_threads_enabled = selected_chat
            .filter(|c| c.key.provider == Provider::Slack)
            .map(|c| {
                self.slack_threads_by_account
                    .get(&c.key.account)
                    .copied()
                    .unwrap_or_else(|| {
                        self.store
                            .get_account_slack_threads(Provider::Slack, &c.key.account)
                            .unwrap_or(true)
                    })
            })
            .unwrap_or(true);
        let slack_reply_style = selected_chat
            .map(|c| self.effective_replies_fold(c))
            .unwrap_or(false);

        let version_label = self.m7.version_label(&self.version);
        let catalog_ctx = PaletteCatalogContext {
            version: &self.version,
            version_label: &version_label,
            hub_status: &self.hub_status,
            theme: self.theme,
            font_scale: self.font_scale,
            dictation_language: self.dictation_language,
            playback_speed_pct: self.playback_speed_pct,
            show_archived_inline: self.show_archived_inline(),
            show_archived_only: self.show_archived_only,
            slack_threads_enabled,
            slack_reply_style,
            accounts: &self.accounts,
            microphones: &self.m4.microphones,
            selected_microphone: self.m4.selected_microphone.as_deref(),
            selected_chat,
            selected_message: self.selected_message(),
            bulk_selected_count: self.bulk_selected.len(),
            can_undo_archive: self.can_undo_archive(),
            marked_messages_count: self.marked_voice_messages_count(),
            update_label: self.m7.update_label(),
            restart_label: self.m7.restart_label(),
        };
        let mut commands = build_palette_items(&catalog_ctx);
        commands.extend(self.hibernate_palette_commands());

        let trimmed = self.palette.query.trim();
        let archived_chats = if !trimmed.is_empty()
            && matches!(
                self.palette.mode,
                PaletteMode::Normal | PaletteMode::SearchChats
            ) {
            self.store
                .list_chats_filtered(&ViewTab::CombinedInbox, true, true, false, MAX_CHATS_QUERY)
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let fts_hits = if !trimmed.is_empty()
            && matches!(
                self.palette.mode,
                PaletteMode::Normal | PaletteMode::SearchChats
            ) {
            self.store
                .search_messages_fts(trimmed, MAX_FTS_HITS)
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let links = if self.palette.mode == PaletteMode::Links {
            self.chat_links_and_attachments()
        } else {
            Vec::new()
        };

        self.palette.entries = filter_palette(PaletteFilterInput {
            mode: self.palette.mode,
            query: &self.palette.query,
            commands: &commands,
            visible_chats: &self.chats,
            archived_chats: &archived_chats,
            fts_hits: &fts_hits,
            accounts: &self.accounts,
            links: &links,
        });
        if self.palette.selected_index >= self.palette.entries.len() {
            self.palette.selected_index = 0;
        }
    }

    pub fn execute_palette_selected(&mut self) -> bool {
        let Some(entry) = self.palette.selected_entry().cloned() else {
            return false;
        };
        self.execute_palette_entry(&entry)
    }

    pub fn execute_palette_section_row(&mut self, section: usize, row: usize) -> bool {
        let Some(entry) = self.palette.entry_for_section_row(section, row).cloned() else {
            return false;
        };
        self.execute_palette_entry(&entry)
    }

    pub fn execute_palette_entry(&mut self, entry: &PaletteEntry) -> bool {
        let archive_snapshot = self.palette.archive_snapshot.clone();
        match &entry.kind {
            PaletteEntryKind::Chat { key, .. } => {
                self.palette.open = false;
                self.palette.query.clear();
                self.search_filter.clear();
                self.refresh_chats();
                self.focus = FocusTarget::Composer;
                self.select_chat_key(key)
            }
            PaletteEntryKind::MessageHit { chat, msg_id, .. } => {
                self.palette.open = false;
                self.palette.query.clear();
                self.search_filter.clear();
                self.refresh_chats();
                self.select_chat_key(chat);
                if let Some(idx) = self.messages.iter().position(|m| m.msg_id == *msg_id) {
                    self.select_message_index(idx);
                }
                self.focus = FocusTarget::MessageList;
                true
            }
            PaletteEntryKind::AccountView { view_key } => {
                self.palette.open = false;
                self.palette.query.clear();
                self.focus = FocusTarget::ChatList;
                self.switch_to_view_key(view_key)
            }
            PaletteEntryKind::Link { target } => {
                self.palette.open = false;
                self.palette.query.clear();
                self.focus = FocusTarget::MessageList;
                self.open_link_target(target)
            }
            PaletteEntryKind::Command(cmd) => {
                self.execute_palette_command(cmd, archive_snapshot.as_ref())
            }
            PaletteEntryKind::HibernateOption { wake_at_unix } => {
                self.confirm_hibernation(*wake_at_unix)
            }
        }
    }

    fn execute_palette_command(
        &mut self,
        cmd: &PaletteCommand,
        archive_snapshot: Option<&(ChatKey, bool)>,
    ) -> bool {
        match cmd {
            PaletteCommand::SearchChats => {
                self.open_search_palette();
                return true;
            }
            PaletteCommand::SortViews => {
                self.open_sort_views_palette();
                return true;
            }
            PaletteCommand::OpenLinksInChat => {
                self.open_links_palette();
                return true;
            }
            PaletteCommand::ShowShortcuts => {
                let return_focus = self.non_modal_focus_or_chat_list();
                self.dismiss_all_modals();
                self.shortcuts_return_focus = return_focus;
                self.shortcuts_open = true;
                self.focus = FocusTarget::ShortcutsOverlay;
                return true;
            }
            PaletteCommand::Dictate => {
                self.palette.open = false;
                self.palette.query.clear();
                self.toggle_dictation(true);
                return true;
            }
            PaletteCommand::HibernateSelectedChat => {
                if !self.hibernate_selected_chat() {
                    self.close_palette();
                }
                return true;
            }
            PaletteCommand::HibernateWorkspace {
                provider,
                account,
                label,
            } => {
                let target = HibernateTarget::Workspace {
                    provider: *provider,
                    account: account.clone(),
                };
                self.open_hibernate_picker(target, label.clone());
                return true;
            }
            _ => {
                self.palette.open = false;
                self.palette.query.clear();
                self.focus = FocusTarget::ChatList;
            }
        }

        match cmd {
            PaletteCommand::ComposeMessage => {
                self.set_focus(FocusTarget::Composer);
            }
            PaletteCommand::ToggleSlackThreadsForAccount => {
                if let Some(chat) = self.selected_chat().cloned()
                    && chat.key.provider == Provider::Slack
                {
                    let cur = self
                        .slack_threads_by_account
                        .get(&chat.key.account)
                        .copied()
                        .unwrap_or_else(|| {
                            self.store
                                .get_account_slack_threads(Provider::Slack, &chat.key.account)
                                .unwrap_or(true)
                        });
                    let next = !cur;
                    self.slack_threads_by_account
                        .insert(chat.key.account.clone(), next);
                    let _ = self.store.set_account_slack_threads(
                        Provider::Slack,
                        &chat.key.account,
                        next,
                    );
                    self.rebuild_timeline();
                    self.status_notice = Some(if next {
                        "Slack threads enabled".into()
                    } else {
                        "Slack threads disabled".into()
                    });
                }
            }
            PaletteCommand::VersionInfo => {
                self.status_notice = Some(self.m7.version_label(&self.version));
            }
            PaletteCommand::HubStatusInfo => match &self.hub_status {
                HubConnectionStatus::Connected { .. } => {
                    self.request_hub_refresh();
                    self.status_notice = Some("Refreshed Hub".into());
                }
                HubConnectionStatus::Reconnecting { .. } | HubConnectionStatus::Error { .. } => {
                    self.request_restart_live_sync();
                }
                HubConnectionStatus::Connecting { url } => {
                    self.status_notice = Some(format!("Connecting to {url}..."));
                }
                HubConnectionStatus::NotConfigured { .. } => {
                    self.status_notice = Some(
                        "Set POSTBOX_HUB_URL / WAZIG_HUB_URL and POSTBOX_HUB_TOKEN / WAZIG_HUB_TOKEN"
                            .into(),
                    );
                }
            },
            PaletteCommand::Dictate => {
                self.toggle_dictation(true);
            }
            PaletteCommand::RecordVoiceNote => {
                self.toggle_voice_recording(true);
            }
            PaletteCommand::SetDictationLanguage(lang) => {
                self.set_dictation_language(*lang);
            }
            PaletteCommand::SelectMicrophoneDefault => {
                self.select_microphone(None);
            }
            PaletteCommand::SelectMicrophone(name) => {
                self.select_microphone(Some(name.clone()));
            }
            PaletteCommand::SetPlaybackSpeed(speed) => {
                self.set_playback_speed(postbox_core::voice::PlaybackSpeed::from_percent(*speed));
            }
            PaletteCommand::FontSmaller => self.font_smaller(),
            PaletteCommand::FontLarger => self.font_larger(),
            PaletteCommand::FontReset => self.font_reset(),
            PaletteCommand::SetFontPreset(scale) => self.set_font_scale(*scale),
            PaletteCommand::SetTheme(theme) => self.set_theme(*theme),
            PaletteCommand::ToggleUnreadChats => self.toggle_unread_only(),
            PaletteCommand::ShowCombinedInbox => self.switch_to_combined_inbox(),
            PaletteCommand::ShowAccountView(view_key) => {
                self.switch_to_view_key(view_key);
            }
            PaletteCommand::TogglePinSelected => self.toggle_pin_selected(),
            PaletteCommand::ToggleArchivedInline => self.toggle_archived_inline(),
            PaletteCommand::ArchiveBulkSelected => self.archive_selected(),
            PaletteCommand::CancelBulkSelection => self.cancel_bulk_selection(),
            PaletteCommand::SetReplyStyleSlack(slack) => self.set_chat_replies_fold(*slack),
            PaletteCommand::ToggleArchivedOnlyView => self.toggle_archived_only(),
            PaletteCommand::ArchiveOrUnarchiveSelected { expected_archived } => {
                let current_matches = self.selected_chat().is_some_and(|chat| {
                    let same_chat = archive_snapshot
                        .map(|(k, _)| k == &chat.key)
                        .unwrap_or(true);
                    same_chat && chat.is_archived() == *expected_archived
                });
                if current_matches {
                    self.archive_selected();
                } else {
                    self.status_notice = Some("Archive state changed; skipped stale action".into());
                }
            }
            PaletteCommand::KeepSelectedArchived => self.keep_archived_selected(),
            PaletteCommand::UndoArchive => {
                self.undo_archive();
            }
            PaletteCommand::ReplyToSelected => self.start_reply_selected(),
            PaletteCommand::ResendFailedMessage => {
                if !self.retry_selected_failed_message() {
                    self.status_notice = Some("No failed message selected".into());
                }
            }
            PaletteCommand::DeleteMessageForEveryone => {
                if !self.delete_selected_message_for_everyone() {
                    self.status_notice = Some("Select one of your own messages to delete".into());
                }
            }
            PaletteCommand::SelectNextMessage => self.next_message(),
            PaletteCommand::SelectPrevMessage => self.prev_message(),
            PaletteCommand::JumpToLatest => self.jump_to_latest(),
            PaletteCommand::NextChat => self.next_chat(),
            PaletteCommand::PrevChat => self.prev_chat(),
            PaletteCommand::SendMessage => {
                self.submit_composer_message();
            }
            PaletteCommand::Refresh => {
                self.request_hub_refresh();
                self.status_notice = Some("Refreshed".into());
            }
            PaletteCommand::RestartLiveSync => {
                self.request_restart_live_sync();
            }
            PaletteCommand::ManageAccounts => {
                let url = match &self.hub_status {
                    HubConnectionStatus::Connected { url, .. }
                    | HubConnectionStatus::Connecting { url }
                    | HubConnectionStatus::Reconnecting { url, .. } => Some(url),
                    HubConnectionStatus::NotConfigured { configured_url, .. } => {
                        configured_url.as_ref()
                    }
                    HubConnectionStatus::Error { url, .. } => url.as_ref(),
                };
                self.pending_external_url = url
                    .filter(|url| {
                        (url.starts_with("https://") || url.starts_with("http://"))
                            && !url.chars().any(char::is_control)
                    })
                    .cloned();
                self.status_notice = Some(if self.pending_external_url.is_some() {
                    "Opening Hub to manage accounts".into()
                } else {
                    "Set POSTBOX_HUB_URL or WAZIG_HUB_URL to manage accounts on the Hub".into()
                });
            }
            PaletteCommand::Quit => {
                self.quit_requested = true;
            }
            PaletteCommand::PickMention => {
                if !self.accept_composer_popup() {
                    self.status_notice = Some("No active mention to pick".into());
                }
            }
            PaletteCommand::ReactToSelected => {
                self.open_reaction_picker();
            }
            PaletteCommand::InsertEmoji => {
                self.open_insert_emoji_picker();
            }
            PaletteCommand::SendGif => {
                self.open_giphy_picker();
            }
            PaletteCommand::QuickReact(emoji_opt) => {
                if let Some(msg) = self.selected_message().cloned() {
                    let emoji = emoji_opt.unwrap_or("");
                    self.react_to_message_with_chip(&msg.chat, &msg.msg_id, emoji, false);
                }
            }
            PaletteCommand::OpenImageExternal => {
                self.open_selected_image_externally();
            }
            PaletteCommand::CopyMessageText => {
                self.copy_selected_message_text();
            }
            PaletteCommand::CopyTranscript => {
                self.copy_selected_transcript();
            }
            PaletteCommand::CopyAllTranscripts => {
                self.copy_all_marked_transcripts();
            }
            PaletteCommand::PlayPauseVoice => {
                self.play_or_pause_selected_voice();
            }
            PaletteCommand::ToggleTranscript => {
                self.toggle_selected_transcript();
            }
            PaletteCommand::PlayVideoInline => {
                self.request_video_player_open_selected();
            }
            PaletteCommand::CheckForUpdates => {
                // The desktop shell kicks off the real check; headless keeps a visible notice.
                self.m7.reshow_update_prompt();
                self.status_notice = Some(self.m7.update_label().to_owned());
                self.update_check_requested = true;
            }
            PaletteCommand::RestartToUpdate => {
                // The desktop shell performs the swap and relaunch off this request.
                self.status_notice = Some("Restarting to install the update...".to_owned());
                self.update_restart_requested = true;
            }
            PaletteCommand::CopyMessageLink => {
                if let Some(msg) = self.selected_message() {
                    self.m4.pending_clipboard_text =
                        Some(postbox_core::deep_link::build(&msg.chat, Some(&msg.msg_id)));
                    self.status_notice = Some("Message link copied".into());
                } else {
                    self.status_notice = Some("No message selected".into());
                }
            }
            PaletteCommand::CopySlackLink => {
                self.copy_selected_slack_link();
            }
            PaletteCommand::OpenVideoExternal => {
                self.request_external_video();
            }
            PaletteCommand::AttachFile => self.request_attachment_picker(),
            PaletteCommand::WakeHibernated { target, label } => {
                self.wake_hibernation(target, label);
            }
            PaletteCommand::ToggleHibernatedOnlyView => self.toggle_hibernated_only(),
            PaletteCommand::SearchChats
            | PaletteCommand::SortViews
            | PaletteCommand::OpenLinksInChat
            | PaletteCommand::ShowShortcuts
            | PaletteCommand::HibernateSelectedChat
            | PaletteCommand::HibernateWorkspace { .. } => unreachable!(),
        }
        true
    }

    pub fn request_attachment_picker(&mut self) {
        self.pending_attachment_picker = self.selected_chat().map(|chat| chat.key.clone());
        if self.pending_attachment_picker.is_none() {
            self.status_notice = Some("Select a chat first".into());
        }
    }

    pub fn take_attachment_picker_request(&mut self) -> Option<ChatKey> {
        self.pending_attachment_picker.take()
    }

    pub fn stage_picked_attachment(&mut self, chat: &ChatKey, path: PathBuf) -> bool {
        if !self
            .selected_chat()
            .is_some_and(|selected| &selected.key == chat)
        {
            self.status_notice = Some("Chat changed; attachment not added".into());
            return false;
        }
        if self.stage_dropped_files(&[path]) == 0 {
            self.status_notice = Some("Could not attach the selected file".into());
            return false;
        }
        self.set_focus(FocusTarget::Composer);
        true
    }

    fn request_external_video(&mut self) {
        let Some(msg) = self.selected_message().cloned() else {
            self.status_notice = Some("Select a video message first".into());
            return;
        };
        if !self.is_video_message_id(&msg.msg_id) {
            self.status_notice = Some("Selected message is not a video".into());
            return;
        }
        let pair = (msg.chat.clone(), msg.msg_id.clone());
        self.pending_external_video = Some(pair.clone());
        if !self
            .media_path_for(&msg.chat, &msg.msg_id)
            .is_some_and(|path| path.is_file())
        {
            self.m3.media_paths.remove(&pair);
            if !matches!(
                self.media_status_for(&msg.chat, &msg.msg_id),
                MediaItemStatus::Downloading
            ) {
                self.request_explicit_media_download(&msg.msg_id);
            }
            self.status_notice = Some("Downloading video to open externally".into());
        }
    }

    pub fn take_pending_external_video_path(&mut self) -> Option<PathBuf> {
        let (chat, msg_id) = self.pending_external_video.as_ref()?;
        let path = self.media_path_for(chat, msg_id)?.clone();
        self.pending_external_video = None;
        Some(path)
    }

    pub fn take_pending_external_document(&mut self) -> Option<(PathBuf, String)> {
        let (chat, msg_id, _) = self.pending_external_document.as_ref()?;
        let path = self.media_path_for(chat, msg_id)?.clone();
        let (_, _, label) = self.pending_external_document.take()?;
        Some((path, label))
    }

    /// Opens one entry from the `Ctrl+O` `Open` palette.
    ///
    /// A safe URL is queued on `pending_external_url`, which the desktop shell drains into
    /// `cx.open_url`. Anything else is treated as an attachment in the open chat: a downloaded
    /// image opens in the lightbox, and any other file downloads first and then opens.
    pub fn open_link_target(&mut self, target: &str) -> bool {
        if is_safe_link_target(target) {
            if target.to_ascii_lowercase().starts_with("mailto:") {
                self.status_notice = Some(format!("Opening {target}"));
            } else {
                self.status_notice = Some(format!("Opened {target}"));
            }
            self.pending_external_url = Some(target.to_owned());
            return true;
        }
        let Some(attachment) = self.attachment_for_target(target) else {
            self.status_notice = Some(format!("Cannot open {target}"));
            return false;
        };
        let now = now_epoch_millis() as u64;
        self.open_attachment_item(
            &attachment.chat,
            &attachment.media_id,
            attachment.media_kind,
            attachment.filename.as_deref(),
            attachment.file_size,
            now,
            false,
        )
    }

    /// The primary or extra attachment in the open chat (or its open thread) named by `target`.
    fn attachment_for_target(&self, target: &str) -> Option<AttachmentTarget> {
        let in_thread = self
            .thread_panel
            .as_ref()
            .map(|panel| panel.messages.as_slice())
            .unwrap_or_default();
        for msg in self.messages.iter().chain(in_thread.iter()) {
            if msg.filename.as_deref() == Some(target)
                || (!msg.msg_id.is_empty() && msg.msg_id == target)
            {
                return Some(AttachmentTarget {
                    chat: msg.chat.clone(),
                    media_id: msg.msg_id.clone(),
                    media_kind: msg.media_kind.unwrap_or(postbox_core::MediaKind::Document),
                    filename: msg.filename.clone(),
                    file_size: msg.file_size,
                });
            }
            if !msg.deleted {
                for extra in self.extra_media_for(&msg.chat, &msg.msg_id) {
                    if extra.filename.as_deref() == Some(target)
                        || (!extra.media_id.is_empty() && extra.media_id == target)
                    {
                        return Some(AttachmentTarget {
                            chat: msg.chat.clone(),
                            media_id: extra.media_id.clone(),
                            media_kind: extra.media_kind,
                            filename: extra.filename.clone(),
                            file_size: extra.file_size,
                        });
                    }
                }
            }
        }
        None
    }

    /// Opens an attachment card or `Ctrl+O` entry: images in the lightbox, videos via the OS
    /// video launcher, and documents via the OS document launcher. Downloads first if uncached.
    #[allow(clippy::too_many_arguments)]
    pub fn open_attachment_item(
        &mut self,
        chat: &ChatKey,
        media_id: &str,
        kind: postbox_core::MediaKind,
        filename: Option<&str>,
        file_size: Option<u64>,
        now_ms: u64,
        force_explicit_download: bool,
    ) -> bool {
        let display_name = filename
            .filter(|s| !s.is_empty())
            .unwrap_or(match kind {
                postbox_core::MediaKind::Voice => "Voice message",
                postbox_core::MediaKind::Audio => "Audio",
                postbox_core::MediaKind::Image => "Image",
                postbox_core::MediaKind::Gif => "GIF",
                postbox_core::MediaKind::Sticker => "Sticker",
                postbox_core::MediaKind::Video => "Video",
                postbox_core::MediaKind::Document => "Attachment",
            })
            .to_owned();
        let label =
            self.attachment_display_label_for_item(chat, media_id, kind, filename, file_size);
        let is_cached = self
            .media_path_for(chat, media_id)
            .is_some_and(|path| path.is_file());

        if kind.is_viewer_image() {
            if is_cached && self.open_lightbox_for_message(media_id, now_ms) {
                self.status_notice = Some(format!("Opened {label}"));
                return true;
            }
            if force_explicit_download
                || !matches!(
                    self.media_status_for(chat, media_id),
                    MediaItemStatus::Downloading
                )
            {
                self.request_explicit_media_download(media_id);
            }
            self.status_notice = Some(format!("Downloading {label}"));
            return true;
        }

        let pair = (chat.clone(), media_id.to_owned());
        if kind == postbox_core::MediaKind::Video {
            self.pending_external_video = Some(pair.clone());
            if is_cached {
                self.status_notice = Some(format!("Opening {display_name}"));
                return true;
            }
            self.m3.media_paths.remove(&pair);
            if force_explicit_download
                || !matches!(
                    self.media_status_for(chat, media_id),
                    MediaItemStatus::Downloading
                )
            {
                self.request_explicit_media_download(media_id);
            }
            self.status_notice = Some(format!("Downloading {display_name}"));
            return true;
        }

        self.pending_external_document =
            Some((chat.clone(), media_id.to_owned(), display_name.clone()));
        if is_cached {
            self.status_notice = Some(format!("Opening {display_name}"));
            return true;
        }
        self.m3.media_paths.remove(&pair);
        if force_explicit_download
            || !matches!(
                self.media_status_for(chat, media_id),
                MediaItemStatus::Downloading
            )
        {
            self.request_explicit_media_download(media_id);
        }
        self.status_notice = Some(format!("Downloading {display_name}"));
        true
    }

    pub fn take_pending_external_url(&mut self) -> Option<String> {
        self.pending_external_url.take()
    }

    // -------------------------------------------------------------------------
    // Chords, Esc Cascade & Action Dispatch
    // -------------------------------------------------------------------------

    pub fn handle_inbox_chord_key(
        &mut self,
        key: char,
        now_ms: u64,
        repeated: bool,
        modifiers_active: bool,
    ) -> bool {
        let allowed = !modifiers_active
            && !self.palette.open
            && !self.shortcuts_open
            && self.m3.lightbox.is_none()
            && self.m3.emoji_picker.is_none()
            && !self.m3.giphy_picker.is_open()
            && matches!(self.focus, FocusTarget::ChatList | FocusTarget::MessageList);
        if self.inbox_chord.on_key(key, now_ms, allowed, repeated) {
            self.switch_to_combined_inbox();
            true
        } else {
            false
        }
    }

    pub fn handle_alt_g(&mut self, now_ms: u64, repeated: bool) -> LatestChordOutcome {
        let outcome = self.latest_chord.on_alt_g(now_ms, repeated);
        match outcome {
            LatestChordOutcome::Ignored => {}
            LatestChordOutcome::ArmedHint => {
                self.status_notice = Some(LatestChord::HINT_STATUS.into());
            }
            LatestChordOutcome::JumpLatest => {
                self.jump_to_latest();
            }
        }
        outcome
    }

    pub fn reset_latest_chord(&mut self) {
        self.latest_chord.reset();
    }

    pub fn reset_inbox_chord(&mut self) {
        self.inbox_chord.reset();
    }

    pub fn reset_chords(&mut self) {
        self.inbox_chord.reset();
        self.latest_chord.reset();
    }

    // -------------------------------------------------------------------------
    // Milestone 7: deep links, status cards and the updater
    // -------------------------------------------------------------------------

    /// Applies a `postbox://` link or a `focus` signal and reports what the shell should do.
    ///
    /// Selecting the chat is done here, so the caller only has to raise the window. A link to
    /// a chat that is not on disk leaves a dismissible card instead of failing the launch.
    pub fn open_deep_link(&mut self, line: &str, now_ms: u64) -> crate::m7::LinkAction {
        let action = self.m7.accept_link(line, now_ms, |target| {
            self.store.get_chat(&target.chat).ok().flatten().is_some()
                || self.chats.iter().any(|chat| chat.key == target.chat)
        });
        if let Some(target) = action.open.clone() {
            self.focus_deep_link_chat(&target);
        }
        action
    }

    fn focus_deep_link_chat(&mut self, target: &DeepLinkTarget) {
        // A cross-account link must switch the view first, otherwise the chat list cannot
        // contain the chat and `select_chat_key` gives up.
        let view_key = format!("{}:{}", target.chat.provider.as_str(), target.chat.account);
        let already_in_view = self
            .active_view()
            .map(|view| view.view_key() == view_key)
            .unwrap_or(false);
        if !already_in_view {
            let _ = self.switch_to_view_key(&view_key);
        }
        if !self.select_chat_key(&target.chat) {
            // Fall back to the combined inbox, which lists every account.
            self.switch_to_combined_inbox();
            let _ = self.select_chat_key(&target.chat);
        }
        if let Some(message) = target.message.as_deref()
            && let Some(idx) = self
                .messages
                .iter()
                .position(|msg| msg.msg_id == message && msg.chat == target.chat)
        {
            self.select_message_index(idx);
            self.marked_messages.insert(message.to_owned());
            self.rebuild_timeline();
            self.status_notice = Some("Opening linked message".into());
        }
        self.focus = FocusTarget::MessageList;
    }

    /// The status card currently shown, if any.
    pub fn status_card(&self) -> Option<&crate::m7::StatusCard> {
        self.m7.card.as_ref()
    }

    /// Dismisses the status card. Returns `true` when something was dismissed.
    pub fn close_status_card(&mut self) -> bool {
        self.m7.close_card()
    }

    /// Expires a stale card; the shell calls this on its render tick.
    pub fn tick_status_card(&mut self, now_ms: u64) -> bool {
        self.m7.tick(now_ms)
    }

    /// Records the newest exit record so the shell can offer a crash note.
    pub fn set_last_exit_record(&mut self, record: Option<postbox_core::crash::ExitRecord>) {
        self.m7.last_exit_record = record;
    }

    /// `true` once, when the user asked for an update check from `Ctrl+K`.
    pub fn take_update_check_request(&mut self) -> bool {
        std::mem::take(&mut self.update_check_requested)
    }

    /// `true` once, when the user asked to restart into the staged update from `Ctrl+K`.
    pub fn take_update_restart_request(&mut self) -> bool {
        std::mem::take(&mut self.update_restart_requested)
    }

    /// The staged update the restart card offers, when it has not been dismissed.
    pub fn update_prompt(&self) -> Option<&crate::m7::UpdatePrompt> {
        self.m7.visible_update_prompt()
    }

    /// Hides the restart card for this version during this session.
    pub fn dismiss_update_prompt(&mut self) -> bool {
        self.m7.dismiss_update_prompt()
    }

    /// The palette label for the update command, so it reads as state rather than an action
    /// once a check has run.
    pub fn update_command_label(&self) -> &'static str {
        self.m7.update_label()
    }

    pub fn m7(&self) -> &crate::m7::M7State {
        &self.m7
    }

    pub fn m7_mut(&mut self) -> &mut crate::m7::M7State {
        &mut self.m7
    }

    /// Applies an update manifest and returns what to do next.
    pub fn check_for_updates(
        &mut self,
        manifest: &postbox_core::update::UpdateManifest,
    ) -> postbox_core::update::CheckOutcome {
        let current = postbox_core::update::Version::parse(self.version())
            .unwrap_or_else(|| postbox_core::update::Version::new(0, 0, 0));
        let outcome = self.m7.apply_manifest(manifest, current);
        self.status_notice = self.m7.update_note.clone();
        outcome
    }

    /// `true` when the current chat is the one an arriving message belongs to and the window
    /// has focus, so the toast policy can stay silent.
    pub fn focused_chat_key(&self) -> Option<&ChatKey> {
        self.selected_chat().map(|chat| &chat.key)
    }

    /// Raises a toast for a new message unless the policy says it is redundant.
    pub fn notify_incoming(
        &mut self,
        message: &Message,
        ts_seconds: i64,
        window_focused: bool,
        notifier: &dyn postbox_platform::Notifier,
    ) -> bool {
        let focused_chat = self.selected_chat().map(|chat| chat.key.clone());
        let focus = postbox_core::toast::ToastFocus {
            window_focused,
            chat: focused_chat.as_ref(),
        };
        if self
            .notification_gate
            .check(&message.chat, ts_seconds, message.from_me, focus)
            .is_some()
        {
            return false;
        }
        // PORU-59: a hibernated chat stays silent. The gate above already recorded the
        // message, so waking the chat later does not replay it.
        if self.is_chat_hibernated(&message.chat) {
            return false;
        }
        let title = message.sender_name.trim();
        let body = postbox_core::toast::preview_body(title, &message.body);
        notifier.notify_message(&message.chat, title, &body).is_ok()
    }

    /// Seeds the notification gate from the chats already on screen, so a fresh launch does
    /// not replay a toast for every unread chat.
    pub fn prime_notifications(&mut self) {
        for chat in &self.chats {
            if let Some(ts) = postbox_core::archive::unix_seconds(&chat.last_msg_ts) {
                self.notification_gate.prime(&chat.key, ts);
            }
        }
    }

    /// Exact Postbox `Esc` cascade (`main.zig:21127-21132`, `main.zig:21364-21513`).
    pub fn handle_escape(&mut self) {
        // M7: a status card is the outermost, least modal thing on screen.
        if self.m7.close_card() {
            return;
        }
        if self.m3.lightbox.is_some() {
            self.close_lightbox();
            return;
        }
        if self.m3.emoji_picker.is_some() {
            self.close_emoji_picker();
            return;
        }
        if self.m3.giphy_picker.is_open() {
            self.close_giphy_picker();
            return;
        }
        if self.close_composer_popup() {
            return;
        }
        if self.shortcuts_open {
            self.close_shortcuts();
            return;
        }
        if self.palette.open {
            self.close_palette();
            return;
        }
        if self.m4.recording.is_active() {
            self.cancel_voice_recording("Voice note cancelled");
            return;
        }
        if self.is_dictation_active() {
            self.cancel_dictation();
            return;
        }
        if self.thread_panel.is_some() {
            self.close_thread_panel();
            return;
        }
        if !self.marked_messages.is_empty() {
            self.marked_messages.clear();
            self.rebuild_timeline();
            return;
        }
        if !self.bulk_selected.is_empty() {
            self.bulk_selected.clear();
            self.status_notice = Some("Selection cleared".into());
            return;
        }
        if self.chats.is_empty()
            && (!self.search_filter.is_empty()
                || self.unread_only
                || self.show_archived_only
                || self.show_hibernated_only
                || !matches!(self.active_view, Some(ViewTab::CombinedInbox)))
        {
            self.search_filter.clear();
            self.unread_only = false;
            self.show_archived_only = false;
            self.show_hibernated_only = false;
            self.active_view = Some(ViewTab::CombinedInbox);
            self.refresh_chats();
            return;
        }
        if self.reply_to_msg_id.is_some() {
            self.reply_to_msg_id = None;
            self.status_notice = Some("Reply cancelled".into());
            return;
        }
        if self.discard_staged_attachments() {
            return;
        }
        if !self.search_filter.is_empty() {
            self.search_filter.clear();
            self.refresh_chats();
            return;
        }
        if self.selected_message_idx.take().is_some() {
            self.rebuild_timeline();
        }
        if self.focus == FocusTarget::Composer {
            self.focus = FocusTarget::ChatList;
        }
    }

    pub fn handle_action(&mut self, action: Action, now_ms: u64) {
        match action {
            Action::OpenPalette => self.open_palette(),
            Action::ShowShortcutsHelp => self.toggle_shortcuts(),
            Action::SearchChats => self.open_search_palette(),
            Action::ClearSearchOrBack => self.handle_escape(),
            Action::ToggleUnread => self.toggle_unread_only(),
            Action::ToggleArchived => self.toggle_archived_inline(),
            Action::ArchiveSelected => self.archive_selected(),
            Action::KeepArchivedSelected => self.keep_archived_selected(),
            Action::UndoArchive => {
                self.undo_archive();
            }
            Action::SelectAllChats => self.select_all_chats(),
            Action::Refresh => self.request_hub_refresh(),
            Action::RestartLiveSync => self.request_restart_live_sync(),
            Action::Quit => self.quit_requested = true,
            Action::NextChat => self.next_chat(),
            Action::PrevChat => self.prev_chat(),
            Action::FirstChat => self.first_chat(),
            Action::LastChat => self.last_chat(),
            Action::PageUpChats => self.page_up_chats(),
            Action::PageDownChats => self.page_down_chats(),
            Action::OpenChatSlot(slot) => {
                self.open_chat_slot(slot);
            }
            Action::SwitchCombinedInbox => self.switch_to_combined_inbox(),
            Action::SwitchAccountView(slot) => {
                self.switch_to_account_slot(slot);
            }
            Action::NextMessage => self.next_message(),
            Action::PrevMessage => self.prev_message(),
            Action::PageUpMessages => self.page_up_messages(),
            Action::PageDownMessages => self.page_down_messages(),
            Action::JumpLatest => self.jump_to_latest(),
            Action::ReactToMessage => {
                self.open_reaction_picker();
            }
            Action::ReplyToMessage => self.start_reply_selected(),
            Action::OpenThread => {
                self.open_thread_for_selected();
            }
            Action::ResendFailedMessage => {
                self.retry_selected_failed_message();
            }
            Action::OpenImageLightbox => {
                self.open_selected_image_lightbox(now_ms);
            }
            Action::CloseLightbox => self.close_lightbox(),
            Action::PrevLightboxImage => {
                self.lightbox_prev();
            }
            Action::NextLightboxImage => {
                self.lightbox_next();
            }
            Action::ZoomInLightbox => {
                self.lightbox_zoom_in();
            }
            Action::ZoomOutLightbox => {
                self.lightbox_zoom_out();
            }
            Action::ResetLightboxZoom => {
                self.lightbox_reset_zoom();
            }
            Action::DownloadLightboxImage => {
                let _ = self.download_current_lightbox_image();
            }
            Action::EmojiMoveUp => {
                if self.m3.giphy_picker.is_open() {
                    self.move_giphy_picker(-1, 0);
                } else {
                    self.move_emoji_picker(-1, 0);
                }
            }
            Action::EmojiMoveDown => {
                if self.m3.giphy_picker.is_open() {
                    self.move_giphy_picker(1, 0);
                } else {
                    self.move_emoji_picker(1, 0);
                }
            }
            Action::EmojiMoveLeft => {
                if self.m3.giphy_picker.is_open() {
                    self.move_giphy_picker(0, -1);
                } else {
                    self.move_emoji_picker(0, -1);
                }
            }
            Action::EmojiMoveRight => {
                if self.m3.giphy_picker.is_open() {
                    self.move_giphy_picker(0, 1);
                } else {
                    self.move_emoji_picker(0, 1);
                }
            }
            Action::EmojiActivate => {
                if self.m3.giphy_picker.is_open() {
                    self.activate_giphy_enter();
                } else {
                    self.activate_emoji_picker();
                }
            }
            Action::CloseEmojiPicker => {
                if self.m3.giphy_picker.is_open() {
                    self.close_giphy_picker();
                } else {
                    self.close_emoji_picker();
                }
            }
            Action::ShortcodePrev => {
                self.composer_popup_prev();
            }
            Action::ShortcodeNext => {
                self.composer_popup_next();
            }
            Action::ShortcodeAccept => {
                self.accept_composer_popup();
            }
            Action::CloseShortcodePopup => {
                self.close_composer_popup();
            }
            // Escape, Tab and Enter finish an open thread popup before they act on the panel.
            Action::CloseThreadPanel if self.has_composer_popup_for(ComposerTarget::Thread) => {
                self.close_composer_popup();
            }
            Action::CycleThreadFocus | Action::SendThreadReply
                if self.has_composer_popup_for(ComposerTarget::Thread) =>
            {
                self.accept_composer_popup();
            }
            Action::CloseThreadPanel => self.close_thread_panel(),
            Action::CycleThreadFocus => self.cycle_thread_focus(),
            Action::ToggleThreadBroadcast => self.toggle_thread_broadcast(),
            Action::SendThreadReply => {
                self.submit_thread_reply();
            }
            Action::OpenLinksAndMedia => self.open_links_palette(),
            Action::FocusComposer => self.set_focus(FocusTarget::Composer),
            Action::SendMessage => {
                if self.has_composer_popup_for(ComposerTarget::Main) {
                    self.accept_composer_popup();
                } else {
                    self.submit_composer_message();
                }
            }
            Action::FontSmaller => self.font_smaller(),
            Action::FontLarger => self.font_larger(),
            Action::FontReset => self.font_reset(),
            Action::PaletteNext => self.palette_next(),
            Action::PalettePrev => self.palette_prev(),
            Action::PaletteActivate => {
                self.execute_palette_selected();
            }
            Action::ClosePalette => self.close_palette(),
            Action::PlayPauseVoice => {
                self.play_or_pause_selected_voice();
            }
            Action::ToggleTranscript => {
                self.toggle_selected_transcript();
            }
            Action::ToggleVoiceRecord => {
                self.toggle_voice_recording(true);
            }
            Action::FinishVoiceRecord => {
                self.finish_voice_recording();
            }
            Action::CancelVoiceRecord => {
                self.cancel_voice_recording("Voice note cancelled");
            }
            Action::ToggleDictation => {
                self.toggle_dictation(true);
            }
            Action::FinishDictation => {
                self.finish_dictation_and_auto_send();
            }
            Action::CancelDictation => {
                self.cancel_dictation();
            }
            Action::CopyMessageText | Action::SmartCopy => {
                self.copy_selected_message_text();
            }
            Action::MoveViewUp => {
                self.palette_move_view_up();
            }
            Action::MoveViewDown => {
                self.palette_move_view_down();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::PaletteGroupKind;

    fn seeded_store() -> Store {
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

        let c1 = Chat {
            key: ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net"),
            title: "Alice Light".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 2,
            last_msg_ts: "2025-01-15T12:00:00Z".into(),
            last_msg_preview: "See you soon".into(),
            avatar_hash: None,
        };
        let c2 = Chat {
            key: ChatKey::new(Provider::Slack, "T1", "C-eng"),
            title: "Engineering".into(),
            is_group: true,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2025-01-15T11:00:00Z".into(),
            last_msg_preview: "Build is green".into(),
            avatar_hash: None,
        };
        let c3 = Chat {
            key: ChatKey::new(Provider::Slack, "T1", "C-old"),
            title: "Light Archive Room".into(),
            is_group: true,
            archived_local: true,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2025-01-14T10:00:00Z".into(),
            last_msg_preview: "Old notes".into(),
            avatar_hash: None,
        };
        store.upsert_chat(&c1, 100).unwrap();
        store.upsert_chat(&c2, 100).unwrap();
        store.upsert_chat(&c3, 100).unwrap();

        store
            .upsert_message(&Message {
                chat: c1.key.clone(),
                msg_id: "m1".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-14T18:00:00Z".into(),
                body: "Check https://postbox.example/release".into(),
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
                chat: c1.key.clone(),
                msg_id: "m2".into(),
                sender_id: "me".into(),
                sender_name: "You".into(),
                from_me: true,
                ts: "2025-01-15T12:00:00Z".into(),
                body: "Light mode contrast verified".into(),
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
    }

    #[test]
    fn launch_refresh_and_chat_switch_leave_messages_unselected() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        assert_eq!(vm.messages().len(), 2);
        assert!(vm.selected_message_idx().is_none());
        assert!(vm.selected_message().is_none());

        vm.refresh_messages();
        vm.refresh_chats();
        vm.apply_sync_event(SyncEvent::MessagesUpdated {
            chat: vm.selected_chat().unwrap().key.clone(),
            exhausted: false,
            prepended: 0,
        });
        assert!(vm.selected_message_idx().is_none());

        let mut shared_id_message = vm.messages()[0].clone();
        let slack = ChatKey::new(Provider::Slack, "T1", "C-eng");
        shared_id_message.chat = slack.clone();
        vm.store.upsert_message(&shared_id_message).unwrap();
        let whatsapp = vm.selected_chat().unwrap().key.clone();
        assert!(vm.select_message_index(0));
        vm.refresh_messages();
        vm.refresh_chats();
        assert_eq!(vm.selected_message_idx(), Some(0));

        assert!(vm.select_chat_key(&slack));
        assert_eq!(vm.messages()[0].msg_id, shared_id_message.msg_id);
        assert!(vm.selected_message_idx().is_none());
        assert!(vm.select_message_index(0));
        assert!(vm.select_chat_key(&whatsapp));
        assert!(vm.selected_message_idx().is_none());

        assert!(vm.select_message_index(0));
        assert!(vm.switch_to_account_slot(3));
        assert_eq!(vm.selected_chat().unwrap().key, slack);
        assert!(vm.selected_message_idx().is_none());
        assert!(vm.select_message_index(0));
        assert!(vm.switch_to_account_slot(2));
        assert_eq!(vm.selected_chat().unwrap().key, whatsapp);
        assert!(vm.selected_message_idx().is_none());
    }

    #[test]
    fn message_navigation_enters_at_latest_and_escape_clears_selection() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        for action in [Action::NextMessage, Action::PrevMessage] {
            assert!(vm.selected_message_idx().is_none());
            vm.handle_action(action, 0);
            assert_eq!(vm.selected_message_idx(), Some(1));
            vm.handle_action(Action::NextMessage, 0);
            assert_eq!(vm.selected_message_idx(), Some(1));
            vm.handle_action(Action::PrevMessage, 0);
            assert_eq!(vm.selected_message_idx(), Some(0));
            vm.handle_action(Action::PrevMessage, 0);
            assert_eq!(vm.selected_message_idx(), Some(0));
            vm.handle_action(Action::ClearSearchOrBack, 0);
            assert!(vm.selected_message_idx().is_none());
            assert!(
                !vm.timeline_items().iter().any(|item| {
                    matches!(item, TimelineItem::MessageRow { selected: true, .. })
                })
            );
            vm.refresh_messages();
            assert!(vm.selected_message_idx().is_none());
        }

        assert!(vm.select_chat_key(&ChatKey::new(Provider::Slack, "T1", "C-eng")));
        assert!(vm.messages().is_empty());
        vm.next_message();
        vm.prev_message();
        vm.handle_escape();
        assert!(vm.selected_message_idx().is_none());
    }

    #[test]
    fn reply_style_defaults_overrides_and_sync_rebuild_the_folded_timeline() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        let whatsapp_ix = vm
            .chats
            .iter()
            .position(|c| c.key.provider == Provider::Whatsapp)
            .unwrap();
        vm.select_chat_index(whatsapp_ix);
        assert!(!vm.chat_replies_fold());
        let mut root = vm.messages[0].clone();
        vm.set_chat_replies_fold(true);
        assert!(vm.chat_replies_fold());

        let slack_ix = vm
            .chats
            .iter()
            .position(|c| c.key.provider == Provider::Slack)
            .unwrap();
        vm.select_chat_index(slack_ix);
        assert!(vm.chat_replies_fold());
        let chat = vm.selected_chat().unwrap().key.clone();
        root.chat = chat.clone();
        root.msg_id = "1700.1".into();
        root.reply_to_id = None;
        let mut reply = root.clone();
        reply.msg_id = "1700.2".into();
        reply.reply_to_id = Some(root.msg_id.clone());
        vm.store.upsert_message(&root).unwrap();
        vm.store.upsert_message(&reply).unwrap();
        vm.apply_sync_event(SyncEvent::MessagesUpdated {
            chat: chat.clone(),
            prepended: 0,
            exhausted: false,
        });
        assert_eq!(vm.timeline_items.len(), 2);
        assert!(matches!(&vm.timeline_items[1], TimelineItem::MessageRow {
            message, thread_reply_count: 1, ..
        } if message.msg_id == "1700.1"));
        assert!(vm.open_thread("1700.1"));
        assert_eq!(vm.thread_panel().unwrap().messages.len(), 2);

        vm.execute_palette_command(&PaletteCommand::SetReplyStyleSlack(false), None);
        assert!(!vm.chat_replies_fold());
        assert_eq!(vm.timeline_items.len(), 3);
        assert_eq!(vm.store.get_chat_replies_fold(&chat).unwrap(), Some(false));
        vm.replies_fold_by_chat.clear();
        assert!(!vm.chat_replies_fold());
        vm.execute_palette_command(&PaletteCommand::SetReplyStyleSlack(true), None);
        assert!(vm.chat_replies_fold());
        assert_eq!(vm.timeline_items.len(), 2);
        assert_eq!(vm.store.get_chat_replies_fold(&chat).unwrap(), Some(true));
    }

    #[test]
    fn palette_attach_file_stages_images_and_documents_for_sending() {
        let dir =
            std::env::temp_dir().join(format!("postbox-picker-{}", generate_client_id().unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0")
            .with_data_dir(dir.clone());
        let chat = vm.selected_chat().unwrap().key.clone();
        let png = postbox_media::paste::encode_png(2, 2, &[255; 16]).unwrap();
        for (name, bytes) in [
            ("image.png", png),
            ("notes.txt", b"attachment contents".to_vec()),
        ] {
            let source = dir.join(name);
            std::fs::write(&source, &bytes).unwrap();
            vm.execute_palette_command(&PaletteCommand::AttachFile, None);
            assert_eq!(vm.take_attachment_picker_request(), Some(chat.clone()));
            assert!(vm.take_attachment_picker_request().is_none());
            assert!(vm.stage_picked_attachment(&chat, source.clone()));
            assert_eq!(vm.focus(), FocusTarget::Composer);
            assert_eq!(vm.staged_attachments().len(), 1);
            std::fs::remove_file(source).unwrap();
            assert!(vm.submit_composer_message());
            assert!(vm.staged_attachments().is_empty());
            let outbox = vm.store().list_outbox_for_chat(&chat).unwrap();
            let record = outbox
                .iter()
                .find(|record| record.wire_filename == name)
                .unwrap();
            assert_eq!(record.kind, postbox_core::outbox::OutboxKind::File);
            assert_eq!(record.chat, chat);
            assert_eq!(
                std::fs::read(record.staged_file_path.as_ref().unwrap()).unwrap(),
                bytes
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn palette_attach_file_handles_no_chat_cancellation_and_stale_target() {
        let mut empty = PostboxViewModel::new(
            Store::open_in_memory().unwrap(),
            Keymap::postbox_defaults(),
            "0.1.0",
        );
        empty.execute_palette_command(&PaletteCommand::AttachFile, None);
        assert!(empty.take_attachment_picker_request().is_none());
        assert_eq!(empty.status_notice(), Some("Select a chat first"));

        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.execute_palette_command(&PaletteCommand::AttachFile, None);
        let chat = vm.take_attachment_picker_request().unwrap();
        // A cancelled picker never calls the staging callback.
        assert!(vm.staged_attachments().is_empty());
        assert!(vm.take_attachment_picker_request().is_none());
        assert!(!vm.stage_picked_attachment(&chat, PathBuf::from("missing-file")));
        assert_eq!(
            vm.status_notice(),
            Some("Could not attach the selected file")
        );
        vm.next_chat();
        assert!(!vm.stage_picked_attachment(&chat, PathBuf::from("missing-file")));
        assert_eq!(
            vm.status_notice(),
            Some("Chat changed; attachment not added")
        );
    }

    #[test]
    fn palette_open_video_external_opens_cached_file_once() {
        let path = std::env::temp_dir().join(format!(
            "postbox-video-{}.mp4",
            generate_client_id().unwrap()
        ));
        std::fs::write(&path, b"video").unwrap();
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.select_message_index(0);
        vm.messages[0].media_kind = Some(postbox_core::MediaKind::Video);
        let msg = vm.messages[0].clone();
        vm.m3
            .media_paths
            .insert((msg.chat, msg.msg_id), path.clone());
        vm.take_emitted_sync_commands();
        vm.execute_palette_command(&PaletteCommand::OpenVideoExternal, None);
        assert_eq!(vm.take_pending_external_video_path(), Some(path.clone()));
        assert!(vm.take_pending_external_video_path().is_none());
        assert!(vm.take_emitted_sync_commands().is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn palette_open_video_external_downloads_and_waits_for_the_requested_message() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.select_message_index(0);
        vm.messages[0].mime_type = Some("video/mp4".into());
        let msg = vm.messages[0].clone();
        vm.take_emitted_sync_commands();
        vm.execute_palette_command(&PaletteCommand::OpenVideoExternal, None);
        assert!(vm.take_pending_external_video_path().is_none());
        assert!(
            matches!(vm.take_emitted_sync_commands().as_slice(), [SyncCommand::DownloadMediaExplicit { chat, target }] if chat == &msg.chat && target.msg_id == msg.msg_id)
        );
        vm.execute_palette_command(&PaletteCommand::OpenVideoExternal, None);
        assert!(vm.take_emitted_sync_commands().is_empty());
        vm.next_chat();
        vm.apply_sync_event(SyncEvent::MediaDownloaded {
            chat: msg.chat.clone(),
            msg_id: "another-video".into(),
            path: PathBuf::from("other.mp4"),
            mime_type: "video/mp4".into(),
            sha256: "other".into(),
        });
        assert!(vm.take_pending_external_video_path().is_none());
        vm.apply_sync_event(SyncEvent::MediaDownloaded {
            chat: msg.chat,
            msg_id: msg.msg_id,
            path: PathBuf::from("requested.mp4"),
            mime_type: "video/mp4".into(),
            sha256: "requested".into(),
        });
        assert_eq!(
            vm.take_pending_external_video_path(),
            Some(PathBuf::from("requested.mp4"))
        );
        assert!(vm.take_pending_external_video_path().is_none());
    }

    #[test]
    fn palette_open_video_external_rejects_nonvideo_and_clears_failed_download() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.select_message_index(0);
        vm.execute_palette_command(&PaletteCommand::OpenVideoExternal, None);
        assert!(vm.take_pending_external_video_path().is_none());
        assert_eq!(vm.status_notice(), Some("Selected message is not a video"));
        vm.messages[0].media_kind = Some(postbox_core::MediaKind::Video);
        let msg = vm.messages[0].clone();
        vm.execute_palette_command(&PaletteCommand::OpenVideoExternal, None);
        vm.apply_sync_event(SyncEvent::MediaStatusChanged {
            chat: msg.chat.clone(),
            msg_id: msg.msg_id.clone(),
            status: MediaItemStatus::Gone,
        });
        assert_eq!(vm.status_notice(), Some("Could not download the video"));
        vm.apply_sync_event(SyncEvent::MediaStatusChanged {
            chat: msg.chat,
            msg_id: msg.msg_id,
            status: MediaItemStatus::Ready(PathBuf::from("late.mp4")),
        });
        assert!(vm.take_pending_external_video_path().is_none());
    }

    #[test]
    fn ctrl_o_opens_single_and_extra_documents_as_document_not_video() {
        let mut store = seeded_store();
        let chat = ChatKey::new(Provider::Slack, "T1", "C-eng");
        let extra_id = postbox_core::extra_media_id("1700.55", 1);
        store
            .upsert_message(&Message {
                chat: chat.clone(),
                msg_id: "1700.55".into(),
                sender_id: "mohsin".into(),
                sender_name: "Mohsin".into(),
                from_me: false,
                ts: "2026-12-21T09:00:00Z".into(),
                body: String::new(),
                reply_to_id: None,
                reply_broadcast: false,
                media_kind: Some(postbox_core::MediaKind::Document),
                mime_type: Some("application/pdf".into()),
                filename: Some("growth-q1.pdf".into()),
                file_size: Some(167 * 1024),
                reactions: vec![],
                read_status: ReadStatus::Read,
                deleted: false,
            })
            .unwrap();
        store
            .upsert_message_extra_media(
                &chat,
                "1700.55",
                &[postbox_core::ExtraMediaItem {
                    media_id: extra_id.clone(),
                    file_index: 1,
                    media_kind: postbox_core::MediaKind::Document,
                    mime_type: Some("application/pdf".into()),
                    filename: Some("growth-q2.pdf".into()),
                    file_size: Some(98 * 1024),
                }],
            )
            .unwrap();

        let id1 = generate_client_id().unwrap();
        let id2 = generate_client_id().unwrap();
        let pdf_one = std::env::temp_dir().join(format!("postbox-doc-{id1}.pdf"));
        let pdf_two = std::env::temp_dir().join(format!("postbox-doc-{id2}.pdf"));
        std::fs::write(&pdf_one, b"%PDF-1.4 one").unwrap();
        std::fs::write(&pdf_two, b"%PDF-1.4 two").unwrap();

        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        assert!(vm.select_chat_key(&chat));

        // Both primary and extra PDF filenames appear in `Ctrl+O`.
        let entries = vm.chat_links_and_attachments();
        assert!(entries.contains(&"growth-q1.pdf".to_owned()));
        assert!(entries.contains(&"growth-q2.pdf".to_owned()));

        // Cached primary PDF routes to pending_external_document, never video, with no download.
        vm.m3
            .media_paths
            .insert((chat.clone(), "1700.55".into()), pdf_one.clone());
        vm.take_emitted_sync_commands();
        assert!(vm.open_link_target("growth-q1.pdf"));
        assert!(vm.take_pending_external_video_path().is_none());
        assert_eq!(
            vm.take_pending_external_document(),
            Some((pdf_one.clone(), "growth-q1.pdf".to_owned()))
        );
        assert!(vm.take_pending_external_document().is_none());
        assert!(vm.take_emitted_sync_commands().is_empty());

        // Cached second PDF (`extra_media` ?file=1) also opens as Document via `Ctrl+O`.
        vm.m3
            .media_paths
            .insert((chat.clone(), extra_id.clone()), pdf_two.clone());
        assert!(vm.open_link_target("growth-q2.pdf"));
        assert!(vm.take_pending_external_video_path().is_none());
        assert_eq!(
            vm.take_pending_external_document(),
            Some((pdf_two.clone(), "growth-q2.pdf".to_owned()))
        );
        assert!(vm.take_emitted_sync_commands().is_empty());

        // Uncached document requests explicit download and opens when `MediaDownloaded` arrives.
        vm.m3.media_paths.remove(&(chat.clone(), extra_id.clone()));
        vm.m3
            .media_statuses
            .insert((chat.clone(), extra_id.clone()), MediaItemStatus::Idle);
        vm.take_emitted_sync_commands();
        assert!(vm.open_link_target("growth-q2.pdf"));
        assert!(vm.take_pending_external_document().is_none());
        let cmds = vm.take_emitted_sync_commands();
        assert_eq!(cmds.len(), 1);
        match &cmds[0] {
            SyncCommand::DownloadMediaExplicit {
                chat: dl_chat,
                target,
            } => {
                assert_eq!(dl_chat, &chat);
                assert_eq!(target.msg_id, extra_id);
            }
            other => panic!("expected DownloadMediaExplicit, got {other:?}"),
        }
        vm.apply_sync_event(SyncEvent::MediaDownloaded {
            chat: chat.clone(),
            msg_id: extra_id.clone(),
            path: pdf_two.clone(),
            mime_type: "application/pdf".into(),
            sha256: "sha-pdf2".into(),
        });
        assert_eq!(
            vm.take_pending_external_document(),
            Some((pdf_two.clone(), "growth-q2.pdf".to_owned()))
        );

        // Failed download clears pending document open so a later unrelated ready event is ignored.
        vm.m3.media_paths.remove(&(chat.clone(), extra_id.clone()));
        vm.m3
            .media_statuses
            .insert((chat.clone(), extra_id.clone()), MediaItemStatus::Idle);
        assert!(vm.open_link_target("growth-q2.pdf"));
        vm.apply_sync_event(SyncEvent::MediaStatusChanged {
            chat: chat.clone(),
            msg_id: extra_id.clone(),
            status: MediaItemStatus::Gone,
        });
        let notice = vm.status_notice();
        assert_eq!(notice, Some("Could not download the attachment"));
        vm.apply_sync_event(SyncEvent::MediaStatusChanged {
            chat,
            msg_id: extra_id,
            status: MediaItemStatus::Ready(pdf_two.clone()),
        });
        assert!(vm.take_pending_external_document().is_none());

        let _ = std::fs::remove_file(pdf_one);
        let _ = std::fs::remove_file(pdf_two);
    }

    #[test]
    fn unfurl_card_for_message_exposes_direct_image_only_when_cached() {
        let mut store = seeded_store();
        let chat = ChatKey::new(Provider::Slack, "T1", "C-eng");
        let url_body = "<https://screencast2.com/VXSby.png|screencast2.com/VXSby.png>";
        store
            .upsert_message(&Message {
                chat: chat.clone(),
                msg_id: "1796383609.395659".into(),
                sender_id: "valentin".into(),
                sender_name: "Valentin".into(),
                from_me: false,
                ts: "2026-12-21T10:00:00Z".into(),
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
        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        assert!(vm.select_chat_key(&chat));
        let msg = vm
            .messages()
            .iter()
            .find(|m| m.msg_id == "1796383609.395659")
            .cloned()
            .unwrap();
        let cls = postbox_media::unfurl::extract_first_unfurl_url(&msg.body, false).unwrap();
        assert_eq!(cls.provider, postbox_media::unfurl::UnfurlProvider::Image);

        // Card without thumb_path stays hidden so the clickable URL remains visible.
        vm.apply_sync_event(SyncEvent::UnfurlReady {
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
                thumb_path: None,
            }),
        });
        assert!(vm.unfurl_card_for_message(&msg).is_none());

        // Card with thumb_path is returned for inline rendering.
        vm.apply_sync_event(SyncEvent::UnfurlReady {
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
                thumb_path: Some(PathBuf::from("cache/VXSby.img")),
            }),
        });
        let (card, matched) = vm.unfurl_card_for_message(&msg).unwrap();
        assert_eq!(card.provider, postbox_media::unfurl::UnfurlProvider::Image);
        assert_eq!(matched.canonical, "https://screencast2.com/VXSby.png");
    }

    #[test]
    fn palette_copy_message_link_uses_the_text_clipboard_path_with_encoded_ids() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.select_message_index(0);
        vm.messages[0].msg_id = "message /?#%é".into();
        let msg = vm.messages[0].clone();
        vm.execute_palette_command(&PaletteCommand::CopyMessageLink, None);
        let link = vm.take_pending_clipboard_text().unwrap();
        assert_eq!(
            postbox_core::deep_link::parse(&link).unwrap(),
            DeepLinkTarget {
                chat: msg.chat,
                message: Some(msg.msg_id),
            }
        );
        assert!(vm.take_pending_clipboard_text().is_none());
        assert_eq!(vm.status_notice(), Some("Message link copied"));
        vm.selected_message_idx = None;
        vm.execute_palette_command(&PaletteCommand::CopyMessageLink, None);
        assert!(vm.take_pending_clipboard_text().is_none());
        assert_eq!(vm.status_notice(), Some("No message selected"));
    }

    #[test]
    fn palette_copy_slack_link_copies_selected_message_reply_thread_root_and_fallback() {
        let mut store = seeded_store();
        let slack_chat = ChatKey::new(Provider::Slack, "T1", "slack:T1:C02ENG");
        store
            .upsert_chat(
                &Chat {
                    key: slack_chat.clone(),
                    title: "Eng Slack".into(),
                    is_group: true,
                    archived_local: false,
                    archived_remote: false,
                    pinned: false,
                    unread_count: 0,
                    last_msg_ts: "2025-01-15T13:00:00Z".into(),
                    last_msg_preview: "Slack root".into(),
                    avatar_hash: None,
                },
                200,
            )
            .unwrap();
        let root_id = "1700000100.000100";
        let reply_id = "1700000101.000200";
        store
            .upsert_message(&Message {
                chat: slack_chat.clone(),
                msg_id: root_id.into(),
                sender_id: "U1".into(),
                sender_name: "Bob".into(),
                from_me: false,
                ts: "2025-01-15T13:00:00Z".into(),
                body: "Slack root".into(),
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
                chat: slack_chat.clone(),
                msg_id: reply_id.into(),
                sender_id: "U2".into(),
                sender_name: "Carol".into(),
                from_me: false,
                ts: "2025-01-15T13:01:00Z".into(),
                body: "Slack reply".into(),
                reply_to_id: Some(root_id.into()),
                reply_broadcast: true,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::None,
                deleted: false,
            })
            .unwrap();

        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        let slack_ix = vm.chats.iter().position(|c| c.key == slack_chat).unwrap();
        assert!(vm.select_chat_index(slack_ix));

        // Without a cached workspace URL, fallback goes to `https://app.slack.com`.
        let root_ix = vm
            .messages
            .iter()
            .position(|m| m.msg_id == root_id)
            .unwrap();
        assert!(vm.select_message_index(root_ix));
        vm.execute_palette_command(&PaletteCommand::CopySlackLink, None);
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some("https://app.slack.com/archives/C02ENG/p1700000100000100")
        );
        assert_eq!(vm.status_notice(), Some("Slack link copied"));

        // With a cached workspace URL, root message uses the workspace host.
        vm.store
            .set_account_workspace_url(Provider::Slack, "T1", "https://acme.slack.com/")
            .unwrap();
        vm.execute_palette_command(&PaletteCommand::CopySlackLink, None);
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some("https://acme.slack.com/archives/C02ENG/p1700000100000100")
        );

        // Selected reply includes `thread_ts` and `cid`.
        let reply_ix = vm
            .messages
            .iter()
            .position(|m| m.msg_id == reply_id)
            .unwrap();
        assert!(vm.select_message_index(reply_ix));
        let expected_reply = concat!(
            "https://acme.slack.com/archives/C02ENG/p1700000101000200",
            "?thread_ts=1700000100.000100&cid=C02ENG"
        );
        vm.execute_palette_command(&PaletteCommand::CopySlackLink, None);
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some(expected_reply)
        );

        // With no selected message, an open Slack thread panel copies the thread root URL.
        assert!(vm.open_thread(root_id));
        vm.selected_message_idx = None;
        vm.execute_palette_command(&PaletteCommand::CopySlackLink, None);
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some("https://acme.slack.com/archives/C02ENG/p1700000100000100")
        );

        // With neither a selected Slack message nor an open Slack thread, reports cleanly.
        vm.close_thread_panel();
        vm.execute_palette_command(&PaletteCommand::CopySlackLink, None);
        assert!(vm.take_pending_clipboard_text().is_none());
        assert_eq!(vm.status_notice(), Some("Select a Slack message first"));
    }

    #[test]
    fn palette_manage_accounts_opens_configured_hub_in_every_connection_state() {
        let url = "https://hub.example/base";
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        for status in [
            HubConnectionStatus::Connected {
                url: url.into(),
                last_event_id: None,
            },
            HubConnectionStatus::Connecting { url: url.into() },
            HubConnectionStatus::Reconnecting {
                url: url.into(),
                attempt: 1,
                retry_in_secs: 1,
                last_error: "offline".into(),
            },
            HubConnectionStatus::NotConfigured {
                missing_url: false,
                missing_token: true,
                configured_url: Some(url.into()),
                detail: None,
            },
            HubConnectionStatus::Error {
                url: Some(url.into()),
                message: "unauthorized".into(),
            },
        ] {
            vm.set_hub_status(status);
            vm.execute_palette_command(&PaletteCommand::ManageAccounts, None);
            assert_eq!(vm.take_pending_external_url().as_deref(), Some(url));
            assert!(vm.take_pending_external_url().is_none());
        }
        for status in [
            HubConnectionStatus::default(),
            HubConnectionStatus::Error {
                url: None,
                message: "No URL".into(),
            },
            HubConnectionStatus::Connecting {
                url: "file:///unsafe.exe".into(),
            },
        ] {
            vm.set_hub_status(status);
            vm.execute_palette_command(&PaletteCommand::ManageAccounts, None);
            assert!(vm.take_pending_external_url().is_none());
            assert!(vm.status_notice().unwrap().contains("POSTBOX_HUB_URL"));
        }
    }

    #[test]
    fn refresh_chats_fetches_restored_or_fallback_selection() {
        for remembered in [None, Some(ChatKey::new(Provider::Slack, "T1", "C-eng"))] {
            let store = seeded_store();
            store
                .set_view_selected_chat("all", remembered.as_ref())
                .unwrap();
            let mut vm =
                PostboxViewModel::new_uninitialized(store, Keymap::postbox_defaults(), "0.1.0");

            vm.refresh_chats();

            let selected = vm.selected_chat().unwrap().key.clone();
            if let Some(remembered) = remembered {
                assert_eq!(selected, remembered);
            }
            let fetches: Vec<_> = vm
                .take_emitted_sync_commands()
                .into_iter()
                .filter(|cmd| matches!(cmd, SyncCommand::FetchChatMessages { .. }))
                .collect();
            assert_eq!(
                fetches,
                vec![SyncCommand::FetchChatMessages {
                    chat: selected,
                    limit: OLDER_PAGE_LIMIT,
                }]
            );
        }
    }

    #[test]
    fn toggle_pin_in_combined_inbox_moves_chat_to_top_and_unpin_restores_recency() {
        let store = Store::open_in_memory().unwrap();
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
        let newer = Chat {
            key: ChatKey::new(Provider::Whatsapp, "main", "newer@s.whatsapp.net"),
            title: "Newer Unpinned".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2026-11-26T12:00:00Z".into(),
            last_msg_preview: "newer".into(),
            avatar_hash: None,
        };
        let older = Chat {
            key: ChatKey::new(Provider::Whatsapp, "main", "older@s.whatsapp.net"),
            title: "Older Unpinned".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2026-11-26T11:00:00Z".into(),
            last_msg_preview: "older".into(),
            avatar_hash: None,
        };
        store.upsert_chat(&newer, 100).unwrap();
        store.upsert_chat(&older, 200).unwrap();

        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        assert_eq!(vm.active_view(), Some(&ViewTab::CombinedInbox));
        assert_eq!(vm.chats()[0].key, newer.key);
        assert_eq!(vm.chats()[1].key, older.key);
        assert!(vm.select_chat_key(&older.key));

        vm.toggle_pin_chat(&older.key);
        assert_eq!(vm.chats()[0].key, older.key, "pinned chat moves to index 0");
        assert!(vm.chats()[0].pinned);
        assert_eq!(vm.selected_chat().unwrap().key, older.key);
        assert_eq!(vm.status_notice(), Some("Pinned Older Unpinned"));

        vm.toggle_pin_chat(&older.key);
        assert_eq!(vm.chats()[0].key, newer.key, "unpinned chat falls back");
        assert_eq!(vm.chats()[1].key, older.key);
        assert!(!vm.chats()[1].pinned);
        assert_eq!(vm.selected_chat().unwrap().key, older.key);
        assert_eq!(vm.status_notice(), Some("Unpinned Older Unpinned"));
    }

    #[test]
    fn refresh_chats_prioritizes_messages_over_a_large_avatar_burst() {
        let store = seeded_store();
        let template = store
            .get_chat(&ChatKey::new(
                Provider::Whatsapp,
                "main",
                "alice@s.whatsapp.net",
            ))
            .unwrap()
            .unwrap();
        for index in 0..300 {
            let mut chat = template.clone();
            chat.key.id = format!("contact-{index}@s.whatsapp.net");
            store.upsert_chat(&chat, 100).unwrap();
        }
        let mut vm =
            PostboxViewModel::new_uninitialized(store, Keymap::postbox_defaults(), "0.1.0");
        let (tx, rx) = async_channel::bounded(256);
        vm.attach_sync_sender(tx);

        vm.refresh_chats();

        assert!(vm.chats.len() > 256);
        let selected = vm.selected_chat().unwrap().key.clone();
        assert!(matches!(
            rx.try_recv().unwrap(),
            SyncCommand::FetchChatMessages { chat, .. } if chat == selected
        ));
        let commands: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let avatars = commands
            .iter()
            .filter(|command| matches!(command, SyncCommand::FetchAvatar { .. }))
            .count();
        assert!((1..=33).contains(&avatars));
    }

    #[test]
    fn initialize_preloads_cached_avatar_beyond_first_32_without_sync_bridge() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let data_dir = std::env::temp_dir().join(format!(
            "postbox_vm_avatar_cache_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();
        let store = Store::open_in_memory().unwrap();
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
        let mut target = None;
        for index in 0..40 {
            let key = ChatKey::new(
                Provider::Whatsapp,
                "main",
                format!("contact-{index}@s.whatsapp.net"),
            );
            if index == 0 {
                target = Some(key.clone());
            }
            store
                .upsert_chat(
                    &Chat {
                        key,
                        title: format!("Contact {index}"),
                        is_group: false,
                        archived_local: false,
                        archived_remote: false,
                        pinned: false,
                        unread_count: 0,
                        last_msg_ts: format!("2025-01-15T12:{index:02}:00Z"),
                        last_msg_preview: "hi".into(),
                        avatar_hash: None,
                    },
                    100,
                )
                .unwrap();
        }
        let target = target.unwrap();
        let now = now_epoch_secs();
        let avatar_path = postbox_media::avatar::commit_avatar_fetch_result(
            &store,
            &data_dir.join("avatars"),
            &target,
            now,
            Ok(postbox_hub::AvatarFetchState::Ready(b"AVATAR".to_vec())),
        )
        .unwrap()
        .unwrap();

        let mut vm =
            PostboxViewModel::new_uninitialized(store, Keymap::postbox_defaults(), "0.1.0")
                .with_data_dir(data_dir.clone());
        vm.initialize();

        let target_idx = vm
            .chats()
            .iter()
            .position(|chat| chat.key == target)
            .unwrap();
        assert!(target_idx >= 32, "target chat index was {target_idx}");
        assert_eq!(vm.avatar_path_for(&target), Some(&avatar_path));
        assert!(
            !vm.take_emitted_sync_commands()
                .iter()
                .any(|cmd| matches!(cmd, SyncCommand::FetchAvatar { chat } if chat == &target))
        );
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn refresh_accounts_preloads_cached_workspace_icon_and_does_not_poison_uncached() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cached_dir = std::env::temp_dir().join(format!(
            "postbox_vm_wsicon_cached_{}_{nanos}",
            std::process::id()
        ));
        let uncached_dir = std::env::temp_dir().join(format!(
            "postbox_vm_wsicon_uncached_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&cached_dir).unwrap();
        std::fs::create_dir_all(&uncached_dir).unwrap();

        let store = seeded_store();
        let now = now_epoch_secs();
        let icon_path = postbox_media::avatar::commit_workspace_icon_fetch_result(
            &store,
            &cached_dir.join("avatars"),
            "T1",
            now,
            Ok(Some(b"ICON".to_vec())),
        )
        .unwrap()
        .unwrap();
        let mut vm =
            PostboxViewModel::new_uninitialized(store, Keymap::postbox_defaults(), "0.1.0")
                .with_data_dir(cached_dir.clone());
        let (tx, rx) = async_channel::bounded(16);
        vm.attach_sync_sender(tx);
        vm.refresh_accounts();
        assert_eq!(vm.workspace_icon_path_for("T1"), Some(&icon_path));
        assert!(
            !vm.take_emitted_sync_commands()
                .iter()
                .any(|cmd| matches!(cmd, SyncCommand::FetchWorkspaceIcon { .. }))
        );
        assert!(rx.try_recv().is_err());

        let mut uncached_vm = PostboxViewModel::new_uninitialized(
            seeded_store(),
            Keymap::postbox_defaults(),
            "0.1.0",
        )
        .with_data_dir(uncached_dir.clone());
        uncached_vm.refresh_accounts();
        assert!(uncached_vm.workspace_icon_path_for("T1").is_none());
        assert!(!uncached_vm.m3().workspace_icon_requested.contains("T1"));
        let (tx, rx) = async_channel::bounded(16);
        uncached_vm.attach_sync_sender(tx);
        uncached_vm.refresh_accounts();
        assert!(matches!(
            rx.try_recv().unwrap(),
            SyncCommand::FetchWorkspaceIcon { team } if team == "T1"
        ));

        let _ = std::fs::remove_dir_all(&cached_dir);
        let _ = std::fs::remove_dir_all(&uncached_dir);
    }

    #[test]
    fn failed_message_fetch_retries_on_refresh_or_reselect() {
        for reselect in [false, true] {
            let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
            let chat = vm.selected_chat().unwrap().key.clone();
            assert!(vm.last_fetched_chat_ts.contains_key(&chat));
            vm.take_emitted_sync_commands();

            vm.apply_sync_event(SyncEvent::MessagesFetchFailed { chat: chat.clone() });

            assert!(!vm.last_fetched_chat_ts.contains_key(&chat));
            if reselect {
                vm.select_chat_index(vm.selected_chat_idx.unwrap());
            } else {
                vm.apply_sync_event(SyncEvent::ChatsUpdated { reset: false });
            }
            assert!(
                vm.take_emitted_sync_commands()
                    .iter()
                    .any(|command| matches!(
                        command,
                        SyncCommand::FetchChatMessages { chat: key, .. } if key == &chat
                    ))
            );
            vm.apply_sync_event(SyncEvent::ChatsUpdated { reset: false });
            assert!(
                !vm.take_emitted_sync_commands()
                    .iter()
                    .any(|command| matches!(command, SyncCommand::FetchChatMessages { .. }))
            );
        }
    }

    #[test]
    fn full_command_channel_does_not_record_a_message_fetch_watermark() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        let chat = vm.selected_chat().unwrap().clone();
        vm.last_fetched_chat_ts.clear();
        let (tx, rx) = async_channel::bounded(1);
        tx.try_send(SyncCommand::WakeOutbox).unwrap();
        vm.attach_sync_sender(tx);

        vm.emit_fetch_chat_messages(&chat);

        assert!(!vm.last_fetched_chat_ts.contains_key(&chat.key));
        rx.try_recv().unwrap();
        vm.select_chat_index(vm.selected_chat_idx.unwrap());
        assert!(matches!(
            rx.try_recv().unwrap(),
            SyncCommand::FetchChatMessages { chat: key, .. } if key == chat.key
        ));
        assert!(vm.last_fetched_chat_ts.contains_key(&chat.key));
    }

    #[test]
    fn unread_same_timestamp_fetches_once_until_failure() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        let chat = vm.selected_chat().unwrap().clone();
        assert!(chat.unread_count > 0);
        assert_eq!(vm.messages.last().unwrap().ts, chat.last_msg_ts);
        vm.last_fetched_chat_ts.clear();
        assert!(vm.chat_has_unfetched_newer_messages(&chat));
        vm.emit_fetch_chat_messages(&chat);
        assert!(!vm.chat_has_unfetched_newer_messages(&chat));
        vm.apply_sync_event(SyncEvent::MessagesFetchFailed {
            chat: chat.key.clone(),
        });
        assert!(vm.chat_has_unfetched_newer_messages(&chat));
    }

    #[test]
    fn chats_updated_fetches_newer_selected_chat_once() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.take_emitted_sync_commands();
        let mut chat = vm.selected_chat().unwrap().clone();
        chat.last_msg_ts = "2025-01-15T12:00:00.1Z".into();
        vm.store.upsert_chat(&chat, 101).unwrap();

        vm.apply_sync_event(SyncEvent::ChatsUpdated { reset: false });

        assert_eq!(
            vm.take_emitted_sync_commands()
                .iter()
                .filter(|cmd| matches!(
                    cmd,
                    SyncCommand::FetchChatMessages { chat: key, limit }
                        if key == &chat.key && *limit == OLDER_PAGE_LIMIT
                ))
                .count(),
            1
        );
        // A folded reaction or filtered stub may leave the newest visible message unchanged.
        assert_ne!(vm.messages.last().unwrap().ts, chat.last_msg_ts);
        vm.apply_sync_event(SyncEvent::ChatsUpdated { reset: false });
        assert!(
            !vm.take_emitted_sync_commands()
                .iter()
                .any(|cmd| matches!(cmd, SyncCommand::FetchChatMessages { .. }))
        );
    }

    #[test]
    fn reselecting_chat_fetches_unfetched_or_newer_messages_once() {
        for never_fetched in [false, true] {
            let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
            vm.take_emitted_sync_commands();
            let idx = vm.selected_chat_idx.unwrap();
            if never_fetched {
                vm.last_fetched_chat_ts.clear();
            } else {
                vm.chats[idx].last_msg_ts = "2025-01-15T12:00:01Z".into();
            }
            let key = vm.chats[idx].key.clone();

            assert!(vm.select_chat_index(idx));
            assert!(vm.take_emitted_sync_commands().iter().any(|cmd| matches!(
                cmd,
                SyncCommand::FetchChatMessages { chat, limit }
                    if chat == &key && *limit == OLDER_PAGE_LIMIT
            )));
            assert!(vm.select_chat_index(idx));
            assert!(
                !vm.take_emitted_sync_commands()
                    .iter()
                    .any(|cmd| matches!(cmd, SyncCommand::FetchChatMessages { .. }))
            );
        }
    }

    #[test]
    fn selected_chat_refetch_uses_newest_message_and_handles_empty_history() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        let mut chat = vm.selected_chat().unwrap().clone();
        chat.unread_count = 0;
        vm.last_fetched_chat_ts.clear();
        assert_eq!(vm.messages.last().unwrap().ts, chat.last_msg_ts);
        assert!(!vm.chat_has_unfetched_newer_messages(&chat));
        vm.messages.clear();
        assert!(vm.chat_has_unfetched_newer_messages(&chat));
        chat.last_msg_ts.clear();
        assert!(!vm.chat_has_unfetched_newer_messages(&chat));
    }

    #[test]
    fn window_title_enforces_pre_view_combined_account_marked_and_notice() {
        let store = seeded_store();
        let vm_uninit =
            PostboxViewModel::new_uninitialized(store, Keymap::postbox_defaults(), "0.1.0");
        assert_eq!(vm_uninit.window_title(), "Postbox v0.1.0");

        // The first chat is selected on load, so the title names it before the view.
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        assert_eq!(vm.window_title(), "Alice Light - Postbox v0.1.0");

        vm.toggle_mark_message("m1");
        assert_eq!(
            vm.window_title(),
            "Alice Light \u{00B7} 1 messages marked - Postbox v0.1.0"
        );
        vm.set_title_notice(Some("Copied transcript".into()));
        assert_eq!(
            vm.window_title(),
            "Alice Light \u{00B7} 1 messages marked \u{00B7} Copied transcript - Postbox v0.1.0"
        );

        assert!(vm.switch_to_account_slot(3));
        assert_eq!(
            vm.window_title(),
            "Engineering \u{00B7} Copied transcript - Postbox v0.1.0"
        );
        vm.toggle_mark_message("slack-m1");
        assert_eq!(
            vm.window_title(),
            "Engineering \u{00B7} 1 messages marked \u{00B7} Copied transcript - Postbox v0.1.0"
        );
    }

    #[test]
    fn theme_and_font_scale_persist_to_sqlite_settings() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        assert_eq!(vm.theme(), ThemeChoice::ZincDark);
        assert_eq!(vm.font_scale(), FontScale::default());

        vm.set_theme(ThemeChoice::Amoled);
        vm.font_larger();
        vm.font_larger();
        assert_eq!(vm.font_scale().percent(), 120);

        let persisted = vm.store().load_ui_settings().unwrap();
        assert_eq!(persisted.theme, ThemeChoice::Amoled);
        assert_eq!(persisted.font_scale.percent(), 120);

        vm.font_reset();
        assert_eq!(vm.font_scale().percent(), 100);
    }

    #[test]
    fn hold_ctrl_badges_appear_clear_on_blur_and_slot_jumps_focus_composer() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        assert!(!vm.ctrl_badges_visible());
        assert!(vm.sidebar_rows().iter().all(|r| r.slot_badge.is_none()));

        assert!(vm.on_ctrl_down());
        let rows = vm.sidebar_rows();
        assert_eq!(rows[0].slot_badge, Some(1));
        assert_eq!(rows[1].slot_badge, Some(2));

        assert!(vm.open_chat_slot(2));
        assert_eq!(vm.selected_chat().unwrap().title, "Engineering");
        assert_eq!(vm.focus(), FocusTarget::Composer);

        assert!(vm.on_window_blur());
        assert!(!vm.ctrl_badges_visible());
        assert!(vm.sidebar_rows().iter().all(|r| r.slot_badge.is_none()));
    }

    #[test]
    fn ctrl_k_palette_ranks_chats_above_fts_above_commands_and_executes_theme() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.open_palette();
        assert!(vm.palette_open());

        vm.set_palette_query("light");
        let entries = vm.palette_entries();
        let first_chat = entries
            .iter()
            .position(|e| e.group == PaletteGroupKind::Chats)
            .unwrap();
        let first_msg = entries
            .iter()
            .position(|e| e.group == PaletteGroupKind::Messages)
            .unwrap();
        let first_cmd = entries
            .iter()
            .position(|e| e.group == PaletteGroupKind::Commands)
            .unwrap();
        assert!(first_chat < first_msg);
        assert!(first_msg < first_cmd);

        vm.set_palette_query("Theme: Light");
        assert!(vm.execute_palette_selected());
        assert!(!vm.palette_open());
        assert_eq!(vm.theme(), ThemeChoice::Light);
    }

    #[test]
    fn open_palette_collects_links_across_the_whole_chat_newest_first() {
        let mut store = seeded_store();
        let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        for (id, ts, body) in [
            (
                "m3",
                "2025-01-16T09:00:00Z",
                "older https://postbox.example/older",
            ),
            (
                "m4",
                "2025-01-16T10:00:00Z",
                "newer <https://postbox.example/newest|Newest> and www.hetzner.com/support",
            ),
            (
                "m5",
                "2025-01-16T11:00:00Z",
                "no links in this one, just words",
            ),
        ] {
            store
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
        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        assert!(vm.select_chat_index(0));
        // Selecting the oldest message with a link must still list the whole chat.
        vm.select_message_index(0);
        vm.open_links_palette();
        assert_eq!(vm.palette_mode(), PaletteMode::Links);
        let labels: Vec<&str> = vm
            .palette_entries()
            .iter()
            .map(|e| e.label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec![
                "https://postbox.example/release",
                "https://postbox.example/newest",
                "https://www.hetzner.com/support",
                "https://postbox.example/older",
            ]
        );

        // Typing filters, arrow keys move, Enter opens and closes.
        vm.set_palette_query("hetzner");
        assert_eq!(vm.palette_entries().len(), 1);
        assert!(vm.execute_palette_selected());
        assert!(!vm.palette_open());
        assert_eq!(
            vm.take_pending_external_url().as_deref(),
            Some("https://www.hetzner.com/support")
        );
    }

    #[test]
    fn open_palette_puts_the_selected_messages_links_first() {
        let mut store = seeded_store();
        let chat = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        store
            .upsert_message(&Message {
                chat,
                msg_id: "m9".into(),
                sender_id: "alice".into(),
                sender_name: "Alice".into(),
                from_me: false,
                ts: "2025-01-17T09:00:00Z".into(),
                body: "pinned https://postbox.example/pinned".into(),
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
        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        assert!(vm.select_chat_index(0));
        let pinned_ix = vm
            .messages
            .iter()
            .position(|m| m.msg_id == "m9")
            .expect("the pinned message is loaded");
        vm.select_message_index(pinned_ix);
        vm.open_links_palette();
        assert_eq!(
            vm.palette_entries()[0].label,
            "https://postbox.example/pinned"
        );
        // The rest of the chat still follows, de-duplicated.
        let labels: Vec<&str> = vm
            .palette_entries()
            .iter()
            .map(|e| e.label.as_str())
            .collect();
        assert!(labels.contains(&"https://postbox.example/release"));
        assert_eq!(
            labels
                .iter()
                .filter(|l| **l == "https://postbox.example/pinned")
                .count(),
            1
        );
    }

    #[test]
    fn ctrl_o_inside_the_open_palette_keeps_the_query() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        assert!(vm.select_chat_index(0));
        vm.open_links_palette();
        vm.set_palette_query("release");
        vm.palette_next();
        vm.open_links_palette();
        assert_eq!(vm.palette_query(), "release");
        assert_eq!(vm.palette_selected_index(), 0);
        assert_eq!(vm.palette_entries().len(), 1);
    }

    #[test]
    fn open_palette_refuses_unsafe_targets() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        assert!(!vm.open_link_target("javascript:alert(1)"));
        assert!(vm.take_pending_external_url().is_none());
        assert!(vm.open_link_target("mailto:hi@example.com"));
        assert_eq!(
            vm.take_pending_external_url().as_deref(),
            Some("mailto:hi@example.com")
        );
    }

    #[test]
    fn sort_views_palette_reorders_accounts_and_persists_view_order() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        assert_eq!(vm.accounts()[0].label, "WhatsApp");
        assert_eq!(vm.accounts()[1].label, "Acme Slack");

        vm.open_sort_views_palette();
        assert_eq!(vm.palette_mode(), PaletteMode::SortViews);
        assert!(vm.palette_move_view_down());
        assert_eq!(vm.accounts()[0].label, "Acme Slack");
        assert_eq!(vm.accounts()[1].label, "WhatsApp");

        let persisted = vm.store().load_ui_settings().unwrap();
        assert_eq!(
            persisted.view_order,
            vec!["slack:T1".to_owned(), "whatsapp:main".to_owned()]
        );
    }

    #[test]
    fn escape_leaves_the_update_prompt_visible_and_later_dismisses_it() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.m7_mut().mark_staged("v0.2.0", "", 1_000);
        vm.set_focus(FocusTarget::Composer);

        vm.handle_escape();
        assert_eq!(vm.focus(), FocusTarget::ChatList);
        assert!(vm.update_prompt().is_some());
        vm.handle_escape();
        assert!(vm.update_prompt().is_some());

        assert!(vm.dismiss_update_prompt());
        assert!(vm.update_prompt().is_none());
        assert_eq!(vm.m7().staged_tag(), Some("v0.2.0"));
    }

    #[test]
    fn chords_f1_links_composer_and_escape_cascade_work_end_to_end() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");

        assert!(vm.switch_to_account_slot(3));
        assert_eq!(vm.active_view().unwrap().label(), "Acme Slack");
        assert!(!vm.handle_inbox_chord_key('g', 1000, false, false));
        assert!(vm.handle_inbox_chord_key('i', 1400, false, false));
        assert_eq!(vm.active_view(), Some(&ViewTab::CombinedInbox));

        assert!(vm.select_chat_index(0));
        vm.select_message_index(0);
        assert_eq!(vm.selected_message_idx(), Some(0));
        assert_eq!(vm.handle_alt_g(2000, false), LatestChordOutcome::ArmedHint);
        assert_eq!(vm.handle_alt_g(2500, false), LatestChordOutcome::JumpLatest);
        assert_eq!(vm.selected_message_idx(), Some(1));
        assert!(vm.take_scroll_to_latest_pending());

        vm.select_message_index(0);
        vm.open_links_palette();
        assert_eq!(vm.palette_entries().len(), 1);
        assert_eq!(
            vm.palette_entries()[0].label,
            "https://postbox.example/release"
        );
        assert!(vm.execute_palette_selected());
        assert!(!vm.palette_open());
        assert_eq!(
            vm.take_pending_external_url().as_deref(),
            Some("https://postbox.example/release")
        );
        assert_eq!(
            vm.status_notice(),
            Some("Opened https://postbox.example/release")
        );
        vm.handle_escape();
        assert!(!vm.palette_open());

        vm.toggle_shortcuts();
        assert!(vm.shortcuts_open());
        vm.handle_escape();
        assert!(!vm.shortcuts_open());

        vm.set_focus(FocusTarget::Composer);
        vm.set_composer_text("Hello from M1");
        assert!(vm.submit_composer_message());
        assert!(vm.composer_text().is_empty());
        assert_eq!(vm.messages().last().unwrap().body, "Hello from M1");
    }

    #[test]
    fn ctrl_f_confirm_chat_and_message_hit_restores_full_sidebar_list() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        assert_eq!(vm.chats().len(), 2);

        vm.open_search_palette();
        vm.set_palette_query("Engineering");
        assert_eq!(vm.chats().len(), 1);
        assert!(vm.execute_palette_selected());
        assert!(!vm.palette_open());
        assert!(vm.search_filter().is_empty());
        assert_eq!(vm.chats().len(), 2);
        assert_eq!(vm.selected_chat().unwrap().title, "Engineering");
        assert_eq!(vm.focus(), FocusTarget::Composer);

        vm.open_search_palette();
        vm.set_palette_query("Alice");
        assert_eq!(vm.chats().len(), 1);
        let msg_hit_entry = vm
            .palette_entries()
            .iter()
            .find(|e| matches!(e.kind, PaletteEntryKind::MessageHit { .. }))
            .cloned()
            .expect("expected FTS5 message hit for Alice");
        assert!(vm.execute_palette_entry(&msg_hit_entry));
        assert!(!vm.palette_open());
        assert!(vm.search_filter().is_empty());
        assert_eq!(vm.chats().len(), 2);
        assert_eq!(vm.selected_chat().unwrap().title, "Alice Light");
        assert_eq!(vm.focus(), FocusTarget::MessageList);
    }

    #[test]
    fn format_utc_rfc3339_and_submit_composer_use_real_utc_timestamps() {
        assert_eq!(format_utc_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_rfc3339(-1), "1969-12-31T23:59:59Z");
        assert_eq!(format_utc_rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_utc_rfc3339(951_868_800), "2000-03-01T00:00:00Z");
        assert_eq!(format_utc_rfc3339(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(format_utc_rfc3339(1_795_731_482), "2026-11-26T22:18:02Z");

        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        let before = format_utc_rfc3339(now_epoch_secs());
        vm.set_composer_text("Timestamped message");
        assert!(vm.submit_composer_message());
        let after = format_utc_rfc3339(now_epoch_secs());
        let sent = vm.messages().last().unwrap();
        assert_eq!(sent.body, "Timestamped message");
        assert_eq!(sent.ts.len(), 20);
        assert!(sent.ts.ends_with('Z'));
        assert!(
            sent.ts.as_str() >= before.as_str() && sent.ts.as_str() <= after.as_str(),
            "expected {} to fall within [{}, {}]",
            sent.ts,
            before,
            after
        );
    }

    #[test]
    fn palette_section_row_sync_and_chord_resets_work() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.open_sort_views_palette();
        assert_eq!(vm.palette_selected_section_row(), Some((0, 0)));
        assert!(vm.select_palette_section_row(0, 1));
        assert_eq!(vm.palette_selected_index(), 1);
        assert_eq!(vm.palette_selected_section_row(), Some((0, 1)));
        assert!(vm.palette_move_view_up());
        assert_eq!(vm.accounts()[0].label, "Acme Slack");
        assert_eq!(vm.palette_selected_section_row(), Some((0, 0)));
        vm.close_palette();

        assert!(vm.switch_to_account_slot(2));
        assert!(!vm.handle_inbox_chord_key('g', 1000, false, false));
        vm.reset_inbox_chord();
        assert!(!vm.handle_inbox_chord_key('i', 1200, false, false));
        assert_ne!(vm.active_view(), Some(&ViewTab::CombinedInbox));

        assert_eq!(vm.handle_alt_g(2000, false), LatestChordOutcome::ArmedHint);
        vm.reset_latest_chord();
        assert_eq!(vm.handle_alt_g(2200, false), LatestChordOutcome::ArmedHint);
    }

    #[test]
    fn start_reply_to_message_targets_that_message_and_previews_it() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        let whatsapp_ix = vm
            .chats
            .iter()
            .position(|c| c.key.provider == Provider::Whatsapp)
            .unwrap();
        vm.select_chat_index(whatsapp_ix);

        assert!(!vm.start_reply_to_message("missing"));
        assert_eq!(vm.reply_to_msg_id(), None);

        assert!(vm.start_reply_to_message("m1"));
        assert_eq!(vm.reply_to_msg_id(), Some("m1"));
        assert_eq!(vm.focus(), FocusTarget::Composer);
        assert_eq!(vm.selected_message().unwrap().msg_id, "m1");
        let (sender, snippet) = vm.reply_preview_target().unwrap();
        assert_eq!(sender, "Alice");
        assert_eq!(snippet, "Check https://postbox.example/release");

        assert!(vm.start_reply_to_message("m2"));
        assert_eq!(vm.reply_preview_target().unwrap().0, "You");

        vm.reply_to_msg_id = Some("not-loaded".into());
        let (sender, snippet) = vm.reply_preview_target().unwrap();
        assert_eq!(
            (sender.as_str(), snippet.as_str()),
            ("Original message", "")
        );

        vm.cancel_reply();
        assert_eq!(vm.reply_preview_target(), None);

        let m1 = vm.messages.iter().position(|m| m.msg_id == "m1").unwrap();
        vm.messages[m1].deleted = true;
        assert!(!vm.start_reply_to_message("m1"));
    }

    #[test]
    fn a_wiped_telegram_message_leaves_the_timeline_reply_and_photo_viewer() {
        let mut store = seeded_store();
        let mut chat = store.list_inbox_chats(false, 10).unwrap().remove(0);
        chat.key = ChatKey::new(Provider::Telegram, "telegram", "telegram:user:1");
        store.upsert_chat(&chat, 100).unwrap();
        let photo = Message {
            chat: chat.key.clone(),
            msg_id: "p1".into(),
            sender_id: "u1".into(),
            sender_name: "Karin".into(),
            from_me: false,
            ts: "2025-01-15T12:00:00Z".into(),
            body: "look".into(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind: Some(postbox_core::MediaKind::Image),
            mime_type: Some("image/png".into()),
            filename: Some("p1.png".into()),
            file_size: None,
            reactions: Vec::new(),
            read_status: ReadStatus::None,
            deleted: false,
        };
        store.upsert_message(&photo).unwrap();
        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        assert!(vm.select_chat_key(&chat.key));
        assert!(vm.start_reply_to_message("p1"));
        assert!(vm.open_lightbox_for_message("p1", 0));
        let updated = SyncEvent::MessagesUpdated {
            chat: chat.key.clone(),
            prepended: 0,
            exhausted: false,
        };

        vm.apply_sync_event(updated.clone());
        assert!(vm.lightbox().is_some());
        assert_eq!(vm.reply_to_msg_id(), Some("p1"));

        vm.store
            .wipe_messages_completely(&chat.key, &["p1".to_owned()], |_, id| id.to_owned())
            .unwrap();
        vm.apply_sync_event(updated);
        assert!(vm.messages().is_empty());
        assert!(vm.lightbox().is_none());
        assert_eq!(vm.reply_to_msg_id(), None);
    }

    #[test]
    fn reply_snippet_collapses_lines_truncates_on_chars_and_names_media() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        let whatsapp_ix = vm
            .chats
            .iter()
            .position(|c| c.key.provider == Provider::Whatsapp)
            .unwrap();
        vm.select_chat_index(whatsapp_ix);
        let mut msg = vm.messages[0].clone();
        msg.body = "first line\n\n  second\tline ".into();
        assert_eq!(reply_snippet(&msg), "first line second line");

        msg.body = "é".repeat(REPLY_SNIPPET_MAX_CHARS + 5);
        let snippet = reply_snippet(&msg);
        assert_eq!(snippet.chars().count(), REPLY_SNIPPET_MAX_CHARS + 1);
        assert!(snippet.ends_with('…'));

        msg.body = String::new();
        assert_eq!(reply_snippet(&msg), "[Media]");
        msg.filename = Some("report.pdf".into());
        assert_eq!(reply_snippet(&msg), "report.pdf");

        msg.filename = None;
        msg.body = "> old quote\nactual reply".into();
        msg.reply_to_id = None;
        assert_eq!(reply_snippet(&msg), "> old quote actual reply");
        msg.reply_to_id = Some("parent".into());
        assert_eq!(reply_snippet(&msg), "actual reply");
    }

    #[test]
    fn reply_preview_for_matches_whatsapp_account_prefixed_ids() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        let whatsapp_ix = vm
            .chats
            .iter()
            .position(|c| c.key.provider == Provider::Whatsapp)
            .unwrap();
        vm.select_chat_index(whatsapp_ix);
        let chat = vm.messages[0].chat.clone();
        let mut msg = incoming(&chat, "2026-01-15T12:05:00Z");
        msg.msg_id = "business:3A9DD2049F13D55954E6".into();
        msg.sender_name = "Matt".into();
        msg.body = "yeah not hard".into();
        vm.messages.push(msg);

        let (sender, snippet) = vm
            .reply_preview_for("3A9DD2049F13D55954E6")
            .expect("the prefixed message id must resolve");
        assert_eq!(sender, "Matt");
        assert_eq!(snippet, "yeah not hard");
        assert_eq!(
            strip_msg_account_prefix("business:3A9DD2049F13D55954E6"),
            "3A9DD2049F13D55954E6"
        );
        assert_eq!(strip_msg_account_prefix("1700.1"), "1700.1");
        assert_eq!(strip_msg_account_prefix("bare-id"), "bare-id");
    }

    /// Friday 2026-12-04 15:00 UTC.
    const FRIDAY_3PM_UTC: i64 = 1_796_396_400;
    /// Monday 2026-12-07 09:00 UTC.
    const MONDAY_9AM_UTC: i64 = 1_796_634_000;

    fn incoming(chat: &ChatKey, ts: &str) -> Message {
        Message {
            chat: chat.clone(),
            msg_id: format!("in-{ts}"),
            sender_id: "bob".into(),
            sender_name: "Bob".into(),
            from_me: false,
            ts: ts.into(),
            body: "Deploy is done".into(),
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

    fn palette_entry(vm: &PostboxViewModel, label: &str) -> PaletteEntry {
        vm.palette_entries()
            .iter()
            .find(|entry| entry.label == label)
            .cloned()
            .unwrap()
    }

    fn shows(vm: &PostboxViewModel, key: &ChatKey) -> bool {
        vm.chats().iter().any(|chat| &chat.key == key)
    }

    #[test]
    fn hibernate_workspace_from_ctrl_k_hides_mutes_and_wakes_on_monday() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.set_hibernate_clock(FRIDAY_3PM_UTC, 0);
        let eng = ChatKey::new(Provider::Slack, "T1", "C-eng");
        let platform = postbox_platform::MemoryPlatform::default();
        assert!(shows(&vm, &eng));

        vm.open_palette();
        vm.set_palette_query("hibernate acme");
        let top = vm.palette_entries()[0].label.clone();
        assert_eq!(top, "Hibernate workspace: Acme Slack");
        assert!(vm.execute_palette_selected());
        assert!(vm.palette_open());
        assert_eq!(vm.palette_mode(), PaletteMode::HibernateTime);
        assert_eq!(vm.palette_entries()[0].label, "Monday morning");
        assert!(vm.execute_palette_selected());

        assert!(!vm.palette_open());
        assert_eq!(
            vm.status_notice(),
            Some("Hibernated Acme Slack until Mon 09:00")
        );
        assert!(vm.is_chat_hibernated(&eng));
        assert!(!shows(&vm, &eng));
        let now = FRIDAY_3PM_UTC;
        let saved = vm.store().list_active_hibernations(now).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].wake_at_unix, MONDAY_9AM_UTC);

        let message = incoming(&eng, "2026-12-04T15:01:00Z");
        let toasted = vm.notify_incoming(&message, FRIDAY_3PM_UTC + 60, false, &platform);
        assert!(!toasted);
        assert_eq!(platform.notification_count(), 0);

        assert!(vm.switch_to_view_key("slack:T1"));
        assert!(shows(&vm, &eng));
        assert!(vm.active_view_hibernation().is_some());
        assert!(vm.switch_to_view_key("all"));
        assert!(!shows(&vm, &eng));

        vm.set_hibernate_clock(MONDAY_9AM_UTC, 0);
        assert_eq!(vm.wake_due_hibernations(), 1);
        assert_eq!(vm.status_notice(), Some("Acme Slack is awake"));
        assert!(vm.hibernations().is_empty());
        assert!(shows(&vm, &eng));
        assert_eq!(vm.wake_due_hibernations(), 0);

        let message = incoming(&eng, "2026-12-07T09:01:00Z");
        let toasted = vm.notify_incoming(&message, MONDAY_9AM_UTC + 60, false, &platform);
        assert!(toasted);
        assert_eq!(platform.notification_count(), 1);
    }

    #[test]
    fn hibernate_chat_with_custom_time_lists_reopens_and_wakes_early() {
        let mut vm = PostboxViewModel::new(seeded_store(), Keymap::postbox_defaults(), "0.1.0");
        vm.set_hibernate_clock(FRIDAY_3PM_UTC, 0);
        let alice = ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net");
        assert!(vm.select_chat_key(&alice));

        vm.open_palette();
        vm.set_palette_query("snooze chat");
        let entry = palette_entry(&vm, "Hibernate chat: Alice Light");
        assert!(vm.execute_palette_entry(&entry));
        assert_eq!(vm.palette_mode(), PaletteMode::HibernateTime);
        vm.set_palette_query("tue 14:30");
        assert_eq!(vm.palette_entries()[0].label, "Custom: Tue 14:30");
        assert!(vm.execute_palette_selected());

        assert_eq!(
            vm.status_notice(),
            Some("Hibernated Alice Light until Tue 14:30")
        );
        assert!(!shows(&vm, &alice));

        vm.open_palette();
        vm.set_palette_query("show hibernated");
        let entry = palette_entry(&vm, "Show hibernated chats");
        assert!(vm.execute_palette_entry(&entry));
        assert!(vm.show_hibernated_only());
        let titles: Vec<&str> = vm.chats().iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, ["Alice Light"]);
        vm.toggle_hibernated_only();
        assert!(!vm.show_hibernated_only());
        assert!(!shows(&vm, &alice));

        assert!(vm.select_chat_key(&alice));
        let view = vm.active_view().map(ViewTab::view_key);
        assert_eq!(view.as_deref(), Some("whatsapp:main"));

        vm.open_palette();
        vm.set_palette_query("unhibernate");
        let entry = palette_entry(&vm, "Wake Alice Light (hibernated until Tue 14:30)");
        assert!(vm.execute_palette_entry(&entry));
        assert_eq!(vm.status_notice(), Some("Alice Light is awake"));
        assert!(!vm.is_chat_hibernated(&alice));
        assert!(vm.switch_to_view_key("all"));
        assert!(shows(&vm, &alice));
    }

    // --- PORU-62: right-click Copy on one message -------------------------------------------

    fn alice_key() -> ChatKey {
        ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net")
    }

    fn alice_message(
        msg_id: &str,
        body: &str,
        media_kind: Option<postbox_core::MediaKind>,
    ) -> Message {
        Message {
            chat: alice_key(),
            msg_id: msg_id.into(),
            sender_id: "alice".into(),
            sender_name: "Alice".into(),
            from_me: false,
            ts: "2025-01-15T12:30:00Z".into(),
            body: body.into(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind,
            mime_type: None,
            filename: None,
            file_size: None,
            reactions: vec![],
            read_status: ReadStatus::Read,
            deleted: false,
        }
    }

    /// The seeded store plus `extra` messages in Alice's chat, opened on that chat.
    fn vm_on_alice(extra: &[Message]) -> PostboxViewModel {
        let mut store = seeded_store();
        for msg in extra {
            store.upsert_message(msg).unwrap();
        }
        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        let ix = vm.chats.iter().position(|c| c.key == alice_key()).unwrap();
        vm.select_chat_index(ix);
        vm
    }

    // --- PORU-93: quoted parents outside the loaded history, and jumping to them ------------

    const QUOTED_PHOTO: &str = "business:4AB6DF47C7F56783E860";

    /// A chat where the newest message quotes a photo `newer` messages further back.
    fn vm_with_quoted_photo(newer: usize) -> (PostboxViewModel, ChatKey) {
        let mut store = seeded_store();
        store
            .upsert_account(&Account {
                provider: Provider::Whatsapp,
                account_id: "business".into(),
                label: "WhatsApp Business".into(),
                state: "connected".into(),
                sort_order: 3,
                last_event_at: None,
            })
            .unwrap();
        let key = ChatKey::new(Provider::Whatsapp, "business", "matt@s.whatsapp.net");
        store
            .upsert_chat(
                &Chat {
                    key: key.clone(),
                    title: "Matt".into(),
                    is_group: false,
                    archived_local: false,
                    archived_remote: false,
                    pinned: false,
                    unread_count: 0,
                    last_msg_ts: "2026-12-27T10:00:00Z".into(),
                    last_msg_preview: "Is something like this possible ?".into(),
                    avatar_hash: None,
                },
                100,
            )
            .unwrap();
        let message = |msg_id: String, ts: String, body: &str| Message {
            chat: key.clone(),
            sender_id: "matt".into(),
            sender_name: "Matt".into(),
            ts,
            ..alice_message(&msg_id, body, None)
        };
        let mut batch = Vec::new();
        for n in 0..30 {
            let ts = format!("2026-11-24T10:{n:02}:00Z");
            batch.push(message(format!("business:before-{n}"), ts, "before"));
        }
        let mut photo = message(QUOTED_PHOTO.into(), "2026-11-25T10:00:00Z".into(), "");
        photo.media_kind = Some(postbox_core::MediaKind::Image);
        photo.mime_type = Some("image/jpeg".into());
        batch.push(photo);
        for n in 0..newer {
            let ts = format!("2026-12-01T{:02}:{:02}:00Z", n / 60, n % 60);
            batch.push(message(format!("business:after-{n}"), ts, "after"));
        }
        let mut reply = message(
            "business:reply".into(),
            "2026-12-27T10:00:00Z".into(),
            "> Sent image\nIs something like this possible ?",
        );
        reply.reply_to_id = Some("4AB6DF47C7F56783E860".into());
        batch.push(reply);
        store.upsert_messages_batch(&batch).unwrap();

        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        assert!(vm.select_chat_key(&key));
        (vm, key)
    }

    /// Asserts that the photo is selected and that its own row is the pending scroll target.
    fn assert_jumped_to_photo(vm: &mut PostboxViewModel) {
        let selected = vm.selected_message().map(|m| m.msg_id.as_str());
        assert_eq!(selected, Some(QUOTED_PHOTO));
        assert!(!vm.take_scroll_to_latest_pending());
        let row = vm.take_scroll_to_timeline_index_pending().unwrap();
        match &vm.timeline_items()[row] {
            TimelineItem::MessageRow { message, .. } => assert_eq!(message.msg_id, QUOTED_PHOTO),
            other => panic!("expected the photo's row, got {other:?}"),
        }
        assert_eq!(vm.take_scroll_to_timeline_index_pending(), None);
    }

    #[test]
    fn a_quoted_photo_outside_the_loaded_history_resolves_and_downloads() {
        let (mut vm, key) = vm_with_quoted_photo(462);
        assert_eq!(vm.messages().len(), MAX_MESSAGES_QUERY);
        assert!(vm.messages().iter().all(|m| m.msg_id != QUOTED_PHOTO));

        let quoted = vm.resolve_quoted_message("4AB6DF47C7F56783E860").unwrap();
        assert_eq!(quoted.msg_id, QUOTED_PHOTO);
        let media_id = vm.quoted_visual_media_id(quoted);
        assert_eq!(media_id.as_deref(), Some(QUOTED_PHOTO));
        let (sender, _) = vm.reply_preview_for("4AB6DF47C7F56783E860").unwrap();
        assert_eq!(sender, "Matt");

        let mut queued = false;
        for cmd in vm.take_emitted_sync_commands() {
            if let SyncCommand::DownloadChatMedia { chat, items } = cmd {
                queued |= chat == key && items.iter().any(|i| i.msg_id == QUOTED_PHOTO);
            }
        }
        assert!(queued, "opening the chat must download the quoted photo");

        assert!(vm.select_chat_key(&alice_key()));
        assert!(vm.quoted_messages().is_empty());
    }

    #[test]
    fn jumping_to_an_old_quoted_photo_loads_history_and_targets_its_row() {
        // More than the paging cap, so a later prepend must not unload the target again.
        let (mut vm, key) = vm_with_quoted_photo(1_100);
        assert!(vm.jump_to_quoted_message("4AB6DF47C7F56783E860", false));
        assert!(vm.loaded_message_limit > MAX_HISTORY_MESSAGES);
        assert_jumped_to_photo(&mut vm);

        vm.apply_sync_event(SyncEvent::MessagesUpdated {
            chat: key,
            prepended: 5,
            exhausted: false,
        });
        let selected = vm.selected_message().map(|m| m.msg_id.as_str());
        assert_eq!(selected, Some(QUOTED_PHOTO));
    }

    #[test]
    fn jumping_to_a_loaded_quoted_photo_keeps_the_history_limit() {
        let (mut vm, _) = vm_with_quoted_photo(20);
        assert!(vm.quoted_messages().is_empty());
        assert!(vm.jump_to_quoted_message("4AB6DF47C7F56783E860", false));
        assert_eq!(vm.loaded_message_limit, MAX_MESSAGES_QUERY);
        assert_jumped_to_photo(&mut vm);
    }

    #[test]
    fn jumping_to_an_unknown_quoted_message_says_so() {
        let (mut vm, _) = vm_with_quoted_photo(20);
        assert!(!vm.jump_to_quoted_message("", false));
        assert!(!vm.jump_to_quoted_message("never-synced", false));
        assert_eq!(
            vm.status_notice(),
            Some("Original message is older than loaded history")
        );
        assert_eq!(vm.take_scroll_to_timeline_index_pending(), None);
    }

    #[test]
    fn copy_message_text_copies_the_target_message_without_a_selection() {
        let mut vm = vm_on_alice(&[]);
        let alice = alice_key();
        assert_eq!(vm.selected_message_idx(), None);
        assert_eq!(
            vm.copyable_text_for_message(&alice, "m2").as_deref(),
            Some("Light mode contrast verified")
        );

        assert!(vm.copy_message_text(&alice, "m2"));
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some("Light mode contrast verified")
        );
        assert_eq!(vm.status_notice(), Some("Message copied"));
        assert_eq!(
            vm.selected_message_idx(),
            None,
            "copying never selects the row"
        );

        // The same id in another chat is a different message.
        let eng = ChatKey::new(Provider::Slack, "T1", "C-eng");
        assert!(vm.copyable_text_for_message(&eng, "m2").is_none());
    }

    #[test]
    fn copy_message_text_falls_back_to_the_ready_transcript_of_a_voice_note() {
        use postbox_core::MediaKind;
        use postbox_core::voice::{TranscriptRecord, TranscriptStatus};

        let mut vm = vm_on_alice(&[
            alice_message("v-placeholder", "Sent audio", Some(MediaKind::Voice)),
            alice_message("v-empty", "", Some(MediaKind::Audio)),
            alice_message("v-caption", "Listen to this", Some(MediaKind::Voice)),
        ]);
        let alice = alice_key();
        for id in ["v-placeholder", "v-empty", "v-caption"] {
            vm.m4.transcripts.insert(
                (alice.clone(), id.to_owned()),
                TranscriptStatus::Ready(TranscriptRecord {
                    media_sha256: "sha".into(),
                    language: "en".into(),
                    raw_text: format!("transcript of {id}"),
                    formatted_text: None,
                    updated_at: 1,
                }),
            );
        }

        for id in ["v-placeholder", "v-empty"] {
            assert!(vm.copy_message_text(&alice, id));
            assert_eq!(
                vm.take_pending_clipboard_text(),
                Some(format!("transcript of {id}"))
            );
            assert_eq!(vm.status_notice(), Some("Transcript copied"));
        }

        // A real caption is what the bubble shows, so it wins over the transcript.
        assert!(vm.copy_message_text(&alice, "v-caption"));
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some("Listen to this")
        );
        assert_eq!(vm.status_notice(), Some("Message copied"));

        // `Ctrl+C` on a selected voice note copies the same text as the menu.
        let ix = vm
            .messages
            .iter()
            .position(|m| m.msg_id == "v-placeholder")
            .unwrap();
        assert!(vm.select_message_index(ix));
        assert!(vm.copy_selected_message_text());
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some("transcript of v-placeholder")
        );
    }

    #[test]
    fn copy_message_text_reports_a_message_with_no_text() {
        use postbox_core::MediaKind;

        let mut vm = vm_on_alice(&[
            alice_message("photo", "", Some(MediaKind::Image)),
            alice_message("v-untranscribed", "Sent audio", Some(MediaKind::Voice)),
        ]);
        let alice = alice_key();
        for id in ["photo", "v-untranscribed", "not-loaded"] {
            assert!(vm.copyable_text_for_message(&alice, id).is_none(), "{id}");
            assert!(!vm.copy_message_text(&alice, id), "{id}");
            assert_eq!(vm.status_notice(), Some("Message has no text to copy"));
            assert!(vm.take_pending_clipboard_text().is_none());
        }

        let deleted = vm.messages.iter().position(|m| m.msg_id == "m2").unwrap();
        vm.messages[deleted].deleted = true;
        assert!(!vm.copy_message_text(&alice, "m2"));
    }

    #[test]
    fn copy_message_text_reaches_a_message_in_the_open_thread_panel() {
        let mut vm = vm_on_alice(&[]);
        let channel = ChatKey::new(Provider::Slack, "T1", "C-eng");
        let mut reply = alice_message("1700.2", "Only in the thread", None);
        reply.chat = channel.clone();
        vm.thread_panel = Some(ThreadPanelState {
            chat: channel.clone(),
            root_msg_id: "1700.1".into(),
            messages: vec![reply],
            timeline_items: vec![],
            composer_text: String::new(),
            broadcast: false,
            focus_on_broadcast: false,
            exhausted: true,
        });

        assert!(vm.copy_message_text(&channel, "1700.2"));
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some("Only in the thread")
        );
        assert_eq!(vm.selected_message_idx(), None);
    }

    #[test]
    fn copy_message_text_and_copy_message_url_clean_slack_links() {
        let mut store = seeded_store();
        let channel = ChatKey::new(Provider::Slack, "T1", "C-eng");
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
        let mut figma_msg = alice_message("1700.9", raw_figma, None);
        figma_msg.chat = channel.clone();
        store.upsert_message(&figma_msg).unwrap();

        let mut plain_msg = alice_message("1700.10", "No links here &amp; plain", None);
        plain_msg.chat = channel.clone();
        store.upsert_message(&plain_msg).unwrap();

        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        let ix = vm.chats.iter().position(|c| c.key == channel).unwrap();
        vm.select_chat_index(ix);

        assert_eq!(
            vm.first_link_for_message(&channel, "1700.9").as_deref(),
            Some(expected_url)
        );
        assert!(vm.first_link_for_message(&channel, "1700.10").is_none());

        assert!(vm.copy_message_text(&channel, "1700.9"));
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some(expected_url)
        );
        assert_eq!(vm.status_notice(), Some("Message copied"));

        assert!(vm.copy_message_url(&channel, "1700.9"));
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some(expected_url)
        );
        assert_eq!(vm.status_notice(), Some("Link copied"));

        assert!(!vm.copy_message_url(&channel, "1700.10"));
        assert_eq!(vm.status_notice(), Some("Message has no link to copy"));
        assert!(vm.take_pending_clipboard_text().is_none());

        assert!(vm.copy_message_text(&channel, "1700.10"));
        assert_eq!(
            vm.take_pending_clipboard_text().as_deref(),
            Some("No links here & plain")
        );
    }

    #[test]
    fn viewing_chat_advances_read_watermark_past_folded_reaction_last_msg_ts() {
        let mut store = seeded_store();
        let key = ChatKey::new(Provider::Signal, "signal", "signal:paul");
        store
            .upsert_account(&Account {
                provider: Provider::Signal,
                account_id: "signal".into(),
                label: "Signal".into(),
                state: "connected".into(),
                sort_order: 4,
                last_event_at: None,
            })
            .unwrap();
        // Chat last_msg_ts is 17:36:02Z (from a folded reaction) while the newest visible message
        // row is at 17:34:55Z.
        store
            .upsert_chat(
                &Chat {
                    key: key.clone(),
                    title: "Paul Pesce".into(),
                    is_group: false,
                    archived_local: false,
                    archived_remote: false,
                    pinned: false,
                    unread_count: 2,
                    last_msg_ts: "2026-12-31T17:36:02.576Z".into(),
                    last_msg_preview: String::new(),
                    avatar_hash: None,
                },
                100,
            )
            .unwrap();
        let msg = Message {
            chat: key.clone(),
            msg_id: "paul:1798738495100".into(),
            sender_id: "paul".into(),
            sender_name: "Paul Pesce".into(),
            from_me: false,
            ts: "2026-12-31T17:34:55.1Z".into(),
            body: "Nice one bravs".into(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind: None,
            mime_type: None,
            filename: None,
            file_size: None,
            reactions: Vec::new(),
            read_status: ReadStatus::None,
            deleted: false,
        };
        store.upsert_message(&msg).unwrap();

        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        assert!(vm.select_chat_key(&key));

        let reaction_ts = unix_seconds("2026-12-31T17:36:02.576Z").unwrap();
        assert_eq!(vm.read_state().get(&key).read_ts, reaction_ts);
        assert_eq!(vm.selected_chat().unwrap().unread_count, 0);
        let persisted = vm.store().load_read_state().unwrap();
        assert_eq!(persisted.get(&key).read_ts, reaction_ts);
    }
}

#[cfg(test)]
mod ram_diet_tests {
    use super::*;
    use postbox_core::{Account, Chat, Message, Provider};

    fn seed(store: &mut Store) {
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
        for (id, title, ts) in [
            ("a@s.whatsapp.net", "Alice", "2025-01-15T12:00:00Z"),
            ("b@s.whatsapp.net", "Bob", "2025-01-15T11:00:00Z"),
        ] {
            let key = ChatKey::new(Provider::Whatsapp, "main", id);
            store
                .upsert_chat(
                    &Chat {
                        key: key.clone(),
                        title: title.into(),
                        is_group: false,
                        archived_local: false,
                        archived_remote: false,
                        pinned: false,
                        unread_count: 0,
                        last_msg_ts: ts.into(),
                        last_msg_preview: "hi".into(),
                        avatar_hash: None,
                    },
                    100,
                )
                .unwrap();
            for n in 0..50 {
                store
                    .upsert_message(&Message {
                        chat: key.clone(),
                        msg_id: format!("{id}-{n}"),
                        sender_id: "u1".into(),
                        sender_name: title.into(),
                        from_me: false,
                        ts: format!("2025-01-15T12:{n:02}:00Z"),
                        body: format!("{title} message {n}"),
                        reply_to_id: None,
                        reply_broadcast: false,
                        media_kind: None,
                        mime_type: None,
                        filename: None,
                        file_size: None,
                        reactions: vec![],
                        read_status: postbox_core::ReadStatus::Read,
                        deleted: false,
                    })
                    .unwrap();
            }
        }
    }

    #[test]
    fn chat_switch_reloads_only_the_active_timeline_from_sqlite_within_5ms() {
        let mut store = Store::open_in_memory().unwrap();
        seed(&mut store);
        let mut vm =
            PostboxViewModel::new(store, postbox_keymap::Keymap::postbox_defaults(), "0.1.0");
        vm.initialize();

        assert!(vm.select_chat_index(0));
        let first_chat = vm.selected_chat().unwrap().key.clone();
        let first_msgs = vm.messages().len();
        assert_eq!(first_msgs, 50);
        assert!(vm.messages().iter().all(|m| m.chat == first_chat));

        // Switching chat replaces the vec: no multi-chat message map, no accumulation.
        let started = std::time::Instant::now();
        assert!(vm.select_chat_index(1));
        let switch_ms = started.elapsed().as_secs_f64() * 1000.0;

        let second_chat = vm.selected_chat().unwrap().key.clone();
        assert_ne!(second_chat, first_chat);
        assert_eq!(vm.messages().len(), 50);
        assert!(
            vm.messages().iter().all(|m| m.chat == second_chat),
            "only the active chat's messages may stay in RAM"
        );
        assert!(
            switch_ms < 5.0,
            "chat switch + SQLite reload took {switch_ms:.3} ms, budget is 5 ms"
        );

        // Standing memory diet: the same `shrink_memory` the idle hook calls must work here too.
        assert!(vm.shrink_store_memory().is_ok());
    }
}
