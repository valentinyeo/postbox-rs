//! Dedicated M4 audio playback/recording worker thread (0% idle when stopped) and
//! offline-capable bridge so voice playback, recording, mic enumeration, and Cohere
//! transcription work identically whether Hub is connected or unconfigured.

use postbox_audio::{
    CohereDictationConfig, CohereDictationSession, CohereTranscribeClient, DictationError,
    FormatCache, FormatCacheKey, LiveDictationPhase, PLAYBACK_POLL_INTERVAL, PlayerState,
    RECORDING_POLL_INTERVAL, RECORDING_TICK_INTERVAL, ReplyPredictor, TranscriptFormatter,
    VoicePlayer, VoiceRecorder, VoiceTranscribeTarget, write_formatted_txt_sidecar,
    write_transcript_sidecars,
};
use postbox_core::ChatKey;
use postbox_core::dictation::DictationLanguage;
use postbox_core::predict::ReplyPredictContext;
use postbox_core::voice::{PlaybackSpeed, TranscriptError, VoiceSpeakerContext};
use postbox_platform::{
    ApiKeyOutcome, AudioBackend, FormatProviderConfig, NativePlatform,
    discover_cohere_api_key_from_system, refresh_cohere_api_key_if_changed_from_system,
    save_dictation_language, save_microphone_choice,
};
use postbox_store::Store;
use postbox_ui::{SyncCommand, SyncEvent, SyncWorkerHandle};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug)]
pub enum AudioWorkerCmd {
    Play {
        chat: ChatKey,
        msg_id: String,
        path: PathBuf,
        speed: PlaybackSpeed,
        start_ms: u64,
    },
    Pause,
    Resume,
    Stop,
    Seek {
        pos_ms: u64,
    },
    SetSpeed(PlaybackSpeed),
    RecordStart {
        generation: u64,
        origin_chat: ChatKey,
        preferred_mic: Option<String>,
    },
    RecordFinish,
    RecordCancel,
    RefreshMicrophones,
    Shutdown,
}

#[derive(Clone)]
pub struct AudioWorkerHandle {
    tx: Sender<AudioWorkerCmd>,
}

impl AudioWorkerHandle {
    pub fn spawn(
        backend: Arc<dyn AudioBackend>,
        event_tx: async_channel::Sender<SyncEvent>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("postbox-audio-worker".into())
            .spawn(move || run_audio_worker(backend, rx, event_tx));
        Self { tx }
    }

    pub fn send(&self, cmd: AudioWorkerCmd) {
        let _ = self.tx.send(cmd);
    }
}

fn run_audio_worker(
    backend: Arc<dyn AudioBackend>,
    rx: mpsc::Receiver<AudioWorkerCmd>,
    event_tx: async_channel::Sender<SyncEvent>,
) {
    // Emit initial microphone list on startup.
    if let Ok(devices) = backend.list_capture_devices() {
        let _ = event_tx.try_send(SyncEvent::MicrophonesUpdated(devices));
    }

    let mut player = VoicePlayer::new();
    let mut active_playback: Option<(ChatKey, String)> = None;
    let mut last_progress_emit = Instant::now();

    let mut recorder: Option<(u64, ChatKey, VoiceRecorder)> = None;
    let mut last_record_tick = Instant::now();

    loop {
        let is_playing = player.state() == PlayerState::Playing;
        let is_recording = recorder.is_some();

        let next_cmd = if is_playing || is_recording {
            let timeout = if is_playing {
                PLAYBACK_POLL_INTERVAL
            } else {
                RECORDING_POLL_INTERVAL
            };
            match rx.recv_timeout(timeout) {
                Ok(cmd) => Some(cmd),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            // Strictly 0% CPU parked when neither playing nor recording!
            match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            }
        };

        if let Some(cmd) = next_cmd {
            match cmd {
                AudioWorkerCmd::Play {
                    chat,
                    msg_id,
                    path,
                    speed,
                    start_ms,
                } => match player.load_file(backend.as_ref(), &path, speed, start_ms) {
                    Ok(waveform) => {
                        let snap = player.snapshot();
                        active_playback = Some((chat.clone(), msg_id.clone()));
                        last_progress_emit = Instant::now();
                        let _ = event_tx.try_send(SyncEvent::VoicePlaybackProgress {
                            chat,
                            msg_id,
                            pos_ms: snap.position_ms,
                            dur_ms: snap.duration_ms,
                            waveform: waveform.to_vec(),
                            playing: true,
                        });
                    }
                    Err(_) => {
                        active_playback = None;
                        let _ = event_tx.try_send(SyncEvent::VoicePlaybackFailed {
                            chat,
                            msg_id,
                            message: "Windows cannot play this audio format".to_owned(),
                        });
                    }
                },
                AudioWorkerCmd::Pause => {
                    let _ = player.pause();
                    if let Some((ref chat, ref msg_id)) = active_playback {
                        let snap = player.snapshot();
                        let _ = event_tx.try_send(SyncEvent::VoicePlaybackProgress {
                            chat: chat.clone(),
                            msg_id: msg_id.clone(),
                            pos_ms: snap.position_ms,
                            dur_ms: snap.duration_ms,
                            waveform: Vec::new(),
                            playing: false,
                        });
                    }
                }
                AudioWorkerCmd::Resume => {
                    let _ = player.resume();
                    last_progress_emit = Instant::now();
                    if let Some((ref chat, ref msg_id)) = active_playback {
                        let snap = player.snapshot();
                        let _ = event_tx.try_send(SyncEvent::VoicePlaybackProgress {
                            chat: chat.clone(),
                            msg_id: msg_id.clone(),
                            pos_ms: snap.position_ms,
                            dur_ms: snap.duration_ms,
                            waveform: Vec::new(),
                            playing: true,
                        });
                    }
                }
                AudioWorkerCmd::Stop => {
                    player.stop();
                    active_playback = None;
                }
                AudioWorkerCmd::Seek { pos_ms } => {
                    let _ = player.seek_ms(pos_ms);
                    if let Some((ref chat, ref msg_id)) = active_playback {
                        let snap = player.snapshot();
                        let _ = event_tx.try_send(SyncEvent::VoicePlaybackProgress {
                            chat: chat.clone(),
                            msg_id: msg_id.clone(),
                            pos_ms: snap.position_ms,
                            dur_ms: snap.duration_ms,
                            waveform: Vec::new(),
                            playing: snap.state == PlayerState::Playing,
                        });
                    }
                }
                AudioWorkerCmd::SetSpeed(speed) => {
                    player.set_speed(speed);
                }
                AudioWorkerCmd::RecordStart {
                    generation,
                    origin_chat,
                    preferred_mic,
                } => {
                    if let Some((_, _, prev)) = recorder.take() {
                        prev.cancel();
                    }
                    player.stop();
                    active_playback = None;
                    match VoiceRecorder::start(backend.as_ref(), preferred_mic.as_deref()) {
                        Ok(rec) => {
                            last_record_tick = Instant::now();
                            recorder = Some((generation, origin_chat, rec));
                        }
                        Err(err) => {
                            let _ = event_tx.try_send(SyncEvent::VoiceRecordFailed {
                                generation,
                                message: err.user_message().to_owned(),
                            });
                        }
                    }
                }
                AudioWorkerCmd::RecordFinish => {
                    if let Some((generation, origin_chat, rec)) = recorder.take() {
                        match rec.finish() {
                            Ok(encoded) => {
                                let _ = event_tx.try_send(SyncEvent::VoiceRecordFinished {
                                    generation,
                                    origin_chat,
                                    ogg_bytes: encoded.ogg_bytes,
                                    duration_secs: encoded.duration_secs,
                                    waveform: encoded.waveform.to_vec(),
                                });
                            }
                            Err(err) => {
                                let _ = event_tx.try_send(SyncEvent::VoiceRecordFailed {
                                    generation,
                                    message: err.user_message().to_owned(),
                                });
                            }
                        }
                    }
                }
                AudioWorkerCmd::RecordCancel => {
                    if let Some((_, _, rec)) = recorder.take() {
                        rec.cancel();
                    }
                }
                AudioWorkerCmd::RefreshMicrophones => {
                    if let Ok(devices) = backend.list_capture_devices() {
                        let _ = event_tx.try_send(SyncEvent::MicrophonesUpdated(devices));
                    }
                }
                AudioWorkerCmd::Shutdown => {
                    player.stop();
                    if let Some((_, _, rec)) = recorder.take() {
                        rec.cancel();
                    }
                    break;
                }
            }
        }

        // Pump active playback stream.
        if player.state() == PlayerState::Playing {
            match player.pump() {
                Ok(true) => {
                    if let Some((chat, msg_id)) = active_playback.take() {
                        let _ = event_tx.try_send(SyncEvent::VoicePlaybackEnded { chat, msg_id });
                    }
                }
                Ok(false) => {
                    if last_progress_emit.elapsed() >= Duration::from_millis(100)
                        && let Some((ref chat, ref msg_id)) = active_playback
                    {
                        last_progress_emit = Instant::now();
                        let snap = player.snapshot();
                        let _ = event_tx.try_send(SyncEvent::VoicePlaybackProgress {
                            chat: chat.clone(),
                            msg_id: msg_id.clone(),
                            pos_ms: snap.position_ms,
                            dur_ms: snap.duration_ms,
                            waveform: Vec::new(),
                            playing: true,
                        });
                    }
                }
                Err(_) => {
                    player.stop();
                    if let Some((chat, msg_id)) = active_playback.take() {
                        let _ = event_tx.try_send(SyncEvent::VoicePlaybackFailed {
                            chat,
                            msg_id,
                            message: "Windows cannot play this audio format".to_owned(),
                        });
                    }
                }
            }
        }

        // Poll active recording stream & emit 100 ms live meter ticks ONLY while recording.
        if let Some((generation, origin_chat, mut rec)) = recorder.take() {
            match rec.poll_packets() {
                Ok(_) => {
                    if rec.reached_max_duration() {
                        match rec.finish() {
                            Ok(encoded) => {
                                let _ = event_tx.try_send(SyncEvent::VoiceRecordFinished {
                                    generation,
                                    origin_chat,
                                    ogg_bytes: encoded.ogg_bytes,
                                    duration_secs: encoded.duration_secs,
                                    waveform: encoded.waveform.to_vec(),
                                });
                            }
                            Err(err) => {
                                let _ = event_tx.try_send(SyncEvent::VoiceRecordFailed {
                                    generation,
                                    message: err.user_message().to_owned(),
                                });
                            }
                        }
                    } else {
                        if last_record_tick.elapsed() >= RECORDING_TICK_INTERVAL {
                            last_record_tick = Instant::now();
                            let _ = event_tx.try_send(SyncEvent::VoiceRecordTick {
                                generation,
                                elapsed_ms: rec.elapsed_ms(),
                                bars: rec.live_bars(),
                            });
                        }
                        recorder = Some((generation, origin_chat, rec));
                    }
                }
                Err(err) => {
                    rec.cancel();
                    let _ = event_tx.try_send(SyncEvent::VoiceRecordFailed {
                        generation,
                        message: err.user_message().to_owned(),
                    });
                }
            }
        }
    }
}

fn cohere_dictation_message(err: DictationError) -> &'static str {
    match err {
        DictationError::MissingKey => "Set COHERE_API_KEY to enable dictation",
        DictationError::NetworkFailed
        | DictationError::ApiFailed
        | DictationError::TranscriptionFailed => {
            "Dictation failed; check the microphone and COHERE_API_KEY"
        }
        other => other.user_message(),
    }
}

fn resolve_voice_target(
    slot: &Mutex<Option<VoiceTranscribeTarget>>,
) -> Option<VoiceTranscribeTarget> {
    let mut guard = slot.lock().ok();
    let existing = guard
        .as_deref()
        .and_then(|opt| opt.clone())
        .filter(|target| !target.bearer_token().trim().is_empty());
    if let Some(target) = existing {
        return Some(target);
    }
    let plat = NativePlatform::default();
    if let ApiKeyOutcome::Ready(found) = discover_cohere_api_key_from_system(&plat, &plat) {
        let target = VoiceTranscribeTarget::direct_cohere(found);
        if let Some(g) = guard.as_deref_mut() {
            *g = Some(target.clone());
        }
        Some(target)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_transcription_task(
    cohere_client: CohereTranscribeClient,
    voice_target: Arc<Mutex<Option<VoiceTranscribeTarget>>>,
    chat: ChatKey,
    msg_id: String,
    path: PathBuf,
    sha256: String,
    mime_type: String,
    language: DictationLanguage,
    event_tx: async_channel::Sender<SyncEvent>,
) {
    tokio::spawn(async move {
        let Some(target) = resolve_voice_target(&voice_target) else {
            let _ = event_tx.try_send(SyncEvent::TranscriptFailed {
                chat,
                msg_id,
                error: TranscriptError::MissingKey,
            });
            return;
        };

        let target_slot = Arc::clone(&voice_target);
        let result = cohere_client
            .transcribe_file(&path, &mime_type, language, &target, move |curr| {
                let plat = NativePlatform::default();
                let refreshed = refresh_cohere_api_key_if_changed_from_system(curr, &plat, &plat);
                if let Some(ref new_key) = refreshed
                    && let Ok(mut guard) = target_slot.lock()
                    && let Some(VoiceTranscribeTarget::DirectCohere { api_key, .. }) =
                        guard.as_mut()
                {
                    *api_key = new_key.clone();
                }
                refreshed
            })
            .await;

        match result {
            Ok(res) => {
                let _ = write_transcript_sidecars(&path, &res.text);
                let _ = event_tx.try_send(SyncEvent::TranscriptReady {
                    chat,
                    msg_id,
                    sha256,
                    raw_text: res.text,
                    formatted_text: None,
                    language: res.language,
                });
            }
            Err(error) => {
                let _ = event_tx.try_send(SyncEvent::TranscriptFailed {
                    chat,
                    msg_id,
                    error,
                });
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_format_task(
    formatter: TranscriptFormatter,
    provider_config: Option<FormatProviderConfig>,
    data_dir: PathBuf,
    chat: ChatKey,
    msg_id: String,
    sha256: String,
    raw_text: String,
    speaker: VoiceSpeakerContext,
    local_path: Option<PathBuf>,
    event_tx: async_channel::Sender<SyncEvent>,
) {
    let Some(config) = provider_config else {
        return;
    };
    tokio::spawn(async move {
        let cache_key = FormatCacheKey::new(
            chat.account.clone(),
            chat.id.clone(),
            msg_id.clone(),
            speaker.owner_name.replace(['\r', '\n'], " "),
        );
        if let Some(cached) = FormatCache::load_from_disk(&data_dir, &cache_key) {
            let _ = event_tx.try_send(SyncEvent::TranscriptFormatted {
                chat,
                msg_id,
                sha256,
                formatted_text: cached,
            });
            return;
        }
        if let Ok(formatted) = formatter
            .format_transcript(&config, &raw_text, &speaker)
            .await
        {
            let _ = FormatCache::save_to_disk(&data_dir, &cache_key, &formatted);
            if let Some(ref p) = local_path {
                let _ = write_formatted_txt_sidecar(p, &formatted);
            }
            let _ = event_tx.try_send(SyncEvent::TranscriptFormatted {
                chat,
                msg_id,
                sha256,
                formatted_text: formatted,
            });
        }
    });
}

/// Drafts a reply off the sync loop. Every request gets an answer, so the composer never keeps
/// saying "Drafting reply..." after a failure or without a provider.
pub fn spawn_predict_reply_task(
    predictor: ReplyPredictor,
    provider: Option<FormatProviderConfig>,
    chat: ChatKey,
    last_msg_id: String,
    request_id: u64,
    context: ReplyPredictContext,
    event_tx: async_channel::Sender<SyncEvent>,
) {
    tokio::spawn(async move {
        let draft = match provider {
            Some(config) => predictor.predict_reply(&config, &context).await.ok(),
            None => None,
        };
        let event = match draft {
            Some(draft) => SyncEvent::ReplyPredicted {
                chat,
                last_msg_id,
                request_id,
                draft,
            },
            None => SyncEvent::ReplyPredictFailed {
                chat,
                last_msg_id,
                request_id,
            },
        };
        let _ = event_tx.send(event).await;
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveMgrCmd {
    Stop,
    Cancel,
}

/// Manages active M5 `CohereDictationSession` lifecycle (shared by both online `SyncEngine` and
/// offline audio worker), streaming `SyncEvent::Dictation*` and performing a single `ApiFailed`
/// key-refresh retry via `refresh_cohere_api_key_if_changed_from_system`.
pub struct LiveDictationController {
    backend: Arc<dyn AudioBackend>,
    voice_target: Arc<Mutex<Option<VoiceTranscribeTarget>>>,
    event_tx: async_channel::Sender<SyncEvent>,
    active: Option<(u64, tokio::sync::mpsc::UnboundedSender<LiveMgrCmd>)>,
}

impl LiveDictationController {
    pub fn new(
        backend: Arc<dyn AudioBackend>,
        voice_target: Arc<Mutex<Option<VoiceTranscribeTarget>>>,
        event_tx: async_channel::Sender<SyncEvent>,
    ) -> Self {
        Self {
            backend,
            voice_target,
            event_tx,
            active: None,
        }
    }

    pub fn start(
        &mut self,
        generation: u64,
        language: DictationLanguage,
        preferred_mic: Option<String>,
    ) {
        self.shutdown();

        let Some(target) = resolve_voice_target(&self.voice_target) else {
            let _ = self.event_tx.try_send(SyncEvent::DictationFailed {
                generation,
                message: cohere_dictation_message(DictationError::MissingKey).to_owned(),
            });
            return;
        };

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        self.active = Some((generation, cmd_tx));

        let backend = Arc::clone(&self.backend);
        let target_slot = Arc::clone(&self.voice_target);
        let event_tx = self.event_tx.clone();

        tokio::spawn(async move {
            run_live_dictation_bridge(
                backend,
                target_slot,
                event_tx,
                generation,
                language,
                preferred_mic,
                target,
                cmd_rx,
            )
            .await;
        });
    }

    pub fn stop(&self, generation: u64) {
        if let Some((active_gen, tx)) = &self.active
            && (*active_gen == generation || generation == 0)
        {
            let _ = tx.send(LiveMgrCmd::Stop);
        }
    }

    pub fn cancel(&mut self, generation: u64) {
        if let Some((active_gen, tx)) = self.active.take() {
            if active_gen == generation || generation == 0 {
                let _ = tx.send(LiveMgrCmd::Cancel);
            } else {
                self.active = Some((active_gen, tx));
            }
        }
    }

    pub fn shutdown(&mut self) {
        if let Some((_, tx)) = self.active.take() {
            let _ = tx.send(LiveMgrCmd::Cancel);
        }
    }
}

impl Drop for LiveDictationController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_live_dictation_bridge(
    backend: Arc<dyn AudioBackend>,
    target_slot: Arc<Mutex<Option<VoiceTranscribeTarget>>>,
    event_tx: async_channel::Sender<SyncEvent>,
    generation: u64,
    language: DictationLanguage,
    preferred_mic: Option<String>,
    initial_target: VoiceTranscribeTarget,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<LiveMgrCmd>,
) {
    let mut active_target = initial_target;
    let mut retried_key_once = false;

    loop {
        let mut cfg = CohereDictationConfig::new(active_target.clone(), language);
        cfg.preferred_mic_name = preferred_mic.clone();

        let session = match CohereDictationSession::start(Arc::clone(&backend), cfg) {
            Ok(s) => s,
            Err(err) => {
                let _ = event_tx.try_send(SyncEvent::DictationFailed {
                    generation,
                    message: cohere_dictation_message(err).to_owned(),
                });
                return;
            }
        };

        let mut rx = session.subscribe();
        let mut saw_connected = false;
        let mut saw_draining = false;
        let mut last_level = 0u8;

        let terminal = loop {
            let snap = rx.borrow().clone();
            if snap.phase == LiveDictationPhase::Recording && !saw_connected {
                saw_connected = true;
                let _ = event_tx.try_send(SyncEvent::DictationConnected { generation });
            }
            if snap.phase == LiveDictationPhase::Recording && snap.meter_level != last_level {
                last_level = snap.meter_level;
                let _ = event_tx.try_send(SyncEvent::DictationLevel {
                    generation,
                    level: snap.meter_level,
                });
            }
            if snap.phase == LiveDictationPhase::Transcribing && !saw_draining {
                saw_draining = true;
                let _ = event_tx.try_send(SyncEvent::DictationDraining { generation });
            }
            if snap.phase.is_terminal() {
                break snap;
            }

            tokio::select! {
                biased;
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(LiveMgrCmd::Stop) => session.request_stop(),
                        Some(LiveMgrCmd::Cancel) | None => {
                            session.cancel();
                            return;
                        }
                    }
                }
                changed = rx.changed() => {
                    if changed.is_err() {
                        break rx.borrow().clone();
                    }
                }
            }
        };

        match terminal.phase {
            LiveDictationPhase::Ready => {
                let _ = event_tx.try_send(SyncEvent::DictationFinal {
                    generation,
                    text: terminal.text,
                });
                return;
            }
            LiveDictationPhase::Cancelled => return,
            LiveDictationPhase::Failed => {
                let err = terminal
                    .error
                    .unwrap_or(DictationError::TranscriptionFailed);
                if err == DictationError::ApiFailed && !retried_key_once {
                    let direct = match &active_target {
                        VoiceTranscribeTarget::DirectCohere { base_url, api_key } => {
                            Some((base_url.clone(), api_key.clone()))
                        }
                        VoiceTranscribeTarget::HubProxy { .. } => None,
                    };
                    if let Some((base_url, api_key)) = direct {
                        retried_key_once = true;
                        let plat = NativePlatform::default();
                        if let Some(refreshed) =
                            refresh_cohere_api_key_if_changed_from_system(&api_key, &plat, &plat)
                        {
                            let next = VoiceTranscribeTarget::DirectCohere {
                                base_url,
                                api_key: refreshed,
                            };
                            if let Ok(mut guard) = target_slot.lock() {
                                *guard = Some(next.clone());
                            }
                            active_target = next;
                            continue;
                        }
                    }
                }
                let _ = event_tx.try_send(SyncEvent::DictationFailed {
                    generation,
                    message: cohere_dictation_message(err).to_owned(),
                });
                return;
            }
            LiveDictationPhase::Idle
            | LiveDictationPhase::Recording
            | LiveDictationPhase::Transcribing => return,
        }
    }
}

/// Persists `DictationLanguage` to both `NativePlatform` (`HKCU\Software\Messages` on Windows)
/// and local SQLite `Store`.
pub fn persist_dictation_language_pref(store: Option<&Store>, lang: DictationLanguage) {
    let platform = NativePlatform::default();
    let _ = save_dictation_language(&platform, lang);
    if let Some(s) = store {
        let _ = s.save_dictation_language(lang);
    }
}

/// Persists `Microphone` choice to both `NativePlatform` (`HKCU\Software\Messages` on Windows)
/// and local SQLite `Store`.
pub fn persist_microphone_pref(store: Option<&Store>, mic: Option<&str>) {
    let platform = NativePlatform::default();
    let _ = save_microphone_choice(&platform, mic);
    if let Some(s) = store {
        let _ = s.save_microphone_preference(mic);
    }
}

/// Standalone audio + transcription + live dictation worker spawned when Hub is unconfigured/offline
/// so voice playback, recording, microphone listing, transcription, and live dictation work seamlessly.
pub fn spawn_offline_audio_worker(
    store_loc: crate::sync::StoreLocation,
    data_dir: PathBuf,
    voice_target: Option<VoiceTranscribeTarget>,
    format_provider: Option<FormatProviderConfig>,
    backend: Arc<dyn AudioBackend>,
    worker: SyncWorkerHandle,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("postbox-offline-audio".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                let store = store_loc.open().ok();
                let audio_handle =
                    AudioWorkerHandle::spawn(Arc::clone(&backend), worker.event_tx.clone());
                let cohere_client = CohereTranscribeClient::new();
                let voice_target = Arc::new(Mutex::new(voice_target));
                let mut dictation = LiveDictationController::new(
                    backend,
                    Arc::clone(&voice_target),
                    worker.event_tx.clone(),
                );
                let formatter = TranscriptFormatter::new();
                let predictor = ReplyPredictor::new();

                while let Ok(cmd) = worker.cmd_rx.recv().await {
                    match cmd {
                        SyncCommand::VoicePlay {
                            chat,
                            msg_id,
                            path,
                            speed,
                            start_ms,
                        } => audio_handle.send(AudioWorkerCmd::Play {
                            chat,
                            msg_id,
                            path,
                            speed,
                            start_ms,
                        }),
                        SyncCommand::VoicePause => audio_handle.send(AudioWorkerCmd::Pause),
                        SyncCommand::VoiceResume => audio_handle.send(AudioWorkerCmd::Resume),
                        SyncCommand::VoiceStop => audio_handle.send(AudioWorkerCmd::Stop),
                        SyncCommand::VoiceSeek { pos_ms } => {
                            audio_handle.send(AudioWorkerCmd::Seek { pos_ms })
                        }
                        SyncCommand::VoiceSetSpeed(speed) => {
                            audio_handle.send(AudioWorkerCmd::SetSpeed(speed))
                        }
                        SyncCommand::VoiceRecordStart {
                            generation,
                            origin_chat,
                            preferred_mic,
                        } => audio_handle.send(AudioWorkerCmd::RecordStart {
                            generation,
                            origin_chat,
                            preferred_mic,
                        }),
                        SyncCommand::VoiceRecordFinish => {
                            audio_handle.send(AudioWorkerCmd::RecordFinish)
                        }
                        SyncCommand::VoiceRecordCancel => {
                            audio_handle.send(AudioWorkerCmd::RecordCancel)
                        }
                        SyncCommand::RefreshMicrophones => {
                            audio_handle.send(AudioWorkerCmd::RefreshMicrophones)
                        }
                        SyncCommand::DictationStart {
                            generation,
                            language,
                            preferred_mic,
                            ..
                        } => {
                            dictation.start(generation, language, preferred_mic);
                        }
                        SyncCommand::DictationStop { generation } => {
                            dictation.stop(generation);
                        }
                        SyncCommand::DictationCancel { generation } => {
                            dictation.cancel(generation);
                        }
                        SyncCommand::SaveDictationLanguage(lang) => {
                            persist_dictation_language_pref(store.as_ref(), lang);
                        }
                        SyncCommand::SaveMicrophonePreference(mic) => {
                            persist_microphone_pref(store.as_ref(), mic.as_deref());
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
                            if let Some(ref s) = store
                                && !sha256.is_empty()
                                && let Ok(Some(rec)) = s.get_transcript_record(&sha256)
                            {
                                let _ = worker.event_tx.try_send(SyncEvent::TranscriptReady {
                                    chat,
                                    msg_id,
                                    sha256,
                                    raw_text: rec.raw_text,
                                    formatted_text: rec.formatted_text,
                                    language: rec.language,
                                });
                                continue;
                            }
                            spawn_transcription_task(
                                cohere_client.clone(),
                                Arc::clone(&voice_target),
                                chat,
                                msg_id,
                                path,
                                sha256,
                                mime_type,
                                language,
                                worker.event_tx.clone(),
                            );
                        }
                        SyncCommand::FormatTranscript {
                            chat,
                            msg_id,
                            sha256,
                            raw_text,
                            speaker,
                            local_path,
                        } => {
                            spawn_format_task(
                                formatter.clone(),
                                format_provider.clone(),
                                data_dir.clone(),
                                chat,
                                msg_id,
                                sha256,
                                raw_text,
                                speaker,
                                local_path,
                                worker.event_tx.clone(),
                            );
                        }
                        SyncCommand::PredictReply {
                            chat,
                            last_msg_id,
                            request_id,
                            context,
                        } => {
                            spawn_predict_reply_task(
                                predictor.clone(),
                                format_provider.clone(),
                                chat,
                                last_msg_id,
                                request_id,
                                context,
                                worker.event_tx.clone(),
                            );
                        }
                        SyncCommand::Shutdown => {
                            dictation.shutdown();
                            audio_handle.send(AudioWorkerCmd::Shutdown);
                            break;
                        }
                        _ => {}
                    }
                }
            });
        })
        .expect("spawn postbox-offline-audio thread")
}

pub fn persist_transcript_to_store(store: &Store, sha256: &str, language: &str, raw_text: &str) {
    if sha256.is_empty() || raw_text.trim().is_empty() {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let _ = store.cache_raw_transcript(sha256, language, raw_text, now);
}
