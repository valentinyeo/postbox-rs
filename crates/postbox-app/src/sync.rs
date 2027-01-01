use crate::audio_service::{
    AudioWorkerCmd, AudioWorkerHandle, LiveDictationController, persist_dictation_language_pref,
    persist_microphone_pref, persist_transcript_to_store, spawn_format_task,
    spawn_transcription_task,
};
use postbox_audio::{CohereTranscribeClient, TranscriptFormatter, VoiceTranscribeTarget};
use postbox_core::archive::{IncomingProbeMessage, PendingArchiveIntent, unix_seconds};
use postbox_core::deep_link::normalize_slack_workspace_url;
use postbox_core::outbox::{
    OutboxKind, OutboxPhase, OutboxRecord, classify_http_outcome, verify_attachment_bytes,
};
use postbox_core::read::{PendingReadEntry, select_read_message_id};
use postbox_core::views::{
    canonical_ts_sort_key, format_account_label, resolve_slack_workspace_name,
};
use postbox_core::{Account, ChatKey, MediaKind, Message, Provider, ReadStatus};
use postbox_hub::{
    ArchiveOutcome, AvatarFetchState, Endpoint, EventStream, HubChat, HubClient, HubError,
    HubMessage, MAX_ROWS, OLDER_PAGE_LIMIT, SendFileRequest, SendReply, SseEvent, SseParser,
    SseReconnectState, extract_hub_error_detail, is_real_message, read_message_id,
    send_failure_reason, should_run_safety_poll,
};
use postbox_media::MEDIA_EVICTION_DAYS;
use postbox_media::age::{evict_expired_media_cache, format_utc_rfc3339};
use postbox_media::avatar::{
    AvatarCacheLookup, SlackEmojiIndex, commit_avatar_fetch_result,
    commit_workspace_icon_fetch_result, default_wacli_remote_avatars_dir,
    fetch_or_load_slack_emoji_media, resolve_avatar_cache_or_seed, resolve_workspace_icon_cache,
    slack_emoji_media_path,
};
use postbox_media::drain::{
    BACKGROUND_MEDIA_LIMIT, CachedDownloadResult, DownloadOutcome, MAX_BACKGROUND_READ_FAILURES,
    MediaDownloadSpec, MediaDownloader, MediaDrainTracker, MediaItemStatus, atomic_write_file,
    background_chat_due, background_may_start, effective_cached_mime, is_downloadable_message,
    is_oversized, media_cache_key,
};
use postbox_media::emoji::same_emoji;
use postbox_media::giphy::{
    GIPHY_DEFAULT_LIMIT, GIPHY_MSG_NEEDS_KEY, GiphyClient, giphy_error_message,
};
use postbox_media::mrkdwn::reaction_display_emoji;
use postbox_media::unfurl::{ClassifiedUrl, UnfurlCard, UnfurlService};
use postbox_platform::{AudioBackend, FormatProviderConfig, NativePlatform, VideoBackend};
use postbox_store::{MediaCacheEntry, PendingArchiveRow, Store, WipedMediaArtifacts};
use postbox_ui::{
    HubConnectionStatus, MediaDownloadTarget, SyncCommand, SyncEvent, SyncWorkerHandle,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};

/// Giphy preview downloads in flight at once.
const GIPHY_PREVIEW_CONCURRENCY: usize = 6;

/// Cancels the request in `slot` when it belongs to `generation`; `0` matches any generation.
fn cancel_giphy_request(slot: &mut Option<(u64, watch::Sender<bool>)>, generation: u64) {
    let matching = slot.take_if(|(current, _)| generation == 0 || *current == generation);
    if let Some((_, cancel_tx)) = matching {
        let _ = cancel_tx.send(true);
    }
}

/// Reports every `(index, gif_id, url)` preview as it becomes available: files already on disk
/// first, then the rest downloaded side by side.
async fn fetch_giphy_previews(
    giphy: GiphyClient,
    event_tx: async_channel::Sender<SyncEvent>,
    preview_dir: PathBuf,
    generation: u64,
    previews: Vec<(usize, String, String)>,
    cancel_rx: watch::Receiver<bool>,
) {
    let mut missing = Vec::new();
    for (index, gif_id, url) in previews {
        let path = preview_dir.join(format!("{gif_id}.gif"));
        if std::fs::metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
            let ready = SyncEvent::GiphyPreviewReady {
                generation,
                index,
                path,
            };
            let _ = event_tx.send(ready).await;
        } else {
            missing.push((index, gif_id, url, path));
        }
    }
    let permits = Arc::new(tokio::sync::Semaphore::new(GIPHY_PREVIEW_CONCURRENCY));
    let mut downloads = tokio::task::JoinSet::new();
    for (index, gif_id, url, path) in missing {
        let giphy = giphy.clone();
        let event_tx = event_tx.clone();
        let permits = Arc::clone(&permits);
        let mut cancel_rx = cancel_rx.clone();
        downloads.spawn(async move {
            let Ok(_permit) = permits.acquire_owned().await else {
                return;
            };
            let downloaded = giphy
                .download_gif(&gif_id, &url, true, &mut cancel_rx)
                .await;
            let Ok(bytes) = downloaded else {
                return;
            };
            if atomic_write_file(&path, &bytes).is_ok() {
                let ready = SyncEvent::GiphyPreviewReady {
                    generation,
                    index,
                    path,
                };
                let _ = event_tx.send(ready).await;
            }
        });
    }
    while downloads.join_next().await.is_some() {}
}

pub(crate) fn normalize_confirmed_msg_id(
    chat: &ChatKey,
    raw_msg_id: &str,
    client_id: &str,
) -> String {
    if raw_msg_id.is_empty() {
        return client_id.to_owned();
    }
    if chat.provider == Provider::Whatsapp && !raw_msg_id.contains(':') {
        let prefix = chat
            .id
            .split_once(':')
            .map(|(p, _)| p)
            .filter(|p| !p.is_empty())
            .unwrap_or(chat.account.as_str());
        if !prefix.is_empty() {
            return format!("{prefix}:{raw_msg_id}");
        }
    }
    raw_msg_id.to_owned()
}

/// The name shown for whoever sent a reaction row. Your own rows can carry a phone number, a
/// UUID or `"me"`, so they are always `"You"`.
fn reaction_sender_label(msg: &HubMessage) -> Option<String> {
    if msg.from_me {
        return Some("You".to_owned());
    }
    let name = msg.sender_name.trim();
    let raw = if name.is_empty() {
        msg.sender_id.trim()
    } else {
        name
    };
    let label = ["@s.whatsapp.net", "@lid", "@c.us", "@g.us"]
        .into_iter()
        .find_map(|suffix| raw.strip_suffix(suffix))
        .unwrap_or(raw);
    (!label.is_empty()).then(|| label.to_owned())
}

pub(crate) fn fold_hub_messages_and_reactions(
    hub_msgs: &[HubMessage],
    chat: &ChatKey,
    is_group: bool,
) -> (
    Vec<Message>,
    Vec<String>,
    BTreeMap<String, Vec<postbox_core::Reaction>>,
) {
    let mut core_msgs = Vec::new();
    let mut reaction_rows = Vec::new();
    let mut reaction_row_ids = Vec::new();
    for msg in hub_msgs {
        if !msg.reaction_to_id.is_empty() {
            reaction_row_ids.push(msg.msg_id.clone());
            reaction_rows.push(msg);
        } else if is_real_message(msg) {
            core_msgs.push(msg.to_core_message(chat, is_group));
        }
    }

    reaction_rows.sort_by_key(|m| (m.ts.as_str(), m.msg_id.as_str()));
    // Slack lets one person hold several reactions on a message, so each emoji is its own slot
    // there. The other providers keep one reaction per person.
    let slack = chat.provider == Provider::Slack;
    let mut active: BTreeMap<(&str, &str, &str), _> = BTreeMap::new();
    // Messages with rows of your own: those rows, not the inline counts, say what is yours.
    let mut your_rows: HashSet<&str> = HashSet::new();
    let mut reactions_by_target_id: BTreeMap<String, Vec<postbox_core::Reaction>> = BTreeMap::new();
    for msg in reaction_rows {
        let target_id = msg.reaction_to_id.as_str();
        let sender_key = if msg.from_me {
            "__me__"
        } else if !msg.sender_id.is_empty() {
            msg.sender_id.as_str()
        } else {
            msg.msg_id.as_str()
        };
        // Keep empty targets so an unreact also clears reactions on cached parents.
        reactions_by_target_id
            .entry(target_id.to_owned())
            .or_default();
        if msg.from_me {
            your_rows.insert(target_id);
        }
        let emoji = msg.reaction_emoji.trim();
        if emoji.is_empty() {
            active.retain(|&(target, sender, _), _| target != target_id || sender != sender_key);
        } else {
            let slot = if slack { emoji } else { "" };
            active.insert(
                (target_id, sender_key, slot),
                (emoji.to_owned(), msg.from_me, reaction_sender_label(msg)),
            );
        }
    }
    for ((target_id, _, _), (emoji, from_me, sender)) in active {
        let reactions = reactions_by_target_id
            .entry(target_id.to_owned())
            .or_default();
        if let Some(reaction) = reactions.iter_mut().find(|r| r.emoji == emoji) {
            reaction.count += 1;
            reaction.from_me |= from_me;
            if let Some(sender) = sender
                && !reaction.senders.contains(&sender)
            {
                reaction.senders.push(sender);
            }
        } else {
            reactions.push(postbox_core::Reaction {
                emoji,
                count: 1,
                from_me,
                senders: sender.into_iter().collect(),
            });
        }
    }
    for reactions in reactions_by_target_id.values_mut() {
        reactions.sort_by(|a, b| a.emoji.cmp(&b.emoji));
        for reaction in reactions {
            reaction
                .senders
                .sort_by_cached_key(|s| (s != "You", s.to_ascii_lowercase(), s.clone()));
        }
    }
    for msg in &mut core_msgs {
        if let Some(reactions) = reactions_by_target_id.remove(&msg.msg_id) {
            let yours_folded = your_rows.contains(msg.msg_id.as_str());
            msg.reactions = if slack {
                merge_slack_reactions(&msg.reactions, reactions, yours_folded)
            } else {
                reactions
            };
        }
    }
    (core_msgs, reaction_row_ids, reactions_by_target_id)
}

/// Per-user Slack rows can name an emoji by shortcode where the inline chip has the glyph.
fn same_slack_reaction(a: &str, b: &str) -> bool {
    a == b || same_emoji(&reaction_display_emoji(a), &reaction_display_emoji(b))
}

/// Slack supplies both inline counts (with your own `from_me`) and per-user rows for the same
/// reactions. Each chip keeps the larger count, so nothing is counted twice. Your highlight
/// comes from the inline chips only until rows of your own arrive (`yours_folded`): after
/// that, an inline chip that still counts you on an emoji they do not is from before you
/// took it off. Reactor names come from the per-user rows; inline chips carry none.
fn merge_slack_reactions(
    inline: &[postbox_core::Reaction],
    folded: Vec<postbox_core::Reaction>,
    yours_folded: bool,
) -> Vec<postbox_core::Reaction> {
    let mut merged = folded;
    for chip in inline {
        let slot = merged
            .iter_mut()
            .find(|r| same_slack_reaction(&r.emoji, &chip.emoji));
        let folded_mine = slot.as_ref().is_some_and(|r| r.from_me);
        let stale_you = yours_folded && chip.from_me && !folded_mine;
        let count = if stale_you {
            chip.count.saturating_sub(1)
        } else {
            chip.count
        };
        let from_me = chip.from_me && !stale_you;
        if let Some(slot) = slot {
            slot.emoji.clone_from(&chip.emoji);
            slot.count = slot.count.max(count);
            slot.from_me |= from_me;
            if stale_you {
                slot.senders.retain(|s| s != "You");
            }
            if slot.from_me && !slot.senders.iter().any(|s| s == "You") {
                slot.senders.insert(0, "You".to_owned());
            }
        } else if count > 0 {
            merged.push(postbox_core::Reaction {
                emoji: chip.emoji.clone(),
                count,
                from_me,
                senders: if from_me {
                    vec!["You".to_owned()]
                } else {
                    Vec::new()
                },
            });
        }
    }
    merged.sort_by(|a, b| a.emoji.cmp(&b.emoji));
    merged
}

pub(crate) fn sse_event_provider(ev: &SseEvent) -> Option<Provider> {
    if ev.chat.starts_with("slack:") {
        Some(Provider::Slack)
    } else if ev.chat.starts_with("telegram:") {
        Some(Provider::Telegram)
    } else if ev.chat.starts_with("signal:") {
        Some(Provider::Signal)
    } else if ev.chat.starts_with("sms:") {
        Some(Provider::Sms)
    } else if !ev.account.is_empty()
        || [
            "@s.whatsapp.net",
            "@g.us",
            "@lid",
            "@broadcast",
            "@newsletter",
            "@c.us",
        ]
        .iter()
        .any(|suffix| ev.chat.ends_with(suffix))
    {
        Some(Provider::Whatsapp)
    } else {
        None
    }
}

pub(crate) fn sse_batch_target_provider(events: &[SseEvent]) -> Option<Provider> {
    if events.iter().any(|e| e.kind == "reset") {
        return None;
    }
    let provider = sse_event_provider(events.first()?)?;
    events
        .iter()
        .all(|e| sse_event_provider(e) == Some(provider))
        .then_some(provider)
}

pub(crate) fn sse_batch_hits_open_chat(events: &[SseEvent], open_chat: &ChatKey) -> bool {
    events.iter().any(|e| {
        e.kind != "reset"
            && !e.chat.is_empty()
            && (e.chat == open_chat.id
                || (open_chat.provider == Provider::Whatsapp
                    && (e.account.is_empty() || e.account == open_chat.account)
                    && (postbox_hub::lid_alias(&e.chat, &open_chat.id)
                        || postbox_hub::lid_alias(&open_chat.id, &e.chat))))
    })
}

const MAX_PREFETCH_CHATS: usize = 4;
/// How often expired messages are wiped locally, with or without a Hub connection.
const EXPIRY_SWEEP_INTERVAL: Duration = Duration::from_secs(30);
/// How often chats with a self-destruct timer are compared with Telegram again.
const TELEGRAM_RECONCILE_INTERVAL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub enum StoreLocation {
    File(PathBuf),
    SharedMemory(String),
}

impl StoreLocation {
    pub fn open(&self) -> Result<Store, postbox_store::StoreError> {
        match self {
            Self::File(path) => Store::open(path),
            Self::SharedMemory(name) => Store::open_shared_memory(name),
        }
    }
}

/// Hub media cache root (video thumbnails live beside the downloaded videos).
fn data_dir_hub_media(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("hub-media")
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Deletes the files behind wiped messages. Files that are already gone are fine.
fn unlink_wiped_media(hub_media_dir: &Path, artifacts: &WipedMediaArtifacts) {
    let mut paths = Vec::new();
    for rel in &artifacts.rel_paths {
        let path = hub_media_dir.join(rel);
        paths.push(postbox_media::mp4_alias_path(&path));
        paths.push(path);
    }
    for sha in &artifacts.orphaned_video_sha256s {
        paths.push(hub_media_dir.join(postbox_media::video_thumbnail_rel_path(sha)));
        paths.push(hub_media_dir.join(postbox_media::video_thumbnail_meta_rel_path(sha)));
    }
    for path in paths {
        if let Err(err) = std::fs::remove_file(&path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("could not delete wiped media: {}", err.kind());
        }
    }
}

/// When a message self-destructs. A Telegram message without its own timer takes the chat's.
fn message_expires_at(chat: &ChatKey, msg: &HubMessage, chat_ttl: u32) -> Option<i64> {
    let ttl = if msg.ttl_period > 0 {
        msg.ttl_period
    } else if chat.provider == Provider::Telegram {
        chat_ttl
    } else {
        0
    };
    if ttl == 0 {
        return None;
    }
    Some(unix_seconds(&msg.ts)?.saturating_add(i64::from(ttl)))
}

fn now_epoch_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Spawns the dedicated background OS thread owning a single-threaded Tokio runtime for live
/// Hub HTTP/2 + SSE sync, durable SQLite outbox delivery, pending mark-read, archive batching,
/// media auto-downloading, avatars/Slack emoji, link unfurls, and cancellable Giphy searches.
#[allow(clippy::too_many_arguments)]
pub fn spawn_sync_engine(
    endpoint: Endpoint,
    token: String,
    store_loc: StoreLocation,
    data_dir: PathBuf,
    giphy_api_key: Option<String>,
    voice_target: Option<VoiceTranscribeTarget>,
    format_provider: Option<FormatProviderConfig>,
    audio_backend: Arc<dyn AudioBackend>,
    worker: SyncWorkerHandle,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("postbox-hub-sync".to_owned())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = worker.event_tx.try_send(SyncEvent::StatusChanged(
                        HubConnectionStatus::Error {
                            url: Some(endpoint.base_url()),
                            message: format!("Failed to initialize async runtime: {err}"),
                        },
                    ));
                    return;
                }
            };
            rt.block_on(async move {
                let mut store = match store_loc.open() {
                    Ok(s) => s,
                    Err(err) => {
                        let _ = worker.event_tx.try_send(SyncEvent::StatusChanged(
                            HubConnectionStatus::Error {
                                url: Some(endpoint.base_url()),
                                message: format!("Failed to open local store for sync: {err}"),
                            },
                        ));
                        return;
                    }
                };

                // Startup 14-day media disk + SQLite cache eviction (`main.zig:7986-8039`).
                let hub_media_dir = data_dir.join("hub-media");
                let _ = evict_expired_media_cache(
                    &store,
                    &hub_media_dir,
                    now_epoch_secs(),
                    MEDIA_EVICTION_DAYS,
                );

                // SendQueue.tla startup crash recovery: any `uncertain` rows from a prior crash
                // become `held` + `ambiguous = true` and NEVER auto-resend.
                if let Ok(recovered) = store.recover_uncertain_on_startup() {
                    for rec in recovered {
                        let _ = worker.event_tx.try_send(SyncEvent::OutboxUpdated {
                            chat: rec.chat,
                            notice: Some(
                                "Previous send unconfirmed after restart — click to retry".into(),
                            ),
                        });
                    }
                }

                let client = match HubClient::new(endpoint.clone(), token) {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = worker.event_tx.try_send(SyncEvent::StatusChanged(
                            HubConnectionStatus::Error {
                                url: Some(endpoint.base_url()),
                                message: format!("Invalid Hub credentials: {err}"),
                            },
                        ));
                        return;
                    }
                };

                let mut engine = SyncEngine::with_m4(
                    client,
                    store,
                    worker,
                    data_dir,
                    giphy_api_key,
                    voice_target,
                    format_provider,
                    audio_backend,
                );
                // Milestone 6: warm the video thumbnail cache off the UI thread as soon as a
                // video finishes auto-downloading.
                engine.store_loc = Some(store_loc);
                engine.run().await;
            });
        })
        .expect("spawn postbox-hub-sync thread")
}

enum BackgroundTaskResult {
    MessageDeleted {
        chat: ChatKey,
        msg_id: String,
        result: Result<(), HubError>,
    },
    ReactionDone {
        chat: ChatKey,
        msg_id: String,
        emoji: String,
        remove: bool,
        result: Result<SendReply, HubError>,
    },
    OutboxSendDone {
        claimed: OutboxRecord,
        send_res: Result<SendReply, HubError>,
    },
    OutboxAttachmentUnavailable {
        claimed: OutboxRecord,
        notice: &'static str,
    },
    MarkReadDone {
        item: PendingReadEntry,
        result: Result<(), HubError>,
    },
    ArchiveBatchDone {
        rows: Vec<PendingArchiveRow>,
        results: Vec<bool>,
    },
    WorkspaceIconFetched {
        team: String,
        outcome: Result<Option<Vec<u8>>, HubError>,
    },
    SlackEmojiIndexFetched {
        team: String,
        index: Option<SlackEmojiIndex>,
    },
    SlackEmojiMediaFetched {
        team: String,
        name: String,
        result: Result<Option<PathBuf>, postbox_media::MediaError>,
    },
    MessagesFetched {
        chat: ChatKey,
        limit: usize,
        before: Option<String>,
        result: Result<Vec<HubMessage>, HubError>,
    },
    ChatsFetched {
        reset: bool,
        result: Result<Vec<HubChat>, HubError>,
    },
    ArchiveProbed {
        chat: ChatKey,
        row_ts: String,
        result: Result<Vec<HubMessage>, HubError>,
    },
    AvatarFetched {
        chat: ChatKey,
        outcome: Result<AvatarFetchState, HubError>,
    },
    MediaDownloadDone {
        chat: ChatKey,
        target: MediaDownloadTarget,
        automatic: bool,
        is_background: bool,
        result: Result<CachedDownloadResult, postbox_media::MediaError>,
    },
    UnfurlDone {
        target: ClassifiedUrl,
        card: Option<UnfurlCard>,
    },
    BackgroundChatMessagesFetched {
        chat: ChatKey,
        last_msg_ts: String,
        is_group: bool,
        result: Result<Vec<postbox_hub::HubMessage>, HubError>,
    },
}

struct SyncEngine {
    client: Arc<HubClient>,
    store: Store,
    worker: SyncWorkerHandle,
    open_chat: Option<ChatKey>,
    sse_parser: SseParser,
    reconnect: SseReconnectState,
    last_sync_mono: Instant,
    last_sync_wall: i64,
    started_at: Instant,
    #[cfg(test)]
    test_clock_offset_ms: u64,
    data_dir: PathBuf,
    downloader: Arc<MediaDownloader>,
    drain_tracker: MediaDrainTracker,
    unfurl_service: Option<Arc<UnfurlService>>,
    giphy_client: Option<GiphyClient>,
    giphy_api_key: Option<String>,
    /// Running search and its preview downloads.
    giphy_search_cancel_tx: Option<(u64, watch::Sender<bool>)>,
    /// Running download of the clicked tile. Separate, so a click never stops the previews.
    giphy_download_cancel_tx: Option<(u64, watch::Sender<bool>)>,
    slack_emoji_cache: HashMap<String, SlackEmojiIndex>,
    workspace_icon_in_flight: HashSet<String>,
    slack_emoji_index_in_flight: HashSet<String>,
    slack_emoji_media_in_flight: HashSet<(String, String)>,
    outbox_in_flight: bool,
    mark_read_in_flight: bool,
    archive_in_flight: bool,
    avatar_sem: Arc<tokio::sync::Semaphore>,
    avatar_in_flight: HashSet<ChatKey>,
    messages_in_flight: HashSet<(ChatKey, Option<String>)>,
    messages_refetch_queued: HashMap<(ChatKey, Option<String>), usize>,
    messages_prefetch_pending: VecDeque<ChatKey>,
    /// Chats waiting for a reconcile fetch. They run one at a time, after every prefetch, so
    /// slow Telegram calls never hold up new messages.
    telegram_reconcile_pending: VecDeque<ChatKey>,
    /// Telegram chats compared with Telegram's own history since the app started.
    reconciled_telegram_once: HashSet<ChatKey>,
    last_telegram_reconcile: Option<Instant>,
    next_expiry_sweep: tokio::time::Instant,
    pending_sse_messages: Vec<SseEvent>,
    chats_in_flight: bool,
    chats_refresh_queued: Option<bool>,
    probes_in_flight: HashSet<ChatKey>,
    probe_sem: Arc<tokio::sync::Semaphore>,
    background_swept_chats: HashMap<ChatKey, String>,
    bg_tx: mpsc::UnboundedSender<BackgroundTaskResult>,
    bg_rx: mpsc::UnboundedReceiver<BackgroundTaskResult>,
    retry_targets: HashMap<String, (ChatKey, MediaDownloadTarget)>,
    pending_gone_events: Vec<(ChatKey, String)>,
    open_media_in_flight: usize,
    bg_media_in_flight: usize,
    bg_fetch_in_flight: HashSet<ChatKey>,
    bg_read_failures: HashMap<ChatKey, (String, u8)>,
    bg_burst_started_ms: u64,
    bg_burst_files_started: usize,
    bg_drain_pending: bool,
    voice_target: Arc<std::sync::Mutex<Option<VoiceTranscribeTarget>>>,
    cohere_client: CohereTranscribeClient,
    format_provider: Option<FormatProviderConfig>,
    formatter: TranscriptFormatter,
    audio_worker: AudioWorkerHandle,
    dictation_controller: LiveDictationController,
    /// Milestone 6: Media Foundation + Intel Arc DXVA thumbnail extraction for downloaded videos.
    video_backend: Arc<dyn VideoBackend>,
    video_thumb_cache: postbox_media::VideoThumbnailCache,
    /// Store location, so the off-thread thumbnail job can open its own SQLite connection.
    store_loc: Option<StoreLocation>,
}

impl Drop for SyncEngine {
    fn drop(&mut self) {
        self.dictation_controller.shutdown();
        self.audio_worker.send(AudioWorkerCmd::Shutdown);
    }
}

impl SyncEngine {
    #[cfg(test)]
    fn new(client: HubClient, store: Store, worker: SyncWorkerHandle) -> Self {
        let data_dir = std::env::temp_dir().join("postbox-sync-test");
        Self::with_m3(client, store, worker, data_dir, None)
    }

    #[cfg(test)]
    fn with_m3(
        client: HubClient,
        store: Store,
        worker: SyncWorkerHandle,
        data_dir: PathBuf,
        giphy_api_key: Option<String>,
    ) -> Self {
        Self::with_m4(
            client,
            store,
            worker,
            data_dir,
            giphy_api_key,
            None,
            None,
            Arc::new(NativePlatform::default()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_m4(
        client: HubClient,
        store: Store,
        worker: SyncWorkerHandle,
        data_dir: PathBuf,
        giphy_api_key: Option<String>,
        voice_target: Option<VoiceTranscribeTarget>,
        format_provider: Option<FormatProviderConfig>,
        audio_backend: Arc<dyn AudioBackend>,
    ) -> Self {
        let data_dir_hint = data_dir.clone();
        let downloader = Arc::new(MediaDownloader::new(data_dir.join("hub-media")));
        let unfurl_service = UnfurlService::new(data_dir.join("link-previews"))
            .ok()
            .map(Arc::new);
        let giphy_client = GiphyClient::new().ok();
        let (bg_tx, bg_rx) = mpsc::unbounded_channel();
        let audio_worker =
            AudioWorkerHandle::spawn(Arc::clone(&audio_backend), worker.event_tx.clone());
        let voice_target = Arc::new(std::sync::Mutex::new(voice_target));
        let dictation_controller = LiveDictationController::new(
            audio_backend,
            Arc::clone(&voice_target),
            worker.event_tx.clone(),
        );
        let now = Instant::now();
        Self {
            client: Arc::new(client),
            store,
            worker,
            open_chat: None,
            sse_parser: SseParser::new(),
            reconnect: SseReconnectState::new(),
            last_sync_mono: now,
            last_sync_wall: now_epoch_secs(),
            started_at: now,
            #[cfg(test)]
            test_clock_offset_ms: 0,
            data_dir,
            downloader,
            drain_tracker: MediaDrainTracker::new(),
            unfurl_service,
            giphy_client,
            giphy_api_key,
            giphy_search_cancel_tx: None,
            giphy_download_cancel_tx: None,
            slack_emoji_cache: HashMap::new(),
            workspace_icon_in_flight: HashSet::new(),
            slack_emoji_index_in_flight: HashSet::new(),
            slack_emoji_media_in_flight: HashSet::new(),
            outbox_in_flight: false,
            mark_read_in_flight: false,
            archive_in_flight: false,
            avatar_sem: Arc::new(tokio::sync::Semaphore::new(4)),
            avatar_in_flight: HashSet::new(),
            messages_in_flight: HashSet::new(),
            messages_refetch_queued: HashMap::new(),
            messages_prefetch_pending: VecDeque::new(),
            telegram_reconcile_pending: VecDeque::new(),
            reconciled_telegram_once: HashSet::new(),
            last_telegram_reconcile: None,
            next_expiry_sweep: tokio::time::Instant::now() + EXPIRY_SWEEP_INTERVAL,
            pending_sse_messages: Vec::new(),
            chats_in_flight: false,
            chats_refresh_queued: None,
            probes_in_flight: HashSet::new(),
            probe_sem: Arc::new(tokio::sync::Semaphore::new(MAX_PREFETCH_CHATS)),
            background_swept_chats: HashMap::new(),
            bg_tx,
            bg_rx,
            retry_targets: HashMap::new(),
            pending_gone_events: Vec::new(),
            open_media_in_flight: 0,
            bg_media_in_flight: 0,
            bg_fetch_in_flight: HashSet::new(),
            bg_read_failures: HashMap::new(),
            bg_burst_started_ms: 0,
            bg_burst_files_started: 0,
            bg_drain_pending: false,
            voice_target,
            cohere_client: CohereTranscribeClient::new(),
            format_provider,
            formatter: TranscriptFormatter::new(),
            audio_worker,
            dictation_controller,
            video_backend: Arc::new(NativePlatform::default()),
            video_thumb_cache: postbox_media::VideoThumbnailCache::new(data_dir_hub_media(
                &data_dir_hint,
            )),
            store_loc: None,
        }
    }

    /// Extracts and caches one video thumbnail after a download completed, on the blocking pool
    /// so the sync loop never stalls and the UI thread never decodes a video.
    fn schedule_video_thumbnail(&self, path: &std::path::Path, mime_type: &str, sha256: &str) {
        if !postbox_media::is_video_mime(mime_type) || sha256.is_empty() {
            return;
        }
        let Some(store_loc) = self.store_loc.clone() else {
            return;
        };
        let backend = Arc::clone(&self.video_backend);
        let cache = self.video_thumb_cache.clone();
        let path = path.to_path_buf();
        let sha = sha256.to_owned();
        tokio::task::spawn_blocking(move || {
            let Ok(store) = store_loc.open() else {
                return;
            };
            let _ = cache.ensure(&store, backend.as_ref(), &sha, &path);
        });
    }

    fn now_media_ms(&self) -> u64 {
        let base = self.started_at.elapsed().as_millis() as u64;
        #[cfg(test)]
        {
            base.saturating_add(self.test_clock_offset_ms)
        }
        #[cfg(not(test))]
        {
            base
        }
    }

    fn next_media_wake_duration(&self) -> Option<Duration> {
        let now_ms = self.now_media_ms();
        let earliest = [
            self.drain_tracker.next_retry_due_ms(),
            self.drain_tracker.next_gone_flush_due_ms(),
        ]
        .into_iter()
        .flatten()
        .min()?;
        Some(Duration::from_millis(earliest.saturating_sub(now_ms)))
    }

    fn emit(&self, ev: SyncEvent) {
        let _ = self.worker.event_tx.try_send(ev);
    }

    /// Wipes every message whose self-destruct timer has run out: rows, search index and files.
    fn run_expired_message_purge(&mut self) {
        self.next_expiry_sweep = tokio::time::Instant::now() + EXPIRY_SWEEP_INTERVAL;
        let Ok((chats, artifacts)) = self
            .store
            .purge_expired_messages(now_epoch_secs(), media_cache_key)
        else {
            return;
        };
        unlink_wiped_media(self.downloader.cache_dir(), &artifacts);
        if chats.is_empty() {
            return;
        }
        for chat in chats {
            self.emit(SyncEvent::MessagesUpdated {
                chat,
                prepended: 0,
                exhausted: false,
            });
        }
        self.emit(SyncEvent::ChatsUpdated { reset: false });
    }

    /// Queues a fetch of the newest page for Telegram chats whose cache may hold messages
    /// Telegram has deleted: every cached chat once per app start, then chats with a timer.
    /// `commit_fetched_messages` does the comparing. A failed chat is retried next round.
    fn reconcile_telegram_chats(&mut self) {
        if self
            .last_telegram_reconcile
            .is_some_and(|last| last.elapsed() < TELEGRAM_RECONCILE_INTERVAL)
        {
            return;
        }
        let Ok(chats) = self.store.list_telegram_chats_for_reconcile() else {
            return;
        };
        self.last_telegram_reconcile = Some(Instant::now());
        for (chat, ttl_period, has_cached_messages) in chats {
            let first_pass = has_cached_messages && !self.reconciled_telegram_once.contains(&chat);
            let in_flight = self.messages_in_flight.contains(&(chat.clone(), None));
            let queued = self.telegram_reconcile_pending.contains(&chat);
            if (first_pass || ttl_period > 0) && !in_flight && !queued {
                self.telegram_reconcile_pending.push_back(chat);
            }
        }
        self.start_pending_message_prefetches();
    }

    async fn run(&mut self) {
        self.run_expired_message_purge();
        let url = self.client.endpoint().base_url();
        self.emit(SyncEvent::StatusChanged(HubConnectionStatus::Connecting {
            url: url.clone(),
        }));

        // Initial baseline chats fetch + drain any pending queues.
        if let Err(err) = self.sync_chats(true).await
            && Self::is_fatal_auth(&err)
        {
            self.emit_auth_error(&url);
            if !self.wait_for_restart_or_shutdown().await {
                return;
            }
        }
        self.kick_outbox();
        self.kick_pending_reads();
        self.kick_pending_archives();

        loop {
            self.sse_parser.clear_buffer();
            let connect_res = self
                .client
                .connect_events(self.sse_parser.last_event_id())
                .await;

            match connect_res {
                Ok(resp) => {
                    self.reconnect.on_connected();
                    self.emit(SyncEvent::StatusChanged(HubConnectionStatus::Connected {
                        url: url.clone(),
                        last_event_id: self.sse_parser.last_event_id_u64(),
                    }));
                    // Synthetic reset on connect (`main.zig:25085-25142`).
                    self.spawn_chats_fetch(true, None);
                    if let Some(chat) = self.open_chat.clone() {
                        self.spawn_chat_messages_fetch(&chat, OLDER_PAGE_LIMIT, None, true);
                    }

                    let outcome = self.drive_sse_stream(resp).await;
                    match outcome {
                        StreamExit::Shutdown => return,
                        StreamExit::RestartRequested => {
                            self.reconnect.on_connected();
                            continue;
                        }
                        StreamExit::CleanEof => {
                            let wait_ms = self.reconnect.on_clean_eof();
                            self.emit(SyncEvent::StatusChanged(
                                HubConnectionStatus::Reconnecting {
                                    url: url.clone(),
                                    attempt: 1,
                                    retry_in_secs: (wait_ms / 1_000).max(1),
                                    last_error: "stream closed".to_owned(),
                                },
                            ));
                            if !self
                                .sleep_interruptible(Duration::from_millis(wait_ms))
                                .await
                            {
                                return;
                            }
                        }
                        StreamExit::Error(err_msg) => {
                            let wait_ms = self.reconnect.on_error();
                            self.emit(SyncEvent::StatusChanged(
                                HubConnectionStatus::Reconnecting {
                                    url: url.clone(),
                                    attempt: self.reconnect.failures(),
                                    retry_in_secs: (wait_ms / 1_000).max(1),
                                    last_error: err_msg,
                                },
                            ));
                            if !self
                                .sleep_interruptible(Duration::from_millis(wait_ms))
                                .await
                            {
                                return;
                            }
                        }
                    }
                }
                Err(err) if Self::is_fatal_auth(&err) => {
                    self.emit_auth_error(&url);
                    if !self.wait_for_restart_or_shutdown().await {
                        return;
                    }
                }
                Err(err) => {
                    let wait_ms = self.reconnect.on_error();
                    self.emit(SyncEvent::StatusChanged(
                        HubConnectionStatus::Reconnecting {
                            url: url.clone(),
                            attempt: self.reconnect.failures(),
                            retry_in_secs: (wait_ms / 1_000).max(1),
                            last_error: err.to_string(),
                        },
                    ));
                    if !self
                        .sleep_interruptible(Duration::from_millis(wait_ms))
                        .await
                    {
                        return;
                    }
                }
            }
        }
    }

    fn is_fatal_auth(err: &HubError) -> bool {
        matches!(
            err,
            HubError::HttpStatus {
                status: 401 | 403,
                ..
            }
        )
    }

    fn emit_auth_error(&self, url: &str) {
        self.emit(SyncEvent::StatusChanged(HubConnectionStatus::Error {
            url: Some(url.to_owned()),
            message:
                "Hub rejected credentials (HTTP 401/403). Check POSTBOX_HUB_TOKEN / WAZIG_HUB_TOKEN."
                    .to_owned(),
        }));
    }

    async fn wait_for_restart_or_shutdown(&mut self) -> bool {
        loop {
            tokio::select! {
                cmd = self.worker.cmd_rx.recv() => {
                    match cmd {
                        Ok(SyncCommand::Shutdown) | Err(_) => return false,
                        Ok(SyncCommand::RestartLiveSync) => return true,
                        Ok(other) => {
                            self.handle_command(other);
                        }
                    }
                }
                Some(bg) = self.bg_rx.recv() => {
                    self.handle_bg_result(bg);
                }
                _ = tokio::time::sleep_until(self.next_expiry_sweep) => {
                    self.run_expired_message_purge();
                }
            }
        }
    }

    async fn sleep_interruptible(&mut self, dur: Duration) -> bool {
        let sleep = tokio::time::sleep(dur);
        tokio::pin!(sleep);
        loop {
            let media_wake_opt = self.next_media_wake_duration();
            let media_sleep = async {
                match media_wake_opt {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(media_sleep);

            tokio::select! {
                _ = &mut sleep => return true,
                cmd = self.worker.cmd_rx.recv() => {
                    match cmd {
                        Ok(SyncCommand::Shutdown) | Err(_) => return false,
                        Ok(SyncCommand::RestartLiveSync) => return true,
                        Ok(other) => {
                            self.handle_command(other);
                        }
                    }
                }
                Some(bg) = self.bg_rx.recv() => {
                    self.handle_bg_result(bg);
                }
                _ = tokio::time::sleep_until(self.next_expiry_sweep) => {
                    self.run_expired_message_purge();
                }
                _ = &mut media_sleep => {
                    self.process_media_timers();
                }
            }
        }
    }

    async fn drive_sse_stream(&mut self, mut stream: EventStream) -> StreamExit {
        let mut safety_interval = tokio::time::interval(Duration::from_secs(10));
        safety_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            let outbox_sleep_dur = self.next_outbox_sleep_duration();
            let outbox_sleep = tokio::time::sleep(outbox_sleep_dur);
            tokio::pin!(outbox_sleep);

            let media_wake_opt = self.next_media_wake_duration();
            let media_sleep = async {
                match media_wake_opt {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(media_sleep);

            tokio::select! {
                chunk_opt = stream.next_chunk() => {
                    match chunk_opt {
                        Some(Ok(chunk)) => {
                            match self.sse_parser.push_bytes(&chunk) {
                                Ok(events) if !events.is_empty() => {
                                    let is_reset = events.iter().any(|e| e.kind == "reset");
                                    if is_reset {
                                        if let Some(chat) = self.open_chat.clone() {
                                            self.spawn_chat_messages_fetch(&chat, OLDER_PAGE_LIMIT, None, true);
                                        }
                                        self.spawn_chats_fetch(true, None);
                                    } else {
                                        self.prefetch_sse_messages(&events);
                                        self.spawn_chats_fetch(false, sse_batch_target_provider(&events));
                                    }
                                    self.emit(SyncEvent::StatusChanged(HubConnectionStatus::Connected {
                                        url: self.client.endpoint().base_url(),
                                        last_event_id: self.sse_parser.last_event_id_u64(),
                                    }));
                                }
                                Ok(_) => {}
                                Err(err) => return StreamExit::Error(err.to_string()),
                            }
                        }
                        Some(Err(err)) => return StreamExit::Error(err.to_string()),
                        None => return StreamExit::CleanEof,
                    }
                }
                cmd_res = self.worker.cmd_rx.recv() => {
                    match cmd_res {
                        Ok(SyncCommand::Shutdown) | Err(_) => return StreamExit::Shutdown,
                        Ok(SyncCommand::RestartLiveSync) => return StreamExit::RestartRequested,
                        Ok(cmd) => {
                            self.handle_command(cmd);
                        }
                    }
                }
                Some(bg) = self.bg_rx.recv() => {
                    self.handle_bg_result(bg);
                }
                _ = tokio::time::sleep_until(self.next_expiry_sweep) => {
                    self.run_expired_message_purge();
                }
                _ = &mut media_sleep => {
                    self.process_media_timers();
                }
                _ = &mut outbox_sleep => {
                    self.kick_outbox();
                    self.kick_pending_reads();
                    self.kick_pending_archives();
                }
                _ = safety_interval.tick() => {
                    let mono_ms = self.last_sync_mono.elapsed().as_millis() as u64;
                    let wall_secs = now_epoch_secs().saturating_sub(self.last_sync_wall);
                    if should_run_safety_poll(mono_ms, wall_secs) {
                        self.spawn_chats_fetch(false, None);
                        if let Some(chat) = self.open_chat.clone() {
                            self.spawn_chat_messages_fetch(&chat, OLDER_PAGE_LIMIT, None, true);
                        }
                        self.kick_outbox();
                        self.kick_pending_reads();
                        self.kick_pending_archives();
                    }
                }
            }
        }
    }

    fn next_outbox_sleep_duration(&self) -> Duration {
        let now_ms = now_epoch_millis();
        let candidates = [
            (!self.outbox_in_flight)
                .then(|| self.store.next_outbox_ready_at_ms().ok().flatten())
                .flatten(),
            (!self.archive_in_flight)
                .then(|| self.store.next_pending_archive_ready_at_ms().ok().flatten())
                .flatten(),
            (!self.mark_read_in_flight)
                .then(|| {
                    self.store
                        .next_pending_read_ready_at_ms(now_ms)
                        .ok()
                        .flatten()
                })
                .flatten(),
        ];
        match candidates.into_iter().flatten().min() {
            Some(ready_at) => {
                if ready_at <= now_ms {
                    Duration::from_millis(50)
                } else {
                    Duration::from_millis((ready_at - now_ms).min(60_000) as u64)
                }
            }
            None => Duration::from_secs(60),
        }
    }

    fn handle_command(&mut self, cmd: SyncCommand) {
        match cmd {
            SyncCommand::RefreshAll { open_chat } => {
                if let Some(c) = open_chat {
                    self.open_chat = Some(c);
                }
                if let Some(chat) = self.open_chat.clone() {
                    self.spawn_chat_messages_fetch(&chat, OLDER_PAGE_LIMIT, None, true);
                }
                self.spawn_chats_fetch(true, None);
                self.kick_outbox();
                self.kick_pending_reads();
                self.kick_pending_archives();
            }
            SyncCommand::FetchChatMessages { chat, limit } => {
                self.open_chat = Some(chat.clone());
                self.spawn_chat_messages_fetch(&chat, limit, None, true);
            }
            SyncCommand::FetchOlderMessages {
                chat,
                before_cursor,
                limit,
            } => {
                self.spawn_chat_messages_fetch(&chat, limit, Some(before_cursor), false);
            }
            SyncCommand::WakeOutbox => {
                self.kick_outbox();
            }
            SyncCommand::WakeMarkRead => {
                self.kick_pending_reads();
            }
            SyncCommand::WakeArchive => {
                self.kick_pending_archives();
            }
            SyncCommand::DeleteMessage {
                chat,
                msg_id,
                client_id,
            } => {
                let client = Arc::clone(&self.client);
                let bg_tx = self.bg_tx.clone();
                tokio::spawn(async move {
                    let result = client.delete_message(&chat.id, &msg_id, &client_id).await;
                    let _ = bg_tx.send(BackgroundTaskResult::MessageDeleted {
                        chat,
                        msg_id,
                        result,
                    });
                });
            }
            SyncCommand::DownloadChatMedia { chat, items } => {
                self.open_chat = Some(chat.clone());
                self.enqueue_media_targets(&chat, &items, true, false);
                self.maybe_start_background_drain();
            }
            SyncCommand::DownloadMediaExplicit { chat, target } => {
                let key = media_cache_key(&chat, &target.msg_id);
                self.drain_tracker.forget_attempt(&key);
                self.retry_targets.remove(&key);
                self.enqueue_media_targets(&chat, &[target], false, false);
            }
            SyncCommand::FetchAvatar { chat } => {
                let avatar_dir = self.data_dir.join("avatars");
                match resolve_avatar_cache_or_seed(
                    &self.store,
                    &avatar_dir,
                    default_wacli_remote_avatars_dir().as_deref(),
                    &chat,
                    now_epoch_secs(),
                ) {
                    Ok(AvatarCacheLookup::Ready(path)) => {
                        self.emit(SyncEvent::AvatarReady {
                            chat,
                            path: Some(path),
                        });
                    }
                    Ok(AvatarCacheLookup::Missing) => {
                        self.emit(SyncEvent::AvatarReady { chat, path: None });
                    }
                    Ok(AvatarCacheLookup::NeedsFetch { fallback_path }) => {
                        if let Some(path) = fallback_path {
                            self.emit(SyncEvent::AvatarReady {
                                chat: chat.clone(),
                                path: Some(path),
                            });
                        }
                        if self.avatar_in_flight.insert(chat.clone()) {
                            let client = Arc::clone(&self.client);
                            let avatar_sem = Arc::clone(&self.avatar_sem);
                            let bg_tx = self.bg_tx.clone();
                            tokio::spawn(async move {
                                let mut outcome = Ok(AvatarFetchState::Pending);
                                for attempt in 0..3 {
                                    if attempt > 0 {
                                        tokio::time::sleep(Duration::from_secs(15)).await;
                                    }
                                    outcome = {
                                        let _permit = Arc::clone(&avatar_sem)
                                            .acquire_owned()
                                            .await
                                            .expect("avatar semaphore is never closed");
                                        client.fetch_avatar_state(&chat.id).await
                                    };
                                    if !matches!(outcome, Ok(AvatarFetchState::Pending)) {
                                        break;
                                    }
                                }
                                let _ = bg_tx
                                    .send(BackgroundTaskResult::AvatarFetched { chat, outcome });
                            });
                        }
                    }
                    Err(_) => {}
                }
            }
            SyncCommand::FetchWorkspaceIcon { team } => {
                let avatar_dir = self.data_dir.join("avatars");
                match resolve_workspace_icon_cache(
                    &self.store,
                    &avatar_dir,
                    &team,
                    now_epoch_secs(),
                ) {
                    Ok(AvatarCacheLookup::Ready(path)) => {
                        self.emit(SyncEvent::WorkspaceIconReady {
                            team,
                            path: Some(path),
                        });
                    }
                    Ok(AvatarCacheLookup::Missing) => {
                        self.emit(SyncEvent::WorkspaceIconReady { team, path: None });
                    }
                    Ok(AvatarCacheLookup::NeedsFetch { fallback_path }) => {
                        if let Some(path) = fallback_path {
                            self.emit(SyncEvent::WorkspaceIconReady {
                                team: team.clone(),
                                path: Some(path),
                            });
                        }
                        if self.workspace_icon_in_flight.insert(team.clone()) {
                            let client = Arc::clone(&self.client);
                            let bg_tx = self.bg_tx.clone();
                            tokio::spawn(async move {
                                let outcome = client.fetch_workspace_icon(&team).await;
                                let _ = bg_tx.send(BackgroundTaskResult::WorkspaceIconFetched {
                                    team,
                                    outcome,
                                });
                            });
                        }
                    }
                    Err(_) => {}
                }
            }
            SyncCommand::EnsureSlackEmojiIndex { team } => {
                let now = now_epoch_secs();
                if let Some(cached) = self.slack_emoji_cache.get(&team)
                    && cached.is_fresh(now)
                {
                    self.emit(SyncEvent::SlackEmojiIndexReady {
                        team,
                        index: cached.clone(),
                    });
                    return;
                }
                if self.slack_emoji_index_in_flight.insert(team.clone()) {
                    let client = Arc::clone(&self.client);
                    let bg_tx = self.bg_tx.clone();
                    tokio::spawn(async move {
                        let index =
                            client
                                .fetch_slack_emoji_index(&team)
                                .await
                                .ok()
                                .map(|json_val| {
                                    SlackEmojiIndex::from_hub_json(
                                        &team,
                                        &json_val,
                                        now_epoch_secs(),
                                    )
                                });
                        let _ = bg_tx
                            .send(BackgroundTaskResult::SlackEmojiIndexFetched { team, index });
                    });
                }
            }
            SyncCommand::FetchSlackEmojiMedia { team, name, url } => {
                let dir = self.data_dir.join("slack-emoji");
                let path = slack_emoji_media_path(&dir, &team, &name, &url);
                if path.is_file() {
                    self.emit(SyncEvent::SlackEmojiMediaReady { team, name, path });
                } else if self
                    .slack_emoji_media_in_flight
                    .insert((team.clone(), name.clone()))
                {
                    let client = Arc::clone(&self.client);
                    let bg_tx = self.bg_tx.clone();
                    tokio::spawn(async move {
                        let result =
                            fetch_or_load_slack_emoji_media(&client, &dir, &team, &name, &url)
                                .await;
                        let _ = bg_tx.send(BackgroundTaskResult::SlackEmojiMediaFetched {
                            team,
                            name,
                            result,
                        });
                    });
                }
            }
            SyncCommand::ReactToMessage {
                chat,
                msg_id,
                emoji,
                remove,
                client_id,
            } => {
                let client = Arc::clone(&self.client);
                let bg_tx = self.bg_tx.clone();
                // Only Slack names the emoji it takes off. The other providers remove a reaction
                // with an empty emoji, so a removal is sent that way.
                let (wire_emoji, wire_remove) = if remove && chat.provider != Provider::Slack {
                    (String::new(), false)
                } else {
                    (emoji.clone(), remove)
                };
                tokio::spawn(async move {
                    let result = client
                        .react_with_remove(&chat.id, &msg_id, &wire_emoji, wire_remove, &client_id)
                        .await;
                    let _ = bg_tx.send(BackgroundTaskResult::ReactionDone {
                        chat,
                        msg_id,
                        emoji,
                        remove,
                        result,
                    });
                });
            }
            SyncCommand::UnfurlUrl { target } => {
                let Some(svc) = self.unfurl_service.clone() else {
                    self.emit(SyncEvent::UnfurlReady { target, card: None });
                    return;
                };
                if let Some(cached) = svc.load_from_disk(&target) {
                    self.emit(SyncEvent::UnfurlReady {
                        target,
                        card: Some(cached),
                    });
                    return;
                }
                let bg_tx = self.bg_tx.clone();
                tokio::spawn(async move {
                    let card = svc.fetch_or_load(&target).await.ok();
                    let _ = bg_tx.send(BackgroundTaskResult::UnfurlDone { target, card });
                });
            }
            SyncCommand::SearchGiphy {
                query,
                offset,
                generation,
                target,
            } => {
                cancel_giphy_request(&mut self.giphy_search_cancel_tx, 0);
                cancel_giphy_request(&mut self.giphy_download_cancel_tx, 0);
                if self.giphy_api_key.is_none() {
                    let plat = NativePlatform::default();
                    if let postbox_platform::GiphyKeyOutcome::Ready(key) =
                        postbox_platform::discover_giphy_api_key_from_system(&plat, &plat)
                    {
                        self.giphy_api_key = Some(key);
                    }
                }
                let Some(api_key) = self.giphy_api_key.clone() else {
                    self.emit(SyncEvent::GiphyResults {
                        generation,
                        target,
                        page: None,
                        error: Some(GIPHY_MSG_NEEDS_KEY.to_owned()),
                    });
                    return;
                };
                let Some(giphy) = self.giphy_client.clone() else {
                    return;
                };
                let (cancel_tx, mut cancel_rx) = watch::channel(false);
                self.giphy_search_cancel_tx = Some((generation, cancel_tx));
                let event_tx = self.worker.event_tx.clone();
                let preview_dir = self.data_dir.join("giphy-previews");
                tokio::spawn(async move {
                    match giphy
                        .search_or_trending(
                            &api_key,
                            &query,
                            GIPHY_DEFAULT_LIMIT,
                            offset,
                            &mut cancel_rx,
                        )
                        .await
                    {
                        Ok(page) => {
                            let preview_urls: Vec<(usize, String, String)> = page
                                .items
                                .iter()
                                .enumerate()
                                .map(|(i, item)| (i, item.id.clone(), item.preview.url.clone()))
                                .collect();
                            let results = SyncEvent::GiphyResults {
                                generation,
                                target,
                                page: Some(page),
                                error: None,
                            };
                            // The picker ignores previews until it has the results.
                            if event_tx.send(results).await.is_ok() {
                                fetch_giphy_previews(
                                    giphy,
                                    event_tx,
                                    preview_dir,
                                    generation,
                                    preview_urls,
                                    cancel_rx,
                                )
                                .await;
                            }
                        }
                        Err(postbox_media::MediaError::Cancelled) => {}
                        Err(err) => {
                            let msg = giphy_error_message(&err, false).to_owned();
                            let failed = SyncEvent::GiphyResults {
                                generation,
                                target,
                                page: None,
                                error: Some(msg),
                            };
                            let _ = event_tx.send(failed).await;
                        }
                    }
                });
            }
            SyncCommand::DownloadGiphyGif {
                gif_id,
                url,
                index,
                generation,
                download_generation,
                target,
            } => {
                let Some(giphy) = self.giphy_client.clone() else {
                    return;
                };
                let (cancel_tx, mut cancel_rx) = watch::channel(false);
                cancel_giphy_request(&mut self.giphy_download_cancel_tx, 0);
                self.giphy_download_cancel_tx = Some((generation, cancel_tx));
                let event_tx = self.worker.event_tx.clone();
                tokio::spawn(async move {
                    match giphy
                        .download_gif(&gif_id, &url, false, &mut cancel_rx)
                        .await
                    {
                        Ok(bytes) => {
                            let ready = SyncEvent::GiphyDownloadReady {
                                generation,
                                download_generation,
                                target,
                                index,
                                gif_id,
                                bytes,
                            };
                            let _ = event_tx.send(ready).await;
                        }
                        Err(postbox_media::MediaError::Cancelled) => {}
                        Err(err) => {
                            let msg = giphy_error_message(&err, true).to_owned();
                            let failed = SyncEvent::GiphyError {
                                generation,
                                index,
                                download_generation,
                                message: msg,
                            };
                            let _ = event_tx.send(failed).await;
                        }
                    }
                });
            }
            SyncCommand::CancelGiphy { generation } => {
                cancel_giphy_request(&mut self.giphy_search_cancel_tx, generation);
                cancel_giphy_request(&mut self.giphy_download_cancel_tx, generation);
            }
            SyncCommand::TranscribeAudio {
                chat,
                msg_id,
                path,
                sha256,
                mime_type,
                language,
                ..
            } => {
                if !sha256.is_empty()
                    && let Ok(Some(rec)) = self.store.get_transcript_record(&sha256)
                {
                    self.emit(SyncEvent::TranscriptReady {
                        chat,
                        msg_id,
                        sha256,
                        raw_text: rec.raw_text,
                        formatted_text: rec.formatted_text,
                        language: rec.language,
                    });
                } else {
                    spawn_transcription_task(
                        self.cohere_client.clone(),
                        Arc::clone(&self.voice_target),
                        chat,
                        msg_id,
                        path,
                        sha256,
                        mime_type,
                        language,
                        self.worker.event_tx.clone(),
                    );
                }
            }
            SyncCommand::FormatTranscript {
                chat,
                msg_id,
                sha256,
                raw_text,
                speaker,
                local_path,
            } => {
                persist_transcript_to_store(&self.store, &sha256, "auto", &raw_text);
                spawn_format_task(
                    self.formatter.clone(),
                    self.format_provider.clone(),
                    self.data_dir.clone(),
                    chat,
                    msg_id,
                    sha256,
                    raw_text,
                    speaker,
                    local_path,
                    self.worker.event_tx.clone(),
                );
            }
            SyncCommand::VoicePlay {
                chat,
                msg_id,
                path,
                speed,
                start_ms,
            } => self.audio_worker.send(AudioWorkerCmd::Play {
                chat,
                msg_id,
                path,
                speed,
                start_ms,
            }),
            SyncCommand::VoicePause => self.audio_worker.send(AudioWorkerCmd::Pause),
            SyncCommand::VoiceResume => self.audio_worker.send(AudioWorkerCmd::Resume),
            SyncCommand::VoiceStop => self.audio_worker.send(AudioWorkerCmd::Stop),
            SyncCommand::VoiceSeek { pos_ms } => {
                self.audio_worker.send(AudioWorkerCmd::Seek { pos_ms })
            }
            SyncCommand::VoiceSetSpeed(speed) => {
                self.audio_worker.send(AudioWorkerCmd::SetSpeed(speed))
            }
            SyncCommand::VoiceRecordStart {
                generation,
                origin_chat,
                preferred_mic,
            } => self.audio_worker.send(AudioWorkerCmd::RecordStart {
                generation,
                origin_chat,
                preferred_mic,
            }),
            SyncCommand::VoiceRecordFinish => self.audio_worker.send(AudioWorkerCmd::RecordFinish),
            SyncCommand::VoiceRecordCancel => self.audio_worker.send(AudioWorkerCmd::RecordCancel),
            SyncCommand::RefreshMicrophones => {
                self.audio_worker.send(AudioWorkerCmd::RefreshMicrophones)
            }
            SyncCommand::DictationStart {
                generation,
                language,
                preferred_mic,
                ..
            } => {
                self.dictation_controller
                    .start(generation, language, preferred_mic);
            }
            SyncCommand::DictationStop { generation } => {
                self.dictation_controller.stop(generation);
            }
            SyncCommand::DictationCancel { generation } => {
                self.dictation_controller.cancel(generation);
            }
            SyncCommand::SaveDictationLanguage(lang) => {
                persist_dictation_language_pref(Some(&self.store), lang);
            }
            SyncCommand::SaveMicrophonePreference(mic) => {
                persist_microphone_pref(Some(&self.store), mic.as_deref());
            }
            SyncCommand::Shutdown => {
                self.dictation_controller.shutdown();
                self.audio_worker.send(AudioWorkerCmd::Shutdown);
            }
            SyncCommand::RestartLiveSync => {}
        }
    }

    fn enqueue_media_targets(
        &mut self,
        chat: &ChatKey,
        items: &[MediaDownloadTarget],
        automatic: bool,
        is_background: bool,
    ) -> usize {
        let now_ms = self.now_media_ms();
        let mut spawned = 0usize;
        for target in items {
            if automatic && target.file_size.is_some_and(is_oversized) {
                self.emit(SyncEvent::MediaStatusChanged {
                    chat: chat.clone(),
                    msg_id: target.msg_id.clone(),
                    status: MediaItemStatus::Oversized,
                });
                continue;
            }
            let key = media_cache_key(chat, &target.msg_id);
            if self.drain_tracker.is_in_flight(&key) {
                continue;
            }
            if automatic
                && self
                    .store
                    .is_media_gone(chat, &target.msg_id)
                    .unwrap_or(false)
            {
                if !self.drain_tracker.should_skip_auto(&key, now_ms) {
                    self.handle_gone_outcome(
                        chat.clone(),
                        target.msg_id.clone(),
                        &key,
                        now_ms,
                        false,
                    );
                }
                continue;
            }
            if let Some(hit) =
                self.downloader
                    .resolve_cached_entry(&self.store, chat, &target.msg_id)
            {
                self.drain_tracker.forget_attempt(&key);
                self.retry_targets.remove(&key);
                self.emit(SyncEvent::MediaDownloaded {
                    chat: chat.clone(),
                    msg_id: target.msg_id.clone(),
                    path: hit.path,
                    mime_type: effective_cached_mime(target.mime_type.as_deref(), &hit.mime_type),
                    sha256: hit.sha256,
                });
                continue;
            }
            if automatic && self.drain_tracker.should_skip_auto(&key, now_ms) {
                continue;
            }
            self.spawn_media_download(chat.clone(), target.clone(), key, automatic, is_background);
            spawned += 1;
        }
        spawned
    }

    fn spawn_media_download(
        &mut self,
        chat: ChatKey,
        target: MediaDownloadTarget,
        key: String,
        automatic: bool,
        is_background: bool,
    ) {
        self.drain_tracker.mark_in_flight(key);
        if is_background {
            self.bg_media_in_flight = self.bg_media_in_flight.saturating_add(1);
        } else {
            self.open_media_in_flight = self.open_media_in_flight.saturating_add(1);
        }
        let spec = MediaDownloadSpec {
            chat: chat.clone(),
            msg_id: target.msg_id.clone(),
            filename: target.filename.clone(),
            mime_type: target.mime_type.clone(),
            media_kind: target.media_kind,
        };
        let downloader = self.downloader.clone();
        let client = self.client.clone();
        let bg_tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = downloader.download_to_cache_owned(client, None, spec).await;
            let _ = bg_tx.send(BackgroundTaskResult::MediaDownloadDone {
                chat,
                target,
                automatic,
                is_background,
                result,
            });
        });
    }

    /// Drops a download that finished after its Telegram message was wiped, so the file does not
    /// come back. Returns whether the message was gone.
    fn discard_media_of_wiped_message(&mut self, chat: &ChatKey, media_id: &str) -> bool {
        if chat.provider != Provider::Telegram {
            return false;
        }
        let msg_id = media_id
            .split_once(":file:")
            .map_or(media_id, |(msg_id, _)| msg_id);
        if !matches!(self.store.get_message(chat, msg_id), Ok(None)) {
            return false;
        }
        let wiped =
            self.store
                .wipe_messages_completely(chat, &[media_id.to_owned()], media_cache_key);
        if let Ok((_, artifacts)) = wiped {
            unlink_wiped_media(self.downloader.cache_dir(), &artifacts);
        }
        true
    }

    fn handle_gone_outcome(
        &mut self,
        chat: ChatKey,
        msg_id: String,
        key: &str,
        now_ms: u64,
        force_emit: bool,
    ) {
        self.drain_tracker.note_gone(key);
        if self.drain_tracker.should_repaint_gone(now_ms) {
            let pending = std::mem::take(&mut self.pending_gone_events);
            let mut emitted_current = false;
            for (p_chat, p_msg_id) in pending {
                if p_chat == chat && p_msg_id == msg_id {
                    emitted_current = true;
                }
                self.emit(SyncEvent::MediaStatusChanged {
                    chat: p_chat,
                    msg_id: p_msg_id,
                    status: MediaItemStatus::Gone,
                });
            }
            if !emitted_current {
                self.emit(SyncEvent::MediaStatusChanged {
                    chat,
                    msg_id,
                    status: MediaItemStatus::Gone,
                });
            }
        } else if force_emit {
            self.emit(SyncEvent::MediaStatusChanged {
                chat,
                msg_id,
                status: MediaItemStatus::Gone,
            });
        } else if !self
            .pending_gone_events
            .iter()
            .any(|(c, m)| c == &chat && m == &msg_id)
        {
            self.pending_gone_events.push((chat, msg_id));
        }
    }

    fn spawn_chat_messages_fetch(
        &mut self,
        chat: &ChatKey,
        limit: usize,
        before: Option<String>,
        refetch_if_in_flight: bool,
    ) {
        let key = (chat.clone(), before.clone());
        if !self.messages_in_flight.insert(key.clone()) {
            if refetch_if_in_flight && before.is_none() {
                let queued_limit = self.messages_refetch_queued.entry(key).or_default();
                *queued_limit = (*queued_limit).max(limit);
            }
            return;
        }
        self.messages_prefetch_pending
            .retain(|pending| pending != chat);
        if before.is_none() {
            self.telegram_reconcile_pending
                .retain(|pending| pending != chat);
        }
        let client = Arc::clone(&self.client);
        let bg_tx = self.bg_tx.clone();
        let chat = chat.clone();
        tokio::spawn(async move {
            let result = client
                .fetch_messages(&chat.id, limit, before.as_deref())
                .await;
            let _ = bg_tx.send(BackgroundTaskResult::MessagesFetched {
                chat,
                limit,
                before,
                result,
            });
        });
    }

    fn prefetch_chat_messages(&mut self, chat: &ChatKey) {
        if self.messages_in_flight.contains(&(chat.clone(), None)) {
            self.spawn_chat_messages_fetch(chat, OLDER_PAGE_LIMIT, None, true);
        } else if !self.messages_prefetch_pending.contains(chat) {
            self.messages_prefetch_pending.push_back(chat.clone());
        }
        self.start_pending_message_prefetches();
    }

    fn start_pending_message_prefetches(&mut self) {
        loop {
            let in_flight = self
                .messages_in_flight
                .iter()
                .filter(|(chat, before)| before.is_none() && Some(chat) != self.open_chat.as_ref())
                .count();
            if in_flight >= MAX_PREFETCH_CHATS {
                break;
            }
            let mut next = self.messages_prefetch_pending.pop_front();
            if next.is_none() && in_flight == 0 {
                next = self.telegram_reconcile_pending.pop_front();
            }
            let Some(chat) = next else {
                break;
            };
            self.spawn_chat_messages_fetch(&chat, OLDER_PAGE_LIMIT, None, false);
        }
    }

    fn prefetch_sse_messages(&mut self, events: &[SseEvent]) {
        if let Some(chat) = self.open_chat.clone()
            && sse_batch_hits_open_chat(events, &chat)
        {
            self.spawn_chat_messages_fetch(&chat, OLDER_PAGE_LIMIT, None, true);
        }
        let accounts = self.store.list_accounts().unwrap_or_default();
        let mut seen = HashSet::new();
        for event in events {
            if !matches!(
                event.kind.as_str(),
                "msg" | "send" | "delete" | "edit" | "reaction"
            ) || event.chat.is_empty()
                || self
                    .open_chat
                    .as_ref()
                    .is_some_and(|chat| sse_batch_hits_open_chat(std::slice::from_ref(event), chat))
            {
                continue;
            }
            let provider = sse_event_provider(event);
            let chat = accounts.iter().find_map(|account| {
                if provider.is_some_and(|provider| provider != account.provider)
                    || (account.provider == Provider::Whatsapp
                        && !event.account.is_empty()
                        && event.account != account.account_id)
                {
                    return None;
                }
                let key = ChatKey::new(account.provider, &account.account_id, &event.chat);
                self.store.get_chat(&key).ok().flatten()
            });
            if let Some(chat) = chat {
                if seen.insert(chat.key.clone()) {
                    self.prefetch_chat_messages(&chat.key);
                }
            } else if self.pending_sse_messages.len() < MAX_ROWS
                && !self
                    .pending_sse_messages
                    .iter()
                    .any(|pending| pending.chat == event.chat && pending.account == event.account)
            {
                self.pending_sse_messages.push(event.clone());
            }
        }
    }

    fn spawn_chats_fetch(&mut self, reset: bool, provider: Option<Provider>) {
        if self.chats_in_flight {
            self.chats_refresh_queued = Some(self.chats_refresh_queued.unwrap_or(false) || reset);
            return;
        }
        self.chats_in_flight = true;
        let client = Arc::clone(&self.client);
        let bg_tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let provider = if reset { None } else { provider };
            let result = client
                .fetch_archived_and_inbox_chats_for_provider(MAX_ROWS, provider)
                .await;
            let _ = bg_tx.send(BackgroundTaskResult::ChatsFetched { reset, result });
        });
    }

    fn handle_bg_result(&mut self, bg: BackgroundTaskResult) {
        match bg {
            BackgroundTaskResult::MessageDeleted {
                chat,
                msg_id,
                result,
            } => {
                match result {
                    Ok(()) => {
                        // Slack hard-deletes, so the next fetch just omits the message. Drop
                        // the row now, then refresh the chat and the sidebar preview.
                        let _ = self
                            .store
                            .delete_messages_by_ids(&chat, std::slice::from_ref(&msg_id));
                        self.emit(SyncEvent::MessagesUpdated {
                            chat: chat.clone(),
                            prepended: 0,
                            exhausted: false,
                        });
                        self.spawn_chat_messages_fetch(&chat, OLDER_PAGE_LIMIT, None, true);
                        self.spawn_chats_fetch(false, Some(chat.provider));
                        self.emit(SyncEvent::Notice("Message deleted".into()));
                    }
                    Err(err) => {
                        let detail = match &err {
                            HubError::HttpStatus { status, body } => extract_hub_error_detail(body)
                                .unwrap_or_else(|| format!("HTTP {status}")),
                            _ => err.to_string(),
                        };
                        self.emit(SyncEvent::Notice(format!("Delete failed: {detail}")));
                    }
                }
            }
            BackgroundTaskResult::ReactionDone {
                chat,
                msg_id,
                emoji,
                remove,
                result,
            } => {
                let (ok, http_status) = match result {
                    Ok(_) => (true, Some(200)),
                    Err(HubError::HttpStatus { status, .. }) => (false, Some(status)),
                    Err(_) => (false, None),
                };
                self.emit(SyncEvent::ReactionSettled {
                    chat,
                    msg_id,
                    emoji,
                    remove,
                    ok,
                    http_status,
                });
            }
            BackgroundTaskResult::OutboxAttachmentUnavailable { claimed, notice } => {
                self.outbox_in_flight = false;
                let _ = self
                    .store
                    .mark_outbox_attachment_unavailable(&claimed.client_id);
                self.mark_optimistic_failed(&claimed.chat, &claimed.client_id);
                self.emit(SyncEvent::OutboxUpdated {
                    chat: claimed.chat,
                    notice: Some(notice.into()),
                });
                self.kick_outbox();
            }
            BackgroundTaskResult::OutboxSendDone { claimed, send_res } => {
                self.outbox_in_flight = false;
                match send_res {
                    Ok(reply) => {
                        let _ = self
                            .store
                            .acknowledge_outbox(&claimed.client_id, claimed.attempt_serial);
                        let confirmed = Message {
                            chat: claimed.chat.clone(),
                            msg_id: normalize_confirmed_msg_id(
                                &claimed.chat,
                                &reply.msg_id,
                                &claimed.client_id,
                            ),
                            sender_id: "me".into(),
                            sender_name: "You".into(),
                            from_me: true,
                            ts: if reply.ts.is_empty() {
                                postbox_core::archive::format_utc_seconds(now_epoch_secs())
                            } else {
                                reply.ts
                            },
                            body: claimed.text_body.clone(),
                            reply_to_id: claimed.reply_to_id.clone(),
                            reply_broadcast: claimed.reply_broadcast,
                            media_kind: match claimed.kind {
                                OutboxKind::Voice => Some(MediaKind::Voice),
                                OutboxKind::File => Some(MediaKind::Document),
                                OutboxKind::Text | OutboxKind::React | OutboxKind::Delete => None,
                            },
                            mime_type: (claimed.kind == OutboxKind::Voice)
                                .then(|| "audio/ogg".to_owned()),
                            filename: if claimed.wire_filename.is_empty() {
                                None
                            } else {
                                Some(claimed.wire_filename.clone())
                            },
                            file_size: (claimed.file_bytes > 0).then_some(claimed.file_bytes),
                            reactions: Vec::new(),
                            read_status: ReadStatus::Sent,
                            deleted: false,
                        };
                        let _ = self.store.replace_optimistic_message(
                            &claimed.chat,
                            &claimed.client_id,
                            &confirmed,
                        );
                        if claimed.chat.provider == Provider::Telegram {
                            let chat_ttl =
                                self.store.get_chat_ttl_period(&claimed.chat).unwrap_or(0);
                            if chat_ttl > 0 {
                                let expires_at = now_epoch_secs() + i64::from(chat_ttl);
                                let _ = self.store.update_message_expiries(
                                    &claimed.chat,
                                    &[(confirmed.msg_id.clone(), Some(expires_at))],
                                );
                            }
                            // A fetch that started before this send does not list it yet. The
                            // queued refetch keeps the stale page from wiping the new message.
                            let live_fetch = (claimed.chat.clone(), None);
                            if self.messages_in_flight.contains(&live_fetch) {
                                self.spawn_chat_messages_fetch(
                                    &claimed.chat,
                                    OLDER_PAGE_LIMIT,
                                    None,
                                    true,
                                );
                            }
                        }
                        let mut downloaded_event = None;
                        if claimed.kind == OutboxKind::Voice
                            && let Some(staged) = claimed.staged_file_path.as_deref()
                            && let Ok(bytes) = std::fs::read(staged)
                        {
                            let cache_key = media_cache_key(&claimed.chat, &confirmed.msg_id);
                            let rel_path = format!("{cache_key}.bin.ogg");
                            let dest_path = self.downloader.cache_dir().join(&rel_path);
                            if let Some(parent) = dest_path.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            if atomic_write_file(&dest_path, &bytes).is_ok() {
                                let sha_hex: String = claimed
                                    .file_sha256
                                    .map(|digest| {
                                        digest.iter().map(|byte| format!("{byte:02x}")).collect()
                                    })
                                    .unwrap_or_default();
                                let entry = MediaCacheEntry {
                                    cache_key,
                                    sha256: sha_hex.clone(),
                                    rel_path,
                                    mime_type: "audio/ogg".to_owned(),
                                    byte_size: bytes.len() as u64,
                                    last_accessed_at: now_epoch_secs(),
                                };
                                let _ = self.store.upsert_media_cache(&entry);
                                downloaded_event = Some(SyncEvent::MediaDownloaded {
                                    chat: claimed.chat.clone(),
                                    msg_id: confirmed.msg_id.clone(),
                                    path: dest_path,
                                    mime_type: "audio/ogg".to_owned(),
                                    sha256: sha_hex,
                                });
                            }
                        }
                        self.emit(SyncEvent::OutboxUpdated {
                            chat: claimed.chat,
                            notice: None,
                        });
                        if let Some(ev) = downloaded_event {
                            self.emit(ev);
                        }
                    }
                    Err(err) => {
                        let (status, detail) = match &err {
                            HubError::HttpStatus { status, body } => (
                                *status,
                                send_failure_reason(claimed.chat.provider, *status, body),
                            ),
                            HubError::SendNotConfirmed => (200, "delivery unconfirmed".to_owned()),
                            _ => (0, err.to_string()),
                        };

                        let classified = classify_http_outcome(
                            claimed.chat.provider,
                            false,
                            status,
                            false,
                            &detail,
                        );
                        let updated = match classified.outcome {
                            postbox_core::outbox::SendOutcome::Held => self.store.mark_outbox_held(
                                &claimed.client_id,
                                claimed.attempt_serial,
                                classified.ambiguous,
                                classified.reason.as_deref().unwrap_or("send failed"),
                            ),
                            postbox_core::outbox::SendOutcome::Retryable => {
                                self.store.mark_outbox_retryable(
                                    &claimed.client_id,
                                    claimed.attempt_serial,
                                    classified.ambiguous,
                                    classified.reason.as_deref().unwrap_or("send failed"),
                                    now_epoch_millis(),
                                )
                            }
                            postbox_core::outbox::SendOutcome::Acknowledged => Ok(None),
                        };

                        let mut notice = None;
                        if let Ok(Some(rec)) = updated
                            && rec.phase == OutboxPhase::Held
                        {
                            self.mark_optimistic_failed(&claimed.chat, &claimed.client_id);
                            notice = rec.failure_reason.clone();
                        }
                        self.emit(SyncEvent::OutboxUpdated {
                            chat: claimed.chat,
                            notice,
                        });
                    }
                }
                self.kick_outbox();
            }
            BackgroundTaskResult::MarkReadDone { item, result } => {
                self.mark_read_in_flight = false;
                if let Ok(mut queue) = self.store.load_pending_reads()
                    && queue.entries().first() == Some(&item)
                {
                    match result {
                        Ok(()) | Err(HubError::NoIncomingMessage) => {
                            queue.complete_head();
                        }
                        Err(_) => {
                            queue.requeue_failed_head(now_epoch_millis().max(0) as u64);
                        }
                    }
                    let _ = self.store.save_pending_reads(&queue);
                }
                self.kick_pending_reads();
            }
            BackgroundTaskResult::ArchiveBatchDone { rows, results } => {
                self.archive_in_flight = false;
                let current = self
                    .store
                    .list_ready_pending_archives(i64::MAX)
                    .unwrap_or_default();
                let mut table = self.store.load_archive_table().unwrap_or_default();
                let mut table_dirty = false;
                for (row, ok) in rows.iter().zip(results) {
                    // A newer intent must survive a completion for the old request.
                    if !current.contains(row) {
                        continue;
                    }
                    if ok {
                        let _ = self.store.delete_pending_archive(&row.chat);
                        if row.chat.provider == Provider::Whatsapp
                            && row.intent.archived()
                            && table.confirm_archived(&row.chat)
                        {
                            table_dirty = true;
                        }
                    } else {
                        let _ = self.store.delay_pending_archive(
                            &row.chat,
                            now_epoch_millis() + 3_000,
                            row.retries.saturating_add(1),
                        );
                    }
                }
                if table_dirty {
                    let _ = self.store.save_archive_table(&table);
                }
                self.kick_pending_archives();
            }
            BackgroundTaskResult::WorkspaceIconFetched { team, outcome } => {
                self.workspace_icon_in_flight.remove(&team);
                let avatar_dir = self.data_dir.join("avatars");
                if let Ok(path) = commit_workspace_icon_fetch_result(
                    &self.store,
                    &avatar_dir,
                    &team,
                    now_epoch_secs(),
                    outcome,
                ) {
                    self.emit(SyncEvent::WorkspaceIconReady { team, path });
                }
            }
            BackgroundTaskResult::SlackEmojiIndexFetched { team, index } => {
                self.slack_emoji_index_in_flight.remove(&team);
                if let Some(index) = index {
                    self.slack_emoji_cache.insert(team.clone(), index.clone());
                    self.emit(SyncEvent::SlackEmojiIndexReady { team, index });
                }
            }
            BackgroundTaskResult::SlackEmojiMediaFetched { team, name, result } => {
                self.slack_emoji_media_in_flight
                    .remove(&(team.clone(), name.clone()));
                if let Ok(Some(path)) = result {
                    self.emit(SyncEvent::SlackEmojiMediaReady { team, name, path });
                }
            }
            BackgroundTaskResult::MessagesFetched {
                chat,
                limit,
                before,
                result,
            } => {
                let key = (chat.clone(), before.clone());
                self.messages_in_flight.remove(&key);
                match result {
                    Ok(hub_msgs) => {
                        let is_group = self
                            .store
                            .get_chat(&chat)
                            .ok()
                            .flatten()
                            .is_some_and(|c| c.is_group);
                        self.commit_fetched_messages(
                            &chat,
                            &hub_msgs,
                            is_group,
                            before.as_deref(),
                            limit,
                        );
                    }
                    Err(_) => self.emit(SyncEvent::MessagesFetchFailed { chat: chat.clone() }),
                }
                if let Some(queued_limit) = self.messages_refetch_queued.remove(&key) {
                    self.spawn_chat_messages_fetch(&chat, limit.max(queued_limit), before, false);
                }
                self.start_pending_message_prefetches();
            }
            BackgroundTaskResult::ChatsFetched { reset, result } => {
                self.chats_in_flight = false;
                match result {
                    Ok(chats) => self.commit_fetched_chats(reset, &chats, false),
                    Err(err) if Self::is_fatal_auth(&err) => {
                        self.emit_auth_error(&self.client.endpoint().base_url());
                    }
                    Err(_) => {}
                }
                if let Some(reset) = self.chats_refresh_queued.take() {
                    self.spawn_chats_fetch(reset, None);
                }
            }
            BackgroundTaskResult::ArchiveProbed {
                chat,
                row_ts,
                result,
            } => {
                self.probes_in_flight.remove(&chat);
                if let Ok(messages) = result {
                    let mut table = self.store.load_archive_table().unwrap_or_default();
                    let probes: Vec<_> = messages
                        .iter()
                        .map(|message| IncomingProbeMessage {
                            from_me: message.from_me,
                            is_reaction: !message.reaction_to_id.is_empty(),
                            ts: message.ts.as_str(),
                        })
                        .collect();
                    let resurfaced = table.apply_incoming_probe(&chat, &row_ts, &probes);
                    if resurfaced {
                        if let Ok(Some(mut row)) = self.store.get_chat(&chat) {
                            row.archived_local = false;
                            row.archived_remote = false;
                            let _ = self.store.upsert_chat(&row, now_epoch_secs());
                        }
                        let _ = self.store.enqueue_pending_archive(
                            &chat,
                            PendingArchiveIntent::UnarchivePending,
                            now_epoch_millis(),
                        );
                    }
                    let _ = self.store.save_archive_table(&table);
                    if resurfaced {
                        self.emit(SyncEvent::ChatsUpdated { reset: false });
                    }
                }
            }
            BackgroundTaskResult::AvatarFetched { chat, outcome } => {
                self.avatar_in_flight.remove(&chat);
                if matches!(outcome, Ok(AvatarFetchState::Pending)) {
                    return;
                }
                let avatar_dir = self.data_dir.join("avatars");
                if let Ok(path) = commit_avatar_fetch_result(
                    &self.store,
                    &avatar_dir,
                    &chat,
                    now_epoch_secs(),
                    outcome,
                ) {
                    self.emit(SyncEvent::AvatarReady { chat, path });
                }
            }
            BackgroundTaskResult::MediaDownloadDone {
                chat,
                target,
                automatic,
                is_background,
                result,
            } => {
                if is_background {
                    self.bg_media_in_flight = self.bg_media_in_flight.saturating_sub(1);
                } else {
                    self.open_media_in_flight = self.open_media_in_flight.saturating_sub(1);
                }
                let now_ms = self.now_media_ms();
                let key = media_cache_key(&chat, &target.msg_id);
                let outcome = match result {
                    Ok(cached) => MediaDownloader::commit_download_result(
                        &self.store,
                        &chat,
                        &target.msg_id,
                        cached,
                    ),
                    Err(err) => Err(err),
                };
                match outcome {
                    _ if self.discard_media_of_wiped_message(&chat, &target.msg_id) => {
                        self.drain_tracker.note_success(&key);
                        self.retry_targets.remove(&key);
                    }
                    Ok(DownloadOutcome::Ready {
                        path,
                        mime_type,
                        sha256,
                    }) => {
                        // Milestone 6: cache the thumbnail now, keyed by the video's SHA-256.
                        self.schedule_video_thumbnail(&path, &mime_type, &sha256);
                        self.drain_tracker.note_success(&key);
                        self.retry_targets.remove(&key);
                        self.emit(SyncEvent::MediaDownloaded {
                            chat,
                            msg_id: target.msg_id,
                            path,
                            mime_type,
                            sha256,
                        });
                    }
                    Ok(DownloadOutcome::Gone) => {
                        self.retry_targets.remove(&key);
                        self.handle_gone_outcome(chat, target.msg_id, &key, now_ms, !automatic);
                    }
                    Ok(DownloadOutcome::Unavailable) => {
                        let st = self.drain_tracker.note_failure(&key, 404, now_ms);
                        if matches!(st, MediaItemStatus::RetryPending { .. }) {
                            self.retry_targets
                                .insert(key, (chat.clone(), target.clone()));
                        } else {
                            self.retry_targets.remove(&key);
                        }
                        self.emit(SyncEvent::MediaStatusChanged {
                            chat,
                            msg_id: target.msg_id,
                            status: st,
                        });
                    }
                    Ok(DownloadOutcome::TransientFailure { http_status })
                    | Ok(DownloadOutcome::OtherFailure { http_status }) => {
                        let st = self.drain_tracker.note_failure(&key, http_status, now_ms);
                        if matches!(st, MediaItemStatus::RetryPending { .. }) {
                            self.retry_targets
                                .insert(key, (chat.clone(), target.clone()));
                        } else {
                            self.retry_targets.remove(&key);
                        }
                        self.emit(SyncEvent::MediaStatusChanged {
                            chat,
                            msg_id: target.msg_id,
                            status: st,
                        });
                    }
                    Err(_) => {
                        let st = self.drain_tracker.note_failure(&key, 0, now_ms);
                        if matches!(st, MediaItemStatus::RetryPending { .. }) {
                            self.retry_targets
                                .insert(key, (chat.clone(), target.clone()));
                        } else {
                            self.retry_targets.remove(&key);
                        }
                        self.emit(SyncEvent::MediaStatusChanged {
                            chat,
                            msg_id: target.msg_id,
                            status: st,
                        });
                    }
                }
                if self.bg_drain_pending
                    && self.open_media_in_flight == 0
                    && self.bg_media_in_flight == 0
                {
                    self.maybe_start_background_drain();
                }
            }
            BackgroundTaskResult::UnfurlDone { target, card } => {
                self.emit(SyncEvent::UnfurlReady { target, card });
            }
            BackgroundTaskResult::BackgroundChatMessagesFetched {
                chat,
                last_msg_ts,
                is_group,
                result,
            } => {
                self.bg_fetch_in_flight.remove(&chat);
                match result {
                    Ok(hub_msgs) => {
                        self.bg_read_failures.remove(&chat);
                        let added = self.commit_fetched_messages(
                            &chat,
                            &hub_msgs,
                            is_group,
                            None,
                            BACKGROUND_MEDIA_LIMIT,
                        );
                        if added == 0 {
                            self.background_swept_chats.insert(chat, last_msg_ts);
                        } else {
                            self.bg_drain_pending = true;
                            self.maybe_start_background_drain();
                        }
                    }
                    Err(_) => {
                        let entry = self
                            .bg_read_failures
                            .entry(chat)
                            .or_insert_with(|| (last_msg_ts.clone(), 0));
                        if entry.0 != last_msg_ts {
                            entry.0 = last_msg_ts;
                            entry.1 = 1;
                        } else {
                            entry.1 = entry.1.saturating_add(1);
                        }
                    }
                }
            }
        }
    }

    fn process_media_timers(&mut self) {
        let now_ms = self.now_media_ms();
        if self.drain_tracker.should_repaint_gone(now_ms) {
            let pending = std::mem::take(&mut self.pending_gone_events);
            for (chat, msg_id) in pending {
                self.emit(SyncEvent::MediaStatusChanged {
                    chat,
                    msg_id,
                    status: MediaItemStatus::Gone,
                });
            }
        }
        for key in self.drain_tracker.take_due_retries(now_ms) {
            let Some((chat, target)) = self.retry_targets.get(&key).cloned() else {
                self.drain_tracker.clear_in_flight(&key);
                self.drain_tracker.forget_attempt(&key);
                continue;
            };
            if self
                .store
                .is_media_gone(&chat, &target.msg_id)
                .unwrap_or(false)
            {
                self.retry_targets.remove(&key);
                self.handle_gone_outcome(chat, target.msg_id, &key, now_ms, false);
                continue;
            }
            if let Some(hit) =
                self.downloader
                    .resolve_cached_entry(&self.store, &chat, &target.msg_id)
            {
                self.drain_tracker.note_success(&key);
                self.drain_tracker.forget_attempt(&key);
                self.retry_targets.remove(&key);
                self.emit(SyncEvent::MediaDownloaded {
                    chat,
                    msg_id: target.msg_id,
                    path: hit.path,
                    mime_type: effective_cached_mime(target.mime_type.as_deref(), &hit.mime_type),
                    sha256: hit.sha256,
                });
                continue;
            }
            let is_background = self.open_chat.as_ref() != Some(&chat);
            self.spawn_media_download(chat, target, key, true, is_background);
        }
    }

    fn has_due_open_chat_retry(&self, now_ms: u64) -> bool {
        let Some(open) = &self.open_chat else {
            return false;
        };
        self.retry_targets.iter().any(|(key, (chat, _))| {
            chat == open && !self.drain_tracker.should_skip_auto(key, now_ms)
        })
    }

    /// Background 14-day recent-chat media drain yielding to the open chat (up to 4 files / 20s
    /// burst), fetching messages from Hub for unopened 0-message recent chats instead of
    /// prematurely marking them swept.
    fn maybe_start_background_drain(&mut self) {
        let now_ms = self.now_media_ms();
        if self.bg_burst_files_started == 0
            || now_ms.saturating_sub(self.bg_burst_started_ms)
                >= postbox_media::drain::BURST_BUDGET_MS
        {
            self.bg_burst_started_ms = now_ms;
            self.bg_burst_files_started = 0;
        }
        let active = self.open_media_in_flight + self.bg_media_in_flight;
        let open_ready = self.has_due_open_chat_retry(now_ms);
        if !background_may_start(
            active,
            open_ready,
            self.bg_burst_files_started,
            now_ms,
            self.bg_burst_started_ms,
        ) {
            if self.open_media_in_flight > 0 || open_ready {
                self.bg_drain_pending = true;
            }
            return;
        }

        let now_s = now_epoch_secs();
        let cutoff = format_utc_rfc3339(now_s - MEDIA_EVICTION_DAYS * 86_400);
        let Ok(recent) = self.store.list_recent_chats_within_days(&cutoff, 8) else {
            self.bg_drain_pending = false;
            return;
        };

        for chat in recent {
            if !background_chat_due(
                self.open_chat.as_ref() == Some(&chat.key),
                &chat.last_msg_ts,
                self.background_swept_chats
                    .get(&chat.key)
                    .map(String::as_str),
                now_s,
            ) {
                continue;
            }
            if self.bg_fetch_in_flight.contains(&chat.key) {
                continue;
            }
            if self.bg_read_failures.get(&chat.key).is_some_and(|(ts, n)| {
                ts == &chat.last_msg_ts && *n >= MAX_BACKGROUND_READ_FAILURES
            }) {
                continue;
            }
            let Ok(msgs) = self
                .store
                .list_messages(&chat.key, BACKGROUND_MEDIA_LIMIT, None)
            else {
                continue;
            };
            if msgs.is_empty() {
                self.bg_fetch_in_flight.insert(chat.key.clone());
                let client = self.client.clone();
                let bg_tx = self.bg_tx.clone();
                let chat_key = chat.key.clone();
                let last_msg_ts = chat.last_msg_ts.clone();
                let is_group = chat.is_group;
                tokio::spawn(async move {
                    let result = client
                        .fetch_messages(&chat_key.id, BACKGROUND_MEDIA_LIMIT, None)
                        .await;
                    let _ = bg_tx.send(BackgroundTaskResult::BackgroundChatMessagesFetched {
                        chat: chat_key,
                        last_msg_ts,
                        is_group,
                        result,
                    });
                });
                return;
            }

            let extra_media = self
                .store
                .list_extra_media_for_chat(&chat.key)
                .unwrap_or_default();
            let mut spawned_one = false;
            'msg_loop: for msg in msgs.iter().rev() {
                let mut targets = Vec::new();
                if is_downloadable_message(msg) && !msg.file_size.is_some_and(is_oversized) {
                    targets.push(MediaDownloadTarget {
                        msg_id: msg.msg_id.clone(),
                        filename: msg.filename.clone(),
                        mime_type: msg.mime_type.clone(),
                        media_kind: msg.media_kind,
                        file_size: msg.file_size,
                    });
                }
                if !msg.deleted
                    && let Some(extras) = extra_media.get(&msg.msg_id)
                {
                    for extra in extras {
                        if extra.media_kind.is_downloadable()
                            && !extra.file_size.is_some_and(is_oversized)
                        {
                            targets.push(MediaDownloadTarget {
                                msg_id: extra.media_id.clone(),
                                filename: extra.filename.clone(),
                                mime_type: extra.mime_type.clone(),
                                media_kind: Some(extra.media_kind),
                                file_size: extra.file_size,
                            });
                        }
                    }
                }
                for target in targets {
                    if self
                        .store
                        .is_media_gone(&chat.key, &target.msg_id)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    let key = media_cache_key(&chat.key, &target.msg_id);
                    if self
                        .downloader
                        .resolve_cached_entry(&self.store, &chat.key, &target.msg_id)
                        .is_some()
                    {
                        continue;
                    }
                    if self.drain_tracker.should_skip_auto(&key, now_ms) {
                        continue;
                    }
                    self.spawn_media_download(chat.key.clone(), target, key, true, true);
                    self.bg_burst_files_started += 1;
                    self.bg_drain_pending = true;
                    spawned_one = true;
                    break 'msg_loop;
                }
            }
            if spawned_one {
                return;
            }
            self.background_swept_chats
                .insert(chat.key, chat.last_msg_ts);
        }
        self.bg_drain_pending = false;
    }

    async fn sync_chats(&mut self, reset: bool) -> Result<(), HubError> {
        self.sync_chats_for_provider(reset, None, false).await
    }

    async fn sync_chats_for_provider(
        &mut self,
        reset: bool,
        provider: Option<Provider>,
        skip_open_chat_refetch: bool,
    ) -> Result<(), HubError> {
        let provider = if reset { None } else { provider };
        let hub_chats = self
            .client
            .fetch_archived_and_inbox_chats_for_provider(MAX_ROWS, provider)
            .await?;
        self.commit_fetched_chats(reset, &hub_chats, skip_open_chat_refetch);
        Ok(())
    }

    fn commit_fetched_chats(
        &mut self,
        reset: bool,
        hub_chats: &[HubChat],
        skip_open_chat_refetch: bool,
    ) {
        let now_s = now_epoch_secs();
        let now_ms = now_epoch_millis();

        let mut archive_table = self.store.load_archive_table().unwrap_or_default();
        let mut read_state = self.store.load_read_state().unwrap_or_default();
        let existing_accounts: HashMap<(Provider, String), Account> = self
            .store
            .list_accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|a| ((a.provider, a.account_id.clone()), a))
            .collect();

        let mut accounts_to_upsert: BTreeMap<(Provider, String), Account> = BTreeMap::new();
        let mut core_chats = Vec::with_capacity(hub_chats.len());
        let mut probe_candidates: Vec<(ChatKey, String)> = Vec::new();
        let mut rearchive_kept: Vec<ChatKey> = Vec::new();

        for hc in hub_chats {
            let key = hc.chat_key();
            if hc.provider == Provider::Whatsapp {
                if hc.archived {
                    archive_table.observe_provider_archived(&key, &hc.last_message_ts);
                } else {
                    if archive_table.hold_kept(&key, false, &hc.last_message_ts) {
                        rearchive_kept.push(key.clone());
                    } else {
                        archive_table.forget_provider_unarchived(&key);
                    }
                }
                if archive_table.needs_return_probe(&key, &hc.last_message_ts) {
                    probe_candidates.push((key.clone(), hc.last_message_ts.clone()));
                }
            } else {
                archive_table.observe_local(&key, &hc.last_message_ts);
            }

            let last_ts_sec = unix_seconds(&hc.last_message_ts).unwrap_or(0);
            if last_ts_sec > 0 {
                read_state.observe_chat(&key, last_ts_sec, hc.unread, true);
            }

            let effective_archived = archive_table.is_archived(&key, hc.archived);
            let pinned = self.store.is_pinned(&key).unwrap_or(false);
            let mut chat = hc.to_core_chat(effective_archived && !hc.archived, pinned);
            chat.archived_remote = hc.archived;
            if !effective_archived {
                chat.archived_local = false;
                chat.archived_remote = false;
            }
            if last_ts_sec > 0 && read_state.get(&key).read_ts >= last_ts_sec {
                chat.unread_count = 0;
            }
            core_chats.push(chat);

            let acc_key = (hc.provider, hc.view_account.clone());
            let cached_ws = self
                .store
                .get_account_workspace_name(hc.provider, &hc.view_account)
                .ok()
                .flatten()
                .unwrap_or_default();
            let existing_label = existing_accounts.get(&acc_key).map(|a| a.label.as_str());
            let workspace_name = if hc.provider == Provider::Slack {
                if let Some(url) = normalize_slack_workspace_url(&hc.team_url) {
                    let cached_url = self
                        .store
                        .get_account_workspace_url(Provider::Slack, &hc.view_account)
                        .ok()
                        .flatten();
                    if cached_url.as_deref() != Some(url.as_str()) {
                        let _ = self.store.set_account_workspace_url(
                            Provider::Slack,
                            &hc.view_account,
                            &url,
                        );
                    }
                }
                let resolved = resolve_slack_workspace_name("", &hc.team_name, &cached_ws, None)
                    .unwrap_or_default();
                if !resolved.is_empty() && resolved != cached_ws {
                    let _ = self.store.set_account_workspace_name(
                        Provider::Slack,
                        &hc.view_account,
                        &resolved,
                    );
                }
                resolved
            } else {
                String::new()
            };
            let label = if !workspace_name.is_empty() {
                format_account_label(hc.provider, &hc.view_account, &workspace_name)
            } else if let Some(prev) = existing_label.filter(|l| !l.is_empty()) {
                prev.to_owned()
            } else {
                format_account_label(hc.provider, &hc.view_account, "")
            };
            accounts_to_upsert
                .entry(acc_key)
                .or_insert_with(|| Account {
                    provider: hc.provider,
                    account_id: hc.view_account.clone(),
                    label,
                    state: "connected".to_owned(),
                    sort_order: existing_accounts
                        .get(&(hc.provider, hc.view_account.clone()))
                        .map(|a| a.sort_order)
                        .unwrap_or(0),
                    last_event_at: Some(hc.last_message_ts.clone()),
                });
        }

        for acc in accounts_to_upsert.values() {
            let _ = self.store.upsert_account(acc);
        }
        let mut prefetch_candidates = Vec::new();
        let mut open_chat_to_refetch = None;
        for chat in &core_chats {
            if chat.last_msg_ts.is_empty() {
                continue;
            }
            let previous = self.store.get_chat(&chat.key).ok().flatten();
            let advanced = previous.as_ref().is_none_or(|previous| {
                previous.last_msg_ts.is_empty()
                    || postbox_core::views::compare_message_order(
                        &chat.last_msg_ts,
                        "",
                        &previous.last_msg_ts,
                        "",
                    ) == std::cmp::Ordering::Greater
            });
            let cached = self
                .store
                .list_messages(&chat.key, 1, None)
                .unwrap_or_default();
            let cached_lags = cached.last().is_none_or(|newest| {
                postbox_core::views::compare_message_order(&chat.last_msg_ts, "", &newest.ts, "")
                    == std::cmp::Ordering::Greater
            });
            if Some(&chat.key) == self.open_chat.as_ref() {
                let preview_changed = previous
                    .as_ref()
                    .is_some_and(|previous| previous.last_msg_preview != chat.last_msg_preview);
                if !skip_open_chat_refetch && (advanced || preview_changed || cached_lags) {
                    open_chat_to_refetch = Some(chat.key.clone());
                }
            } else if ((!chat.archived_local && !chat.archived_remote) || chat.unread_count > 0)
                && cached_lags
                && ((advanced && (previous.is_some() || chat.unread_count > 0))
                    || (previous.is_some() && !cached.is_empty()))
            {
                prefetch_candidates.push(chat);
            }
        }
        let _ = self.store.upsert_chats_batch(&core_chats, now_s);
        for hc in hub_chats {
            if hc.provider == Provider::Telegram {
                let _ = self
                    .store
                    .set_chat_ttl_period(&hc.chat_key(), hc.ttl_period);
            }
        }
        if let Some(chat) = open_chat_to_refetch {
            self.spawn_chat_messages_fetch(&chat, OLDER_PAGE_LIMIT, None, true);
        }
        prefetch_candidates.sort_by(|a, b| {
            postbox_core::views::compare_message_order(&b.last_msg_ts, "", &a.last_msg_ts, "")
        });
        for chat in prefetch_candidates {
            self.prefetch_chat_messages(&chat.key);
        }
        let pending = std::mem::take(&mut self.pending_sse_messages);
        self.prefetch_sse_messages(&pending);
        let _ = self.store.save_archive_table(&archive_table);
        if read_state.dirty {
            let _ = self.store.save_read_state(&read_state);
        }

        for key in rearchive_kept {
            let _ = self.store.enqueue_pending_archive(
                &key,
                PendingArchiveIntent::ArchivePending,
                now_ms,
            );
        }

        self.last_sync_mono = Instant::now();
        self.last_sync_wall = now_epoch_secs();
        let _ = self.store.shrink_memory();
        self.emit(SyncEvent::ChatsUpdated { reset });
        self.run_expired_message_purge();
        self.reconcile_telegram_chats();

        for (chat, row_ts) in probe_candidates {
            if !self.probes_in_flight.insert(chat.clone()) {
                continue;
            }
            let client = Arc::clone(&self.client);
            let bg_tx = self.bg_tx.clone();
            let sem = Arc::clone(&self.probe_sem);
            tokio::spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                let result = client.fetch_messages(&chat.id, 20, None).await;
                let _ = bg_tx.send(BackgroundTaskResult::ArchiveProbed {
                    chat,
                    row_ts,
                    result,
                });
            });
        }
    }

    #[cfg(test)]
    async fn sync_chat_messages(
        &mut self,
        chat: &ChatKey,
        limit: usize,
        before: Option<&str>,
    ) -> Result<usize, HubError> {
        let hub_msgs = match self.client.fetch_messages(&chat.id, limit, before).await {
            Ok(messages) => messages,
            Err(err) => {
                self.emit(SyncEvent::MessagesFetchFailed { chat: chat.clone() });
                return Err(err);
            }
        };
        let is_group = self
            .store
            .get_chat(chat)
            .ok()
            .flatten()
            .is_some_and(|c| c.is_group);
        Ok(self.commit_fetched_messages(chat, &hub_msgs, is_group, before, limit))
    }

    fn commit_fetched_messages(
        &mut self,
        chat: &ChatKey,
        hub_msgs: &[HubMessage],
        is_group: bool,
        before: Option<&str>,
        requested_limit: usize,
    ) -> usize {
        let (mut core_msgs, reaction_row_ids, orphan_reactions) =
            fold_hub_messages_and_reactions(hub_msgs, chat, is_group);
        let oldest_live_ts_key = core_msgs
            .iter()
            .map(|msg| canonical_ts_sort_key(&msg.ts))
            .filter(|ts_key| !ts_key.is_empty())
            .min();
        let chat_ttl = self.store.get_chat_ttl_period(chat).unwrap_or(0);
        let now = now_epoch_secs();
        let expiries: Vec<(String, Option<i64>)> = hub_msgs
            .iter()
            .map(|hm| (hm.msg_id.clone(), message_expires_at(chat, hm, chat_ttl)))
            .collect();
        let expired: HashSet<&str> = expiries
            .iter()
            .filter(|(_, expires_at)| expires_at.is_some_and(|at| at <= now))
            .map(|(msg_id, _)| msg_id.as_str())
            .collect();
        core_msgs.retain(|msg| !expired.contains(msg.msg_id.as_str()));
        let added = core_msgs.len();
        let _ = self.store.upsert_messages_batch(&core_msgs);
        let _ = self.store.update_message_expiries(chat, &expiries);
        for hm in hub_msgs {
            if expired.contains(hm.msg_id.as_str()) {
                continue;
            }
            if !hm.extra_files.is_empty() || hm.raw.get("files").is_some() {
                let _ = self
                    .store
                    .upsert_message_extra_media(chat, &hm.msg_id, &hm.extra_files);
            }
        }
        if !reaction_row_ids.is_empty() {
            let _ = self.store.delete_messages_by_ids(chat, &reaction_row_ids);
        }
        for (target_id, reactions) in orphan_reactions {
            if let Ok(Some(mut existing)) = self.store.get_message(chat, &target_id) {
                existing.reactions = reactions;
                let _ = self.store.upsert_messages_batch(&[existing]);
            }
        }
        let mut chat_row_changed = false;
        // Own reactions or replies sent after `read_ts` advance `chat.last_msg_ts` without any new
        // incoming message; fold them into `read_ts` so stale hub unread counts cannot resurface.
        if before.is_none() && !hub_msgs.is_empty() {
            let mut read_state = self.store.load_read_state().unwrap_or_default();
            let read_ts = read_state.get(chat).read_ts;
            if read_ts > 0 {
                let newest_any_ts = hub_msgs
                    .iter()
                    .filter_map(|hm| unix_seconds(&hm.ts))
                    .max()
                    .unwrap_or(0);
                let newest_incoming_ts = hub_msgs
                    .iter()
                    .filter(|hm| !hm.from_me)
                    .filter_map(|hm| unix_seconds(&hm.ts))
                    .max()
                    .unwrap_or(0);
                if newest_any_ts > read_ts
                    && newest_incoming_ts <= read_ts
                    && read_state.mark_read(chat, newest_any_ts)
                {
                    let wm = read_state.get(chat);
                    let _ = self.store.upsert_read_watermark(chat, &wm);
                    if let Ok(Some(mut row)) = self.store.get_chat(chat)
                        && row.unread_count > 0
                    {
                        row.unread_count = 0;
                        let _ = self.store.upsert_chat(&row, now);
                        chat_row_changed = true;
                    }
                }
            }
        }
        // A queued refetch means this page may predate a message that is already cached, so the
        // newer page does the comparing.
        let superseded = self
            .messages_refetch_queued
            .contains_key(&(chat.clone(), None));
        if chat.provider == Provider::Telegram && before.is_none() && !superseded {
            let live_msg_ids: HashSet<String> =
                core_msgs.iter().map(|msg| msg.msg_id.clone()).collect();
            chat_row_changed = self.reconcile_telegram_chat(
                chat,
                &live_msg_ids,
                oldest_live_ts_key.as_deref(),
                hub_msgs.len() >= requested_limit,
            );
        }
        // M5.5 RAM diet: release the page cache after every message batch ingest.
        let _ = self.store.shrink_memory();
        let prepended = if before.is_some() { added } else { 0 };
        let exhausted = before.is_some() && added == 0;
        self.emit(SyncEvent::MessagesUpdated {
            chat: chat.clone(),
            prepended,
            exhausted,
        });
        if chat_row_changed {
            self.emit(SyncEvent::ChatsUpdated { reset: false });
        }
        if !expired.is_empty() {
            self.run_expired_message_purge();
        }
        added
    }

    /// Wipes what Telegram no longer has. Returns whether the chat's sidebar row may differ now.
    fn reconcile_telegram_chat(
        &mut self,
        chat: &ChatKey,
        live_msg_ids: &HashSet<String>,
        oldest_live_ts_key: Option<&str>,
        hub_returned_full_page: bool,
    ) -> bool {
        let row_before = self.store.get_chat(chat).ok().flatten();
        let Ok((wiped, artifacts)) = self.store.reconcile_telegram_messages(
            chat,
            live_msg_ids,
            oldest_live_ts_key,
            hub_returned_full_page,
            media_cache_key,
        ) else {
            return false;
        };
        unlink_wiped_media(self.downloader.cache_dir(), &artifacts);
        self.reconciled_telegram_once.insert(chat.clone());
        wiped > 0 || self.store.get_chat(chat).ok().flatten() != row_before
    }

    fn kick_outbox(&mut self) {
        if self.outbox_in_flight {
            return;
        }
        loop {
            let claimed = match self.store.claim_next_ready_outbox(now_epoch_millis()) {
                Ok(Some(rec)) => rec,
                _ => return,
            };
            if matches!(claimed.kind, OutboxKind::React | OutboxKind::Delete) {
                let _ = self
                    .store
                    .acknowledge_outbox(&claimed.client_id, claimed.attempt_serial);
                continue;
            }
            self.outbox_in_flight = true;
            let client = Arc::clone(&self.client);
            let bg_tx = self.bg_tx.clone();
            tokio::spawn(async move {
                let send_res = match claimed.kind {
                    OutboxKind::Text => {
                        client
                            .send_text(
                                &claimed.chat.id,
                                &claimed.text_body,
                                claimed.reply_to_id.as_deref(),
                                claimed.reply_broadcast,
                                &claimed.client_id,
                            )
                            .await
                    }
                    OutboxKind::File | OutboxKind::Voice => {
                        let path = claimed.staged_file_path.clone();
                        let sha = claimed.file_sha256;
                        let file_bytes = claimed.file_bytes;
                        let bytes = tokio::task::spawn_blocking(move || {
                            let path = path.ok_or("Attachment unavailable")?;
                            let bytes =
                                std::fs::read(path).map_err(|_| "Attachment unavailable")?;
                            if !sha.is_some_and(|sha| {
                                verify_attachment_bytes(&bytes, file_bytes, &sha)
                            }) {
                                return Err("Attachment verification failed");
                            }
                            Ok(bytes)
                        })
                        .await
                        .unwrap_or(Err("Attachment unavailable"));
                        let bytes = match bytes {
                            Ok(bytes) => bytes,
                            Err(notice) => {
                                let _ =
                                    bg_tx.send(BackgroundTaskResult::OutboxAttachmentUnavailable {
                                        claimed,
                                        notice,
                                    });
                                return;
                            }
                        };
                        client
                            .send_file(SendFileRequest {
                                chat: &claimed.chat.id,
                                text: &claimed.text_body,
                                reply_to: claimed.reply_to_id.as_deref().unwrap_or(""),
                                client_id: &claimed.client_id,
                                ptt: claimed.ptt,
                                filename: &claimed.wire_filename,
                                bytes: &bytes,
                            })
                            .await
                    }
                    OutboxKind::React | OutboxKind::Delete => unreachable!(),
                };
                let _ = bg_tx.send(BackgroundTaskResult::OutboxSendDone { claimed, send_res });
            });
            return;
        }
    }

    #[cfg(test)]
    async fn drain_outbox(&mut self) {
        self.kick_outbox();
        while self.outbox_in_flight {
            let result = self.bg_rx.recv().await.unwrap();
            self.handle_bg_result(result);
        }
    }

    fn mark_optimistic_failed(&mut self, chat: &ChatKey, client_id: &str) {
        if let Ok(msgs) = self.store.list_messages(chat, 200, None)
            && let Some(mut msg) = msgs.into_iter().find(|m| m.msg_id == client_id)
        {
            msg.read_status = ReadStatus::Failed;
            let _ = self.store.upsert_message(&msg);
        }
    }

    fn kick_pending_reads(&mut self) {
        if self.mark_read_in_flight {
            return;
        }
        let Ok(queue) = self.store.load_pending_reads() else {
            return;
        };
        let Some(item) = queue.peek_ready(now_epoch_millis().max(0) as u64).cloned() else {
            return;
        };
        let needs_message_id = matches!(
            item.chat.provider,
            Provider::Signal | Provider::Telegram | Provider::Sms
        );
        let msg_id = if needs_message_id {
            let messages = self
                .store
                .list_messages(&item.chat, 80, None)
                .unwrap_or_default();
            select_read_message_id(&messages).map(str::to_owned)
        } else {
            Some(String::new())
        };
        self.mark_read_in_flight = true;
        let client = Arc::clone(&self.client);
        let bg_tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = async {
                let msg_id = match msg_id {
                    Some(id) => id,
                    None => {
                        let messages = client.fetch_messages(&item.chat.id, 20, None).await?;
                        read_message_id(&messages)?
                    }
                };
                client.mark_read(&item.chat.id, &msg_id).await
            }
            .await;
            let _ = bg_tx.send(BackgroundTaskResult::MarkReadDone { item, result });
        });
    }

    #[cfg(test)]
    async fn drain_pending_reads(&mut self) {
        self.kick_pending_reads();
        while self.mark_read_in_flight {
            let result = self.bg_rx.recv().await.unwrap();
            self.handle_bg_result(result);
        }
    }

    fn kick_pending_archives(&mut self) {
        if self.archive_in_flight {
            return;
        }
        let rows = match self.store.list_ready_pending_archives(now_epoch_millis()) {
            Ok(rows) if !rows.is_empty() => rows,
            _ => return,
        };
        let first = &rows[0];
        let rows: Vec<_> = if first.chat.provider == Provider::Whatsapp {
            rows.iter()
                .filter(|row| row.chat.provider == Provider::Whatsapp && row.intent == first.intent)
                .cloned()
                .collect()
        } else {
            vec![first.clone()]
        };
        self.archive_in_flight = true;
        let client = Arc::clone(&self.client);
        let bg_tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let target_archived = rows[0].intent.archived();
            let results = if rows.len() >= 2 {
                let ids: Vec<_> = rows.iter().map(|row| row.chat.id.as_str()).collect();
                match client.archive_batch(&ids, target_archived).await {
                    Ok(items) => items.into_iter().map(|item| item.ok).collect(),
                    Err(_) => vec![false; rows.len()],
                }
            } else {
                let ok = matches!(
                    client.archive(&rows[0].chat.id, target_archived).await,
                    Ok(ArchiveOutcome::Completed | ArchiveOutcome::ManagedLocally)
                );
                vec![ok]
            };
            let _ = bg_tx.send(BackgroundTaskResult::ArchiveBatchDone { rows, results });
        });
    }
}

enum StreamExit {
    Shutdown,
    RestartRequested,
    CleanEof,
    Error(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;
    use postbox_core::archive::ArchiveTable;
    use postbox_core::outbox::{format_client_id, sha256_bytes};
    use postbox_core::read::{PendingReadQueue, ReadWatermark};
    use postbox_ui::create_sync_bridge;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn whatsapp_reaction_folds_onto_parent_and_deletes_stale_bubble() {
        let chat = ChatKey::new(
            Provider::Whatsapp,
            "personal",
            "personal:123@s.whatsapp.net",
        );
        let hub_msgs = postbox_hub::normalize_messages(
            r#"[
                {"MsgID":"personal:m1","ChatJID":"personal:123@s.whatsapp.net","Text":"Hello"},
                {"MsgID":"personal:r1","ChatJID":"personal:123@s.whatsapp.net","SenderJID":"alice","ReactionToID":"personal:m1","ReactionEmoji":"😍","DisplayText":"Reacted 😍 to message"}
            ]"#,
            &chat.id,
        ).unwrap();
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert_message(&hub_msgs[1].to_core_message(&chat, false))
            .unwrap();
        assert_eq!(store.search_messages_fts("Reacted", 10).unwrap().len(), 1);

        let (messages, reaction_ids, orphans) =
            fold_hub_messages_and_reactions(&hub_msgs, &chat, false);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].msg_id, "personal:m1");
        assert_eq!(
            messages[0].reactions,
            vec![postbox_core::Reaction {
                emoji: "😍".into(),
                count: 1,
                from_me: false,
                senders: vec!["alice".into()],
            }]
        );
        assert_eq!(reaction_ids, vec!["personal:r1"]);
        assert!(orphans.is_empty());
        store.upsert_messages_batch(&messages).unwrap();
        assert_eq!(
            store.delete_messages_by_ids(&chat, &reaction_ids).unwrap(),
            1
        );
        assert_eq!(store.list_messages(&chat, 10, None).unwrap(), messages);
        assert!(store.get_message(&chat, "personal:r1").unwrap().is_none());
        assert!(store.search_messages_fts("Reacted", 10).unwrap().is_empty());
    }

    #[test]
    fn reaction_changes_and_removals_follow_timestamp_then_id_order() {
        let chat = ChatKey::new(
            Provider::Whatsapp,
            "personal",
            "personal:123@s.whatsapp.net",
        );
        let hub_msgs = postbox_hub::normalize_messages(
            r#"[
                {"MsgID":"m1","ChatJID":"personal:123@s.whatsapp.net","Text":"Hello","ReactionEmoji":"😍"},
                {"MsgID":"r2","ChatJID":"personal:123@s.whatsapp.net","SenderJID":"alice","Timestamp":"2026-11-26T10:02:00Z","ReactionToID":"m1","ReactionEmoji":" 👍 "},
                {"MsgID":"r1","ChatJID":"personal:123@s.whatsapp.net","SenderJID":"alice","Timestamp":"2026-11-26T10:01:00Z","ReactionToID":"m1","ReactionEmoji":"😍"}
            ]"#,
            &chat.id,
        ).unwrap();
        let (messages, _, orphans) = fold_hub_messages_and_reactions(&hub_msgs, &chat, false);
        assert_eq!(
            messages[0].reactions,
            vec![postbox_core::Reaction {
                emoji: "👍".into(),
                count: 1,
                from_me: false,
                senders: vec!["alice".into()],
            }]
        );
        assert!(orphans.is_empty());

        let mut with_removal = hub_msgs.clone();
        let mut removal = hub_msgs[1].clone();
        removal.msg_id = "r3".into();
        removal.reaction_emoji = "  ".into();
        with_removal.insert(0, removal.clone());
        let (messages, ids, _) = fold_hub_messages_and_reactions(&with_removal, &chat, false);
        assert!(messages[0].reactions.is_empty());
        assert_eq!(ids.len(), 3);

        let (messages, _, orphans) = fold_hub_messages_and_reactions(&[removal], &chat, false);
        assert!(messages.is_empty());
        assert_eq!(orphans.get("m1"), Some(&Vec::new()));
    }

    #[test]
    fn reactions_aggregate_senders_and_unify_own_sender_ids() {
        let chat = ChatKey::new(
            Provider::Whatsapp,
            "personal",
            "personal:123@s.whatsapp.net",
        );
        let hub_msgs = postbox_hub::normalize_messages(
            r#"[
                {"MsgID":"m1","ChatJID":"personal:123@s.whatsapp.net","Text":"Hello"},
                {"MsgID":"r3","ChatJID":"personal:123@s.whatsapp.net","FromMe":true,"SenderJID":"me-new","Timestamp":"2026-11-26T10:03:00Z","ReactionToID":"m1","ReactionEmoji":"😍"},
                {"MsgID":"r2","ChatJID":"personal:123@s.whatsapp.net","SenderJID":"alice","Timestamp":"2026-11-26T10:02:00Z","ReactionToID":"m1","ReactionEmoji":"😍"},
                {"MsgID":"r1","ChatJID":"personal:123@s.whatsapp.net","FromMe":true,"SenderJID":"me-old","Timestamp":"2026-11-26T10:01:00Z","ReactionToID":"m1","ReactionEmoji":"👍"}
            ]"#,
            &chat.id,
        ).unwrap();
        let (messages, _, _) = fold_hub_messages_and_reactions(&hub_msgs, &chat, false);
        assert_eq!(
            messages[0].reactions,
            vec![postbox_core::Reaction {
                emoji: "😍".into(),
                count: 2,
                from_me: true,
                senders: vec!["You".into(), "alice".into()],
            }]
        );
    }

    #[test]
    fn reactions_without_sender_ids_remain_distinct_and_protocol_stubs_are_filtered() {
        let chat = ChatKey::new(
            Provider::Whatsapp,
            "personal",
            "personal:123@s.whatsapp.net",
        );
        let hub_msgs = postbox_hub::normalize_messages(
            r#"[
                {"MsgID":"m1","ChatJID":"personal:123@s.whatsapp.net","Text":"Hello"},
                {"MsgID":"stub","ChatJID":"personal:123@s.whatsapp.net","Text":"(message)"},
                {"MsgID":"r1","ChatJID":"personal:123@s.whatsapp.net","ReactionToID":"m1","ReactionEmoji":"😍"},
                {"MsgID":"r2","ChatJID":"personal:123@s.whatsapp.net","ReactionToID":"m1","ReactionEmoji":"😍"}
            ]"#,
            &chat.id,
        ).unwrap();
        let (messages, _, _) = fold_hub_messages_and_reactions(&hub_msgs, &chat, false);
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].reactions,
            vec![postbox_core::Reaction {
                emoji: "😍".into(),
                count: 2,
                from_me: false,
                senders: Vec::new(),
            }]
        );
    }

    #[test]
    fn slack_folded_reactions_replace_inline_counts_and_preserve_inline_only_parents() {
        let chat = ChatKey::new(Provider::Slack, "T1", "slack:T1:C1");
        let hub_msgs = postbox_hub::normalize_messages(
            r#"[
                {"MsgID":"m1","ChatJID":"slack:T1:C1","Text":"Hello","reactions":[{"name":"thumbsup","count":2,"from_me":true}]},
                {"MsgID":"m2","ChatJID":"slack:T1:C1","Text":"Inline only","reactions":[{"name":"thumbsup","count":3}]},
                {"MsgID":"reaction:aaa","ChatJID":"slack:T1:C1","SenderJID":"U1","ReactionToID":"m1","ReactionEmoji":"👍"},
                {"MsgID":"reaction:bbb","ChatJID":"slack:T1:C1","FromMe":true,"ReactionToID":"m1","ReactionEmoji":"👍"}
            ]"#,
            &chat.id,
        ).unwrap();
        let (messages, ids, orphans) = fold_hub_messages_and_reactions(&hub_msgs, &chat, true);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0].reactions,
            vec![postbox_core::Reaction {
                emoji: "👍".into(),
                count: 2,
                from_me: true,
                senders: vec!["You".into(), "U1".into()],
            }]
        );
        assert_eq!(
            messages[1].reactions,
            vec![postbox_core::Reaction {
                emoji: "👍".into(),
                count: 3,
                from_me: false,
                senders: Vec::new(),
            }]
        );
        assert_eq!(ids, vec!["reaction:aaa", "reaction:bbb"]);
        assert!(orphans.is_empty());
    }

    #[test]
    fn slack_fold_keeps_several_reactions_per_person_and_inline_from_me() {
        let chat = ChatKey::new(Provider::Slack, "T1", "slack:T1:C1");
        let hub_msgs = postbox_hub::normalize_messages(
            r#"[
                {"MsgID":"m1","ChatJID":"slack:T1:C1","Text":"Hello","reactions":[{"name":"thumbsup","count":1,"from_me":true},{"name":"tada","count":2}]},
                {"MsgID":"reaction:a","ChatJID":"slack:T1:C1","SenderJID":"U1","Timestamp":"2026-11-26T10:01:00Z","ReactionToID":"m1","ReactionEmoji":"🎉"},
                {"MsgID":"reaction:b","ChatJID":"slack:T1:C1","SenderJID":"U1","Timestamp":"2026-11-26T10:02:00Z","ReactionToID":"m1","ReactionEmoji":"😂"},
                {"MsgID":"reaction:c","ChatJID":"slack:T1:C1","SenderJID":"U2","Timestamp":"2026-11-26T10:03:00Z","ReactionToID":"m1","ReactionEmoji":"🎉"}
            ]"#,
            &chat.id,
        ).unwrap();
        let (messages, _, _) = fold_hub_messages_and_reactions(&hub_msgs, &chat, true);
        let mut expected = vec![
            postbox_core::Reaction {
                emoji: "👍".into(),
                count: 1,
                from_me: true,
                senders: vec!["You".into()],
            },
            postbox_core::Reaction {
                emoji: "🎉".into(),
                count: 2,
                from_me: false,
                senders: vec!["U1".into(), "U2".into()],
            },
            postbox_core::Reaction {
                emoji: "😂".into(),
                count: 1,
                from_me: false,
                senders: vec!["U1".into()],
            },
        ];
        expected.sort_by(|a, b| a.emoji.cmp(&b.emoji));
        assert_eq!(messages[0].reactions, expected);
    }

    #[test]
    fn slack_fold_trusts_your_removal_row_over_a_stale_inline_count() {
        let chat = ChatKey::new(Provider::Slack, "T1", "slack:T1:C1");
        let hub_msgs = postbox_hub::normalize_messages(
            r#"[
                {"MsgID":"m1","ChatJID":"slack:T1:C1","Text":"Hello","reactions":[{"name":"thumbsup","count":2,"from_me":true}]},
                {"MsgID":"reaction:a","ChatJID":"slack:T1:C1","SenderJID":"U1","Timestamp":"2026-11-26T10:01:00Z","ReactionToID":"m1","ReactionEmoji":"👍"},
                {"MsgID":"reaction:b","ChatJID":"slack:T1:C1","FromMe":true,"Timestamp":"2026-11-26T10:02:00Z","ReactionToID":"m1","ReactionEmoji":"👍"},
                {"MsgID":"reaction:c","ChatJID":"slack:T1:C1","FromMe":true,"Timestamp":"2026-11-26T10:03:00Z","ReactionToID":"m1","ReactionEmoji":""}
            ]"#,
            &chat.id,
        ).unwrap();
        let (messages, _, _) = fold_hub_messages_and_reactions(&hub_msgs, &chat, true);
        assert_eq!(
            messages[0].reactions,
            vec![postbox_core::Reaction {
                emoji: "👍".into(),
                count: 1,
                from_me: false,
                senders: vec!["U1".into()],
            }]
        );
    }

    /// Each chip as `(emoji, count, from_me, senders)`.
    fn chips(message: &Message) -> Vec<(&str, u32, bool, Vec<&str>)> {
        message
            .reactions
            .iter()
            .map(|r| {
                let senders = r.senders.iter().map(String::as_str).collect();
                (r.emoji.as_str(), r.count, r.from_me, senders)
            })
            .collect()
    }

    #[test]
    fn whatsapp_group_reactions_name_every_reactor_and_follow_emoji_changes() {
        let chat = ChatKey::new(Provider::Whatsapp, "personal", "personal:123@g.us");
        let mut hub_msgs = postbox_hub::normalize_messages(
            r#"[
                {"MsgID":"m1","ChatJID":"personal:123@g.us","Text":"Hello"},
                {"MsgID":"r1","ChatJID":"personal:123@g.us","SenderJID":"1@s.whatsapp.net","SenderName":"Paul Belaj","Timestamp":"2026-11-26T10:01:00Z","ReactionToID":"m1","ReactionEmoji":"👍"},
                {"MsgID":"r2","ChatJID":"personal:123@g.us","SenderJID":"2@s.whatsapp.net","SenderName":"Markus Dallapiazza","Timestamp":"2026-11-26T10:02:00Z","ReactionToID":"m1","ReactionEmoji":"👍"},
                {"MsgID":"r3","ChatJID":"personal:123@g.us","FromMe":true,"SenderJID":"3@s.whatsapp.net","SenderName":"+44 1","Timestamp":"2026-11-26T10:03:00Z","ReactionToID":"m1","ReactionEmoji":"👍"},
                {"MsgID":"r4","ChatJID":"personal:123@g.us","SenderJID":"4@lid","Timestamp":"2026-11-26T10:04:00Z","ReactionToID":"m1","ReactionEmoji":"👍"}
            ]"#,
            &chat.id,
        )
        .unwrap();
        let (messages, _, _) = fold_hub_messages_and_reactions(&hub_msgs, &chat, true);
        let everyone = vec!["You", "4", "Markus Dallapiazza", "Paul Belaj"];
        assert_eq!(chips(&messages[0]), vec![("👍", 4, true, everyone)]);

        // Paul moves to another emoji and Markus takes theirs off.
        for (row, msg_id, emoji) in [(1, "r5", "😂"), (2, "r6", "")] {
            let mut change = hub_msgs[row].clone();
            change.msg_id = msg_id.into();
            change.ts = "2026-11-26T10:05:00Z".into();
            change.reaction_emoji = emoji.into();
            hub_msgs.push(change);
        }
        let (messages, _, _) = fold_hub_messages_and_reactions(&hub_msgs, &chat, true);
        assert_eq!(
            chips(&messages[0]),
            vec![
                ("👍", 2, true, vec!["You", "4"]),
                ("😂", 1, false, vec!["Paul Belaj"]),
            ]
        );
    }

    #[test]
    fn slack_merge_keeps_reactor_names_with_the_larger_inline_count() {
        let chat = ChatKey::new(Provider::Slack, "T1", "slack:T1:C1");
        let hub_msgs = postbox_hub::normalize_messages(
            r#"[
                {"MsgID":"m1","ChatJID":"slack:T1:C1","Text":"Hello","reactions":[{"name":"orange_heart","count":13},{"name":"thumbsup","count":2,"from_me":true}]},
                {"MsgID":"reaction:a","ChatJID":"slack:T1:C1","SenderJID":"U1","SenderName":"Kamil Grzegorzewicz","ReactionToID":"m1","ReactionEmoji":":orange_heart:"},
                {"MsgID":"reaction:b","ChatJID":"slack:T1:C1","SenderJID":"U1","SenderName":"Kamil Grzegorzewicz","ReactionToID":"m1","ReactionEmoji":":thumbsup:"}
            ]"#,
            &chat.id,
        )
        .unwrap();
        let (messages, _, _) = fold_hub_messages_and_reactions(&hub_msgs, &chat, true);
        assert_eq!(
            chips(&messages[0]),
            vec![
                (":orange_heart:", 13, false, vec!["Kamil Grzegorzewicz"]),
                ("👍", 2, true, vec!["You", "Kamil Grzegorzewicz"]),
            ]
        );
    }

    #[test]
    fn signal_own_reaction_with_a_raw_uuid_name_reads_you() {
        let chat = ChatKey::new(Provider::Signal, "main", "signal:g1");
        let hub_msgs = postbox_hub::normalize_messages(
            r#"[
                {"MsgID":"m1","ChatJID":"signal:g1","Text":"Hello"},
                {"MsgID":"r1","ChatJID":"signal:g1","FromMe":true,"SenderJID":"u-1","SenderName":"0b9f7c1e-52ab-4c0e-9d55-0c6f2f1f7a11","ReactionToID":"m1","ReactionEmoji":"👍"}
            ]"#,
            &chat.id,
        )
        .unwrap();
        let (messages, _, _) = fold_hub_messages_and_reactions(&hub_msgs, &chat, true);
        assert_eq!(chips(&messages[0]), vec![("👍", 1, true, vec!["You"])]);
    }

    #[tokio::test]
    async fn foreground_and_background_sync_fold_reactions_and_update_cached_orphan_targets() {
        let chat = ChatKey::new(
            Provider::Whatsapp,
            "personal",
            "personal:123@s.whatsapp.net",
        );
        let payload = r#"[
            {"MsgID":"personal:m1","ChatJID":"personal:123@s.whatsapp.net","Text":"Hello"},
            {"MsgID":"personal:r1","ChatJID":"personal:123@s.whatsapp.net","SenderJID":"alice","ReactionToID":"personal:m1","ReactionEmoji":"😍","DisplayText":"Reacted 😍 to message"}
        ]"#;
        let hub_msgs = postbox_hub::normalize_messages(payload, &chat.id).unwrap();
        let state = Arc::new(Mutex::new(MockState::default()));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        for background in [false, true] {
            let mut store = Store::open_in_memory().unwrap();
            store
                .upsert_message(&hub_msgs[1].to_core_message(&chat, false))
                .unwrap();
            let client = HubClient::new(endpoint.clone(), "test-token").unwrap();
            let (_bridge, worker) = create_sync_bridge();
            let mut engine = SyncEngine::new(client, store, worker);
            state
                .lock()
                .unwrap()
                .messages_by_chat
                .insert(chat.id.clone(), payload.into());
            if background {
                engine.handle_bg_result(BackgroundTaskResult::BackgroundChatMessagesFetched {
                    chat: chat.clone(),
                    last_msg_ts: String::new(),
                    is_group: false,
                    result: Ok(hub_msgs.clone()),
                });
            } else {
                assert_eq!(engine.sync_chat_messages(&chat, 10, None).await.unwrap(), 1);
            }
            let stored = engine.store.list_messages(&chat, 10, None).unwrap();
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].msg_id, "personal:m1");
            assert_eq!(
                stored[0].reactions,
                vec![postbox_core::Reaction {
                    emoji: "😍".into(),
                    count: 1,
                    from_me: false,
                    senders: vec!["alice".into()],
                }]
            );
            assert!(
                engine
                    .store
                    .search_messages_fts("Reacted", 10)
                    .unwrap()
                    .is_empty()
            );

            for emoji in ["👍", ""] {
                let mut reaction = hub_msgs[1].clone();
                reaction.reaction_emoji = emoji.into();
                let orphan_payload = serde_json::json!([{
                    "MsgID": reaction.msg_id, "ChatJID": chat.id,
                    "SenderJID": "alice", "ReactionToID": "personal:m1", "ReactionEmoji": emoji,
                }])
                .to_string();
                state
                    .lock()
                    .unwrap()
                    .messages_by_chat
                    .insert(chat.id.clone(), orphan_payload);
                if background {
                    engine.handle_bg_result(BackgroundTaskResult::BackgroundChatMessagesFetched {
                        chat: chat.clone(),
                        last_msg_ts: String::new(),
                        is_group: false,
                        result: Ok(vec![reaction]),
                    });
                } else {
                    assert_eq!(engine.sync_chat_messages(&chat, 10, None).await.unwrap(), 0);
                }
                let mut expected = stored[0].clone();
                expected.reactions = if emoji.is_empty() {
                    vec![]
                } else {
                    vec![postbox_core::Reaction {
                        emoji: emoji.into(),
                        count: 1,
                        from_me: false,
                        senders: vec!["alice".into()],
                    }]
                };
                assert_eq!(
                    engine.store.get_message(&chat, "personal:m1").unwrap(),
                    Some(expected.clone())
                );
                assert_eq!(
                    engine.store.list_messages(&chat, 10, None).unwrap(),
                    vec![expected]
                );
            }
        }
        server.abort();
    }

    #[test]
    fn confirmed_message_ids_use_the_whatsapp_account_prefix() {
        let cid = format_client_id([0x34; 16]);
        for (provider, account, chat_id, raw_id, expected) in [
            (
                Provider::Whatsapp,
                "other",
                "personal:123@s.whatsapp.net",
                "3EB0ABC",
                "personal:3EB0ABC",
            ),
            (
                Provider::Whatsapp,
                "personal",
                "personal:123@s.whatsapp.net",
                "work:3EB0ABC",
                "work:3EB0ABC",
            ),
            (
                Provider::Whatsapp,
                "personal",
                "personal:123@s.whatsapp.net",
                "",
                cid.as_str(),
            ),
            (Provider::Slack, "T1", "slack:T1:C1", "3EB0ABC", "3EB0ABC"),
            (
                Provider::Whatsapp,
                "personal",
                "123@s.whatsapp.net",
                "3EB0ABC",
                "personal:3EB0ABC",
            ),
            (
                Provider::Whatsapp,
                "personal",
                ":123@s.whatsapp.net",
                "3EB0ABC",
                "personal:3EB0ABC",
            ),
            (
                Provider::Whatsapp,
                "",
                "123@s.whatsapp.net",
                "3EB0ABC",
                "3EB0ABC",
            ),
        ] {
            let chat = ChatKey::new(provider, account, chat_id);
            assert_eq!(normalize_confirmed_msg_id(&chat, raw_id, &cid), expected);
        }
    }

    #[tokio::test]
    async fn unprefixed_whatsapp_send_and_next_sync_keep_one_message_poru_34() {
        let chat = ChatKey::new(
            Provider::Whatsapp,
            "personal",
            "personal:777@s.whatsapp.net",
        );
        let state = Arc::new(Mutex::new(MockState {
            send_reply_template: Some(
                r#"{"client_id":"{cid}","status":"sent","msg_id":"3EB0ABC"}"#.into(),
            ),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let mut store = Store::open_in_memory().unwrap();
        let cid = format_client_id([0x34; 16]);
        store
            .enqueue_outbox(&OutboxRecord::new_text(
                cid,
                chat.clone(),
                "one outgoing message",
                None,
                false,
                1_000,
            ))
            .unwrap();
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, store, worker);
        engine.drain_outbox().await;
        let after_send = engine.store.list_messages(&chat, 10, None).unwrap();
        assert_eq!(after_send.len(), 1);
        assert_eq!(after_send[0].msg_id, "personal:3EB0ABC");
        assert_eq!(after_send[0].read_status, ReadStatus::Sent);
        assert_eq!(state.lock().unwrap().send_count, 1);

        state.lock().unwrap().messages_by_chat.insert(
            chat.id.clone(),
            serde_json::json!([{
                "MsgID": "personal:3EB0ABC",
                "ChatJID": chat.id,
                "FromMe": true,
                "Timestamp": after_send[0].ts,
                "Text": "one outgoing message",
                "DeliveredTo": 1,
            }])
            .to_string(),
        );
        for _ in 0..2 {
            assert_eq!(engine.sync_chat_messages(&chat, 10, None).await.unwrap(), 1);
            let stored = engine.store.list_messages(&chat, 10, None).unwrap();
            assert_eq!(stored.len(), 1, "one bubble, got {stored:?}");
            assert_eq!(stored[0].msg_id, "personal:3EB0ABC");
            assert_eq!(stored[0].read_status, ReadStatus::Delivered);
            assert_eq!(
                engine
                    .store
                    .search_messages_fts("outgoing", 10)
                    .unwrap()
                    .len(),
                1
            );
        }
        server.abort();
    }

    /// End-to-end PORU-25: an unconfirmed send lands under the local `client_id`, then the next
    /// sync returns the real server row. The timeline and the search index must hold one bubble.
    #[tokio::test]
    async fn unconfirmed_text_send_collapses_into_synced_server_copy_poru_25() {
        for background in [false, true] {
            let chat = ChatKey::new(
                Provider::Whatsapp,
                "personal",
                "personal:777@s.whatsapp.net",
            );
            let state = Arc::new(Mutex::new(MockState::default()));
            state.lock().unwrap().send_reply_template =
                Some(r#"{"client_id":"{cid}","status":"sent"}"#.to_owned());
            let (endpoint, server) = start_mock_server(state.clone()).await;

            let mut store = Store::open_in_memory().unwrap();
            let cid = format_client_id([0x5A; 16]);
            store
                .enqueue_outbox(&OutboxRecord::new_text(
                    cid.clone(),
                    chat.clone(),
                    "https://x.com/liam_fallen/status/1",
                    None,
                    false,
                    1_000,
                ))
                .unwrap();

            let client = HubClient::new(endpoint.clone(), "test-token").unwrap();
            let (_bridge, worker) = create_sync_bridge();
            let mut engine = SyncEngine::new(client, store, worker);
            engine.drain_outbox().await;

            // Hub confirmed without a server id, so the row stays keyed by the local client id.
            let after_send = engine.store.list_messages(&chat, 10, None).unwrap();
            assert_eq!(after_send.len(), 1);
            assert_eq!(after_send[0].msg_id, cid);

            let payload = serde_json::json!({
                "MsgID": "3EB0A1B2C3D4E5",
                "ChatJID": chat.id,
                "FromMe": true,
                "Timestamp": after_send[0].ts,
                "Text": "https://x.com/liam_fallen/status/1",
            })
            .to_string();
            state
                .lock()
                .unwrap()
                .messages_by_chat
                .insert(chat.id.clone(), format!("[{payload}]"));
            if background {
                let fetched = engine
                    .client
                    .fetch_messages(&chat.id, 20, None)
                    .await
                    .unwrap();
                engine.handle_bg_result(BackgroundTaskResult::BackgroundChatMessagesFetched {
                    chat: chat.clone(),
                    last_msg_ts: String::new(),
                    is_group: false,
                    result: Ok(fetched),
                });
            } else {
                engine.sync_chat_messages(&chat, 10, None).await.unwrap();
            }

            let stored = engine.store.list_messages(&chat, 10, None).unwrap();
            assert_eq!(stored.len(), 1, "one bubble, got {stored:?}");
            assert_eq!(stored[0].msg_id, "3EB0A1B2C3D4E5");
            assert_eq!(
                engine
                    .store
                    .search_messages_fts("liam_fallen", 10)
                    .unwrap()
                    .len(),
                1
            );
            server.abort();
        }
    }

    /// PORU-25 for the screenshot's image bubble: a filename-only local row must give way to the
    /// server row that carries the real byte size.
    #[tokio::test]
    async fn unconfirmed_file_send_keeps_server_file_size_poru_25() {
        let chat = ChatKey::new(
            Provider::Whatsapp,
            "personal",
            "personal:888@s.whatsapp.net",
        );
        let cid = format_client_id([0x6B; 16]);
        let dir = TestDir::new("poru25");
        let path = dir.join("{CDAA5B2F}.png");
        let bytes = b"PNG-bytes-for-the-dedup-test";
        std::fs::write(&path, bytes).unwrap();

        let state = Arc::new(Mutex::new(MockState::default()));
        state.lock().unwrap().send_reply_template =
            Some(r#"{"client_id":"{cid}","status":"sent"}"#.to_owned());
        let (endpoint, server) = start_mock_server(state.clone()).await;

        let mut store = Store::open_in_memory().unwrap();
        store
            .enqueue_outbox(&OutboxRecord::new_file(
                cid.clone(),
                chat.clone(),
                "",
                None,
                path.to_string_lossy(),
                "{CDAA5B2F-0000-4000-8000-000000000000}.png",
                sha256_bytes(bytes),
                bytes.len() as u64,
                1_000,
            ))
            .unwrap();

        let client = HubClient::new(endpoint.clone(), "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, store, worker);
        engine.drain_outbox().await;

        let mut local = engine.store.list_messages(&chat, 10, None).unwrap();
        assert_eq!(local.len(), 1);
        local[0].file_size = None;
        engine.store.upsert_message(&local[0]).unwrap();

        let payload = serde_json::json!({
            "MsgID": "3EB0F11E",
            "ChatJID": chat.id,
            "FromMe": true,
            "Timestamp": local[0].ts,
            "MediaType": "document",
            "Filename": "{CDAA5B2F-0000-4000-8000-000000000000}.png",
            "FileSize": 115_000,
        })
        .to_string();
        state
            .lock()
            .unwrap()
            .messages_by_chat
            .insert(chat.id.clone(), format!("[{payload}]"));
        engine.sync_chat_messages(&chat, 10, None).await.unwrap();

        let stored = engine.store.list_messages(&chat, 10, None).unwrap();
        assert_eq!(stored.len(), 1, "one bubble, got {stored:?}");
        assert_eq!(stored[0].msg_id, "3EB0F11E");
        assert_eq!(stored[0].file_size, Some(115_000));

        server.abort();
    }

    fn sse_event(kind: &str, chat: &str, account: &str) -> SseEvent {
        SseEvent {
            id: 1,
            account: account.to_owned(),
            chat: chat.to_owned(),
            ts: String::new(),
            kind: kind.to_owned(),
        }
    }

    #[test]
    fn sse_event_provider_recognizes_prefixes_jids_and_account_fallback() {
        for (chat, provider) in [
            ("slack:T1:C1", Provider::Slack),
            ("telegram:123", Provider::Telegram),
            ("signal:u1", Provider::Signal),
            ("sms:conv-42", Provider::Sms),
        ] {
            for account in ["", "account"] {
                assert_eq!(
                    sse_event_provider(&sse_event("msg", chat, account)),
                    Some(provider)
                );
            }
        }
        for suffix in [
            "@s.whatsapp.net",
            "@g.us",
            "@lid",
            "@broadcast",
            "@newsletter",
            "@c.us",
        ] {
            for prefix in ["", "personal:"] {
                let chat = format!("{prefix}123{suffix}");
                assert_eq!(
                    sse_event_provider(&sse_event("msg", &chat, "")),
                    Some(Provider::Whatsapp)
                );
            }
        }
        for chat in ["", "unknown", "personal:123@s.whatsapp.net"] {
            assert_eq!(
                sse_event_provider(&sse_event("msg", chat, "personal")),
                Some(Provider::Whatsapp)
            );
        }
        for chat in ["", "unknown", "slack", "123@s.whatsapp.net.invalid"] {
            assert_eq!(sse_event_provider(&sse_event("msg", chat, "")), None);
        }
    }

    #[test]
    fn sse_batch_target_provider_requires_one_known_provider_without_resets() {
        assert_eq!(sse_batch_target_provider(&[]), None);
        for (chat, provider) in [
            ("personal:123@s.whatsapp.net", Provider::Whatsapp),
            ("slack:T1:C1", Provider::Slack),
            ("telegram:123", Provider::Telegram),
            ("signal:u1", Provider::Signal),
            ("sms:conv-42", Provider::Sms),
        ] {
            let event = sse_event("msg", chat, "");
            assert_eq!(
                sse_batch_target_provider(std::slice::from_ref(&event)),
                Some(provider)
            );
            assert_eq!(
                sse_batch_target_provider(&[event.clone(), sse_event("read", chat, "")]),
                Some(provider)
            );
            for other in [
                sse_event("msg", "unknown", ""),
                sse_event("reset", chat, ""),
            ] {
                assert_eq!(
                    sse_batch_target_provider(&[event.clone(), other.clone()]),
                    None
                );
                assert_eq!(sse_batch_target_provider(&[other, event.clone()]), None);
            }
        }
        assert_eq!(
            sse_batch_target_provider(&[
                sse_event("msg", "personal:123@s.whatsapp.net", "personal"),
                sse_event("msg", "slack:T1:C1", ""),
            ]),
            None
        );
        assert_eq!(
            sse_batch_target_provider(&[sse_event("reset", "", "")]),
            None
        );
        assert_eq!(
            sse_batch_target_provider(&[sse_event("msg", "unknown", "")]),
            None
        );
    }

    #[test]
    fn sse_batch_hits_open_chat_ignores_resets_empty_and_unrelated_chats() {
        let open_chat = ChatKey::new(
            Provider::Whatsapp,
            "personal",
            "personal:123@s.whatsapp.net",
        );
        let unrelated = sse_event("msg", "personal:456@s.whatsapp.net", "personal");
        assert!(!sse_batch_hits_open_chat(&[], &open_chat));
        assert!(!sse_batch_hits_open_chat(
            std::slice::from_ref(&unrelated),
            &open_chat
        ));
        assert!(!sse_batch_hits_open_chat(
            &[sse_event("reset", &open_chat.id, "personal")],
            &open_chat
        ));
        assert!(sse_batch_hits_open_chat(
            &[unrelated, sse_event("msg", &open_chat.id, "personal")],
            &open_chat
        ));
        let empty_chat = ChatKey::new(Provider::Whatsapp, "personal", "");
        assert!(!sse_batch_hits_open_chat(
            &[sse_event("msg", "", "personal")],
            &empty_chat
        ));
    }

    #[test]
    fn sse_open_chat_matches_only_same_account_whatsapp_lid_aliases() {
        let chat = ChatKey::new(
            Provider::Whatsapp,
            "personal",
            "personal:123@s.whatsapp.net",
        );
        for (id, account, expected) in [
            ("personal:123@s.whatsapp.net", "personal", true),
            ("personal:999@lid", "personal", true),
            ("personal:999@lid", "", true),
            ("work:999@lid", "work", false),
            ("personal:999@lid", "work", false),
            ("personal:999@s.whatsapp.net", "personal", false),
        ] {
            assert_eq!(
                sse_batch_hits_open_chat(&[sse_event("msg", id, account)], &chat),
                expected,
                "id={id}, account={account}"
            );
        }
        let lid_chat = ChatKey::new(Provider::Whatsapp, "personal", "personal:999@lid");
        assert!(sse_batch_hits_open_chat(
            &[sse_event("msg", &chat.id, "personal")],
            &lid_chat
        ));
        assert!(!sse_batch_hits_open_chat(
            &[sse_event("msg", "work:123@s.whatsapp.net", "work")],
            &lid_chat
        ));
        let telegram = ChatKey::new(Provider::Telegram, "personal", &chat.id);
        assert!(!sse_batch_hits_open_chat(
            &[sse_event("msg", "personal:999@lid", "personal")],
            &telegram
        ));
    }

    /// Drains queued bridge events and returns the first one that is not the
    /// audio worker's startup `MicrophonesUpdated`, which arrives whenever it
    /// runs, so the tests cannot rely on it being first in the channel.
    fn next_non_mic_event(event_rx: &async_channel::Receiver<SyncEvent>) -> SyncEvent {
        std::iter::from_fn(|| event_rx.try_recv().ok())
            .find(|event| !matches!(event, SyncEvent::MicrophonesUpdated(_)))
            .expect("bridge must emit an event other than MicrophonesUpdated")
    }

    async fn finish_message_and_chat_fetches(engine: &mut SyncEngine) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !engine.messages_in_flight.is_empty()
                || !engine.probes_in_flight.is_empty()
                || engine.chats_in_flight
            {
                let result = engine.bg_rx.recv().await.unwrap();
                engine.handle_bg_result(result);
            }
        })
        .await
        .expect("background sync must complete");
    }

    #[derive(Default)]
    struct MockState {
        chat_fetches: Vec<String>,
        chats_archived: String,
        chats_inbox: String,
        messages_by_chat: HashMap<String, String>,
        message_fetches: Vec<String>,
        message_statuses: HashMap<String, u16>,
        response_gates: HashMap<String, Arc<tokio::sync::Semaphore>>,
        avatar_statuses: HashMap<String, u16>,
        request_tx: Option<mpsc::UnboundedSender<String>>,
        events_body: String,
        event_chunks: Option<mpsc::UnboundedReceiver<String>>,
        mark_read_bodies: Vec<String>,
        send_count: usize,
        /// Reply body for `/v1/wazig/send`; `{cid}` is replaced with the request's client id.
        send_reply_template: Option<String>,
        /// Status for `/v1/wazig/send`; `None` answers 200.
        send_status: Option<u16>,
        delete_bodies: Vec<String>,
        /// Status for `/v1/wazig/delete`; `None` answers 200.
        delete_status: Option<u16>,
        delete_error_body: Option<String>,
    }

    async fn start_mock_server(
        state: Arc<Mutex<MockState>>,
    ) -> (Endpoint, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{}", addr.port()), true).unwrap();

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let st = state.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let Ok(n) = sock.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                    let content_len: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let Ok(n) = sock.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let req_line = head.lines().next().unwrap_or("");
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let target = parts.next().unwrap_or("");
                    let body = String::from_utf8_lossy(&buf[header_end..]).into_owned();

                    let (status, resp_body) = if method == "GET"
                        && target.starts_with("/v1/wazig/chats?")
                    {
                        let mut g = st.lock().unwrap();
                        g.chat_fetches.push(target.to_owned());
                        if target.contains("archived=true") {
                            (200, g.chats_archived.clone())
                        } else {
                            (200, g.chats_inbox.clone())
                        }
                    } else if method == "GET" && target.starts_with("/v1/wazig/messages?") {
                        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
                        let chat_raw = query
                            .split('&')
                            .find_map(|kv| kv.strip_prefix("chat="))
                            .unwrap_or("");
                        let chat = chat_raw.replace("%3A", ":").replace("%40", "@");
                        let mut g = st.lock().unwrap();
                        g.message_fetches.push(chat.clone());
                        let payload = g
                            .messages_by_chat
                            .get(&chat)
                            .cloned()
                            .unwrap_or_else(|| "[]".to_owned());
                        (*g.message_statuses.get(&chat).unwrap_or(&200), payload)
                    } else if method == "GET" && target.starts_with("/v1/wazig/avatar/") {
                        let chat = target
                            .trim_start_matches("/v1/wazig/avatar/")
                            .replace("%3A", ":")
                            .replace("%40", "@");
                        let status = st
                            .lock()
                            .unwrap()
                            .avatar_statuses
                            .get(&chat)
                            .copied()
                            .unwrap_or(404);
                        let body = if status == 202 {
                            r#"{"status":"queued"}"#
                        } else {
                            "{}"
                        };
                        (status, body.to_owned())
                    } else if method == "GET" && target == "/v1/wazig/events" {
                        (200, st.lock().unwrap().events_body.clone())
                    } else if method == "POST" && target == "/v1/wazig/mark-read" {
                        st.lock().unwrap().mark_read_bodies.push(body);
                        (200, "{}".to_owned())
                    } else if method == "POST" && target == "/v1/wazig/delete" {
                        let mut g = st.lock().unwrap();
                        g.delete_bodies.push(body);
                        (
                            g.delete_status.unwrap_or(200),
                            g.delete_error_body
                                .clone()
                                .unwrap_or_else(|| "{}".to_owned()),
                        )
                    } else if method == "POST" && target == "/v1/wazig/archive" {
                        (200, "{}".to_owned())
                    } else if method == "POST" && target == "/v1/wazig/send" {
                        let mut g = st.lock().unwrap();
                        g.send_count += 1;
                        let seq = g.send_count;
                        // `client_id` arrives as a multipart field or in the JSON body.
                        let cid = body
                            .split("name=\"client_id\"\r\n\r\n")
                            .nth(1)
                            .and_then(|s| s.split("\r\n").next())
                            .map(str::to_owned)
                            .or_else(|| {
                                let marker = "\"client_id\":\"";
                                let tail = body.split_once(marker)?.1;
                                Some(tail.split('"').next()?.to_owned())
                            })
                            .unwrap_or_else(|| "00000000000000000000000000000000".to_owned());
                        if let Some(template) = g.send_reply_template.clone() {
                            (
                                g.send_status.unwrap_or(200),
                                template.replace("{cid}", &cid),
                            )
                        } else {
                            (
                                200,
                                format!(
                                    "{{\"client_id\":\"{cid}\",\"msg_id\":\"srv_{seq}\",\"ts\":\"2026-11-26T12:00:00Z\",\"status\":\"sent\"}}"
                                ),
                            )
                        }
                    } else {
                        (404, "{}".to_owned())
                    };

                    let gate = {
                        let state = st.lock().unwrap();
                        if let Some(tx) = &state.request_tx {
                            let _ = tx.send(target.to_owned());
                        }
                        let key = if target.starts_with("/v1/wazig/messages?") {
                            target
                                .split_once('?')
                                .and_then(|(_, query)| {
                                    query.split('&').find_map(|kv| kv.strip_prefix("chat="))
                                })
                                .unwrap_or("")
                                .replace("%3A", ":")
                                .replace("%40", "@")
                        } else if target.starts_with("/v1/wazig/chats?") {
                            "chats".to_owned()
                        } else {
                            target.to_owned()
                        };
                        state.response_gates.get(&key).cloned()
                    };
                    if let Some(gate) = gate {
                        let permit = gate.acquire().await.unwrap();
                        permit.forget();
                    }
                    if target == "/v1/wazig/events" {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{resp_body}\r\n",
                            resp_body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let chunks = st.lock().unwrap().event_chunks.take();
                        if let Some(mut chunks) = chunks {
                            while let Some(chunk) = chunks.recv().await {
                                let frame = format!("{:x}\r\n{chunk}\r\n", chunk.len());
                                if sock.write_all(frame.as_bytes()).await.is_err() {
                                    return;
                                }
                            }
                        } else {
                            let _ = sock.read(&mut tmp).await;
                        }
                        return;
                    }
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (endpoint, handle)
    }

    #[tokio::test]
    async fn stalled_delete_and_outbox_send_do_not_block_live_business_messages() {
        for sending in [false, true] {
            let chat = ChatKey::new(
                Provider::Whatsapp,
                "business",
                "business:61433067908@s.whatsapp.net",
            );
            let path = if sending {
                "/v1/wazig/send"
            } else {
                "/v1/wazig/delete"
            };
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let (request_tx, mut request_rx) = mpsc::unbounded_channel();
            let (event_tx, event_rx) = mpsc::unbounded_channel();
            let state = Arc::new(Mutex::new(MockState {
                chats_archived: "[]".into(),
                chats_inbox: "[]".into(),
                events_body: ": ready\n\n".into(),
                event_chunks: Some(event_rx),
                messages_by_chat: HashMap::from([(
                    chat.id.clone(),
                    serde_json::json!([{
                        "MsgID": "business:new1",
                        "ChatJID": chat.id,
                        "Text": "new from Matt",
                        "Timestamp": "2026-11-28T12:00:00Z",
                    }, {
                        "MsgID": "business:new2",
                        "ChatJID": chat.id,
                        "Text": "another from Matt",
                        "Timestamp": "2026-11-28T12:00:01Z",
                    }])
                    .to_string(),
                )]),
                response_gates: HashMap::from([(path.to_owned(), Arc::clone(&gate))]),
                request_tx: Some(request_tx),
                ..Default::default()
            }));
            let (endpoint, server) = start_mock_server(state.clone()).await;
            let client = HubClient::new(endpoint, "test-token").unwrap();
            let (bridge, worker) = create_sync_bridge();
            let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
            engine.open_chat = Some(chat.clone());
            if sending {
                for (index, byte) in [0x56, 0x57].into_iter().enumerate() {
                    engine
                        .store
                        .enqueue_outbox(&OutboxRecord::new_text(
                            format_client_id([byte; 16]),
                            chat.clone(),
                            "queued reply",
                            None,
                            false,
                            1_000 + index as i64,
                        ))
                        .unwrap();
                }
            }
            let stream = engine.client.connect_events(None).await.unwrap();
            let command = if sending {
                SyncCommand::WakeOutbox
            } else {
                SyncCommand::DeleteMessage {
                    chat: chat.clone(),
                    msg_id: "business:old".into(),
                    client_id: format_client_id([0x58; 16]),
                }
            };
            bridge.cmd_tx.send(command).await.unwrap();
            let observer = async {
                while request_rx.recv().await.unwrap() != path {}
                // The HTTP request has reached the server and cannot complete yet.
                event_tx
                    .send(format!(
                        "id: 1\ndata: {}\n\n",
                        serde_json::json!({
                            "id": 1,
                            "kind": "msg",
                            "account": "business",
                            "chat": chat.id,
                        })
                    ))
                    .unwrap();
                loop {
                    let event = bridge.event_rx.recv().await.unwrap();
                    assert!(!matches!(event, SyncEvent::OutboxUpdated { .. }));
                    assert!(!matches!(event, SyncEvent::Notice(_)));
                    if matches!(
                        event,
                        SyncEvent::MessagesUpdated { chat: key, .. } if key == chat
                    ) {
                        break;
                    }
                }
                assert_eq!(gate.available_permits(), 0);
                if sending {
                    assert_eq!(state.lock().unwrap().send_count, 1);
                } else {
                    assert_eq!(state.lock().unwrap().delete_bodies.len(), 1);
                }
                bridge.cmd_tx.send(SyncCommand::Shutdown).await.unwrap();
            };
            let (exit, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(engine.drive_sse_stream(stream), observer)
            })
            .await
            .expect("new messages must commit before the stalled HTTP request is released");
            assert!(matches!(exit, StreamExit::Shutdown));
            let messages = engine.store.list_messages(&chat, 10, None).unwrap();
            assert_eq!(messages.len(), 2);
            assert!(
                messages
                    .iter()
                    .any(|message| message.body == "another from Matt")
            );
            if sending {
                assert!(engine.outbox_in_flight);
                engine.kick_outbox();
                assert_eq!(state.lock().unwrap().send_count, 1);
                assert_eq!(engine.next_outbox_sleep_duration(), Duration::from_secs(60));
            }
            gate.add_permits(2);
            if sending {
                tokio::time::timeout(Duration::from_secs(3), engine.drain_outbox())
                    .await
                    .unwrap();
                assert_eq!(state.lock().unwrap().send_count, 2);
                assert!(engine.store.list_outbox().unwrap().is_empty());
            } else {
                loop {
                    let result = tokio::time::timeout(Duration::from_secs(3), engine.bg_rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    let deleted = matches!(result, BackgroundTaskResult::MessageDeleted { .. });
                    engine.handle_bg_result(result);
                    if deleted {
                        break;
                    }
                }
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn chat_rows_catch_up_lagging_cached_messages_without_a_timestamp_advance() {
        for (is_open, preview_changed) in [(false, false), (true, false), (true, true)] {
            let chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:lagging");
            let hub_chats = postbox_hub::normalize_chats(
                &serde_json::json!([{
                    "jid": chat.id,
                    "provider": "telegram",
                    "last_message_ts": "2026-11-28T12:00:00Z",
                }])
                .to_string(),
                "telegram",
            )
            .unwrap();
            let state = Arc::new(Mutex::new(MockState {
                messages_by_chat: HashMap::from([(
                    chat.id.clone(),
                    serde_json::json!([{
                        "MsgID": "new",
                        "ChatJID": chat.id,
                        "Text": "missing until catch-up",
                        "Timestamp": "2026-11-28T12:00:00Z",
                    }, {
                        "MsgID": "old",
                        "ChatJID": chat.id,
                        "Text": "already cached",
                        "Timestamp": "2026-11-28T11:00:00Z",
                    }])
                    .to_string(),
                )]),
                ..Default::default()
            }));
            let (endpoint, server) = start_mock_server(state.clone()).await;
            let client = HubClient::new(endpoint, "test-token").unwrap();
            let (bridge, worker) = create_sync_bridge();
            let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
            let mut row = hub_chats[0].to_core_chat(false, false);
            if preview_changed {
                row.last_msg_preview = "before editing".into();
            }
            engine.store.upsert_chat(&row, 100).unwrap();
            let old = postbox_hub::normalize_messages(
                &serde_json::json!([{
                    "MsgID": "old",
                    "ChatJID": chat.id,
                    "Text": "already cached",
                    "Timestamp": if preview_changed {
                        "2026-11-28T12:00:00Z"
                    } else {
                        "2026-11-28T11:00:00Z"
                    },
                }])
                .to_string(),
                &chat.id,
            )
            .unwrap();
            engine
                .store
                .upsert_message(&old[0].to_core_message(&chat, false))
                .unwrap();
            if is_open {
                engine.open_chat = Some(chat.clone());
            }
            engine.commit_fetched_chats(false, &hub_chats, false);
            let result = tokio::time::timeout(Duration::from_secs(3), engine.bg_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                result,
                BackgroundTaskResult::MessagesFetched { .. }
            ));
            engine.handle_bg_result(result);
            assert_eq!(state.lock().unwrap().message_fetches.len(), 1);
            assert_eq!(
                engine.store.list_messages(&chat, 10, None).unwrap().len(),
                2
            );
            assert!(engine.store.get_message(&chat, "new").unwrap().is_some());
            assert!(
                std::iter::from_fn(|| bridge.event_rx.try_recv().ok()).any(|event| {
                    matches!(event, SyncEvent::MessagesUpdated { chat: key, .. } if key == chat)
                })
            );
            server.abort();
        }
    }

    /// A Telegram chat with one cached video (file, thumbnail, transcript) sent on 2026-11-28.
    struct SelfDestructFixture {
        engine: SyncEngine,
        bridge: postbox_ui::SyncBridge,
        chat: ChatKey,
        files: Vec<PathBuf>,
        _dir: TestDir,
    }

    const FIXTURE_SENT_AT: &str = "2026-11-28T12:00:00Z";

    impl SelfDestructFixture {
        fn new() -> Self {
            let dir = TestDir::new("self-destruct");
            let chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:user:1");
            let endpoint = Endpoint::parse("http://127.0.0.1:9", true).unwrap();
            let client = HubClient::new(endpoint, "test-token").unwrap();
            let (bridge, worker) = create_sync_bridge();
            let store = Store::open_in_memory().unwrap();
            let data_dir = dir.path().to_owned();
            let mut engine = SyncEngine::with_m3(client, store, worker, data_dir, None);

            let hub_chats = Self::hub_chats(&chat, 0);
            let mut row = hub_chats[0].to_core_chat(false, false);
            row.last_msg_preview = "secret plan".into();
            row.unread_count = 1;
            engine.store.upsert_chat(&row, 1).unwrap();
            let cached = Self::hub_messages(&chat, &[("m1", FIXTURE_SENT_AT, 0)]);
            engine
                .store
                .upsert_message(&cached[0].to_core_message(&chat, false))
                .unwrap();

            let cache_dir = engine.downloader.cache_dir().to_owned();
            let sha = "ab12";
            let thumb_rel = postbox_media::video_thumbnail_rel_path(sha);
            let meta_rel = postbox_media::video_thumbnail_meta_rel_path(sha);
            for (cache_key, rel_path) in [
                (media_cache_key(&chat, "m1"), "clip.f4v"),
                (
                    postbox_media::video_thumbnail_cache_key(sha),
                    thumb_rel.as_str(),
                ),
            ] {
                let entry = MediaCacheEntry {
                    cache_key,
                    sha256: sha.into(),
                    rel_path: rel_path.into(),
                    mime_type: "video/mp4".into(),
                    byte_size: 1,
                    last_accessed_at: 1,
                };
                engine.store.upsert_media_cache(&entry).unwrap();
            }
            engine
                .store
                .cache_raw_transcript(sha, "en", "secret words", 1)
                .unwrap();
            let files = vec![
                cache_dir.join("clip.f4v"),
                cache_dir.join("clip.f4v.mp4"),
                cache_dir.join(&thumb_rel),
                cache_dir.join(&meta_rel),
            ];
            for file in &files {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, b"x").unwrap();
            }
            while bridge.event_rx.try_recv().is_ok() {}
            Self {
                engine,
                bridge,
                chat,
                files,
                _dir: dir,
            }
        }

        fn hub_chats(chat: &ChatKey, ttl_period: u32) -> Vec<HubChat> {
            let rows = serde_json::json!([{
                "jid": chat.id,
                "provider": "telegram",
                "last_message_ts": FIXTURE_SENT_AT,
                "ttl_period": ttl_period,
            }]);
            postbox_hub::normalize_chats(&rows.to_string(), "telegram").unwrap()
        }

        /// Hub rows from `(msg_id, timestamp, ttl)`.
        fn hub_messages(chat: &ChatKey, rows: &[(&str, &str, u32)]) -> Vec<HubMessage> {
            let rows: Vec<_> = rows
                .iter()
                .map(|(msg_id, ts, ttl)| {
                    serde_json::json!({
                        "MsgID": msg_id,
                        "ChatJID": chat.id,
                        "Text": "secret plan",
                        "Timestamp": ts,
                        "TTLPeriod": ttl,
                    })
                })
                .collect();
            let raw = serde_json::Value::from(rows).to_string();
            postbox_hub::normalize_messages(&raw, &chat.id).unwrap()
        }

        fn assert_wiped(&self) {
            for file in &self.files {
                assert!(!file.exists(), "{} is still there", file.display());
            }
            let store = &self.engine.store;
            assert!(store.get_message(&self.chat, "m1").unwrap().is_none());
            assert!(store.search_messages_fts("secret", 10).unwrap().is_empty());
            assert!(store.get_transcript_record("ab12").unwrap().is_none());
            assert!(store.list_live_media_rel_paths().unwrap().is_empty());
            let row = store.get_chat(&self.chat).unwrap().unwrap();
            assert_eq!(row.last_msg_preview, "");
            assert_eq!(row.unread_count, 0);

            let events: Vec<_> =
                std::iter::from_fn(|| self.bridge.event_rx.try_recv().ok()).collect();
            assert!(events.contains(&SyncEvent::MessagesUpdated {
                chat: self.chat.clone(),
                prepended: 0,
                exhausted: false,
            }));
            assert!(events.contains(&SyncEvent::ChatsUpdated { reset: false }));
        }
    }

    #[tokio::test]
    async fn an_empty_telegram_history_wipes_the_chat_and_its_files() {
        let mut fx = SelfDestructFixture::new();
        let chat = fx.chat.clone();
        fx.engine
            .commit_fetched_messages(&chat, &[], false, None, OLDER_PAGE_LIMIT);
        fx.assert_wiped();
    }

    #[tokio::test]
    async fn an_older_page_never_wipes_the_cached_chat() {
        let mut fx = SelfDestructFixture::new();
        let chat = fx.chat.clone();
        let before = Some("m1:2026-11-28T12:00:00Z");
        fx.engine
            .commit_fetched_messages(&chat, &[], false, before, OLDER_PAGE_LIMIT);
        assert!(fx.engine.store.get_message(&chat, "m1").unwrap().is_some());
        assert!(fx.files.iter().all(|file| file.exists()));
    }

    #[tokio::test]
    async fn a_page_with_a_queued_refetch_leaves_the_comparing_to_the_newer_page() {
        let mut fx = SelfDestructFixture::new();
        let chat = fx.chat.clone();
        fx.engine
            .messages_refetch_queued
            .insert((chat.clone(), None), OLDER_PAGE_LIMIT);
        fx.engine
            .commit_fetched_messages(&chat, &[], false, None, OLDER_PAGE_LIMIT);
        assert!(fx.engine.store.get_message(&chat, "m1").unwrap().is_some());
    }

    #[tokio::test]
    async fn an_expired_message_is_wiped_even_while_the_hub_still_lists_it() {
        // The timer comes from the message in one case and from the chat in the other.
        for (message_ttl, chat_ttl) in [(60, 0), (0, 60)] {
            let mut fx = SelfDestructFixture::new();
            let chat = fx.chat.clone();
            fx.engine
                .store
                .set_chat_ttl_period(&chat, chat_ttl)
                .unwrap();
            let rows = [("m1", FIXTURE_SENT_AT, message_ttl)];
            let page = SelfDestructFixture::hub_messages(&chat, &rows);
            fx.engine
                .commit_fetched_messages(&chat, &page, false, None, OLDER_PAGE_LIMIT);
            fx.assert_wiped();
        }
    }

    #[tokio::test]
    async fn the_sweep_wipes_a_message_once_its_timer_runs_out() {
        let mut fx = SelfDestructFixture::new();
        let chat = fx.chat.clone();
        let now = now_epoch_secs();
        for (expires_at, survives) in [(now + 3_600, true), (now - 1, false)] {
            fx.engine
                .store
                .update_message_expiries(&chat, &[("m1".to_owned(), Some(expires_at))])
                .unwrap();
            fx.engine.run_expired_message_purge();
            let cached = fx.engine.store.get_message(&chat, "m1").unwrap();
            assert_eq!(cached.is_some(), survives);
        }
        fx.assert_wiped();
    }

    #[tokio::test]
    async fn a_download_that_finishes_after_the_wipe_leaves_no_file() {
        let mut fx = SelfDestructFixture::new();
        let chat = fx.chat.clone();
        fx.engine
            .commit_fetched_messages(&chat, &[], false, None, OLDER_PAGE_LIMIT);
        let cache_key = media_cache_key(&chat, "m1");
        let path = fx.engine.downloader.cache_dir().join("late.jpg");
        std::fs::write(&path, b"x").unwrap();
        let done = BackgroundTaskResult::MediaDownloadDone {
            chat: chat.clone(),
            target: MediaDownloadTarget {
                msg_id: "m1".into(),
                filename: None,
                mime_type: None,
                media_kind: Some(MediaKind::Image),
                file_size: None,
            },
            automatic: true,
            is_background: false,
            result: Ok(CachedDownloadResult::Ready {
                path: path.clone(),
                cache_entry: MediaCacheEntry {
                    cache_key: cache_key.clone(),
                    sha256: "cd34".into(),
                    rel_path: "late.jpg".into(),
                    mime_type: "image/jpeg".into(),
                    byte_size: 1,
                    last_accessed_at: 1,
                },
            }),
        };
        fx.engine.handle_bg_result(done);
        assert!(!path.exists());
        let entry = fx.engine.store.get_media_cache(&cache_key).unwrap();
        assert!(entry.is_none());
    }

    #[tokio::test]
    async fn reconciles_run_one_at_a_time_and_after_prefetches() {
        let mut fx = SelfDestructFixture::new();
        for index in 0..3 {
            let chat = ChatKey::new(Provider::Telegram, "telegram", format!("telegram:{index}"));
            fx.engine.telegram_reconcile_pending.push_back(chat);
        }
        let urgent = ChatKey::new(Provider::Slack, "T1", "slack:T1:C1");
        fx.engine.prefetch_chat_messages(&urgent);
        assert_eq!(fx.engine.messages_in_flight.len(), 1);
        assert_eq!(fx.engine.telegram_reconcile_pending.len(), 3);

        fx.engine.messages_in_flight.remove(&(urgent, None));
        fx.engine.start_pending_message_prefetches();
        assert_eq!(fx.engine.messages_in_flight.len(), 1);
        assert_eq!(fx.engine.telegram_reconcile_pending.len(), 2);
    }

    #[tokio::test]
    async fn cached_telegram_chats_reconcile_once_and_timed_chats_keep_reconciling() {
        for (ttl_period, second_round) in [(0, false), (86_400, true)] {
            let mut fx = SelfDestructFixture::new();
            let chat = fx.chat.clone();
            let key = (chat.clone(), None);
            let hub_chats = SelfDestructFixture::hub_chats(&chat, ttl_period);
            fx.engine.commit_fetched_chats(true, &hub_chats, false);
            assert_eq!(
                fx.engine.store.get_chat_ttl_period(&chat).unwrap(),
                ttl_period
            );
            assert!(fx.engine.messages_in_flight.remove(&key));

            // Within the interval nothing is fetched again.
            fx.engine.reconcile_telegram_chats();
            assert!(!fx.engine.messages_in_flight.contains(&key));

            // The live page still has the message, so the chat counts as reconciled.
            let page = SelfDestructFixture::hub_messages(&chat, &[("m1", FIXTURE_SENT_AT, 0)]);
            fx.engine.store.set_chat_ttl_period(&chat, 0).unwrap();
            fx.engine
                .commit_fetched_messages(&chat, &page, false, None, OLDER_PAGE_LIMIT);
            fx.engine
                .store
                .set_chat_ttl_period(&chat, ttl_period)
                .unwrap();
            fx.engine.last_telegram_reconcile = None;
            fx.engine.reconcile_telegram_chats();
            assert_eq!(fx.engine.messages_in_flight.contains(&key), second_round);
        }
    }

    #[tokio::test]
    async fn pending_read_completion_preserves_new_items_and_runs_one_request_at_a_time() {
        let first = ChatKey::new(Provider::Whatsapp, "business", "business:1@s.whatsapp.net");
        let second = ChatKey::new(Provider::Whatsapp, "business", "business:2@s.whatsapp.net");
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (request_tx, mut request_rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(MockState {
            response_gates: HashMap::from([("/v1/wazig/mark-read".into(), Arc::clone(&gate))]),
            request_tx: Some(request_tx),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
        let mut queue = PendingReadQueue::new();
        queue.enqueue(first);
        engine.store.save_pending_reads(&queue).unwrap();
        engine.kick_pending_reads();
        tokio::time::timeout(Duration::from_secs(3), request_rx.recv())
            .await
            .unwrap()
            .unwrap();
        queue.enqueue(second.clone());
        engine.store.save_pending_reads(&queue).unwrap();
        engine.kick_pending_reads();
        assert_eq!(state.lock().unwrap().mark_read_bodies.len(), 1);
        assert_eq!(engine.next_outbox_sleep_duration(), Duration::from_secs(60));
        gate.add_permits(1);
        let result = tokio::time::timeout(Duration::from_secs(3), engine.bg_rx.recv())
            .await
            .unwrap()
            .unwrap();
        engine.handle_bg_result(result);
        assert!(engine.mark_read_in_flight);
        let queue = engine.store.load_pending_reads().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.entries()[0].chat, second);
        tokio::time::timeout(Duration::from_secs(3), request_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.lock().unwrap().mark_read_bodies.len(), 2);
        gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(3), engine.drain_pending_reads())
            .await
            .unwrap();
        assert!(engine.store.load_pending_reads().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn archive_completion_keeps_a_newer_intent_and_immediately_sends_it() {
        let chat = ChatKey::new(Provider::Whatsapp, "business", "business:1@s.whatsapp.net");
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (request_tx, mut request_rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(MockState {
            response_gates: HashMap::from([("/v1/wazig/archive".into(), Arc::clone(&gate))]),
            request_tx: Some(request_tx),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
        engine
            .store
            .enqueue_pending_archive(&chat, PendingArchiveIntent::ArchivePending, 0)
            .unwrap();
        engine.kick_pending_archives();
        tokio::time::timeout(Duration::from_secs(3), request_rx.recv())
            .await
            .unwrap()
            .unwrap();
        engine
            .store
            .enqueue_pending_archive(&chat, PendingArchiveIntent::UnarchivePending, 0)
            .unwrap();
        engine.kick_pending_archives();
        assert!(request_rx.try_recv().is_err());
        assert_eq!(engine.next_outbox_sleep_duration(), Duration::from_secs(60));
        gate.add_permits(1);
        let result = tokio::time::timeout(Duration::from_secs(3), engine.bg_rx.recv())
            .await
            .unwrap()
            .unwrap();
        engine.handle_bg_result(result);
        assert!(engine.archive_in_flight);
        let rows = engine.store.list_ready_pending_archives(i64::MAX).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].intent, PendingArchiveIntent::UnarchivePending);
        tokio::time::timeout(Duration::from_secs(3), request_rx.recv())
            .await
            .unwrap()
            .unwrap();
        gate.add_permits(1);
        let result = tokio::time::timeout(Duration::from_secs(3), engine.bg_rx.recv())
            .await
            .unwrap()
            .unwrap();
        engine.handle_bg_result(result);
        assert!(!engine.archive_in_flight);
        assert!(
            engine
                .store
                .list_ready_pending_archives(i64::MAX)
                .unwrap()
                .is_empty()
        );
        server.abort();
    }

    #[tokio::test]
    async fn sse_prefetches_non_open_messages_while_chat_list_is_blocked() {
        for (known_chat, kind) in [
            (false, "msg"),
            (true, "msg"),
            (true, "send"),
            (true, "delete"),
            (true, "edit"),
            (true, "reaction"),
        ] {
            let chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:live");
            let state = Arc::new(Mutex::new(MockState {
                chats_archived: "[]".into(),
                chats_inbox: serde_json::json!([{
                    "jid": chat.id,
                    "provider": "telegram",
                    "name": "Live",
                    "last_message_ts": "2026-11-28T12:00:00Z",
                }])
                .to_string(),
                messages_by_chat: HashMap::from([(
                    chat.id.clone(),
                    r#"[{"MsgID":"live1","ChatJID":"telegram:live","Text":"arrived before clicking","Timestamp":"2026-11-28T12:00:00Z"}]"#.into(),
                )]),
                events_body: format!(
                    "id: 1\ndata: {{\"id\":1,\"kind\":\"{kind}\",\"chat\":\"{}\"}}\n\n",
                    chat.id
                ),
                ..Default::default()
            }));
            let (endpoint, server) = start_mock_server(state.clone()).await;
            let client = HubClient::new(endpoint, "test-token").unwrap();
            let (bridge, worker) = create_sync_bridge();
            let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
            if known_chat {
                engine.sync_chats(true).await.unwrap();
                state
                    .lock()
                    .unwrap()
                    .response_gates
                    .insert("chats".into(), Arc::new(tokio::sync::Semaphore::new(0)));
            }
            while bridge.event_rx.try_recv().is_ok() {}
            let other_chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:other");
            engine.open_chat = Some(other_chat.clone());
            let stream = engine.client.connect_events(None).await.unwrap();
            let observer = async {
                loop {
                    let event = bridge.event_rx.recv().await.unwrap();
                    if let SyncEvent::MessagesUpdated { chat: key, .. } = event {
                        if key == chat {
                            bridge
                                .cmd_tx
                                .send(SyncCommand::FetchChatMessages {
                                    chat: other_chat.clone(),
                                    limit: 80,
                                })
                                .await
                                .unwrap();
                        } else if key == other_chat {
                            bridge.cmd_tx.send(SyncCommand::Shutdown).await.unwrap();
                            break;
                        }
                    }
                }
            };
            let (exit, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(engine.drive_sse_stream(stream), observer)
            })
            .await
            .expect("SSE must populate a non-open chat without a UI fetch command");
            assert!(matches!(exit, StreamExit::Shutdown));
            let messages = engine.store.list_messages(&chat, 10, None).unwrap();
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].body, "arrived before clicking");
            assert_eq!(
                state.lock().unwrap().message_fetches,
                vec![chat.id, other_chat.id]
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn inbox_timestamp_advances_prefetch_with_a_cap_and_an_interactive_exemption() {
        let chats: Vec<_> = (0..6)
            .map(|index| ChatKey::new(Provider::Telegram, "telegram", format!("telegram:{index}")))
            .collect();
        let rows: Vec<_> = chats
            .iter()
            .map(|chat| {
                serde_json::json!({
                    "jid": chat.id,
                    "provider": "telegram",
                    "name": chat.id,
                    "last_message_ts": "2026-11-28T11:00:00Z",
                })
            })
            .collect();
        let state = Arc::new(Mutex::new(MockState {
            chats_archived: "[]".into(),
            chats_inbox: serde_json::to_string(&rows).unwrap(),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
        engine.sync_chats(true).await.unwrap();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (request_tx, mut request_rx) = mpsc::unbounded_channel();
        let open_chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:clicked");
        {
            let mut state = state.lock().unwrap();
            state.chats_inbox = state.chats_inbox.replace("11:00:00Z", "12:00:00Z");
            for chat in chats.iter().chain(std::iter::once(&open_chat)) {
                state
                    .response_gates
                    .insert(chat.id.clone(), Arc::clone(&gate));
                state.messages_by_chat.insert(
                    chat.id.clone(),
                    serde_json::json!([{
                        "MsgID": "new1",
                        "ChatJID": chat.id,
                        "Text": "prefetched notification",
                        "Timestamp": "2026-11-28T12:00:00Z",
                    }])
                    .to_string(),
                );
            }
        }
        engine.sync_chats(false).await.unwrap();
        state.lock().unwrap().request_tx = Some(request_tx);
        tokio::time::timeout(Duration::from_secs(3), async {
            for _ in 0..MAX_PREFETCH_CHATS {
                request_rx.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(
            state.lock().unwrap().message_fetches.len(),
            MAX_PREFETCH_CHATS
        );
        engine.handle_command(SyncCommand::FetchChatMessages {
            chat: open_chat.clone(),
            limit: 80,
        });
        tokio::time::timeout(Duration::from_secs(3), request_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            state.lock().unwrap().message_fetches.len(),
            MAX_PREFETCH_CHATS + 1
        );
        gate.add_permits(chats.len() + 1);
        finish_message_and_chat_fetches(&mut engine).await;
        for chat in chats.iter().chain(std::iter::once(&open_chat)) {
            let messages = engine.store.list_messages(chat, 10, None).unwrap();
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].body, "prefetched notification");
        }
        let updates = std::iter::from_fn(|| bridge.event_rx.try_recv().ok())
            .filter(|event| matches!(event, SyncEvent::MessagesUpdated { .. }))
            .count();
        assert_eq!(updates, chats.len() + 1);
        server.abort();
    }

    #[tokio::test]
    async fn newer_open_chat_fetch_does_not_wait_for_archive_probes() {
        let chat = ChatKey::new(Provider::Whatsapp, "p", "p:open@s.whatsapp.net");
        let probe = ChatKey::new(Provider::Whatsapp, "p", "p:probe@s.whatsapp.net");
        let state = Arc::new(Mutex::new(MockState {
            chats_archived: "[]".into(),
            chats_inbox: serde_json::json!([{
                "jid": chat.id,
                "provider": "whatsapp",
                "account": "p",
                "name": "Open",
                "last_message_ts": "2026-11-28T11:00:00Z",
            }])
            .to_string(),
            messages_by_chat: HashMap::from([(
                chat.id.clone(),
                r#"[{"MsgID":"new1","ChatJID":"p:open@s.whatsapp.net","Text":"live update","Timestamp":"2026-11-28T12:00:00Z"}]"#.into(),
            )]),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
        engine.sync_chats(true).await.unwrap();
        engine.open_chat = Some(chat.clone());
        let mut table = ArchiveTable::new();
        table.archive(&probe, "2026-11-28T10:00:00Z", false);
        engine.store.save_archive_table(&table).unwrap();
        {
            let mut state = state.lock().unwrap();
            state.chats_inbox = state.chats_inbox.replace("11:00:00Z", "12:00:00Z");
            state.chats_archived = serde_json::json!([{
                "jid": probe.id,
                "provider": "whatsapp",
                "account": "p",
                "name": "Archived",
                "archived": true,
                "last_message_ts": "2026-11-28T11:00:00Z",
            }])
            .to_string();
        }
        let permits = Arc::clone(&engine.probe_sem)
            .acquire_many_owned(MAX_PREFETCH_CHATS as u32)
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(3),
            engine.sync_chats_for_provider(false, Some(Provider::Whatsapp), false),
        )
        .await
        .expect("chat refresh must not wait for archive probes")
        .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), engine.bg_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            BackgroundTaskResult::MessagesFetched { .. }
        ));
        engine.handle_bg_result(result);
        let messages = engine.store.list_messages(&chat, 10, None).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].body, "live update");
        assert!(
            std::iter::from_fn(|| bridge.event_rx.try_recv().ok()).any(|event| matches!(
                event,
                SyncEvent::MessagesUpdated { chat: key, .. } if key == chat
            ))
        );
        assert!(!engine.probes_in_flight.is_empty());
        drop(permits);
        finish_message_and_chat_fetches(&mut engine).await;
        server.abort();
    }

    #[tokio::test]
    async fn confirmed_delete_drops_the_row_at_once_and_a_failed_one_keeps_it() {
        for (status, confirmed) in [(200, true), (403, false), (502, false)] {
            let chat = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-delete");
            let state = Arc::new(Mutex::new(MockState {
                chats_archived: "[]".into(),
                chats_inbox: "[]".into(),
                delete_status: Some(status),
                delete_error_body: Some(
                    r#"{"error":"Only your own messages can be deleted"}"#.into(),
                ),
                ..Default::default()
            }));
            let (endpoint, server) = start_mock_server(state.clone()).await;
            let client = HubClient::new(endpoint, "test-token").unwrap();
            let (bridge, worker) = create_sync_bridge();
            let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
            let mine = Message {
                chat: chat.clone(),
                msg_id: "1700.9".into(),
                sender_id: "U-me".into(),
                sender_name: "Me".into(),
                from_me: true,
                ts: "1700000000.000900".into(),
                body: "delete me".into(),
                reply_to_id: Some("1700.1".into()),
                reply_broadcast: false,
                media_kind: None,
                mime_type: None,
                filename: None,
                file_size: None,
                reactions: vec![],
                read_status: ReadStatus::Sent,
                deleted: false,
            };
            engine.store.upsert_message(&mine).unwrap();
            while bridge.event_rx.try_recv().is_ok() {}

            engine.handle_command(SyncCommand::DeleteMessage {
                chat: chat.clone(),
                msg_id: "1700.9".into(),
                client_id: "cid-delete".into(),
            });

            let result = tokio::time::timeout(Duration::from_secs(3), engine.bg_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                result,
                BackgroundTaskResult::MessageDeleted { .. }
            ));
            engine.handle_bg_result(result);

            // The row is gone the moment the Hub confirms, before any refresh lands.
            let stored = engine.store.get_message(&chat, "1700.9").unwrap();
            assert_eq!(stored.is_none(), confirmed, "status {status}");
            let events: Vec<SyncEvent> = std::iter::from_fn(|| bridge.event_rx.try_recv().ok())
                .filter(|event| !matches!(event, SyncEvent::MicrophonesUpdated(_)))
                .collect();
            let updated = events.iter().position(|event| {
                matches!(event, SyncEvent::MessagesUpdated { chat: key, .. } if key == &chat)
            });
            let notice = events.iter().find_map(|event| match event {
                SyncEvent::Notice(text) => Some(text.clone()),
                _ => None,
            });
            assert_eq!(state.lock().unwrap().delete_bodies.len(), 1);
            if confirmed {
                assert_eq!(notice.as_deref(), Some("Message deleted"));
                let notice_ix = events
                    .iter()
                    .position(|event| matches!(event, SyncEvent::Notice(_)))
                    .unwrap();
                assert!(
                    updated.is_some_and(|ix| ix < notice_ix),
                    "events: {events:?}"
                );
                assert!(engine.messages_in_flight.contains(&(chat.clone(), None)));
                assert!(engine.chats_in_flight);
                finish_message_and_chat_fetches(&mut engine).await;
                let g = state.lock().unwrap();
                assert_eq!(g.message_fetches, vec![chat.id.clone()]);
                assert!(!g.chat_fetches.is_empty());
            } else {
                assert_eq!(
                    notice.as_deref(),
                    Some("Delete failed: Only your own messages can be deleted"),
                    "events: {events:?}"
                );
                assert!(updated.is_none(), "events: {events:?}");
                assert!(engine.messages_in_flight.is_empty());
                assert!(!engine.chats_in_flight);
                let g = state.lock().unwrap();
                assert!(g.message_fetches.is_empty());
                assert!(g.chat_fetches.is_empty());
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn failed_message_fetch_notifies_ui_and_can_retry() {
        let chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:retry");
        let state = Arc::new(Mutex::new(MockState {
            message_statuses: HashMap::from([(chat.id.clone(), 503)]),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
        let command = SyncCommand::FetchChatMessages {
            chat: chat.clone(),
            limit: 80,
        };
        engine.handle_command(command.clone());
        finish_message_and_chat_fetches(&mut engine).await;
        let event = next_non_mic_event(&bridge.event_rx);
        assert_eq!(event, SyncEvent::MessagesFetchFailed { chat: chat.clone() });
        state.lock().unwrap().message_statuses.clear();
        engine.handle_command(command);
        finish_message_and_chat_fetches(&mut engine).await;
        let event = next_non_mic_event(&bridge.event_rx);
        assert_eq!(
            event,
            SyncEvent::MessagesUpdated {
                chat: chat.clone(),
                prepended: 0,
                exhausted: false,
            }
        );
        assert_eq!(state.lock().unwrap().message_fetches.len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn selecting_chat_during_prefetch_fetches_a_fresh_snapshot_afterward() {
        let chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:clicked");
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (request_tx, mut request_rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(MockState {
            messages_by_chat: HashMap::from([(chat.id.clone(), "[]".into())]),
            response_gates: HashMap::from([(chat.id.clone(), Arc::clone(&gate))]),
            request_tx: Some(request_tx),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
        engine.prefetch_chat_messages(&chat);
        tokio::time::timeout(Duration::from_secs(3), request_rx.recv())
            .await
            .unwrap()
            .unwrap();
        state.lock().unwrap().messages_by_chat.insert(
            chat.id.clone(),
            serde_json::json!([{
                "MsgID": "new",
                "ChatJID": chat.id,
                "Text": "arrived after prefetch began",
            }])
            .to_string(),
        );
        engine.handle_command(SyncCommand::FetchChatMessages {
            chat: chat.clone(),
            limit: 80,
        });
        gate.add_permits(2);
        finish_message_and_chat_fetches(&mut engine).await;
        assert_eq!(state.lock().unwrap().message_fetches.len(), 2);
        let messages = engine.store.list_messages(&chat, 10, None).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].body, "arrived after prefetch began");
        server.abort();
    }

    #[tokio::test]
    async fn sse_during_in_flight_fetch_queues_one_followup_for_new_messages() {
        let chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:live");
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (request_tx, mut request_rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(MockState {
            messages_by_chat: HashMap::from([(
                chat.id.clone(),
                r#"[{"MsgID":"first","ChatJID":"telegram:live","Text":"first response snapshot"}]"#
                    .into(),
            )]),
            response_gates: HashMap::from([(chat.id.clone(), Arc::clone(&gate))]),
            request_tx: Some(request_tx),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
        engine.handle_command(SyncCommand::FetchChatMessages {
            chat: chat.clone(),
            limit: 80,
        });
        tokio::time::timeout(Duration::from_secs(3), request_rx.recv())
            .await
            .unwrap()
            .unwrap();
        state.lock().unwrap().messages_by_chat.insert(
            chat.id.clone(),
            r#"[{"MsgID":"first","ChatJID":"telegram:live","Text":"first response snapshot"},{"MsgID":"second","ChatJID":"telegram:live","Text":"arrived mid-flight"}]"#.into(),
        );
        let events = [sse_event("msg", &chat.id, "")];
        engine.prefetch_sse_messages(&events);
        engine.prefetch_sse_messages(&events);
        engine.handle_command(SyncCommand::FetchChatMessages {
            chat: chat.clone(),
            limit: 80,
        });
        gate.add_permits(2);
        finish_message_and_chat_fetches(&mut engine).await;
        assert_eq!(state.lock().unwrap().message_fetches.len(), 2);
        let messages = engine.store.list_messages(&chat, 10, None).unwrap();
        assert_eq!(messages.len(), 2);
        assert!(
            messages
                .iter()
                .any(|message| message.body == "arrived mid-flight")
        );
        let updates = std::iter::from_fn(|| bridge.event_rx.try_recv().ok())
            .filter(|event| matches!(event, SyncEvent::MessagesUpdated { .. }))
            .count();
        assert_eq!(updates, 2);
        server.abort();
    }

    #[tokio::test]
    async fn history_fetch_does_not_wait_for_a_live_fetch_of_the_same_chat() {
        let chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:history");
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (request_tx, mut request_rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(MockState {
            response_gates: HashMap::from([(chat.id.clone(), Arc::clone(&gate))]),
            request_tx: Some(request_tx),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
        engine.handle_command(SyncCommand::FetchChatMessages {
            chat: chat.clone(),
            limit: 80,
        });
        tokio::time::timeout(Duration::from_secs(3), request_rx.recv())
            .await
            .unwrap()
            .unwrap();
        state.lock().unwrap().response_gates.clear();
        engine.handle_command(SyncCommand::FetchOlderMessages {
            chat: chat.clone(),
            before_cursor: "oldest:2026-11-28T12:00:00Z".into(),
            limit: 80,
        });
        let result = tokio::time::timeout(Duration::from_secs(3), engine.bg_rx.recv())
            .await
            .unwrap()
            .unwrap();
        engine.handle_bg_result(result);
        let event = next_non_mic_event(&bridge.event_rx);
        assert_eq!(
            event,
            SyncEvent::MessagesUpdated {
                chat: chat.clone(),
                prepended: 0,
                exhausted: true,
            }
        );
        assert_eq!(state.lock().unwrap().message_fetches.len(), 2);
        gate.add_permits(1);
        finish_message_and_chat_fetches(&mut engine).await;
        let event = next_non_mic_event(&bridge.event_rx);
        assert_eq!(
            event,
            SyncEvent::MessagesUpdated {
                chat,
                prepended: 0,
                exhausted: false,
            }
        );
        server.abort();
    }

    #[tokio::test]
    async fn provider_scoped_chat_sync_preserves_other_providers_and_resets_fetch_all() {
        let slack_key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C1");
        let whatsapp_key = ChatKey::new(Provider::Whatsapp, "p", "p:123@s.whatsapp.net");
        let mut store = Store::open_in_memory().unwrap();
        let mut archive_table = ArchiveTable::new();
        archive_table.archive(&slack_key, "2026-11-26T10:00:00Z", false);
        store.save_archive_table(&archive_table).unwrap();
        let state = Arc::new(Mutex::new(MockState {
            chats_archived: "[]".to_owned(),
            chats_inbox: r##"[
                {"jid":"slack:T1:C1","provider":"slack","account":"T1","name":"#general","last_message_ts":"2026-11-26T10:00:00Z","unread":false},
                {"jid":"p:123@s.whatsapp.net","provider":"whatsapp","account":"p","name":"Before","last_message_ts":"2026-11-26T10:00:00Z","unread":false}
            ]"##.to_owned(),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, store, worker);
        engine.sync_chats(true).await.unwrap();
        let slack_chat = engine.store.get_chat(&slack_key).unwrap().unwrap();
        let slack_archive = engine
            .store
            .load_archive_table()
            .unwrap()
            .get(&slack_key)
            .unwrap()
            .clone();
        let slack_read = engine.store.load_read_state().unwrap().get(&slack_key);
        {
            let mut state = state.lock().unwrap();
            assert_eq!(state.chat_fetches.len(), 2);
            assert!(
                state
                    .chat_fetches
                    .iter()
                    .all(|path| !path.contains("provider="))
            );
            state.chat_fetches.clear();
            state.chats_inbox = r#"[
                {"jid":"p:123@s.whatsapp.net","provider":"whatsapp","account":"p","name":"After","last_message_ts":"2026-11-26T11:00:00Z","unread":false}
            ]"#.to_owned();
        }

        engine
            .sync_chats_for_provider(false, Some(Provider::Whatsapp), false)
            .await
            .unwrap();

        assert_eq!(
            engine.store.get_chat(&whatsapp_key).unwrap().unwrap().title,
            "After"
        );
        assert_eq!(
            engine.store.get_chat(&slack_key).unwrap().unwrap(),
            slack_chat
        );
        assert_eq!(
            engine.store.load_archive_table().unwrap().get(&slack_key),
            Some(&slack_archive)
        );
        assert_eq!(
            engine.store.load_read_state().unwrap().get(&slack_key),
            slack_read
        );
        {
            let mut state = state.lock().unwrap();
            state.chat_fetches.sort();
            assert_eq!(
                state.chat_fetches,
                vec![
                    "/v1/wazig/chats?archived=false&limit=500&provider=whatsapp",
                    "/v1/wazig/chats?archived=true&limit=500&provider=whatsapp",
                ]
            );
            state.chat_fetches.clear();
        }

        engine
            .sync_chats_for_provider(true, Some(Provider::Whatsapp), false)
            .await
            .unwrap();

        let requests = state.lock().unwrap().chat_fetches.clone();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|path| !path.contains("provider=")));
        server.abort();
    }

    #[tokio::test]
    async fn chat_sync_refetches_open_chat_when_timestamp_advances_or_cache_is_missing() {
        let key = ChatKey::new(Provider::Whatsapp, "p", "p:123@s.whatsapp.net");
        for (previous_ts, new_ts, skip_refetch, expect_refetch) in [
            (
                Some("2026-11-28T11:29:24Z"),
                "2026-11-28T11:33:32Z",
                false,
                true,
            ),
            (
                Some("2026-11-28T11:29:24Z"),
                "2026-11-28T11:33:32Z",
                true,
                false,
            ),
            (
                Some("2026-11-28T11:33:32Z"),
                "2026-11-28T11:33:32Z",
                false,
                true,
            ),
            (
                Some("2026-11-28T11:36:07Z"),
                "2026-11-28T11:33:32Z",
                false,
                true,
            ),
            (
                Some("2026-11-28T11:33:32Z"),
                "2026-11-28T11:33:32.1Z",
                false,
                true,
            ),
            (Some(""), "2026-11-28T11:33:32Z", false, true),
            (None, "2026-11-28T11:33:32Z", false, true),
            (Some("2026-11-28T11:33:32Z"), "", false, false),
        ] {
            let state = Arc::new(Mutex::new(MockState {
                chats_archived: "[]".into(),
                chats_inbox: serde_json::json!([{
                    "jid": key.id,
                    "provider": "whatsapp",
                    "account": "p",
                    "name": "Open chat",
                    "last_message_ts": new_ts,
                    "unread": false,
                }]).to_string(),
                messages_by_chat: HashMap::from([(
                    key.id.clone(),
                    r#"[{"MsgID":"voice1","ChatJID":"p:123@s.whatsapp.net","FromMe":false,"Timestamp":"2026-11-28T11:33:32Z","Text":"voice note"}]"#.into(),
                )]),
                ..Default::default()
            }));
            let (endpoint, server) = start_mock_server(state.clone()).await;
            let client = HubClient::new(endpoint, "test-token").unwrap();
            let (bridge, worker) = create_sync_bridge();
            let mut engine = SyncEngine::new(client, Store::open_in_memory().unwrap(), worker);
            if let Some(previous_ts) = previous_ts {
                engine.sync_chats(true).await.unwrap();
                let mut chat = engine.store.get_chat(&key).unwrap().unwrap();
                chat.last_msg_ts = previous_ts.into();
                engine.store.upsert_chat(&chat, 100).unwrap();
            }
            engine.open_chat = Some(key.clone());
            if skip_refetch {
                engine
                    .sync_chat_messages(&key, OLDER_PAGE_LIMIT, None)
                    .await
                    .unwrap();
            }
            let before_fetches = state.lock().unwrap().message_fetches.len();
            while bridge.event_rx.try_recv().is_ok() {}

            engine
                .sync_chats_for_provider(false, Some(Provider::Whatsapp), skip_refetch)
                .await
                .unwrap();
            finish_message_and_chat_fetches(&mut engine).await;

            assert_eq!(
                state.lock().unwrap().message_fetches.len() - before_fetches,
                usize::from(expect_refetch),
                "previous={previous_ts:?}, new={new_ts}, skip={skip_refetch}"
            );
            assert_eq!(
                engine.store.get_message(&key, "voice1").unwrap().is_some(),
                expect_refetch || skip_refetch
            );
            let events: Vec<_> = std::iter::from_fn(|| bridge.event_rx.try_recv().ok()).collect();
            assert_eq!(events.len(), 1 + usize::from(expect_refetch));
            assert!(matches!(
                events.first(),
                Some(SyncEvent::ChatsUpdated { .. })
            ));
            if expect_refetch {
                assert!(
                    matches!(events.last(), Some(SyncEvent::MessagesUpdated { chat, .. }) if chat == &key)
                );
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn sync_chats_suppresses_stale_unread_persists_read_state_local_unarchive_and_probe_checked_unix()
     {
        let stale_key = ChatKey::new(Provider::Whatsapp, "p", "p:stale@s.whatsapp.net");
        let phone_read_key = ChatKey::new(Provider::Whatsapp, "p", "p:phone@s.whatsapp.net");
        let slack_key = ChatKey::new(Provider::Slack, "T1", "slack:T1:C1");
        let probe_key = ChatKey::new(Provider::Whatsapp, "p", "p:probe@s.whatsapp.net");

        let mut store = Store::open_in_memory().unwrap();
        // Local user already marked `stale_key` read at 10:00:00Z.
        let ts_10 = unix_seconds("2026-11-26T10:00:00Z").unwrap();
        store
            .upsert_read_watermark(
                &stale_key,
                &ReadWatermark {
                    read_ts: ts_10,
                    incoming_ts: 0,
                    checked_ts: 0,
                },
            )
            .unwrap();
        // Slack chat locally unarchived despite remote `archived: true`; WA probe chat archived at 10:00Z.
        let mut archive_table = ArchiveTable::new();
        archive_table.set_local_unarchived(&slack_key);
        archive_table.archive(&probe_key, "2026-11-26T10:00:00Z", false);
        store.save_archive_table(&archive_table).unwrap();

        let state = Arc::new(Mutex::new(MockState {
            chats_archived: r##"[
                {"jid":"slack:T1:C1","provider":"slack","account":"T1","name":"#general","last_message_ts":"2026-11-26T10:00:00Z","unread":false,"archived":true},
                {"jid":"p:probe@s.whatsapp.net","provider":"whatsapp","account":"p","name":"Probe","last_message_ts":"2026-11-26T10:05:00Z","unread":false,"archived":true}
            ]"##
            .to_owned(),
            chats_inbox: r#"[
                {"jid":"p:stale@s.whatsapp.net","provider":"whatsapp","account":"p","name":"Stale","last_message_ts":"2026-11-26T10:00:00Z","unread":true,"unread_count":3,"archived":false},
                {"jid":"p:phone@s.whatsapp.net","provider":"whatsapp","account":"p","name":"PhoneRead","last_message_ts":"2026-11-26T11:00:00Z","unread":false,"archived":false}
            ]"#
            .to_owned(),
            messages_by_chat: HashMap::from([(
                "p:probe@s.whatsapp.net".to_owned(),
                r#"[{"MsgID":"own1","ChatJID":"p:probe@s.whatsapp.net","FromMe":true,"Timestamp":"2026-11-26T10:05:00Z","Text":"my own msg"}]"#.to_owned(),
            )]),
            ..Default::default()
        }));

        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, store, worker);

        engine.sync_chats(true).await.unwrap();
        finish_message_and_chat_fetches(&mut engine).await;

        // 1. Stale Hub `unread: true` suppressed because local read_ts >= last_message_ts!
        let stale_chat = engine.store.get_chat(&stale_key).unwrap().unwrap();
        assert_eq!(stale_chat.unread_count, 0);

        // 2. Remote-read watermark persisted to SQLite!
        let persisted_rs = engine.store.load_read_state().unwrap();
        assert_eq!(
            persisted_rs.get(&phone_read_key).read_ts,
            unix_seconds("2026-11-26T11:00:00Z").unwrap()
        );

        // 3. Locally unarchived Slack chat stays unarchived (both flags cleared)!
        let slack_chat = engine.store.get_chat(&slack_key).unwrap().unwrap();
        assert!(!slack_chat.archived_local);
        assert!(!slack_chat.archived_remote);

        // 4. Non-resurfacing IGSH-902 probe persisted `checked_unix` -> 2nd sync MUST NOT re-probe!
        assert_eq!(state.lock().unwrap().message_fetches.len(), 1);
        let persisted_tbl = engine.store.load_archive_table().unwrap();
        assert_eq!(
            persisted_tbl.get(&probe_key).unwrap().checked_unix,
            unix_seconds("2026-11-26T10:05:00Z").unwrap()
        );

        engine.sync_chats(false).await.unwrap();
        finish_message_and_chat_fetches(&mut engine).await;
        assert_eq!(
            state.lock().unwrap().message_fetches.len(),
            1,
            "checked_unix must prevent infinite re-probing on subsequent syncs"
        );

        server.abort();
    }

    #[tokio::test]
    async fn drain_pending_reads_fetches_signal_msg_id_and_never_posts_empty_id() {
        let sig_ok = ChatKey::new(Provider::Signal, "signal", "signal:u1");
        let sig_none = ChatKey::new(Provider::Signal, "signal", "signal:u2");

        let mut store = Store::open_in_memory().unwrap();
        let mut q = PendingReadQueue::new();
        q.enqueue(sig_ok.clone());
        q.enqueue(sig_none.clone());
        store.save_pending_reads(&q).unwrap();

        let state = Arc::new(Mutex::new(MockState {
            messages_by_chat: HashMap::from([
                (
                    "signal:u1".to_owned(),
                    r#"[
                        {"MsgID":"sig_own","ChatJID":"signal:u1","FromMe":true,"Timestamp":"2026-11-26T10:02:00Z","Text":"me"},
                        {"MsgID":"sig_react","ChatJID":"signal:u1","FromMe":false,"Timestamp":"2026-11-26T10:01:00Z","ReactionToID":"sig_m42","ReactionEmoji":"👍"},
                        {"MsgID":"sig_m42","ChatJID":"signal:u1","FromMe":false,"Timestamp":"2026-11-26T10:00:00Z","Text":"incoming"}
                    ]"#
                    .to_owned(),
                ),
                (
                    "signal:u2".to_owned(),
                    r#"[{"MsgID":"only_me","ChatJID":"signal:u2","FromMe":true,"Timestamp":"2026-11-26T10:00:00Z","Text":"hi"}]"#.to_owned(),
                ),
            ]),
            ..Default::default()
        }));

        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, store, worker);

        engine.drain_pending_reads().await;

        let calls = state.lock().unwrap().mark_read_bodies.clone();
        assert_eq!(
            calls.len(),
            1,
            "NoIncomingMessage chat must NOT POST empty message_id"
        );
        assert!(calls[0].contains("\"chat\":\"signal:u1\""));
        assert!(calls[0].contains("\"message_id\":\"sig_m42\""));
        assert!(engine.store.load_pending_reads().unwrap().is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn drain_pending_reads_sends_the_newest_incoming_sms_id() {
        let sms = ChatKey::new(Provider::Sms, "sms", "sms:conv-42");
        let mut store = Store::open_in_memory().unwrap();
        let mut q = PendingReadQueue::new();
        q.enqueue(sms);
        store.save_pending_reads(&q).unwrap();

        let state = Arc::new(Mutex::new(MockState {
            messages_by_chat: HashMap::from([(
                "sms:conv-42".to_owned(),
                r#"[
                    {"MsgID":"sms_own","ChatJID":"sms:conv-42","FromMe":true,"Timestamp":"2026-12-05T10:01:00Z","Text":"ok"},
                    {"MsgID":"sms_in","ChatJID":"sms:conv-42","FromMe":false,"Timestamp":"2026-12-05T10:00:00Z","Text":"Call me"}
                ]"#
                .to_owned(),
            )]),
            ..Default::default()
        }));

        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, store, worker);

        engine.drain_pending_reads().await;

        let calls = state.lock().unwrap().mark_read_bodies.clone();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].contains("\"chat\":\"sms:conv-42\""));
        assert!(calls[0].contains("\"message_id\":\"sms_in\""));
        assert!(engine.store.load_pending_reads().unwrap().is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn drain_outbox_sets_media_kind_for_voice_and_file_and_sleep_timer_tracks_archive_retries()
     {
        let chat = ChatKey::new(Provider::Whatsapp, "p", "p:m@s.whatsapp.net");
        let mut store = Store::open_in_memory().unwrap();

        let voice_path =
            std::env::temp_dir().join(format!("postbox_sync_voice_{}.ogg", std::process::id()));
        let file_path =
            std::env::temp_dir().join(format!("postbox_sync_doc_{}.pdf", std::process::id()));
        let voice_bytes = b"OggS-test-voice";
        let file_bytes = b"%PDF-test-doc";
        std::fs::write(&voice_path, voice_bytes).unwrap();
        std::fs::write(&file_path, file_bytes).unwrap();

        let cid_v = format_client_id([0x11; 16]);
        let cid_f = format_client_id([0x22; 16]);
        let voice_rec = OutboxRecord::new_voice(
            cid_v.clone(),
            chat.clone(),
            None,
            voice_path.to_string_lossy(),
            sha256_bytes(voice_bytes),
            voice_bytes.len() as u64,
            2,
            1_000,
        );
        let file_rec = OutboxRecord::new_file(
            cid_f.clone(),
            chat.clone(),
            "",
            None,
            file_path.to_string_lossy(),
            "report.pdf",
            sha256_bytes(file_bytes),
            file_bytes.len() as u64,
            1_001,
        );
        store.enqueue_outbox(&voice_rec).unwrap();
        store.enqueue_outbox(&file_rec).unwrap();

        let state = Arc::new(Mutex::new(MockState::default()));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, store, worker);

        engine.drain_outbox().await;

        let msgs = engine.store.list_messages(&chat, 10, None).unwrap();
        assert_eq!(msgs.len(), 2);
        let kinds: Vec<Option<MediaKind>> = msgs.iter().map(|m| m.media_kind).collect();
        assert!(kinds.contains(&Some(MediaKind::Voice)));
        assert!(kinds.contains(&Some(MediaKind::Document)));

        // Outbox is now empty -> adding a delayed pending archive (+3s) must wake in <= 3.5s, NOT 60s!
        let now_ms = now_epoch_millis();
        engine
            .store
            .enqueue_pending_archive(&chat, PendingArchiveIntent::ArchivePending, now_ms + 3_000)
            .unwrap();
        let sleep_dur = engine.next_outbox_sleep_duration();
        assert!(
            sleep_dur <= Duration::from_millis(3_500),
            "expected archive retry wake <= 3.5s, got {sleep_dur:?}"
        );

        let _ = std::fs::remove_file(&voice_path);
        let _ = std::fs::remove_file(&file_path);
        server.abort();
    }

    /// PORU-54: the hub's own JSON error reaches the failed bubble. A 409 that says why gets
    /// that sentence stored as the failure reason, not a bare `HTTP 409`.
    #[tokio::test]
    async fn failed_send_keeps_the_hub_error_text_for_the_bubble_poru_54() {
        let chat = ChatKey::new(Provider::Whatsapp, "personal", "group:120363@g.us");
        let state = Arc::new(Mutex::new(MockState {
            send_status: Some(409),
            send_reply_template: Some(
                r#"{"success":false,"error":"failed to get group members: not a participant"}"#
                    .to_owned(),
            ),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state.clone()).await;

        let mut store = Store::open_in_memory().unwrap();
        let cid = format_client_id([0x7E; 16]);
        store
            .enqueue_outbox(&OutboxRecord::new_text(
                cid.clone(),
                chat.clone(),
                "into the void",
                None,
                false,
                1_000,
            ))
            .unwrap();

        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, store, worker);
        while bridge.event_rx.try_recv().is_ok() {}
        engine.drain_outbox().await;

        let held = engine.store.get_outbox(&cid).unwrap().unwrap();
        assert_eq!(held.phase, OutboxPhase::Held);
        assert!(held.ambiguous);
        assert_eq!(
            held.failure_reason.as_deref(),
            Some("failed to get group members: not a participant")
        );

        let notices: Vec<String> = std::iter::from_fn(|| bridge.event_rx.try_recv().ok())
            .filter_map(|event| match event {
                SyncEvent::OutboxUpdated { notice, .. } => notice,
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            vec!["failed to get group members: not a participant".to_owned()]
        );
        server.abort();
    }

    #[tokio::test]
    async fn workspace_and_emoji_requests_deduplicate_and_cached_results_are_immediate() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (request_tx, mut request_rx) = mpsc::unbounded_channel();
        let paths = [
            "/v1/wazig/workspace-icon/T1",
            "/v1/wazig/slack/emoji?account=T1",
            "/v1/wazig/slack/emoji/media?account=T1&name=shipit",
        ];
        let state = Arc::new(Mutex::new(MockState {
            response_gates: paths
                .iter()
                .map(|path| ((*path).to_owned(), Arc::clone(&gate)))
                .collect(),
            request_tx: Some(request_tx),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let dir = TestDir::new("sync-slack-cache");
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::with_m3(
            client,
            Store::open_in_memory().unwrap(),
            worker,
            dir.path().to_owned(),
            None,
        );
        let commands = [
            SyncCommand::FetchWorkspaceIcon { team: "T1".into() },
            SyncCommand::EnsureSlackEmojiIndex { team: "T1".into() },
            SyncCommand::FetchSlackEmojiMedia {
                team: "T1".into(),
                name: "shipit".into(),
                url: "https://example.invalid/shipit.png".into(),
            },
        ];
        for command in commands.iter().chain(commands.iter()) {
            engine.handle_command(command.clone());
        }
        let mut requests = HashSet::new();
        for _ in 0..3 {
            requests.insert(
                tokio::time::timeout(Duration::from_secs(3), request_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        assert_eq!(
            requests,
            paths.into_iter().map(str::to_owned).collect::<HashSet<_>>()
        );
        assert_eq!(engine.workspace_icon_in_flight.len(), 1);
        assert_eq!(engine.slack_emoji_index_in_flight.len(), 1);
        assert_eq!(engine.slack_emoji_media_in_flight.len(), 1);
        assert!(
            engine
                .store
                .get_fetch_marker("wsicon:slack:T1:")
                .unwrap()
                .is_none()
        );
        gate.add_permits(3);
        for _ in 0..3 {
            let result = tokio::time::timeout(Duration::from_secs(3), engine.bg_rx.recv())
                .await
                .unwrap()
                .unwrap();
            engine.handle_bg_result(result);
        }
        assert!(engine.workspace_icon_in_flight.is_empty());
        assert!(engine.slack_emoji_index_in_flight.is_empty());
        assert!(engine.slack_emoji_media_in_flight.is_empty());
        let icon = commit_workspace_icon_fetch_result(
            &engine.store,
            &dir.path().join("avatars"),
            "T1",
            now_epoch_secs(),
            Ok(Some(b"icon".to_vec())),
        )
        .unwrap()
        .unwrap();
        engine.slack_emoji_cache.insert(
            "T1".into(),
            SlackEmojiIndex::from_hub_json("T1", &serde_json::json!({}), now_epoch_secs()),
        );
        let emoji = slack_emoji_media_path(
            &dir.path().join("slack-emoji"),
            "T1",
            "shipit",
            "https://example.invalid/shipit.png",
        );
        atomic_write_file(&emoji, b"emoji").unwrap();
        while bridge.event_rx.try_recv().is_ok() {}
        for command in commands {
            engine.handle_command(command);
        }
        assert!(matches!(
            next_non_mic_event(&bridge.event_rx),
            SyncEvent::WorkspaceIconReady { path: Some(path), .. } if path == icon
        ));
        assert!(matches!(
            next_non_mic_event(&bridge.event_rx),
            SyncEvent::SlackEmojiIndexReady { .. }
        ));
        assert!(matches!(
            next_non_mic_event(&bridge.event_rx),
            SyncEvent::SlackEmojiMediaReady { path, .. } if path == emoji
        ));
        assert!(request_rx.try_recv().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn avatar_fetches_do_not_block_commands_and_deduplicate_in_flight() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let (endpoint, server) = start_mock_server(state.clone()).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let dir = TestDir::new("sync-avatars");
        let data_dir = dir.path().to_owned();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::with_m3(
            client,
            Store::open_in_memory().unwrap(),
            worker,
            data_dir.clone(),
            None,
        );
        let permits = engine.avatar_sem.clone().try_acquire_many_owned(4).unwrap();
        let chats: Vec<_> = (0..5)
            .map(|i| {
                ChatKey::new(
                    Provider::Telegram,
                    "telegram",
                    format!("telegram:avatar-{i}"),
                )
            })
            .collect();
        for chat in chats.iter().chain(chats.iter()) {
            engine.handle_command(SyncCommand::FetchAvatar { chat: chat.clone() });
        }
        assert_eq!(engine.avatar_in_flight.len(), 5);
        while let Ok(event) = bridge.event_rx.try_recv() {
            assert!(!matches!(event, SyncEvent::AvatarReady { .. }));
        }
        engine.handle_command(SyncCommand::FetchChatMessages {
            chat: chats[0].clone(),
            limit: 10,
        });
        finish_message_and_chat_fetches(&mut engine).await;
        assert_eq!(state.lock().unwrap().message_fetches.len(), 1);

        drop(permits);
        for _ in &chats {
            let result = tokio::time::timeout(Duration::from_secs(2), engine.bg_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(result, BackgroundTaskResult::AvatarFetched { .. }));
            engine.handle_bg_result(result);
        }
        assert!(engine.avatar_in_flight.is_empty());
        assert_eq!(engine.avatar_sem.available_permits(), 4);
        server.abort();
    }

    #[tokio::test]
    async fn avatar_fetch_releases_semaphore_during_pending_retry_sleep() {
        let pending_chats: Vec<_> = (0..4)
            .map(|i| {
                ChatKey::new(
                    Provider::Whatsapp,
                    "personal",
                    format!("personal:pending-{i}@s.whatsapp.net"),
                )
            })
            .collect();
        let fast_chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:fast");
        let (request_tx, mut request_rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(MockState {
            avatar_statuses: pending_chats
                .iter()
                .map(|chat| (chat.id.clone(), 202))
                .collect(),
            request_tx: Some(request_tx),
            ..Default::default()
        }));
        let (endpoint, server) = start_mock_server(state).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let dir = TestDir::new("sync-avatar-pending-sem");
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::with_m3(
            client,
            Store::open_in_memory().unwrap(),
            worker,
            dir.path().to_owned(),
            None,
        );
        for chat in &pending_chats {
            engine.handle_command(SyncCommand::FetchAvatar { chat: chat.clone() });
        }
        for _ in 0..pending_chats.len() {
            tokio::time::timeout(Duration::from_secs(2), request_rx.recv())
                .await
                .unwrap()
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while engine.avatar_sem.available_permits() != 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pending retry sleeps must release all avatar permits");

        engine.handle_command(SyncCommand::FetchAvatar {
            chat: fast_chat.clone(),
        });
        let result = tokio::time::timeout(Duration::from_secs(2), engine.bg_rx.recv())
            .await
            .expect("fast Telegram avatar must not starve behind pending WhatsApp retries")
            .unwrap();
        match result {
            BackgroundTaskResult::AvatarFetched { chat, .. } => assert_eq!(chat, fast_chat),
            _ => panic!("expected AvatarFetched for fast chat"),
        }
        server.abort();
    }

    #[tokio::test]
    async fn pending_avatar_result_does_not_emit_missing_or_change_cache() {
        let endpoint = Endpoint::parse("http://127.0.0.1:9", true).unwrap();
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let dir = TestDir::new("sync-avatar-pending");
        let data_dir = dir.path().to_owned();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::with_m3(
            client,
            Store::open_in_memory().unwrap(),
            worker,
            data_dir.clone(),
            None,
        );
        let chat = ChatKey::new(Provider::Telegram, "telegram", "telegram:avatar");
        let marker_key = "avatar:telegram:telegram:telegram:avatar";
        engine.avatar_in_flight.insert(chat.clone());
        engine.handle_bg_result(BackgroundTaskResult::AvatarFetched {
            chat: chat.clone(),
            outcome: Ok(AvatarFetchState::Pending),
        });
        assert!(!engine.avatar_in_flight.contains(&chat));
        while let Ok(event) = bridge.event_rx.try_recv() {
            assert!(!matches!(event, SyncEvent::AvatarReady { .. }));
        }
        assert!(engine.store.get_fetch_marker(marker_key).unwrap().is_none());

        let avatar_dir = data_dir.join("avatars");
        let path = commit_avatar_fetch_result(
            &engine.store,
            &avatar_dir,
            &chat,
            100,
            Ok(AvatarFetchState::Ready(b"CACHED-AVATAR".to_vec())),
        )
        .unwrap()
        .unwrap();
        let before = engine.store.get_fetch_marker(marker_key).unwrap();
        engine.avatar_in_flight.insert(chat.clone());
        engine.handle_bg_result(BackgroundTaskResult::AvatarFetched {
            chat: chat.clone(),
            outcome: Ok(AvatarFetchState::Pending),
        });
        assert!(!engine.avatar_in_flight.contains(&chat));
        while let Ok(event) = bridge.event_rx.try_recv() {
            assert!(!matches!(event, SyncEvent::AvatarReady { .. }));
        }
        assert_eq!(engine.store.get_fetch_marker(marker_key).unwrap(), before);
        assert_eq!(std::fs::read(path).unwrap(), b"CACHED-AVATAR");
    }

    #[tokio::test]
    async fn concurrent_media_downloads_run_3_in_parallel_without_blocking_commands_or_shutdown() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Barrier;

        let current = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(3));

        let cur_srv = current.clone();
        let peak_srv = peak.clone();
        let bar_srv = barrier.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let cur = cur_srv.clone();
                let pk = peak_srv.clone();
                let bar = bar_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");

                    if method == "GET" && path.starts_with("/v1/wazig/events") {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n: keepalive\n\n";
                        let _ = sock.write_all(head.as_bytes()).await;
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        return;
                    }
                    if method == "GET" && path.starts_with("/v1/wazig/chats") {
                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    if method == "POST" && path == "/v1/wazig/react" {
                        let body = r#"{"ok":true}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    if method == "GET" && path.starts_with("/v1/wazig/media/") {
                        let active = cur.fetch_add(1, Ordering::SeqCst) + 1;
                        pk.fetch_max(active, Ordering::SeqCst);
                        // First 3 requests must arrive concurrently to pass the barrier!
                        if path.ends_with("/m0") || path.ends_with("/m1") || path.ends_with("/m2") {
                            let _ = tokio::time::timeout(Duration::from_secs(2), bar.wait()).await;
                        }
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        cur.fetch_sub(1, Ordering::SeqCst);
                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 4\r\nConnection: close\r\n\r\nPNG!";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = TestDir::new("sync-concurrent3");
        let data_dir = dir.path().to_owned();
        let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap();
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let store = Store::open_in_memory().unwrap();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::with_m3(client, store, worker, data_dir.clone(), None);

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let engine_task = tokio::task::spawn_local(async move {
                    engine.run().await;
                });

                // Wait until SSE is Connected
                loop {
                    let ev = tokio::time::timeout(Duration::from_secs(3), bridge.event_rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    if matches!(
                        ev,
                        SyncEvent::StatusChanged(HubConnectionStatus::Connected { .. })
                    ) {
                        break;
                    }
                }

                let chat = ChatKey::new(Provider::Whatsapp, "main", "conc@s.whatsapp.net");
                let items: Vec<MediaDownloadTarget> = (0..5)
                    .map(|i| MediaDownloadTarget {
                        msg_id: format!("m{i}"),
                        filename: Some(format!("pic{i}.png")),
                        mime_type: Some("image/png".into()),
                        media_kind: Some(MediaKind::Image),
                        file_size: Some(1024),
                    })
                    .collect();
                bridge
                    .cmd_tx
                    .send(SyncCommand::DownloadChatMedia {
                        chat: chat.clone(),
                        items,
                    })
                    .await
                    .unwrap();
                bridge
                    .cmd_tx
                    .send(SyncCommand::ReactToMessage {
                        chat: chat.clone(),
                        msg_id: "m0".into(),
                        emoji: "👍".into(),
                        remove: false,
                        client_id: "cid_react".into(),
                    })
                    .await
                    .unwrap();

                let mut downloaded = 0usize;
                let mut reaction_settled_before_all_downloads = false;
                let mut reaction_settled = false;
                while downloaded < 5 || !reaction_settled {
                    let ev = tokio::time::timeout(Duration::from_secs(4), bridge.event_rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    match ev {
                        SyncEvent::MediaDownloaded { .. } => downloaded += 1,
                        SyncEvent::ReactionSettled { ok: true, .. } => {
                            reaction_settled = true;
                            if downloaded < 5 {
                                reaction_settled_before_all_downloads = true;
                            }
                        }
                        _ => {}
                    }
                }

                assert!(
                    reaction_settled_before_all_downloads,
                    "ReactToMessage must complete without waiting for all 5 media downloads"
                );
                assert_eq!(peak.load(Ordering::SeqCst), 3);

                // Shutdown must terminate promptly (< 500ms)
                let shutdown_start = Instant::now();
                bridge.cmd_tx.send(SyncCommand::Shutdown).await.unwrap();
                tokio::time::timeout(Duration::from_millis(500), engine_task)
                    .await
                    .expect("SyncEngine must shut down within 500ms")
                    .unwrap();
                assert!(shutdown_start.elapsed() < Duration::from_millis(500));
            })
            .await;

        server.abort();
    }

    #[tokio::test]
    async fn drain_tracker_suppresses_backoff_and_exhaustion_and_auto_retries_when_due() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits_transient = Arc::new(AtomicUsize::new(0));
        let hits_missing = Arc::new(AtomicUsize::new(0));
        let ht = hits_transient.clone();
        let hm = hits_missing.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let ht = ht.clone();
                let hm = hm.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    let resp = if path.contains("m_transient") {
                        let hit = ht.fetch_add(1, Ordering::SeqCst) + 1;
                        if hit < 3 {
                            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\nConnection: close\r\n\r\nIMG"
                        }
                    } else if path.contains("m_missing") {
                        hm.fetch_add(1, Ordering::SeqCst);
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = TestDir::new("sync-backoff");
        let data_dir = dir.path().to_owned();
        let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap();
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let store = Store::open_in_memory().unwrap();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::with_m3(client, store, worker, data_dir.clone(), None);

        let chat = ChatKey::new(Provider::Whatsapp, "main", "retry@s.whatsapp.net");
        let items = vec![
            MediaDownloadTarget {
                msg_id: "m_transient".into(),
                filename: Some("a.png".into()),
                mime_type: Some("image/png".into()),
                media_kind: Some(MediaKind::Image),
                file_size: Some(100),
            },
            MediaDownloadTarget {
                msg_id: "m_missing".into(),
                filename: Some("b.png".into()),
                mime_type: Some("image/png".into()),
                media_kind: Some(MediaKind::Image),
                file_size: Some(100),
            },
        ];

        engine.enqueue_media_targets(&chat, &items, true, false);
        for _ in 0..2 {
            let bg = engine.bg_rx.recv().await.unwrap();
            engine.handle_bg_result(bg);
        }
        assert_eq!(hits_transient.load(Ordering::SeqCst), 1);
        assert_eq!(hits_missing.load(Ordering::SeqCst), 1);

        // Immediate re-enqueue MUST be suppressed by should_skip_auto!
        assert_eq!(engine.enqueue_media_targets(&chat, &items, true, false), 0);
        assert_eq!(hits_transient.load(Ordering::SeqCst), 1);
        assert_eq!(hits_missing.load(Ordering::SeqCst), 1);

        // +5s -> m_transient retries (attempt 2, 429 -> 10s delay); m_missing still suppressed!
        engine.test_clock_offset_ms += 5_000;
        engine.process_media_timers();
        let bg = engine.bg_rx.recv().await.unwrap();
        engine.handle_bg_result(bg);
        assert_eq!(hits_transient.load(Ordering::SeqCst), 2);
        assert_eq!(hits_missing.load(Ordering::SeqCst), 1);

        // +10s -> m_transient hits 3 and succeeds (MediaDownloaded)!
        engine.test_clock_offset_ms += 10_000;
        engine.process_media_timers();
        let bg = engine.bg_rx.recv().await.unwrap();
        engine.handle_bg_result(bg);
        assert_eq!(hits_transient.load(Ordering::SeqCst), 3);

        // +15s (30s total) -> m_missing attempt 2 (404 -> 60s delay)
        engine.test_clock_offset_ms += 15_000;
        engine.process_media_timers();
        let bg = engine.bg_rx.recv().await.unwrap();
        engine.handle_bg_result(bg);
        assert_eq!(hits_missing.load(Ordering::SeqCst), 2);

        // +60s -> m_missing attempt 3 -> exhausted into Unavailable!
        engine.test_clock_offset_ms += 60_000;
        engine.process_media_timers();
        let bg = engine.bg_rx.recv().await.unwrap();
        engine.handle_bg_result(bg);
        assert_eq!(hits_missing.load(Ordering::SeqCst), 3);
        assert_eq!(engine.drain_tracker.next_retry_due_ms(), None);

        // Further automatic downloads remain suppressed after exhaustion!
        assert_eq!(engine.enqueue_media_targets(&chat, &items, true, false), 0);
        assert_eq!(hits_missing.load(Ordering::SeqCst), 3);

        let mut saw_downloaded = false;
        let mut saw_unavailable = false;
        while let Ok(ev) = bridge.event_rx.try_recv() {
            match ev {
                SyncEvent::MediaDownloaded { msg_id, .. } if msg_id == "m_transient" => {
                    saw_downloaded = true;
                }
                SyncEvent::MediaStatusChanged {
                    msg_id,
                    status: MediaItemStatus::Unavailable,
                    ..
                } if msg_id == "m_missing" => {
                    saw_unavailable = true;
                }
                _ => {}
            }
        }
        assert!(saw_downloaded);
        assert!(saw_unavailable);

        server.abort();
    }

    #[tokio::test]
    async fn gone_410_burst_respects_20s_repaint_throttle_and_flushes_pending() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let h = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    h.fetch_add(1, Ordering::SeqCst);
                    let resp =
                        "HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = TestDir::new("sync-gone410");
        let data_dir = dir.path().to_owned();
        let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap();
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let store = Store::open_in_memory().unwrap();
        let (bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::with_m3(client, store, worker, data_dir.clone(), None);

        let chat = ChatKey::new(Provider::Whatsapp, "main", "gone@s.whatsapp.net");
        let items: Vec<MediaDownloadTarget> = (1..=5)
            .map(|i| MediaDownloadTarget {
                msg_id: format!("g{i}"),
                filename: Some(format!("g{i}.jpg")),
                mime_type: Some("image/jpeg".into()),
                media_kind: Some(MediaKind::Image),
                file_size: Some(500),
            })
            .collect();

        engine.enqueue_media_targets(&chat, &items, true, false);
        for _ in 0..5 {
            let bg = engine.bg_rx.recv().await.unwrap();
            engine.handle_bg_result(bg);
        }

        // All 5 persisted immediately in SQLite `gone_media`
        for i in 1..=5 {
            assert!(engine.store.is_media_gone(&chat, &format!("g{i}")).unwrap());
        }

        // Exactly 1 Gone event emitted immediately; 4 buffered behind 20s throttle!
        let mut immediate_gone = 0usize;
        while let Ok(ev) = bridge.event_rx.try_recv() {
            if matches!(
                ev,
                SyncEvent::MediaStatusChanged {
                    status: MediaItemStatus::Gone,
                    ..
                }
            ) {
                immediate_gone += 1;
            }
        }
        assert_eq!(immediate_gone, 1);
        assert_eq!(engine.pending_gone_events.len(), 4);
        assert!(engine.drain_tracker.next_gone_flush_due_ms().is_some());

        // Re-sending causes 0 additional Hub hits
        let before_hits = hits.load(Ordering::SeqCst);
        assert_eq!(engine.enqueue_media_targets(&chat, &items, true, false), 0);
        assert_eq!(hits.load(Ordering::SeqCst), before_hits);

        // Advance +20s -> flushes remaining 4 Gone events and clears flush timer
        engine.test_clock_offset_ms += 20_000;
        engine.process_media_timers();
        let mut flushed_gone = 0usize;
        while let Ok(ev) = bridge.event_rx.try_recv() {
            if matches!(
                ev,
                SyncEvent::MediaStatusChanged {
                    status: MediaItemStatus::Gone,
                    ..
                }
            ) {
                flushed_gone += 1;
            }
        }
        assert_eq!(flushed_gone, 4);
        assert_eq!(engine.drain_tracker.next_gone_flush_due_ms(), None);

        server.abort();
    }

    #[tokio::test]
    async fn background_drain_yields_to_open_chat_and_fetches_unopened_zero_message_chats() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let msg_fetches = Arc::new(AtomicUsize::new(0));
        let media_fetches = Arc::new(AtomicUsize::new(0));
        let mf = msg_fetches.clone();
        let mef = media_fetches.clone();

        let recent_ts = format_utc_rfc3339(now_epoch_secs() - 60);
        let msg_json = format!(
            r#"[{{"MsgID":"bg_m1","ChatJID":"bg@s.whatsapp.net","FromMe":false,"Timestamp":"{recent_ts}","Text":"","MediaType":"image","MimeType":"image/png","Filename":"bg.png"}}]"#
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mf = mf.clone();
                let mef = mef.clone();
                let mj = msg_json.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    if path.starts_with("/v1/wazig/messages") {
                        mf.fetch_add(1, Ordering::SeqCst);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{mj}",
                            mj.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if path.starts_with("/v1/wazig/media/") {
                        mef.fetch_add(1, Ordering::SeqCst);
                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 4\r\nConnection: close\r\n\r\nDATA";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let dir = TestDir::new("sync-bgdrain");
        let data_dir = dir.path().to_owned();
        let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap();
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let store = Store::open_in_memory().unwrap();
        let open_chat = ChatKey::new(Provider::Whatsapp, "main", "open@s.whatsapp.net");
        let bg_chat = ChatKey::new(Provider::Whatsapp, "main", "bg@s.whatsapp.net");
        let now_s = now_epoch_secs();
        for (k, title) in [(&open_chat, "Open"), (&bg_chat, "Unopened")] {
            store
                .upsert_chat(
                    &postbox_core::Chat {
                        key: k.clone(),
                        title: title.into(),
                        is_group: false,
                        archived_local: false,
                        archived_remote: false,
                        pinned: false,
                        unread_count: 0,
                        last_msg_ts: recent_ts.clone(),
                        last_msg_preview: "img".into(),
                        avatar_hash: None,
                    },
                    now_s,
                )
                .unwrap();
        }

        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::with_m3(client, store, worker, data_dir.clone(), None);
        engine.open_chat = Some(open_chat.clone());

        // 1. While open-chat download is active, background drain MUST yield!
        engine.open_media_in_flight = 1;
        engine.maybe_start_background_drain();
        assert_eq!(msg_fetches.load(Ordering::SeqCst), 0);
        assert!(engine.bg_drain_pending);
        assert!(!engine.background_swept_chats.contains_key(&bg_chat));

        // 2. Open-chat finishes -> background drain fetches Hub messages for 0-message bg_chat!
        engine.open_media_in_flight = 0;
        engine.maybe_start_background_drain();
        let bg_msgs_res = engine.bg_rx.recv().await.unwrap();
        engine.handle_bg_result(bg_msgs_res);
        assert_eq!(msg_fetches.load(Ordering::SeqCst), 1);
        assert!(!engine.background_swept_chats.contains_key(&bg_chat));

        // 3. Message persisted and its media download spawned -> completes & marks bg_chat swept!
        let bg_dl_res = engine.bg_rx.recv().await.unwrap();
        engine.handle_bg_result(bg_dl_res);
        assert_eq!(media_fetches.load(Ordering::SeqCst), 1);
        assert!(engine.background_swept_chats.contains_key(&bg_chat));

        server.abort();
    }

    #[tokio::test]
    async fn giphy_previews_reuse_files_already_on_disk() {
        let dir = std::env::temp_dir().join(format!("pb_giphy_cache_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cached1.gif"), b"GIF89a").unwrap();
        std::fs::write(dir.join("Empty1.gif"), b"").unwrap();
        let (event_tx, event_rx) = async_channel::unbounded();
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        // The URLs fail validation, so a preview can only come from disk.
        let previews = vec![
            (0, "Empty1".to_owned(), "invalid".to_owned()),
            (1, "Cached1".to_owned(), "invalid".to_owned()),
        ];
        let giphy = GiphyClient::new().unwrap();
        fetch_giphy_previews(giphy, event_tx, dir.clone(), 7, previews, cancel_rx).await;

        let event = event_rx.recv().await.unwrap();
        assert!(matches!(
            event,
            SyncEvent::GiphyPreviewReady { generation: 7, index: 1, path }
                if path == dir.join("Cached1.gif")
        ));
        // The empty file is not a cached preview.
        assert!(event_rx.recv().await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelling_giphy_only_touches_the_matching_generation() {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut slot = Some((3, cancel_tx));
        cancel_giphy_request(&mut slot, 2);
        assert!(slot.is_some());
        assert!(!*cancel_rx.borrow());
        cancel_giphy_request(&mut slot, 3);
        assert!(slot.is_none());
        assert!(*cancel_rx.borrow());
    }

    #[tokio::test]
    async fn own_reaction_after_read_watermark_does_not_resurface_signal_unread() {
        let paul = ChatKey::new(Provider::Signal, "signal", "signal:paul");
        let store = Store::open_in_memory().unwrap();
        let msg_ts = unix_seconds("2026-12-31T17:34:55.1Z").unwrap();
        let react_ts = unix_seconds("2026-12-31T17:36:02.576Z").unwrap();
        store
            .upsert_read_watermark(
                &paul,
                &ReadWatermark {
                    read_ts: msg_ts,
                    incoming_ts: 0,
                    checked_ts: 0,
                },
            )
            .unwrap();

        let state = Arc::new(Mutex::new(MockState {
            chats_archived: "[]".to_owned(),
            chats_inbox: r#"[
                {"jid":"signal:paul","provider":"signal","account":"signal","name":"Paul Pesce","last_message_ts":"2026-12-31T17:36:02.576Z","unread":true,"unread_count":2,"archived":false}
            ]"#
            .to_owned(),
            messages_by_chat: HashMap::from([(
                "signal:paul".to_owned(),
                r#"[
                    {"MsgID":"me:1798738562576","ChatJID":"signal:paul","FromMe":true,"Timestamp":"2026-12-31T17:36:02.576Z","ReactionEmoji":"❤️","ReactionToID":"paul:1798738495100","Text":""},
                    {"MsgID":"paul:1798738495100","ChatJID":"signal:paul","FromMe":false,"Timestamp":"2026-12-31T17:34:55.1Z","SenderName":"Paul Pesce","Text":"Nice one bravs"}
                ]"#
                .to_owned(),
            )]),
            ..Default::default()
        }));

        let (endpoint, server) = start_mock_server(state).await;
        let client = HubClient::new(endpoint, "test-token").unwrap();
        let (_bridge, worker) = create_sync_bridge();
        let mut engine = SyncEngine::new(client, store, worker);

        engine.sync_chats(true).await.unwrap();
        finish_message_and_chat_fetches(&mut engine).await;
        engine.spawn_chat_messages_fetch(&paul, 50, None, false);
        finish_message_and_chat_fetches(&mut engine).await;

        let rs = engine.store.load_read_state().unwrap();
        assert_eq!(rs.get(&paul).read_ts, react_ts);
        let row = engine.store.get_chat(&paul).unwrap().unwrap();
        assert_eq!(row.unread_count, 0);

        // Subsequent chat refresh with the hub still reporting unread_count=2 stays at 0.
        engine.sync_chats(true).await.unwrap();
        finish_message_and_chat_fetches(&mut engine).await;
        let row_after = engine.store.get_chat(&paul).unwrap().unwrap();
        assert_eq!(row_after.unread_count, 0);
        server.abort();
    }
}
