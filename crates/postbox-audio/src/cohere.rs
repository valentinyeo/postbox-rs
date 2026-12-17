//! Cohere Transcribe 2 REST voice-note transcription and batch live dictation,
//! supporting direct `COHERE_API_KEY` and the authenticated Triage Hub proxy.

use crate::MAX_IDLE_CONNECTIONS_PER_HOST;
use crate::dictation::{
    DICTATION_CAPTURE_POLL_INTERVAL, DictationError, DictationMeter, LIVE_BYTES_PER_SECOND,
    LIVE_SAMPLE_RATE, LiveDictationPhase, LiveDictationSnapshot, SilenceGate, wav_has_speech,
};
use crate::transcribe::{MAX_TRANSCRIBE_AUDIO_BYTES, TranscriptionResult};
use crate::voice_note::Resampler;
use postbox_core::dictation::DictationLanguage;
use postbox_core::voice::TranscriptError;
use postbox_platform::{AudioBackend, CaptureFormat, CapturePacket};
use reqwest::Client;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;

pub const DEFAULT_COHERE_BASE_URL: &str = "https://api.cohere.com";
pub const COHERE_TRANSCRIBE_MODEL: &str = "cohere-transcribe-2.0";
pub const COHERE_TRANSCRIPT_MODE_CLEAN: &str = "clean";
pub const COHERE_MAX_DICTATION_DURATION_SECS: u64 = 120;
pub const COHERE_MIN_DICTATION_BYTES: usize = 3_200 * 2;

const COHERE_HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const COHERE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PACKETS_PER_TICK: usize = 64;

static BOUNDARY_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceTranscribeTarget {
    DirectCohere { base_url: String, api_key: String },
    HubProxy { hub_url: String, hub_token: String },
}

impl VoiceTranscribeTarget {
    pub fn direct_cohere(api_key: impl Into<String>) -> Self {
        Self::DirectCohere {
            base_url: DEFAULT_COHERE_BASE_URL.to_owned(),
            api_key: api_key.into(),
        }
    }

    pub fn hub_proxy(hub_url: impl Into<String>, hub_token: impl Into<String>) -> Self {
        Self::HubProxy {
            hub_url: hub_url.into(),
            hub_token: hub_token.into(),
        }
    }

    pub fn endpoint_url(&self) -> String {
        match self {
            Self::DirectCohere { base_url, .. } => {
                format!("{}/v2/audio/transcriptions", base_url.trim_end_matches('/'))
            }
            Self::HubProxy { hub_url, .. } => {
                format!("{}/v1/wazig/transcribe", hub_url.trim_end_matches('/'))
            }
        }
    }

    pub fn bearer_token(&self) -> &str {
        match self {
            Self::DirectCohere { api_key, .. } => api_key,
            Self::HubProxy { hub_token, .. } => hub_token,
        }
    }
}

pub const fn cohere_language_code(lang: DictationLanguage) -> &'static str {
    match lang {
        DictationLanguage::Automatic => "auto",
        DictationLanguage::English => "en",
        DictationLanguage::German => "de",
    }
}

/// Encodes raw mono/stereo PCM16LE samples into a RIFF/WAVE container.
pub fn encode_pcm16_wav(
    pcm: &[u8],
    sample_rate: u32,
    channels: u16,
) -> Result<Vec<u8>, DictationError> {
    if pcm.is_empty()
        || !pcm.len().is_multiple_of(2)
        || sample_rate == 0
        || channels == 0
        || pcm.len() > (u32::MAX as usize).saturating_sub(36)
    {
        return Err(DictationError::BadResponse);
    }
    let block_align = channels.checked_mul(2).ok_or(DictationError::BadResponse)?;
    let byte_rate = sample_rate
        .checked_mul(u32::from(block_align))
        .ok_or(DictationError::BadResponse)?;
    let data_len = pcm.len() as u32;
    let riff_size = 36u32
        .checked_add(data_len)
        .ok_or(DictationError::BadResponse)?;

    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    Ok(out)
}

pub fn cohere_filename_and_mime(
    content_type: &str,
    path_ext: Option<&str>,
) -> (&'static str, &'static str) {
    let ct = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let ext = path_ext
        .unwrap_or("")
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();

    if ct == "audio/ogg" || matches!(ext.as_str(), "ogg" | "opus") {
        ("voice.ogg", "audio/ogg")
    } else if ct == "audio/wav" || ext == "wav" {
        ("dictation.wav", "audio/wav")
    } else if ct == "audio/mpeg" || matches!(ext.as_str(), "mp3" | "mpga") {
        ("audio.mp3", "audio/mpeg")
    } else if ct == "audio/flac" || ext == "flac" {
        ("audio.flac", "audio/flac")
    } else {
        ("voice.ogg", "audio/ogg")
    }
}

fn push_text_part(out: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    out.extend_from_slice(b"--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(b"\"\r\n\r\n");
    out.extend_from_slice(value.as_bytes());
    out.extend_from_slice(b"\r\n");
}

pub fn build_cohere_multipart_body(
    audio_bytes: &[u8],
    filename: &str,
    mime_type: &str,
    model: &str,
    language: &str,
    transcript_mode: &str,
    boundary: &str,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(audio_bytes.len() + 512);
    push_text_part(&mut out, boundary, "model", model);
    push_text_part(&mut out, boundary, "language", language);
    push_text_part(&mut out, boundary, "transcript_mode", transcript_mode);
    out.extend_from_slice(b"--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"file\"; filename=\"");
    out.extend_from_slice(filename.as_bytes());
    out.extend_from_slice(b"\"\r\nContent-Type: ");
    out.extend_from_slice(mime_type.as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(audio_bytes);
    out.extend_from_slice(b"\r\n--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"--\r\n");
    out
}

fn map_cohere_http_status(status: u16) -> TranscriptError {
    match status {
        401 | 403 => TranscriptError::Unauthorized,
        402 => TranscriptError::PaymentRequired,
        400 | 413 | 415 | 422 => TranscriptError::BadAudio,
        429 => TranscriptError::RateLimited,
        500..=599 => TranscriptError::TranscriptionUnavailable,
        _ => TranscriptError::ApiFailed,
    }
}

pub fn parse_cohere_transcript_response(
    status: u16,
    body: &str,
) -> Result<String, TranscriptError> {
    if !(200..=299).contains(&status) {
        return Err(map_cohere_http_status(status));
    }
    let parsed: Value = serde_json::from_str(body).map_err(|_| TranscriptError::ApiFailed)?;
    let text = parsed
        .get("text")
        .and_then(Value::as_str)
        .ok_or(TranscriptError::ApiFailed)?
        .trim();
    if text.is_empty() {
        Err(TranscriptError::NoSpeech)
    } else {
        Ok(text.to_owned())
    }
}

fn next_boundary() -> String {
    let seq = BOUNDARY_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("postbox-cohere-{}-{nanos:x}-{seq:x}", std::process::id())
}

#[derive(Debug, Clone)]
pub struct CohereTranscribeClient {
    client: Client,
}

impl Default for CohereTranscribeClient {
    fn default() -> Self {
        Self::new()
    }
}

impl CohereTranscribeClient {
    pub fn new() -> Self {
        let client = Client::builder()
            .timeout(COHERE_HTTP_TIMEOUT)
            .connect_timeout(COHERE_CONNECT_TIMEOUT)
            .pool_max_idle_per_host(MAX_IDLE_CONNECTIONS_PER_HOST)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self { client }
    }

    pub async fn transcribe_file<F>(
        &self,
        path: &Path,
        content_type: &str,
        language: DictationLanguage,
        target: &VoiceTranscribeTarget,
        refresh_direct_key: F,
    ) -> Result<TranscriptionResult, TranscriptError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let meta = std::fs::metadata(path).map_err(|_| TranscriptError::LocalFileUnavailable)?;
        if meta.len() == 0 || meta.len() > MAX_TRANSCRIBE_AUDIO_BYTES as u64 {
            return Err(TranscriptError::LocalFileUnavailable);
        }
        let body = std::fs::read(path).map_err(|_| TranscriptError::LocalFileUnavailable)?;
        let ext = path.extension().and_then(|e| e.to_str());
        self.transcribe_bytes_with_ext(
            &body,
            content_type,
            language,
            target,
            ext,
            refresh_direct_key,
        )
        .await
    }

    pub async fn transcribe_bytes<F>(
        &self,
        body: &[u8],
        content_type: &str,
        language: DictationLanguage,
        target: &VoiceTranscribeTarget,
        refresh_direct_key: F,
    ) -> Result<TranscriptionResult, TranscriptError>
    where
        F: Fn(&str) -> Option<String>,
    {
        self.transcribe_bytes_with_ext(
            body,
            content_type,
            language,
            target,
            None,
            refresh_direct_key,
        )
        .await
    }

    async fn transcribe_bytes_with_ext<F>(
        &self,
        body: &[u8],
        content_type: &str,
        language: DictationLanguage,
        target: &VoiceTranscribeTarget,
        path_ext: Option<&str>,
        refresh_direct_key: F,
    ) -> Result<TranscriptionResult, TranscriptError>
    where
        F: Fn(&str) -> Option<String>,
    {
        if body.is_empty() || body.len() > MAX_TRANSCRIBE_AUDIO_BYTES {
            return Err(TranscriptError::LocalFileUnavailable);
        }
        if content_type.eq_ignore_ascii_case("audio/wav") && !wav_has_speech(body) {
            return Err(TranscriptError::NoSpeech);
        }

        let mut token = target.bearer_token().trim().to_owned();
        if token.is_empty() {
            return Err(TranscriptError::MissingKey);
        }

        let (filename, mime_type) = cohere_filename_and_mime(content_type, path_ext);
        let language_code = cohere_language_code(language);
        let boundary = next_boundary();
        let multipart = build_cohere_multipart_body(
            body,
            filename,
            mime_type,
            COHERE_TRANSCRIBE_MODEL,
            language_code,
            COHERE_TRANSCRIPT_MODE_CLEAN,
            &boundary,
        );
        let url = target.endpoint_url();
        let content_type_header = format!("multipart/form-data; boundary={boundary}");

        let is_direct = matches!(target, VoiceTranscribeTarget::DirectCohere { .. });
        let first = self
            .send_once(&url, &token, &content_type_header, &multipart)
            .await;
        match first {
            Ok(text) => Ok(TranscriptionResult {
                text,
                language: language_code.to_owned(),
                confidence: 1.0,
            }),
            Err(TranscriptError::Unauthorized) if is_direct => {
                if let Some(new_key) = refresh_direct_key(&token) {
                    let trimmed = new_key.trim();
                    if !trimmed.is_empty() && trimmed != token {
                        token = trimmed.to_owned();
                        let text = self
                            .send_once(&url, &token, &content_type_header, &multipart)
                            .await?;
                        return Ok(TranscriptionResult {
                            text,
                            language: language_code.to_owned(),
                            confidence: 1.0,
                        });
                    }
                }
                Err(TranscriptError::Unauthorized)
            }
            Err(err) => Err(err),
        }
    }

    async fn send_once(
        &self,
        url: &str,
        token: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<String, TranscriptError> {
        let resp = self
            .client
            .post(url)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", content_type)
            .header("accept", "application/json")
            .header("user-agent", "postbox-rs")
            .body(body.to_vec())
            .send()
            .await
            .map_err(|_| TranscriptError::NetworkFailed)?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            return Err(map_cohere_http_status(status));
        }
        let payload = resp
            .text()
            .await
            .map_err(|_| TranscriptError::NetworkFailed)?;
        parse_cohere_transcript_response(status, &payload)
    }
}

#[derive(Debug, Clone)]
pub struct CohereDictationConfig {
    pub target: VoiceTranscribeTarget,
    pub language: DictationLanguage,
    pub preferred_mic_name: Option<String>,
    pub capture_poll_interval: Duration,
    pub max_audio_bytes: u64,
}

impl CohereDictationConfig {
    pub fn new(target: VoiceTranscribeTarget, language: DictationLanguage) -> Self {
        Self {
            target,
            language,
            preferred_mic_name: None,
            capture_poll_interval: DICTATION_CAPTURE_POLL_INTERVAL,
            max_audio_bytes: COHERE_MAX_DICTATION_DURATION_SECS * LIVE_BYTES_PER_SECOND as u64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DictationCommand {
    Stop,
    Cancel,
}

/// Active Cohere Transcribe 2 dictation session backed by a single Tokio task.
/// Dropping the handle automatically sends `Cancel` so no orphan mic task leaks.
pub struct CohereDictationSession {
    cmd_tx: mpsc::UnboundedSender<DictationCommand>,
    state_rx: watch::Receiver<LiveDictationSnapshot>,
}

impl CohereDictationSession {
    pub fn start(
        backend: Arc<dyn AudioBackend>,
        config: CohereDictationConfig,
    ) -> Result<Self, DictationError> {
        if config.target.bearer_token().trim().is_empty() {
            return Err(DictationError::MissingKey);
        }

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (state_tx, state_rx) = watch::channel(LiveDictationSnapshot::default());

        tokio::spawn(async move {
            run_cohere_dictation_session(backend, config, cmd_rx, state_tx).await;
        });

        Ok(Self { cmd_tx, state_rx })
    }

    pub fn snapshot(&self) -> LiveDictationSnapshot {
        self.state_rx.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<LiveDictationSnapshot> {
        self.state_rx.clone()
    }

    pub fn request_stop(&self) {
        let _ = self.cmd_tx.send(DictationCommand::Stop);
    }

    pub fn cancel(&self) {
        let _ = self.cmd_tx.send(DictationCommand::Cancel);
    }

    pub async fn wait_for_terminal(&self) -> LiveDictationSnapshot {
        let mut rx = self.state_rx.clone();
        loop {
            let current = rx.borrow().clone();
            if current.phase.is_terminal() {
                return current;
            }
            if rx.changed().await.is_err() {
                return rx.borrow().clone();
            }
        }
    }
}

impl Drop for CohereDictationSession {
    fn drop(&mut self) {
        if !self.state_rx.borrow().phase.is_terminal() {
            let _ = self.cmd_tx.send(DictationCommand::Cancel);
        }
    }
}

fn publish_snapshot(tx: &watch::Sender<LiveDictationSnapshot>, snap: &LiveDictationSnapshot) {
    let _ = tx.send(snap.clone());
}

fn publish_failed(
    tx: &watch::Sender<LiveDictationSnapshot>,
    snap: &mut LiveDictationSnapshot,
    err: DictationError,
) {
    snap.phase = LiveDictationPhase::Failed;
    snap.meter_level = 0;
    snap.error = Some(err);
    publish_snapshot(tx, snap);
}

fn publish_cancelled(tx: &watch::Sender<LiveDictationSnapshot>, snap: &mut LiveDictationSnapshot) {
    snap.phase = LiveDictationPhase::Cancelled;
    snap.meter_level = 0;
    snap.error = None;
    publish_snapshot(tx, snap);
}

fn map_transcript_error(err: TranscriptError) -> DictationError {
    match err {
        TranscriptError::MissingKey => DictationError::MissingKey,
        TranscriptError::NetworkFailed => DictationError::NetworkFailed,
        TranscriptError::NoSpeech => DictationError::NoSpeech,
        TranscriptError::LocalFileUnavailable
        | TranscriptError::BadAudio
        | TranscriptError::Unauthorized
        | TranscriptError::PaymentRequired
        | TranscriptError::RateLimited
        | TranscriptError::TranscriptionUnavailable
        | TranscriptError::ApiFailed => DictationError::ApiFailed,
    }
}

fn process_cohere_packet(
    pkt: CapturePacket,
    format: CaptureFormat,
    resampler: &mut Resampler,
    silence_gate: &mut SilenceGate,
    pcm_buf: &mut Vec<i16>,
    out_bytes: &mut Vec<u8>,
    max_audio_bytes: usize,
) -> u8 {
    let zero_buf;
    let raw_bytes: &[u8] = if pkt.silent {
        let len = if pkt.frames > 0 {
            pkt.frames.saturating_mul(format.block_align())
        } else {
            pkt.data.len()
        };
        zero_buf = vec![0u8; len];
        &zero_buf
    } else {
        &pkt.data
    };

    let meter_level = if pkt.silent {
        0
    } else {
        DictationMeter::level_from_pcm_bytes(raw_bytes, format.bits_per_sample, format.is_float)
    };

    pcm_buf.clear();
    resampler.push_bytes(raw_bytes, pcm_buf);
    silence_gate.push_i16(pcm_buf);

    let remaining = max_audio_bytes.saturating_sub(out_bytes.len());
    let take = pcm_buf.len().min(remaining / 2);
    out_bytes.reserve(take * 2);
    for &sample in &pcm_buf[..take] {
        out_bytes.extend_from_slice(&sample.to_le_bytes());
    }

    meter_level
}

async fn run_cohere_dictation_session(
    backend: Arc<dyn AudioBackend>,
    config: CohereDictationConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<DictationCommand>,
    state_tx: watch::Sender<LiveDictationSnapshot>,
) {
    let mut snap = LiveDictationSnapshot::default();

    let mut capture = match backend.open_capture(config.preferred_mic_name.as_deref()) {
        Ok(stream) => stream,
        Err(_) => {
            publish_failed(&state_tx, &mut snap, DictationError::MicUnavailable);
            return;
        }
    };
    let format = capture.format();
    let max_audio_bytes = usize::try_from(config.max_audio_bytes).unwrap_or(usize::MAX);
    let mut resampler = Resampler::with_output_rate(format, LIVE_SAMPLE_RATE);
    let mut silence_gate = SilenceGate::new(LIVE_SAMPLE_RATE);
    let mut pcm_buf: Vec<i16> = Vec::with_capacity(2048);
    let mut pcm_bytes: Vec<u8> = Vec::with_capacity(4096);

    snap.phase = LiveDictationPhase::Recording;
    publish_snapshot(&state_tx, &snap);

    let mut capture_interval =
        tokio::time::interval(config.capture_poll_interval.max(Duration::from_millis(1)));
    capture_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(DictationCommand::Cancel) | None => {
                        let _ = capture.stop();
                        publish_cancelled(&state_tx, &mut snap);
                        return;
                    }
                    Some(DictationCommand::Stop) => {
                        let mut drained = 0usize;
                        while drained < MAX_PACKETS_PER_TICK && pcm_bytes.len() < max_audio_bytes {
                            match capture.read_packet() {
                                Ok(Some(pkt)) => {
                                    drained += 1;
                                    let _ = process_cohere_packet(
                                        pkt,
                                        format,
                                        &mut resampler,
                                        &mut silence_gate,
                                        &mut pcm_buf,
                                        &mut pcm_bytes,
                                        max_audio_bytes,
                                    );
                                }
                                Ok(None) => break,
                                Err(_) => {
                                    let _ = capture.stop();
                                    publish_failed(
                                        &state_tx,
                                        &mut snap,
                                        DictationError::CaptureFailed,
                                    );
                                    return;
                                }
                            }
                        }
                        snap.elapsed_ms =
                            (pcm_bytes.len() as u64 * 1000) / (LIVE_BYTES_PER_SECOND as u64);
                        break;
                    }
                }
            }
            _ = capture_interval.tick() => {
                let mut tick_level: u8 = 0;
                let mut read_count = 0usize;
                while read_count < MAX_PACKETS_PER_TICK && pcm_bytes.len() < max_audio_bytes {
                    match capture.read_packet() {
                        Ok(Some(pkt)) => {
                            read_count += 1;
                            let lvl = process_cohere_packet(
                                pkt,
                                format,
                                &mut resampler,
                                &mut silence_gate,
                                &mut pcm_buf,
                                &mut pcm_bytes,
                                max_audio_bytes,
                            );
                            if lvl > tick_level {
                                tick_level = lvl;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            let _ = capture.stop();
                            publish_failed(&state_tx, &mut snap, DictationError::CaptureFailed);
                            return;
                        }
                    }
                }

                if read_count > 0 {
                    snap.elapsed_ms =
                        (pcm_bytes.len() as u64 * 1000) / (LIVE_BYTES_PER_SECOND as u64);
                    snap.meter_level = tick_level;
                    snap.speech_detected = silence_gate.speech_detected();
                    publish_snapshot(&state_tx, &snap);
                }

                if pcm_bytes.len() >= max_audio_bytes {
                    break;
                }
            }
        }
    }

    let _ = capture.stop();
    drop(capture);
    silence_gate.flush();
    snap.speech_detected = silence_gate.speech_detected();
    snap.phase = LiveDictationPhase::Transcribing;
    snap.meter_level = 0;
    publish_snapshot(&state_tx, &snap);

    if pcm_bytes.len() < COHERE_MIN_DICTATION_BYTES || !snap.speech_detected {
        publish_failed(&state_tx, &mut snap, DictationError::NoSpeech);
        return;
    }

    let wav = match encode_pcm16_wav(&pcm_bytes, LIVE_SAMPLE_RATE, 1) {
        Ok(wav) => wav,
        Err(err) => {
            publish_failed(&state_tx, &mut snap, err);
            return;
        }
    };

    let client = CohereTranscribeClient::new();
    let fut = client.transcribe_bytes(&wav, "audio/wav", config.language, &config.target, |_| None);
    tokio::pin!(fut);
    let result = loop {
        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(DictationCommand::Cancel) | None => {
                        publish_cancelled(&state_tx, &mut snap);
                        return;
                    }
                    Some(DictationCommand::Stop) => {}
                }
            }
            res = &mut fut => break res,
        }
    };

    match result {
        Ok(res) => {
            snap.text = res.text;
            snap.revision = 1;
            snap.phase = LiveDictationPhase::Ready;
            snap.meter_level = 0;
            snap.error = None;
            publish_snapshot(&state_tx, &snap);
        }
        Err(err) => {
            publish_failed(&state_tx, &mut snap, map_transcript_error(err));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use postbox_platform::MockAudioBackend;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Debug, Clone)]
    struct RecordedCohereRequest {
        path: String,
        auth: String,
        content_type: String,
        accept: String,
        user_agent: String,
        body: Vec<u8>,
    }

    async fn spawn_cohere_mock(
        responses: Vec<(u16, String)>,
    ) -> (String, Arc<Mutex<Vec<RecordedCohereRequest>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);
        tokio::spawn(async move {
            for (status, body) in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut temp = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut temp).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    buf.extend_from_slice(&temp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(pos + 4);
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut lines = head.split("\r\n");
                let request_line = lines.next().unwrap_or("");
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_owned();
                let mut auth = String::new();
                let mut content_type = String::new();
                let mut accept = String::new();
                let mut user_agent = String::new();
                let mut content_length = 0usize;
                for line in lines {
                    let Some((key, value)) = line.split_once(':') else {
                        continue;
                    };
                    let value = value.trim().to_owned();
                    match key.trim().to_ascii_lowercase().as_str() {
                        "authorization" => auth = value,
                        "content-type" => content_type = value,
                        "accept" => accept = value,
                        "user-agent" => user_agent = value,
                        "content-length" => content_length = value.parse().unwrap_or(0),
                        _ => {}
                    }
                }
                while buf.len() < header_end + content_length {
                    let n = sock.read(&mut temp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&temp[..n]);
                }
                let body_end = (header_end + content_length).min(buf.len());
                let body_bytes = buf[header_end..body_end].to_vec();
                rec_clone.lock().unwrap().push(RecordedCohereRequest {
                    path,
                    auth,
                    content_type,
                    accept,
                    user_agent,
                    body: body_bytes,
                });
                let reason = if (200..300).contains(&status) {
                    "OK"
                } else {
                    "ERR"
                };
                tokio::time::sleep(Duration::from_millis(20)).await;
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), recorded)
    }

    #[test]
    fn wav_encoder_writes_riff_header_and_rejects_invalid_input() {
        let pcm = [1i16, -2, 3, -4];
        let mut raw = Vec::new();
        for s in pcm {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let wav = encode_pcm16_wav(&raw, 16_000, 1).unwrap();
        assert_eq!(wav.len(), 44 + raw.len());
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + 8);
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000);
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 8);
        assert_eq!(&wav[44..], raw.as_slice());

        assert!(encode_pcm16_wav(&[], 16_000, 1).is_err());
        assert!(encode_pcm16_wav(&[0u8; 3], 16_000, 1).is_err());
        assert!(encode_pcm16_wav(&[0u8; 4], 0, 1).is_err());
        assert!(encode_pcm16_wav(&[0u8; 4], 16_000, 0).is_err());
    }

    #[test]
    fn filename_mime_and_multipart_body_match_rfc7578() {
        assert_eq!(
            cohere_filename_and_mime("audio/ogg", None),
            ("voice.ogg", "audio/ogg")
        );
        assert_eq!(
            cohere_filename_and_mime("application/octet-stream", Some("opus")),
            ("voice.ogg", "audio/ogg")
        );
        assert_eq!(
            cohere_filename_and_mime("audio/wav", None),
            ("dictation.wav", "audio/wav")
        );
        assert_eq!(
            cohere_filename_and_mime("application/octet-stream", Some("mp3")),
            ("audio.mp3", "audio/mpeg")
        );
        assert_eq!(
            cohere_filename_and_mime("audio/flac", None),
            ("audio.flac", "audio/flac")
        );
        assert_eq!(
            cohere_filename_and_mime("text/plain", Some("txt")),
            ("voice.ogg", "audio/ogg")
        );

        let body = build_cohere_multipart_body(
            b"abc",
            "voice.ogg",
            "audio/ogg",
            COHERE_TRANSCRIBE_MODEL,
            "auto",
            COHERE_TRANSCRIPT_MODE_CLEAN,
            "BOUND",
        );
        let text = String::from_utf8_lossy(body.as_slice());
        assert!(text.starts_with("--BOUND\r\n"));
        assert!(text.contains("name=\"model\"\r\n\r\ncohere-transcribe-2.0\r\n"));
        assert!(text.contains("name=\"language\"\r\n\r\nauto\r\n"));
        assert!(text.contains("name=\"transcript_mode\"\r\n\r\nclean\r\n"));
        assert!(text.contains(
            "Content-Disposition: form-data; name=\"file\"; filename=\"voice.ogg\"\r\nContent-Type: audio/ogg\r\n\r\nabc\r\n"
        ));
        assert!(text.ends_with("--BOUND--\r\n"));
    }

    #[test]
    fn response_parser_maps_every_status_family() {
        assert_eq!(
            parse_cohere_transcript_response(200, r#"{"text":"  hello  "}"#).unwrap(),
            "hello"
        );
        assert_eq!(
            parse_cohere_transcript_response(201, r#"{"text":"ok"}"#).unwrap(),
            "ok"
        );
        assert_eq!(
            parse_cohere_transcript_response(200, r#"{"text":"   "}"#).unwrap_err(),
            TranscriptError::NoSpeech
        );
        assert_eq!(
            parse_cohere_transcript_response(200, r#"{"nope":1}"#).unwrap_err(),
            TranscriptError::ApiFailed
        );
        assert_eq!(
            parse_cohere_transcript_response(200, "not-json").unwrap_err(),
            TranscriptError::ApiFailed
        );
        for (status, expected) in [
            (401, TranscriptError::Unauthorized),
            (403, TranscriptError::Unauthorized),
            (402, TranscriptError::PaymentRequired),
            (400, TranscriptError::BadAudio),
            (413, TranscriptError::BadAudio),
            (415, TranscriptError::BadAudio),
            (422, TranscriptError::BadAudio),
            (429, TranscriptError::RateLimited),
            (500, TranscriptError::TranscriptionUnavailable),
            (503, TranscriptError::TranscriptionUnavailable),
            (418, TranscriptError::ApiFailed),
        ] {
            assert_eq!(
                parse_cohere_transcript_response(status, "{}").unwrap_err(),
                expected,
                "status {status}"
            );
        }
    }

    #[tokio::test]
    async fn direct_cohere_client_retries_once_after_401_with_refreshed_key() {
        let (base, reqs) = spawn_cohere_mock(vec![
            (401, r#"{"message":"unauthorized"}"#.into()),
            (200, r#"{"text":"Hello Cohere"}"#.into()),
        ])
        .await;
        let client = CohereTranscribeClient::new();
        let target = VoiceTranscribeTarget::DirectCohere {
            base_url: base,
            api_key: "old-key".into(),
        };
        let res = client
            .transcribe_bytes(
                b"OggS-fake",
                "audio/ogg",
                DictationLanguage::English,
                &target,
                |curr| {
                    assert_eq!(curr, "old-key");
                    Some("new-key".into())
                },
            )
            .await
            .unwrap();
        assert_eq!(res.text, "Hello Cohere");
        assert_eq!(res.language, "en");
        assert_eq!(res.confidence, 1.0);

        let calls = reqs.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].path, "/v2/audio/transcriptions");
        assert_eq!(calls[0].auth, "Bearer old-key");
        assert_eq!(calls[1].auth, "Bearer new-key");
        assert!(
            calls[0]
                .content_type
                .starts_with("multipart/form-data; boundary=")
        );
        assert_eq!(calls[0].accept, "application/json");
        assert_eq!(calls[0].user_agent, "postbox-rs");
        let body = String::from_utf8_lossy(calls[0].body.as_slice());
        assert!(body.contains("name=\"model\"\r\n\r\ncohere-transcribe-2.0"));
        assert!(body.contains("name=\"language\"\r\n\r\nen"));
        assert!(body.contains("name=\"transcript_mode\"\r\n\r\nclean"));
        assert!(body.contains("filename=\"voice.ogg\""));
        assert!(body.contains("Content-Type: audio/ogg"));
    }

    #[tokio::test]
    async fn direct_cohere_client_does_not_retry_when_key_unchanged() {
        let (base, reqs) =
            spawn_cohere_mock(vec![(401, r#"{"message":"unauthorized"}"#.into())]).await;
        let client = CohereTranscribeClient::new();
        let target = VoiceTranscribeTarget::DirectCohere {
            base_url: base,
            api_key: "same-key".into(),
        };
        let err = client
            .transcribe_bytes(
                b"OggS-fake",
                "audio/ogg",
                DictationLanguage::Automatic,
                &target,
                |_| Some("same-key".into()),
            )
            .await
            .unwrap_err();
        assert_eq!(err, TranscriptError::Unauthorized);
        assert_eq!(reqs.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn hub_proxy_client_posts_to_wazig_transcribe_without_direct_refresh() {
        let (base, reqs) =
            spawn_cohere_mock(vec![(200, r#"{"text":"  Hallo Welt  "}"#.into())]).await;
        let client = CohereTranscribeClient::new();
        let target = VoiceTranscribeTarget::hub_proxy(format!("{base}/"), "hub-token-1");
        let res = client
            .transcribe_bytes(
                b"OggS-fake",
                "audio/ogg",
                DictationLanguage::Automatic,
                &target,
                |_| panic!("hub proxy must not refresh the direct key"),
            )
            .await
            .unwrap();
        assert_eq!(res.text, "Hallo Welt");
        assert_eq!(res.language, "auto");

        let calls = reqs.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].path, "/v1/wazig/transcribe");
        assert_eq!(calls[0].auth, "Bearer hub-token-1");
    }

    #[tokio::test]
    async fn dictation_records_stops_and_publishes_ready_transcript() {
        let (base, reqs) =
            spawn_cohere_mock(vec![(200, r#"{"text":"Dictated text"}"#.into())]).await;
        let backend = Arc::new(MockAudioBackend::new());
        backend.set_capture_format(CaptureFormat {
            sample_rate: LIVE_SAMPLE_RATE,
            channels: 1,
            is_float: false,
            bits_per_sample: 16,
        });
        let samples: Vec<i16> = (0..4_000)
            .map(|i| if i % 2 == 0 { 12_000 } else { -12_000 })
            .collect();
        backend.push_capture_i16(&samples, 1, 500);

        let target = VoiceTranscribeTarget::DirectCohere {
            base_url: base,
            api_key: "cohere-key".into(),
        };
        let config = CohereDictationConfig::new(target, DictationLanguage::English);
        let session = CohereDictationSession::start(backend, config).unwrap();
        let mut rx = session.subscribe();
        while rx.borrow().phase != LiveDictationPhase::Recording {
            rx.changed().await.unwrap();
        }
        session.request_stop();
        let mut saw_transcribing = false;
        let terminal = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snap = rx.borrow().clone();
                if snap.phase == LiveDictationPhase::Transcribing {
                    saw_transcribing = true;
                }
                if snap.phase.is_terminal() {
                    break snap;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(saw_transcribing);
        assert_eq!(terminal.phase, LiveDictationPhase::Ready);
        assert_eq!(terminal.text, "Dictated text");
        assert_eq!(terminal.revision, 1);
        assert_eq!(terminal.error, None);

        let calls = reqs.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].path, "/v2/audio/transcriptions");
        assert_eq!(calls[0].auth, "Bearer cohere-key");
        let body = String::from_utf8_lossy(calls[0].body.as_slice());
        assert!(body.contains("name=\"language\"\r\n\r\nen"));
        assert!(body.contains("filename=\"dictation.wav\""));
        assert!(body.contains("Content-Type: audio/wav"));
    }

    #[tokio::test]
    async fn dictation_cancel_skips_upload() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let backend = Arc::new(MockAudioBackend::new());
        backend.set_capture_format(CaptureFormat {
            sample_rate: LIVE_SAMPLE_RATE,
            channels: 1,
            is_float: false,
            bits_per_sample: 16,
        });
        backend.push_capture_i16(&[12_000i16; 4_000], 1, 500);

        let target = VoiceTranscribeTarget::DirectCohere {
            base_url: format!("http://{addr}"),
            api_key: "cohere-key".into(),
        };
        let config = CohereDictationConfig::new(target, DictationLanguage::Automatic);
        let session = CohereDictationSession::start(backend, config).unwrap();
        let mut rx = session.subscribe();
        while rx.borrow().phase != LiveDictationPhase::Recording {
            rx.changed().await.unwrap();
        }
        session.cancel();
        let terminal = tokio::time::timeout(Duration::from_secs(5), session.wait_for_terminal())
            .await
            .unwrap();
        assert_eq!(terminal.phase, LiveDictationPhase::Cancelled);
        assert_eq!(terminal.error, None);

        tokio::time::sleep(Duration::from_millis(50)).await;
        match listener.accept() {
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock),
            Ok(_) => panic!("cancel must not upload audio"),
        }
    }

    #[tokio::test]
    async fn dictation_short_audio_fails_with_no_speech_before_http() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let backend = Arc::new(MockAudioBackend::new());
        backend.set_capture_format(CaptureFormat {
            sample_rate: LIVE_SAMPLE_RATE,
            channels: 1,
            is_float: false,
            bits_per_sample: 16,
        });
        backend.push_capture_i16(&[12_000i16; 100], 1, 100);

        let target = VoiceTranscribeTarget::DirectCohere {
            base_url: format!("http://{addr}"),
            api_key: "cohere-key".into(),
        };
        let config = CohereDictationConfig::new(target, DictationLanguage::Automatic);
        let session = CohereDictationSession::start(backend, config).unwrap();
        let mut rx = session.subscribe();
        while rx.borrow().phase != LiveDictationPhase::Recording {
            rx.changed().await.unwrap();
        }
        session.request_stop();
        let terminal = tokio::time::timeout(Duration::from_secs(5), session.wait_for_terminal())
            .await
            .unwrap();
        assert_eq!(terminal.phase, LiveDictationPhase::Failed);
        assert_eq!(terminal.error, Some(DictationError::NoSpeech));

        tokio::time::sleep(Duration::from_millis(50)).await;
        match listener.accept() {
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock),
            Ok(_) => panic!("short audio must not upload"),
        }
    }
}
