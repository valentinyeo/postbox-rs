//! Milestone 6 GPUI desktop UI: cached video thumbnails in the timeline plus the inline video
//! player (thumbnail + play badge + duration chip, `F`/`F11`/double-click fullscreen that fills
//! the whole screen, `Esc` exits fullscreen first, `Space` play/pause, `+`/`-`/`0` resize,
//! scrubber, mute, Download, Open externally, `elapsed / total` clock, hardware badge).
//!
//! Frames are pulled from the open `VideoPlaybackSession` on a `16 ms` timer that only exists
//! while a video is playing and the window is active, uploaded through the existing
//! `<= 16 MiB` GPU texture LRU (exactly one player frame is resident at a time), and audio is
//! driven through `AudioBackend::open_render` (WASAPI on Windows) with the render-stream clock
//! driving presentation. Occluded/minimized pauses playback; closing or switching chats stops
//! the render stream and releases the frame buffer.

use crate::desktop::{PostboxShell, RADIUS_BUBBLE_PX, RADIUS_CHIP_PX, RADIUS_MODAL_PX};
use crate::desktop_m3::{INLINE_MEDIA_KEY_PREFIX, lightbox_control_fg, lightbox_icon, sized_icon};
use crate::m6::{
    VIDEO_CONTROL_BAR_PX, VIDEO_PLAYER_TICK_MS, VideoPlayerUiState, VideoSizeStep, VideoThumbReady,
};
use crate::theme::ShadcnPalette;
use crate::{FONT_MONO, scaled_px};
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, ClickEvent, Context, InteractiveElement as _, IntoElement, MouseButton, ObjectFit,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window,
    div, img, px, rgb,
};
use postbox_core::Message;
use postbox_media::decode::{DecodedFrame, DecodedImage};
use postbox_media::video::VideoThumbnailCache;
use postbox_media::{
    INLINE_VIDEO_MAX_H, INLINE_VIDEO_MAX_W, MAX_INLINE_VIDEO_BYTES, PREVIEW_MAX_H, PREVIEW_MAX_W,
};
use postbox_platform::{
    AudioBackend, AudioRenderStream, PlatformError, VideoFrame, VideoPlaybackSession,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Texture key prefix for video bubble thumbnails (transient: purged on chat switch/minimize).
pub(crate) const VIDEO_THUMB_KEY_PREFIX: &str = "videothumb:";
/// Texture key prefix for the single live player frame.
pub(crate) const VIDEO_PLAYER_KEY_PREFIX: &str = "videoplayer:";
/// Scrubber segments: clicking a segment seeks to that fraction of the clip.
pub(crate) const VIDEO_SCRUB_SEGMENTS: usize = 20;
/// Most PCM chunks handed to the render stream in one presentation tick (0.5 s at 20 ms each).
pub(crate) const MAX_AUDIO_CHUNKS_PER_TICK: usize = 25;
const AUDIO_BUFFER_TARGET_MS: u64 = 120;
/// Texture bytes inline loops may hold at once. The rest of the 16 MiB LRU stays free for photos
/// and avatars. A loop counts as `MAX_INLINE_VIDEO_BYTES` until it is decoded, so this also caps
/// wanted decodes at two at a time.
const INLINE_LOOP_BUDGET_BYTES: usize = 2 * MAX_INLINE_VIDEO_BYTES;
const MAX_VIDEO_DECODE_PER_TICK: usize = 8;
/// Control bar buttons, as in the photo lightbox bar.
const VIDEO_BUTTON_PX: f32 = 32.0;
/// The floating player never gets narrower than its control bar, so a portrait clip sits on
/// black bars instead of squeezing the buttons.
const VIDEO_PANEL_MIN_W_PX: f32 = 600.0;

/// Which OS handler an "Open externally" button hands a cached file to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExternalMedia {
    Photo,
    Video,
    Document,
}

/// Opens a cached file in the OS default app; see `PostboxShell::external_launcher`.
pub(crate) type ExternalLauncher = fn(&Path, ExternalMedia) -> Result<(), PlatformError>;

/// The real launcher: the Windows shell, behind the platform's extension allowlists.
pub(crate) fn launch_with_os(path: &Path, media: ExternalMedia) -> Result<(), PlatformError> {
    match media {
        ExternalMedia::Photo => postbox_platform::open_external_image(path),
        ExternalMedia::Video => postbox_platform::open_external_video(path),
        ExternalMedia::Document => postbox_platform::open_external_document(path),
    }
}

pub(crate) fn video_thumb_tex_key(chat_id: &str, msg_id: &str, path: &std::path::Path) -> String {
    format!(
        "{VIDEO_THUMB_KEY_PREFIX}{chat_id}:{msg_id}:{}",
        path.display()
    )
}

/// Lives under the inline-media prefix, so a chat switch evicts loops with the chat's photos.
pub(crate) fn video_loop_tex_key(chat_id: &str, msg_id: &str, path: &Path) -> String {
    format!(
        "{INLINE_MEDIA_KEY_PREFIX}{chat_id}:{msg_id}:loop:{}",
        path.display()
    )
}

/// Where one inline video loop stands. No entry means it has not been looked at yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineLoopState {
    Decoding,
    /// Decoded once, with its byte size. Not decoded again if photos push it out of the LRU.
    Loaded(usize),
    Failed,
    /// More wanted loops use up `INLINE_LOOP_BUDGET_BYTES`.
    OverBudget,
}

pub(crate) fn video_player_tex_key(msg_id: &str, pts_ms: u64) -> String {
    format!("{VIDEO_PLAYER_KEY_PREFIX}{msg_id}:{pts_ms}")
}

/// Audio playback clock derived from accepted frames minus device padding.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AudioClock {
    pub sample_rate: u32,
    pub channels: u16,
    pub frames_written: u64,
    /// Position the current burst started from (a seek re-bases the clock instead of
    /// pretending the clip restarted at zero).
    pub base_ms: u64,
    last_played_ms: u64,
}

impl AudioClock {
    fn played_position_ms(&mut self, padding_frames: u64) -> u64 {
        let played_frames = self.frames_written.saturating_sub(padding_frames);
        let played_ms = self.base_ms.saturating_add(
            played_frames.saturating_mul(1_000) / u64::from(self.sample_rate.max(1)),
        );
        self.last_played_ms = self.last_played_ms.max(played_ms);
        self.last_played_ms
    }

    fn add_chunk(&mut self, sample_rate: u32, channels: u16, frames: usize) {
        self.sample_rate = sample_rate;
        self.channels = channels;
        self.frames_written = self.frames_written.saturating_add(frames as u64);
    }

    fn rebase(&mut self, position_ms: u64) {
        self.base_ms = position_ms;
        self.frames_written = 0;
        self.last_played_ms = position_ms;
    }
}

/// One open decode session plus its WASAPI render stream and clock.
pub(crate) struct VideoRuntime {
    pub session: Box<dyn VideoPlaybackSession>,
    pub audio: Option<Box<dyn AudioRenderStream>>,
    pub clock: AudioClock,
    pub pending_frame: Option<VideoFrame>,
    pub pending_pcm: Vec<f32>,
    pub pending_pcm_offset: usize,
    pub pending_sample_rate: u32,
    pub pending_channels: u16,
    pub audio_eof: bool,
    pub video_eof: bool,
    pub resident_key: Option<String>,
    pub msg_id: String,
}

impl VideoRuntime {
    fn seek(&mut self, position_ms: u64, audible_playing: bool) {
        let _ = self.session.seek_ms(position_ms);
        self.clock.rebase(position_ms);
        self.pending_frame = None;
        self.pending_pcm.clear();
        self.pending_pcm_offset = 0;
        self.pending_sample_rate = 0;
        self.pending_channels = 0;
        self.audio_eof = false;
        self.video_eof = false;
        if let Some(stream) = self.audio.as_mut() {
            let _ = stream.reset();
            if !audible_playing {
                // WASAPI reset starts the client even when the player is paused or muted.
                let _ = stream.pause();
            }
        }
    }

    fn feed_audio(&mut self, backend: Option<&dyn AudioBackend>) {
        let mut fed = 0;
        loop {
            if !self.pending_pcm.is_empty() {
                if self.audio.is_none() {
                    self.audio = backend.and_then(|backend| {
                        backend
                            .open_render(self.pending_sample_rate, self.pending_channels)
                            .ok()
                    });
                }
                let Some(stream) = self.audio.as_mut() else {
                    break;
                };
                let Ok(written) = stream.write_frames(&self.pending_pcm[self.pending_pcm_offset..])
                else {
                    break;
                };
                if written == 0 {
                    break;
                }
                self.pending_pcm_offset += written * usize::from(self.pending_channels);
                self.clock
                    .add_chunk(self.pending_sample_rate, self.pending_channels, written);
                if self.pending_pcm_offset < self.pending_pcm.len() {
                    break;
                }
                self.pending_pcm.clear();
                self.pending_pcm_offset = 0;
            }
            if self.audio_eof || fed >= MAX_AUDIO_CHUNKS_PER_TICK {
                break;
            }
            if let Some(stream) = self.audio.as_ref() {
                let padding = stream.padding_frames().unwrap_or(0);
                let buffered_ms = (padding as u64) * 1_000 / u64::from(stream.sample_rate().max(1));
                if padding >= stream.buffer_frames() || buffered_ms >= AUDIO_BUFFER_TARGET_MS {
                    break;
                }
            }
            match self.session.next_audio_chunk() {
                Ok(Some(chunk)) => {
                    if self.clock.frames_written == 0 {
                        self.clock.base_ms = self.clock.base_ms.max(chunk.pts_ms);
                    }
                    self.pending_sample_rate = chunk.sample_rate;
                    self.pending_channels = chunk.channels;
                    self.pending_pcm = chunk.pcm_f32;
                    fed += 1;
                }
                Ok(None) => {
                    self.audio_eof = true;
                    break;
                }
                Err(_) => break,
            }
        }
    }

    fn frame_for_position(&mut self, position_ms: u64, force_frame: bool) -> Option<VideoFrame> {
        let mut to_present = None;
        if self
            .pending_frame
            .as_ref()
            .is_some_and(|frame| force_frame || frame.pts_ms <= position_ms)
        {
            to_present = self.pending_frame.take();
        }
        for _ in 0..MAX_VIDEO_DECODE_PER_TICK {
            if self.pending_frame.is_some() || self.video_eof {
                break;
            }
            match self.session.next_video_frame() {
                Ok(Some(frame)) => {
                    if frame.pts_ms <= position_ms || (force_frame && to_present.is_none()) {
                        to_present = Some(frame);
                    } else {
                        self.pending_frame = Some(frame);
                        break;
                    }
                }
                Ok(None) => {
                    self.video_eof = true;
                    break;
                }
                Err(_) => break,
            }
        }
        to_present
    }

    fn release(&mut self) {
        if let Some(mut stream) = self.audio.take() {
            let _ = stream.pause();
            let _ = stream.stop();
        }
        self.session.close();
        self.pending_frame = None;
        self.resident_key = None;
    }
}

/// Converts a decoded `VideoFrame` into the BGRA `DecodedImage` the GPU texture LRU uploads.
pub(crate) fn video_frame_to_decoded(frame: VideoFrame) -> Option<DecodedImage> {
    let mut bgra = frame.rgba;
    postbox_media::decode::rgba_to_bgra_in_place(&mut bgra);
    if bgra.len() != (frame.width as usize) * (frame.height as usize) * 4 {
        return None;
    }
    Some(DecodedImage {
        src_width: frame.width,
        src_height: frame.height,
        width: frame.width,
        height: frame.height,
        frames: vec![DecodedFrame {
            width: frame.width,
            height: frame.height,
            bgra,
            delay_ms: 0,
        }],
        is_animated_gif: false,
    })
}

/// One video frame at its bubble size. A thread column is narrower than a preview, so the frame
/// shrinks to the room the row has and keeps its aspect ratio.
fn video_frame_box(
    frame: Arc<gpui_kit::RenderImage>,
    (natural_w, natural_h): (f32, f32),
    id_prefix: &str,
) -> gpui_kit::Div {
    let w = crate::desktop::media_width_cap(id_prefix, natural_w);
    let shrink = if natural_w > 0.0 { w / natural_w } else { 1.0 };
    let h = (natural_h * shrink).round();
    div()
        .relative()
        .w(px(w))
        .max_w_full()
        .flex_shrink_0()
        .rounded(px(RADIUS_BUBBLE_PX))
        .overflow_hidden()
        .child(
            img(frame)
                .w(px(w))
                .h(px(h))
                .object_fit(ObjectFit::Contain)
                .rounded(px(RADIUS_BUBBLE_PX)),
        )
}

impl PostboxShell {
    // ---------------------------------------------------------------------
    // Open / close
    // ---------------------------------------------------------------------

    /// Double-click on a video bubble (or a command) opens the inline player.
    pub(crate) fn open_video_player_for(
        &mut self,
        msg_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let now = self.now_ms();
        let Some(request) = self.vm.request_video_player(msg_id, now) else {
            return false;
        };
        let Some(backend) = self.video_backend.clone() else {
            return false;
        };
        let Ok(session) = backend.open_session(&request.path) else {
            return false;
        };
        let metadata = session.metadata();
        if !self.vm.attach_video_session(&request, metadata, now) {
            return false;
        }
        self.release_video_runtime(window, cx);
        self.video_runtime = Some(VideoRuntime {
            session,
            audio: None,
            clock: AudioClock::default(),
            pending_frame: None,
            pending_pcm: Vec::new(),
            pending_pcm_offset: 0,
            pending_sample_rate: 0,
            pending_channels: 0,
            audio_eof: false,
            video_eof: false,
            resident_key: None,
            msg_id: request.msg_id.clone(),
        });
        self.pump_video_player(now, false, window, cx);
        self.sync_video_player_timer(window, cx);
        self.sync_after_vm_change(window, cx);
        true
    }

    /// Releases the decoder, the render stream and the resident player frame.
    pub(crate) fn release_video_runtime(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_video_window_fullscreen(window);
        let Some(mut runtime) = self.video_runtime.take() else {
            return;
        };
        if let Some(key) = runtime.resident_key.take() {
            self.gpu_textures.remove_key(&key, window, cx);
        }
        runtime.release();
        self.video_timer_task = None;
    }

    pub(crate) fn close_video_player_ui(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let closed = self.vm.close_video_player();
        self.release_video_runtime(window, cx);
        self.pump_inline_video_loops(window, cx);
        cx.notify();
        closed
    }

    /// `Esc`: exit fullscreen first, close only on the second press.
    pub(crate) fn handle_video_escape(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.vm.video_escape() {
            crate::m6::VideoEscapeOutcome::Ignored => false,
            crate::m6::VideoEscapeOutcome::ExitedFullscreen => {
                self.sync_video_window_fullscreen(window);
                cx.notify();
                true
            }
            crate::m6::VideoEscapeOutcome::Closed => {
                self.release_video_runtime(window, cx);
                self.pump_inline_video_loops(window, cx);
                cx.notify();
                true
            }
        }
    }

    pub(crate) fn toggle_video_fullscreen_ui(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = self.vm.toggle_video_fullscreen();
        if changed {
            self.sync_video_window_fullscreen(window);
            cx.notify();
        }
        changed
    }

    /// Keeps the OS window fullscreen exactly while the player is, and only undoes a
    /// fullscreen the player itself entered.
    ///
    /// Windows applies the toggle on a later task, so `is_fullscreen` can still report the old
    /// state; leaving trusts our own flag instead.
    pub(crate) fn sync_video_window_fullscreen(&mut self, window: &Window) {
        let wanted = self.vm.video_player().is_some_and(|p| p.fullscreen);
        if wanted && !self.video_entered_os_fullscreen && !window.is_fullscreen() {
            window.toggle_fullscreen();
            self.video_entered_os_fullscreen = true;
        } else if !wanted && self.video_entered_os_fullscreen {
            self.video_entered_os_fullscreen = false;
            window.toggle_fullscreen();
        }
    }

    pub(crate) fn resize_video_player_ui(
        &mut self,
        step: VideoSizeStep,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.vm.resize_video_player(step, viewport_size(window)) {
            cx.notify();
        }
    }

    /// Saves the playing video to Downloads; the notice over the picture hides itself.
    pub(crate) fn download_video_ui(&mut self, cx: &mut Context<Self>) {
        let _ = self.vm.download_video_player_file();
        Self::clear_media_notices_later(cx);
        cx.notify();
    }

    /// Pauses the inline copy, so its sound never plays over the external player, then hands
    /// the cached file to the OS video player.
    pub(crate) fn open_video_in_external_player_ui(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let playing = self
            .vm
            .video_player()
            .is_some_and(|p| p.playing && !p.is_at_end());
        if playing {
            self.toggle_video_play_pause_ui(window, cx);
        }
        let launch = self.external_launcher;
        self.vm
            .open_video_player_externally(|path| launch(path, ExternalMedia::Video));
        Self::clear_media_notices_later(cx);
        cx.notify();
    }

    fn run_video_control(
        &mut self,
        control: VideoControl,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match control {
            VideoControl::PlayPause => {
                self.toggle_video_play_pause_ui(window, cx);
            }
            VideoControl::Mute => {
                self.toggle_video_mute_ui(cx);
            }
            VideoControl::Size(step) => self.resize_video_player_ui(step, window, cx),
            VideoControl::Download => self.download_video_ui(cx),
            VideoControl::OpenExternal => self.open_video_in_external_player_ui(window, cx),
            VideoControl::Fullscreen => {
                self.toggle_video_fullscreen_ui(window, cx);
            }
            VideoControl::Close => {
                self.close_video_player_ui(window, cx);
            }
        }
    }

    pub(crate) fn toggle_video_play_pause_ui(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.vm.video_player().is_none() {
            return false;
        }
        let now = self.now_ms();
        let replay = self
            .vm
            .video_player()
            .is_some_and(|player| !player.playing && player.is_at_end());
        let toggled = self.vm.toggle_video_play_pause(now);
        let audible_playing = toggled
            && self
                .vm
                .video_player()
                .is_some_and(|p| p.playing && p.clock_follows_audio());
        if let Some(runtime) = self.video_runtime.as_mut() {
            if replay {
                runtime.seek(0, audible_playing);
            }
            match runtime.audio.as_mut() {
                Some(stream) if audible_playing => {
                    let _ = stream.resume();
                }
                Some(stream) => {
                    let _ = stream.pause();
                }
                None => {}
            }
        }
        self.sync_video_player_timer(window, cx);
        cx.notify();
        true
    }

    pub(crate) fn toggle_video_mute_ui(&mut self, cx: &mut Context<Self>) -> bool {
        let now = self.now_ms();
        self.vm.tick_video_player(now);
        let changed = self.vm.toggle_video_mute();
        if changed {
            let muted = self.vm.video_player().is_some_and(|p| p.muted);
            let position = self.vm.video_player().map(|p| p.position_ms).unwrap_or(0);
            let playing = self
                .vm
                .video_player()
                .is_some_and(|p| p.playing && !p.occluded);
            if let Some(runtime) = self.video_runtime.as_mut() {
                if muted {
                    if let Some(stream) = runtime.audio.as_mut() {
                        let _ = stream.pause();
                    }
                } else {
                    // Unmuting resumes audio from the current picture position instead of
                    // letting the stale audio clock drag the video backwards.
                    runtime.seek(position, playing);
                }
            }
            cx.notify();
        }
        changed
    }

    pub(crate) fn seek_video_fraction_ui(
        &mut self,
        fraction: f32,
        now: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.vm.tick_video_player(now);
        let target = self.vm.seek_video_fraction(fraction);
        let audible_playing = self
            .vm
            .video_player()
            .is_some_and(|p| p.playing && !p.occluded && p.clock_follows_audio());
        if let Some(runtime) = self.video_runtime.as_mut() {
            runtime.seek(target, audible_playing);
        }
        self.pump_video_player(now, true, window, cx);
        cx.notify();
    }

    /// Window lost focus / minimized: pause (explicit resume afterwards).
    pub(crate) fn pause_video_when_occluded(&mut self, cx: &mut Context<Self>) {
        if !self.vm.video_player_is_open() {
            return;
        }
        let now = self.now_ms();
        if self.vm.set_video_occluded(true, now) {
            if let Some(runtime) = self.video_runtime.as_mut()
                && let Some(stream) = runtime.audio.as_mut()
            {
                let _ = stream.pause();
            }
            self.video_timer_task = None;
            cx.notify();
        }
    }

    // ---------------------------------------------------------------------
    // Pump
    // ---------------------------------------------------------------------

    /// One presentation tick: advance the clock, push PCM to the render stream, upload the
    /// frame that belongs at the current position.
    pub(crate) fn pump_video_player(
        &mut self,
        now_ms: u64,
        force_frame: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.vm.video_player().is_none() {
            return;
        }
        let was_playing = self
            .vm
            .video_player()
            .is_some_and(|p| p.playing && !p.occluded);
        self.vm.tick_video_player(now_ms);
        let Some(player) = self.vm.video_player().cloned() else {
            return;
        };
        let Some(mut runtime) = self.video_runtime.take() else {
            return;
        };

        if player.playing && !player.occluded && player.clock_follows_audio() {
            runtime.feed_audio(self.audio_backend.as_deref());
        }
        let padding = runtime
            .audio
            .as_ref()
            .and_then(|stream| stream.padding_frames().ok())
            .unwrap_or(0) as u64;
        let audio_drained = runtime.audio_eof && runtime.pending_pcm.is_empty() && padding == 0;
        if player.playing && !player.occluded && player.clock_follows_audio() {
            if runtime.audio.is_some() && runtime.clock.frames_written > 0 {
                let played_ms = runtime.clock.played_position_ms(padding);
                self.vm.set_video_audio_clock(played_ms);
            }
            if audio_drained {
                self.vm.finish_video_audio();
            }
        }

        if force_frame || was_playing {
            let position = self
                .vm
                .video_player()
                .map(|p| p.presentation_ms())
                .unwrap_or(0);
            if let Some(frame) = runtime.frame_for_position(position, force_frame) {
                let pts_ms = frame.pts_ms;
                let key = video_player_tex_key(&runtime.msg_id, pts_ms);
                if let Some(decoded) = video_frame_to_decoded(frame) {
                    let bytes = decoded.byte_size();
                    let old_key = runtime.resident_key.replace(key.clone());
                    self.gpu_textures
                        .ensure_decoded_inserted(&key, &decoded, window, cx);
                    if let Some(old) = old_key
                        && old != key
                    {
                        self.gpu_textures.remove_key(&old, window, cx);
                    }
                    self.vm.present_video_frame(pts_ms, bytes);
                }
            }
        }

        if self.vm.video_player().is_some_and(|p| {
            p.is_at_end()
                || (p.playing && runtime.video_eof && (!p.clock_follows_audio() || audio_drained))
        }) {
            self.vm.pause_video_at_end();
            if let Some(stream) = runtime.audio.as_mut() {
                let _ = stream.pause();
            }
        }

        self.video_runtime = Some(runtime);
        self.sync_video_player_timer(window, cx);
    }

    /// Arms the `16 ms` presentation timer ONLY while a video is playing in an active window.
    pub(crate) fn sync_video_player_timer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let should_run = window.is_window_active()
            && self
                .vm
                .video_player()
                .is_some_and(|p| p.playing && !p.occluded);
        if !should_run {
            self.video_timer_task = None;
            return;
        }
        if self.video_timer_task.is_some() {
            return;
        }
        let task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(VIDEO_PLAYER_TICK_MS))
                    .await;
                let keep_going = this
                    .update_in(cx, |shell, window, cx| {
                        if !window.is_window_active() {
                            shell.pause_video_when_occluded(cx);
                            shell.video_timer_task = None;
                            return false;
                        }
                        if !shell
                            .vm
                            .video_player()
                            .is_some_and(|p| p.playing && !p.occluded)
                        {
                            shell.video_timer_task = None;
                            return false;
                        }
                        let now = shell.now_ms();
                        shell.pump_video_player(now, false, window, cx);
                        cx.notify();
                        shell
                            .vm
                            .video_player()
                            .is_some_and(|p| p.playing && !p.occluded)
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });
        self.video_timer_task = Some(task);
    }

    // ---------------------------------------------------------------------
    // Thumbnails
    // ---------------------------------------------------------------------

    /// Resolves cached thumbnails synchronously and queues extraction for the rest.
    pub(crate) fn pump_video_thumbnails(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cache) = self.video_thumb_cache.clone() else {
            return;
        };
        // Cache hits first (cheap: one indexed row + a file stat), then off-thread extraction.
        let ready: Vec<(ChatKey, String, VideoThumbReady)> = self
            .vm
            .video_thumbnails_to_extract()
            .into_iter()
            .filter_map(|(chat, msg_id, _path, sha)| {
                let cached = cache.lookup(self.vm.store(), &sha)?;
                Some((chat, msg_id, VideoThumbReady::from_cached(&cached)))
            })
            .collect();
        for (chat, msg_id, thumb) in ready {
            self.vm.set_video_thumbnail_ready(&chat, &msg_id, thumb);
        }

        let Some(backend) = self.video_backend.clone() else {
            return;
        };
        for (chat, msg_id, path, sha) in self.vm.video_thumbnails_to_extract() {
            if !self.vm.set_video_thumbnail_extracting(&chat, &msg_id) {
                continue;
            }
            let prepare_backend = backend.clone();
            let video_path = path.clone();
            let bg = cx.background_executor().spawn(async move {
                postbox_media::video::prepare_video_thumbnail(
                    prepare_backend.as_ref(),
                    &video_path,
                    PREVIEW_MAX_W,
                    PREVIEW_MAX_H,
                )
            });
            let cache = cache.clone();
            cx.spawn_in(
                window,
                async move |this: gpui_kit::WeakEntity<PostboxShell>,
                            cx: &mut gpui_kit::AsyncWindowContext| {
                    let prepared = bg.await;
                    let _ = this.update_in(cx, |shell, window, cx| {
                        shell.finish_video_thumbnail(&cache, &chat, &msg_id, &sha, prepared);
                        // The metadata may have just shown that this video is an inline loop.
                        shell.refresh_visible_gpu_textures(window, cx);
                        cx.notify();
                    });
                },
            )
            .detach();
        }
    }

    fn finish_video_thumbnail(
        &mut self,
        cache: &VideoThumbnailCache,
        chat: &ChatKey,
        msg_id: &str,
        sha: &str,
        prepared: Result<
            Option<postbox_media::video::PreparedVideoThumb>,
            postbox_media::MediaError,
        >,
    ) {
        let prepared = match prepared {
            Ok(Some(prepared)) => prepared,
            Ok(None) => {
                self.vm
                    .set_video_thumbnail_failed(chat, msg_id, "no_frame_decoded");
                return;
            }
            Err(err) => {
                self.vm
                    .set_video_thumbnail_failed(chat, msg_id, err.to_string());
                return;
            }
        };
        match cache.store_prepared(self.vm.store(), sha, &prepared) {
            Ok(cached) => self.vm.set_video_thumbnail_ready(
                chat,
                msg_id,
                VideoThumbReady::from_cached(&cached),
            ),
            Err(err) => self
                .vm
                .set_video_thumbnail_failed(chat, msg_id, err.to_string()),
        }
    }

    /// Feeds cached video thumbnails into the existing bounded off-UI-thread decode queue, so
    /// they live in the same `<= 16 MiB` GPU texture LRU as inline images.
    pub(crate) fn queue_video_thumb_textures(&mut self) {
        let ready: Vec<(String, String, PathBuf)> = self
            .vm
            .messages()
            .iter()
            .chain(self.vm.quoted_messages().values())
            .filter(|m| crate::m6::is_video_message(m))
            .filter_map(|m| match self.vm.video_thumb_state(&m.chat, &m.msg_id) {
                Some(crate::m6::VideoThumbState::Ready(thumb)) => {
                    Some((m.chat.id.clone(), m.msg_id.clone(), thumb.path.clone()))
                }
                _ => None,
            })
            .collect();
        for (chat_id, msg_id, path) in ready {
            let key = video_thumb_tex_key(&chat_id, &msg_id, &path);
            self.gpu_textures.enqueue(crate::desktop_m3::DecodeJob {
                key,
                path,
                kind: crate::desktop_m3::DecodeKind::Standard {
                    max_dims: (PREVIEW_MAX_W, PREVIEW_MAX_H),
                    allow_upscale_2x: false,
                },
            });
        }
    }

    /// Decodes the most wanted inline loops off the UI thread, within
    /// `INLINE_LOOP_BUDGET_BYTES`. The rest keep their still thumbnail and play badge.
    /// Returns the most wanted loaded loop, which photos must not push out. Only one is
    /// protected, so a photo-heavy chat keeps most of the texture budget.
    pub(crate) fn pump_inline_video_loops(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        // A full-size photo or player frame needs the texture budget; loops return afterwards.
        if self.vm.lightbox().is_some() || self.vm.video_player_is_open() {
            for key in self.inline_video_loops.keys() {
                self.gpu_textures.remove_key(key, window, cx);
            }
            self.inline_video_loops
                .retain(|_, state| *state == InlineLoopState::Failed);
            return None;
        }
        let backend = self.video_backend.clone()?;
        let mut kept_loop = None;
        let mut reserved = 0usize;
        for (chat, msg_id, path) in self.vm.inline_video_loops_to_decode() {
            let key = video_loop_tex_key(&chat.id, &msg_id, &path);
            let state = self.inline_video_loops.get(&key).copied();
            let bytes = match state {
                Some(InlineLoopState::Failed) => continue,
                Some(InlineLoopState::Loaded(bytes)) => bytes,
                _ => MAX_INLINE_VIDEO_BYTES,
            };
            if reserved + bytes > INLINE_LOOP_BUDGET_BYTES {
                self.gpu_textures.remove_key(&key, window, cx);
                self.inline_video_loops
                    .insert(key, InlineLoopState::OverBudget);
                continue;
            }
            reserved += bytes;
            match state {
                Some(InlineLoopState::Loaded(_)) => {
                    self.gpu_textures.touch_or_needs_decode(&key);
                    kept_loop.get_or_insert(key);
                    continue;
                }
                Some(InlineLoopState::Decoding) => continue,
                _ if !window.is_window_active() => continue,
                _ => {}
            }
            self.inline_video_loops
                .insert(key.clone(), InlineLoopState::Decoding);
            let backend = backend.clone();
            let bg = cx.background_executor().spawn(async move {
                postbox_media::video::extract_inline_video_loop(
                    backend.as_ref(),
                    &path,
                    INLINE_VIDEO_MAX_W,
                    INLINE_VIDEO_MAX_H,
                )
            });
            cx.spawn_in(
                window,
                async move |this: gpui_kit::WeakEntity<PostboxShell>,
                            cx: &mut gpui_kit::AsyncWindowContext| {
                    let decoded = bg.await.ok().flatten();
                    let _ = this.update_in(cx, |shell, window, cx| {
                        shell.finish_inline_video_loop(&key, decoded, window, cx);
                    });
                },
            )
            .detach();
        }
        kept_loop
    }

    fn finish_inline_video_loop(
        &mut self,
        key: &str,
        decoded: Option<DecodedImage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The chat was left, the window went idle or the loop lost its slot while decoding.
        if self.inline_video_loops.get(key) != Some(&InlineLoopState::Decoding) {
            return;
        }
        let state = match decoded {
            Some(image) if image.is_animated_gif => {
                self.gpu_textures
                    .ensure_decoded_inserted(key, &image, window, cx);
                InlineLoopState::Loaded(image.byte_size())
            }
            _ => InlineLoopState::Failed,
        };
        self.inline_video_loops.insert(key.to_owned(), state);
        // Reloads any photo the loop pushed out, starts the next loop and arms the GIF timer.
        self.refresh_visible_gpu_textures(window, cx);
        cx.notify();
    }

    // ---------------------------------------------------------------------
    // Rendering
    // ---------------------------------------------------------------------

    /// Video bubble: a muted inline loop for GIFs and short silent clips, else the cached
    /// thumbnail + play badge + duration chip, or a clean fallback card while the thumbnail is
    /// still being extracted.
    pub(crate) fn render_video_bubble(
        &self,
        msg: &Message,
        p: &ShadcnPalette,
        ix: usize,
        id_prefix: &str,
        shell: &gpui_kit::Entity<Self>,
    ) -> Option<AnyElement> {
        let scale = self.vm.font_scale().percent();
        let chip_px = scaled_px(11.0, scale);
        let state = self.vm.video_thumb_state(&msg.chat, &msg.msg_id).cloned();

        let loop_key = self
            .vm
            .media_path_for(&msg.chat, &msg.msg_id)
            .filter(|_| self.vm.is_inline_loop_video(msg))
            .map(|path| video_loop_tex_key(&msg.chat.id, &msg.msg_id, path));
        let loop_entry = loop_key.as_deref().and_then(|k| self.gpu_textures.peek(k));
        let loop_frame = loop_entry.and_then(|e| Some((e, e.loop_frame_at(self.gif_tick)?)));

        let frame_el: AnyElement = if let Some((entry, frame)) = loop_frame {
            // Drawn at the still's size, so the bubble does not jump when the loop takes over.
            let natural = match &state {
                Some(crate::m6::VideoThumbState::Ready(thumb)) if thumb.width > 0 => {
                    (thumb.width as f32, thumb.height as f32)
                }
                _ => (entry.width as f32, entry.height as f32),
            };
            video_frame_box(frame, natural, id_prefix)
                .id(gpui_kit::SharedString::from(format!(
                    "{id_prefix}-video-loop-{ix}"
                )))
                .test_support()
                .into_any_element()
        } else {
            // No badge flash while a loop is on its way; one that will not play keeps its badge.
            let loop_state = loop_key.map(|k| self.inline_video_loops.get(&k));
            let loop_pending = matches!(loop_state, Some(None | Some(InlineLoopState::Decoding)));
            match &state {
                Some(crate::m6::VideoThumbState::Ready(thumb)) => {
                    let key = video_thumb_tex_key(&msg.chat.id, &msg.msg_id, &thumb.path);
                    let still = self.gpu_textures.peek(&key);
                    match still.and_then(|e| Some((e, e.frame_at(0)?))) {
                        Some((entry, frame)) => {
                            let natural = (entry.width as f32, entry.height as f32);
                            video_frame_box(frame, natural, id_prefix)
                                .when(!loop_pending, |el| {
                                    el.child(self.render_video_play_badge(thumb, chip_px))
                                })
                                .into_any_element()
                        }
                        None => self.render_video_fallback_card(p, chip_px, "Loading thumbnail"),
                    }
                }
                Some(crate::m6::VideoThumbState::Extracting) => {
                    self.render_video_fallback_card(p, chip_px, "Extracting thumbnail")
                }
                Some(crate::m6::VideoThumbState::Failed { .. }) | None => {
                    return None;
                }
            }
        };

        let click_id = msg.msg_id.clone();
        let shell_click = shell.clone();
        let open_id = msg.msg_id.clone();
        let shell_open = shell.clone();
        Some(
            div()
                .id(gpui_kit::SharedString::from(format!(
                    "{id_prefix}-video-{ix}"
                )))
                .test_support()
                .cursor_pointer()
                .rounded(px(RADIUS_BUBBLE_PX))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down(
                    MouseButton::Left,
                    move |event: &gpui_kit::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        if event.click_count >= 2 {
                            shell_open.update(cx, |this, cx| {
                                this.open_video_player_for(&open_id, window, cx);
                            });
                        } else if event.click_count == 1 {
                            let id = click_id.clone();
                            shell_click.update(cx, |this, cx| {
                                if let Some(idx) =
                                    this.vm.messages.iter().position(|m| m.msg_id == id)
                                {
                                    this.vm.select_message_index(idx);
                                    this.sync_after_vm_change(window, cx);
                                }
                            });
                        }
                    },
                )
                .child(frame_el)
                .into_any_element(),
        )
    }

    fn render_video_play_badge(&self, thumb: &VideoThumbReady, chip_px: f32) -> AnyElement {
        div()
            .absolute()
            .left(px(8.0))
            .bottom(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("video-play-badge")
                    .test_support()
                    .w(px(28.0))
                    .h(px(28.0))
                    .rounded(px(RADIUS_CHIP_PX))
                    .bg(gpui_kit::hsla(0.0, 0.0, 0.0, 0.55))
                    .border_1()
                    .border_color(rgb(0xffffff))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(0xffffff))
                    .child(sized_icon(IconName::Play, 18.0)),
            )
            .child(
                div()
                    .id("video-duration-chip")
                    .test_support()
                    .px_1p5()
                    .py_0p5()
                    .rounded(px(RADIUS_CHIP_PX))
                    .bg(gpui_kit::hsla(0.0, 0.0, 0.0, 0.65))
                    .font_family(FONT_MONO)
                    .text_size(px(chip_px))
                    .text_color(rgb(0xffffff))
                    .child(thumb.duration_label()),
            )
            .into_any_element()
    }

    fn render_video_fallback_card(
        &self,
        p: &ShadcnPalette,
        chip_px: f32,
        label: &'static str,
    ) -> AnyElement {
        div()
            .id("video-thumb-fallback")
            .test_support()
            .w(px(260.0))
            .max_w_full()
            .flex_shrink_0()
            .h(px(146.0))
            .rounded(px(RADIUS_BUBBLE_PX))
            .bg(rgb(p.secondary))
            .border_1()
            .border_color(rgb(p.border))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(chip_px))
            .text_color(rgb(p.muted_foreground))
            .child(label)
            .into_any_element()
    }

    /// The player: a floating panel the user can grow and shrink, or the whole window in
    /// fullscreen, with the same icon control bar in both.
    pub(crate) fn render_video_player_overlay(
        &self,
        p: &ShadcnPalette,
        focus: &gpui_kit::FocusHandle,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let player = self.vm.video_player()?.clone();
        let scale = self.vm.font_scale().percent();
        let body_px = scaled_px(13.0, scale);
        let label_px = scaled_px(11.0, scale);

        let frame_key = video_player_tex_key(&player.msg_id, player.frame_pts_ms);
        let frame = self
            .gpu_textures
            .peek(&frame_key)
            .and_then(|e| e.frame_at(0));
        let viewport = viewport_size(window);
        let (frame_w, frame_h) = player.display_size(viewport);

        let picture: AnyElement = match frame {
            Some(frame) => img(frame)
                .w(px(frame_w))
                .h(px(frame_h))
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            None => div()
                .id("video-player-frame-placeholder")
                .test_support()
                .w(px(frame_w))
                .h(px(frame_h))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(body_px))
                .text_color(rgb(p.muted_foreground))
                .child("Buffering")
                .into_any_element(),
        };
        let notice = player.notice.clone().map(|t| video_notice(t, label_px));
        let surface = div()
            .id("video-surface")
            .test_support()
            .relative()
            .w_full()
            .bg(rgb(0x000000))
            .flex()
            .items_center()
            .justify_center()
            .when(player.fullscreen, |el| el.flex_1())
            .when(!player.fullscreen, |el| el.h(px(frame_h)))
            // A double-click toggles fullscreen, as in YouTube, VLC and QuickTime.
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if event.click_count() == 2 {
                    this.toggle_video_fullscreen_ui(window, cx);
                }
            }))
            .child(picture)
            .children(notice);

        // Scrubber: 20 clickable segments spanning the clip.
        let mut scrubber = div()
            .id("video-scrubber")
            .test_support()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(1.0))
            .h(px(14.0))
            .w_full()
            .cursor_pointer();
        let progress = player.progress_fraction();
        for segment in 0..VIDEO_SCRUB_SEGMENTS {
            let filled = (segment as f32 + 0.5) / VIDEO_SCRUB_SEGMENTS as f32 <= progress;
            let color = if filled { p.primary } else { p.muted };
            let seg = div()
                .id(gpui_kit::SharedString::from(format!(
                    "video-scrub-seg-{segment}"
                )))
                .test_support()
                .flex_1()
                .h(px(if filled { 6.0 } else { 3.0 }))
                .rounded_full()
                .bg(rgb(color))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let now = this.now_ms();
                    let fraction = (segment as f32 + 0.5) / VIDEO_SCRUB_SEGMENTS as f32;
                    this.seek_video_fraction_ui(fraction, now, window, cx);
                }));
            scrubber = scrubber.child(seg);
        }

        let btn = |c, cx: &mut Context<Self>| video_control(c, &player, viewport, p, cx);
        let divider = || div().w(px(1.0)).h(px(20.0)).mx_1().bg(rgb(p.border));
        let clock = div()
            .id("video-clock")
            .test_support()
            .px_1()
            .font_family(FONT_MONO)
            .child(player.clock_label());
        let badge = div()
            .id("video-hw-badge")
            .test_support()
            .px_1p5()
            .py_0p5()
            .rounded(px(RADIUS_CHIP_PX))
            .bg(rgb(p.secondary))
            .text_color(rgb(p.muted_foreground))
            .child(player.decode_badge());
        let mut buttons = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .child(btn(VideoControl::PlayPause, cx))
            .child(clock)
            .child(badge)
            .child(div().flex_1())
            .child(btn(VideoControl::Mute, cx));
        // Fullscreen always fills the window, so the size buttons only show inline.
        if !player.fullscreen {
            buttons = buttons
                .child(divider())
                .child(btn(VideoControl::Size(VideoSizeStep::Smaller), cx))
                .child(btn(VideoControl::Size(VideoSizeStep::Reset), cx))
                .child(btn(VideoControl::Size(VideoSizeStep::Larger), cx));
        }
        let buttons = buttons
            .child(divider())
            .child(btn(VideoControl::Download, cx))
            .child(btn(VideoControl::OpenExternal, cx))
            .child(btn(VideoControl::Fullscreen, cx))
            .child(btn(VideoControl::Close, cx));

        let controls = div()
            .w_full()
            .h(px(VIDEO_CONTROL_BAR_PX))
            .flex_none()
            .px_2()
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(2.0))
            .bg(rgb(p.card))
            .border_t_1()
            .border_color(rgb(p.border))
            .text_size(px(label_px))
            .text_color(rgb(p.foreground))
            .child(scrubber)
            .child(buttons);

        let panel_w = frame_w.max(VIDEO_PANEL_MIN_W_PX);
        let overlay = div()
            .id("video-player-overlay")
            .test_support()
            .track_focus(focus)
            .key_context("PostboxVideoPlayer")
            .occlude()
            .absolute()
            .flex()
            .flex_col()
            .overflow_hidden()
            // True fullscreen: edge to edge on black, no panel chrome.
            .when(player.fullscreen, |el| el.inset_0().bg(rgb(0x000000)))
            .when(!player.fullscreen, |panel| {
                panel
                    .right(px(24.0))
                    .bottom(px(96.0))
                    .w(px(panel_w))
                    .rounded(px(RADIUS_MODAL_PX))
                    .bg(rgb(p.background))
                    .border_1()
                    .border_color(rgb(p.border))
                    .shadow_lg()
            })
            .child(surface)
            .child(controls);
        Some(overlay.into_any_element())
    }
}

/// A button in the video player's control bar.
#[derive(Clone, Copy)]
enum VideoControl {
    PlayPause,
    Mute,
    Size(VideoSizeStep),
    Download,
    OpenExternal,
    Fullscreen,
    Close,
}

impl VideoControl {
    fn id(self) -> &'static str {
        match self {
            Self::PlayPause => "video-play-pause",
            Self::Mute => "video-mute",
            Self::Size(VideoSizeStep::Smaller) => "video-size-down",
            Self::Size(VideoSizeStep::Reset) => "video-size-reset",
            Self::Size(VideoSizeStep::Larger) => "video-size-up",
            Self::Download => "video-download",
            Self::OpenExternal => "video-open-external",
            Self::Fullscreen => "video-fullscreen",
            Self::Close => "video-close",
        }
    }

    fn aria_label(self, player: &VideoPlayerUiState) -> &'static str {
        match self {
            Self::PlayPause if player.playing => "Pause",
            Self::PlayPause => "Play",
            Self::Mute if player.muted => "Unmute",
            Self::Mute => "Mute",
            Self::Size(VideoSizeStep::Smaller) => "Smaller video",
            Self::Size(VideoSizeStep::Reset) => "Reset video size",
            Self::Size(VideoSizeStep::Larger) => "Larger video",
            Self::Download => "Download video",
            Self::OpenExternal => "Open in external player",
            Self::Fullscreen if player.fullscreen => "Exit fullscreen",
            Self::Fullscreen => "Fullscreen",
            Self::Close => "Close video",
        }
    }

    /// `None` for the size pill, which shows its percentage instead.
    fn icon(self, player: &VideoPlayerUiState) -> Option<IconName> {
        let icon = match self {
            Self::PlayPause if player.playing => IconName::Pause,
            Self::PlayPause => IconName::Play,
            Self::Mute if player.muted => IconName::VolumeX,
            Self::Mute => IconName::Volume2,
            Self::Size(VideoSizeStep::Smaller) => IconName::ZoomOut,
            Self::Size(VideoSizeStep::Reset) => return None,
            Self::Size(VideoSizeStep::Larger) => IconName::ZoomIn,
            Self::Download => IconName::Download,
            Self::OpenExternal => IconName::ExternalLink,
            Self::Fullscreen if player.fullscreen => IconName::Minimize2,
            Self::Fullscreen => IconName::Maximize2,
            Self::Close => IconName::X,
        };
        Some(icon)
    }

    fn enabled(self, player: &VideoPlayerUiState, viewport: (f32, f32)) -> bool {
        match self {
            Self::Size(VideoSizeStep::Smaller) => player.can_shrink(),
            Self::Size(VideoSizeStep::Larger) => player.can_grow(viewport),
            _ => true,
        }
    }
}

/// One control bar button. Like the lightbox buttons it hides what is under it from the
/// mouse and keeps the click to itself.
fn video_control(
    control: VideoControl,
    player: &VideoPlayerUiState,
    viewport: (f32, f32),
    p: &ShadcnPalette,
    cx: &mut Context<PostboxShell>,
) -> AnyElement {
    let hover_bg = rgb(p.muted);
    let fg = lightbox_control_fg(control.enabled(player, viewport), p);
    let button = div()
        .id(control.id())
        .test_support()
        .aria_label(control.aria_label(player))
        .occlude()
        .h(px(VIDEO_BUTTON_PX))
        .min_w(px(VIDEO_BUTTON_PX))
        .flex_none()
        .rounded(px(RADIUS_CHIP_PX))
        .flex()
        .items_center()
        .justify_center()
        .text_color(rgb(fg))
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.run_video_control(control, window, cx);
        }));
    match control.icon(player) {
        Some(icon) => button.child(lightbox_icon(icon)).into_any_element(),
        None => button.px_2().child(player.size_label()).into_any_element(),
    }
}

/// "Saved to Downloads" and friends, floating over the bottom of the picture.
fn video_notice(text: String, text_px: f32) -> AnyElement {
    let chip = div()
        .id("video-notice")
        .test_support()
        .px_3()
        .py_1()
        .rounded(px(RADIUS_CHIP_PX))
        .bg(gpui_kit::hsla(0.0, 0.0, 0.0, 0.75))
        .text_size(px(text_px))
        .text_color(rgb(0xffffff))
        .child(text);
    div()
        .absolute()
        .left(px(0.0))
        .right(px(0.0))
        .bottom(px(12.0))
        .flex()
        .justify_center()
        .child(chip)
        .into_any_element()
}

fn viewport_size(window: &Window) -> (f32, f32) {
    let size = window.viewport_size();
    (f32::from(size.width), f32::from(size.height))
}

/// Local alias so this module does not need the fully-qualified chat key type everywhere.
use postbox_core::ChatKey;

/// Stand-in for `launch_with_os` in desktop tests: records what would have opened, so no
/// real photo viewer or video player starts on a CI runner.
#[cfg(all(test, feature = "desktop-test"))]
pub(crate) mod test_launcher {
    use super::ExternalMedia;
    use postbox_platform::PlatformError;
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    type Launches = Vec<(PathBuf, ExternalMedia)>;

    thread_local! {
        static LAUNCHED: RefCell<Launches> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn record(path: &Path, media: ExternalMedia) -> Result<(), PlatformError> {
        let entry = (path.to_path_buf(), media);
        LAUNCHED.with_borrow_mut(|launched| launched.push(entry));
        Ok(())
    }

    /// Everything recorded on this test thread so far, emptying the list.
    pub(crate) fn take() -> Launches {
        LAUNCHED.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_conversion_swaps_red_and_blue() {
        let frame = VideoFrame::new(1, 1, 0, vec![10, 20, 30, 255]).unwrap();
        let pixels = frame.rgba.as_ptr();
        let decoded = video_frame_to_decoded(frame).unwrap();
        assert_eq!(decoded.frames[0].bgra.as_ptr(), pixels);
        assert_eq!(decoded.frames[0].bgra, vec![30, 20, 10, 255]);
        assert_eq!(decoded.byte_size(), 4);
        assert!(
            video_frame_to_decoded(VideoFrame {
                width: 2,
                height: 2,
                pts_ms: 0,
                rgba: vec![0; 4],
            })
            .is_none()
        );
    }

    #[test]
    fn audio_clock_subtracts_padding_and_stays_monotonic_until_rebased() {
        let mut clock = AudioClock::default();
        assert_eq!(clock.played_position_ms(0), 0);
        clock.add_chunk(48_000, 2, 9_600);
        assert_eq!(clock.played_position_ms(9_600), 0);
        assert_eq!(clock.played_position_ms(8_832), 16);
        assert_eq!(
            clock.played_position_ms(8_880),
            16,
            "padding jitter cannot rewind"
        );
        assert_eq!(clock.played_position_ms(20_000), 16);
        clock.rebase(5);
        assert_eq!(clock.played_position_ms(0), 5);
        clock.add_chunk(48_000, 2, 960);
        assert_eq!(clock.played_position_ms(480), 15);
    }

    fn runtime() -> VideoRuntime {
        VideoRuntime {
            session: Box::new(postbox_platform::MockVideoSession::new(
                postbox_platform::MockVideoConfig {
                    width: 1,
                    height: 1,
                    ..postbox_platform::MockVideoConfig::default()
                },
            )),
            audio: None,
            clock: AudioClock::default(),
            pending_frame: None,
            pending_pcm: Vec::new(),
            pending_pcm_offset: 0,
            pending_sample_rate: 0,
            pending_channels: 0,
            audio_eof: false,
            video_eof: false,
            resident_key: None,
            msg_id: "vid1".into(),
        }
    }

    #[test]
    fn partial_audio_writes_keep_every_sample_until_the_next_tick() {
        let audio = postbox_platform::MockAudioBackend::new();
        audio.set_render_buffer_frames(480);
        let mut expected_session = runtime();
        let expected = expected_session
            .session
            .next_audio_chunk()
            .unwrap()
            .unwrap();
        let mut runtime = runtime();
        runtime.feed_audio(Some(&audio));
        assert_eq!(runtime.clock.frames_written, 480);
        assert_eq!(runtime.pending_pcm, expected.pcm_f32);
        assert_eq!(runtime.pending_pcm_offset, 960);
        assert_eq!(runtime.clock.played_position_ms(480), 0);

        // A full device accepts nothing and must not consume the remainder.
        runtime.feed_audio(Some(&audio));
        assert_eq!(runtime.clock.frames_written, 480);
        assert_eq!(runtime.pending_pcm_offset, 960);
        audio.advance_render_ms(10);
        runtime.feed_audio(Some(&audio));
        assert_eq!(runtime.clock.frames_written, 960);
        assert!(runtime.pending_pcm.is_empty());
        assert_eq!(runtime.pending_pcm_offset, 0);
        assert_eq!(audio.render_snapshots()[0].samples, expected.pcm_f32);
        assert_eq!(runtime.clock.played_position_ms(480), 10);
    }

    #[test]
    fn first_audio_pts_anchors_the_clock_without_rewinding_a_seek() {
        let audio = postbox_platform::MockAudioBackend::new();
        audio.set_render_buffer_frames(9_600);
        let mut runtime = runtime();
        runtime.session.seek_ms(1_000).unwrap();
        runtime.feed_audio(Some(&audio));
        assert_eq!(runtime.clock.played_position_ms(5_760), 1_000);
        runtime.seek(2_005, true);
        runtime.feed_audio(Some(&audio));
        // The mock's first post-seek chunk begins at 2_000, before the requested position.
        assert_eq!(runtime.clock.played_position_ms(5_760), 2_005);
    }

    #[test]
    fn catch_up_decoding_is_bounded_and_forced_frames_keep_one_lookahead() {
        let mut runtime = runtime();
        let frame = runtime.frame_for_position(1_000, false).unwrap();
        assert_eq!(frame.pts_ms, 7 * 41);
        assert!(runtime.pending_frame.is_none());
        assert!(!runtime.video_eof);

        runtime.seek(0, false);
        let frame = runtime.frame_for_position(0, true).unwrap();
        assert_eq!(frame.pts_ms, 0);
        assert_eq!(runtime.pending_frame.as_ref().unwrap().pts_ms, 41);
        assert!(runtime.frame_for_position(16, false).is_none());
        assert_eq!(runtime.pending_frame.as_ref().unwrap().pts_ms, 41);
        // A forced paused preview can show one future frame, but must retain the next one.
        assert_eq!(runtime.frame_for_position(16, true).unwrap().pts_ms, 41);
        assert_eq!(runtime.pending_frame.as_ref().unwrap().pts_ms, 82);
    }

    #[test]
    fn audio_decoding_is_bounded_even_with_an_instantly_consuming_sink() {
        let audio = postbox_platform::MockAudioBackend::new();
        let mut runtime = runtime();
        runtime.feed_audio(Some(&audio));
        assert_eq!(
            runtime.clock.frames_written,
            MAX_AUDIO_CHUNKS_PER_TICK as u64 * 960
        );
        assert!(runtime.pending_pcm.is_empty());
    }

    #[test]
    fn texture_keys_are_prefix_scoped() {
        let key = video_thumb_tex_key("chat", "m1", std::path::Path::new("/tmp/t.png"));
        assert!(key.starts_with(VIDEO_THUMB_KEY_PREFIX));
        assert!(key.contains("chat:m1"));
        let play = video_player_tex_key("m1", 1_000);
        assert!(player_key_is_fresh(&play));
        assert_eq!(play, "videoplayer:m1:1000");
    }

    fn player_key_is_fresh(key: &str) -> bool {
        key.starts_with(VIDEO_PLAYER_KEY_PREFIX)
    }

    use postbox_media::video::VideoThumbMeta;
    use postbox_platform::{AudioBackend, VideoBackend};

    #[test]
    fn thumb_ready_helpers_are_exposed_to_the_bubble() {
        let thumb = VideoThumbReady {
            path: PathBuf::from("/tmp/t.png"),
            width: 420,
            height: 236,
            duration_ms: 65_000,
            hardware_accelerated: true,
            has_audio: true,
        };
        assert_eq!(thumb.duration_label(), "1:05");
        let _ = VideoThumbMeta {
            width: 420,
            height: 236,
            duration_ms: 65_000,
            hardware_accelerated: true,
            has_audio: Some(true),
        };
        let _ = std::mem::size_of::<Arc<dyn VideoBackend>>();
        let _ = std::mem::size_of::<Arc<dyn AudioBackend>>();
    }
}

#[cfg(all(test, feature = "desktop-test"))]
mod desktop_tests {
    use super::*;
    use crate::viewmodel::PostboxLaunchContext;
    use gpui_kit::base::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext, WindowHandle};
    use postbox_core::{
        Account, Chat, ChatKey, FontScale, MediaKind, Message, Provider, ReadStatus, ThemeChoice,
    };
    use postbox_keymap::Keymap;
    use postbox_media::VideoThumbnailCache;
    use postbox_media::drain::media_cache_key;
    use postbox_platform::{
        MockAudioBackend, MockVideoBackend, MockVideoConfig, PlatformError, VideoAudioChunk,
        VideoMetadata,
    };
    use postbox_store::{MediaCacheEntry, Store};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const VIDEO_SHA: &str = "aabbccdd11223344";

    fn unique_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let dir = std::env::temp_dir().join(format!(
            "postbox-m6-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn video_message(chat: &ChatKey) -> Message {
        Message {
            chat: chat.clone(),
            msg_id: "vid1".into(),
            sender_id: "alice".into(),
            sender_name: "Alice".into(),
            from_me: false,
            ts: "2025-01-15T12:00:00Z".into(),
            body: String::new(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind: Some(MediaKind::Video),
            mime_type: Some("video/mp4".into()),
            filename: Some("clip.mp4".into()),
            file_size: Some(4_096),
            reactions: vec![],
            read_status: ReadStatus::Read,
            deleted: false,
        }
    }

    struct Harness {
        handle: WindowHandle<Root>,
        shell: gpui_kit::Entity<PostboxShell>,
        chat: ChatKey,
        mock: MockVideoBackend,
        audio: Arc<MockAudioBackend>,
        data_dir: PathBuf,
        video_path: PathBuf,
    }

    fn open_harness(cx: &mut TestAppContext) -> Harness {
        open_harness_with(
            cx,
            MockVideoConfig {
                width: 1280,
                height: 720,
                duration_ms: 60_000,
                ..MockVideoConfig::default()
            },
        )
    }

    fn open_harness_with(cx: &mut TestAppContext, video_config: MockVideoConfig) -> Harness {
        open_harness_for(cx, video_config, MediaKind::Video)
    }

    fn open_harness_for(
        cx: &mut TestAppContext,
        video_config: MockVideoConfig,
        media_kind: MediaKind,
    ) -> Harness {
        let data_dir = unique_dir("shell");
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
        let chat = Chat {
            key: ChatKey::new(Provider::Whatsapp, "main", "alice@s.whatsapp.net"),
            title: "Alice".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: "2025-01-15T12:00:00Z".into(),
            last_msg_preview: "clip".into(),
            avatar_hash: None,
        };
        store.upsert_chat(&chat, 100).unwrap();
        let mut message = video_message(&chat.key);
        message.media_kind = Some(media_kind);
        store.upsert_message(&message).unwrap();
        // A second chat proves that switching chats stops the player and drops its frame.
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
        store
            .upsert_chat(
                &Chat {
                    key: ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob"),
                    title: "Bob".into(),
                    is_group: false,
                    archived_local: false,
                    archived_remote: false,
                    pinned: false,
                    unread_count: 0,
                    last_msg_ts: "2025-01-15T11:00:00Z".into(),
                    last_msg_preview: "hi".into(),
                    avatar_hash: None,
                },
                90,
            )
            .unwrap();

        // The video file itself is content-addressed in the Hub media cache, exactly as a real
        // auto-download leaves it (path + sha256 row).
        let video_path = data_dir.join("hub-media").join("clip.mp4");
        std::fs::create_dir_all(video_path.parent().unwrap()).unwrap();
        std::fs::write(&video_path, b"fake-mp4-bytes").unwrap();
        store
            .upsert_media_cache(&MediaCacheEntry {
                cache_key: media_cache_key(&chat.key, "vid1"),
                sha256: VIDEO_SHA.into(),
                rel_path: "clip.mp4".into(),
                mime_type: "video/mp4".into(),
                byte_size: 14,
                last_accessed_at: postbox_media::age::now_unix_secs(),
            })
            .unwrap();

        let mock = MockVideoBackend::with_config(video_config);
        let audio = Arc::new(MockAudioBackend::new());
        audio.set_render_buffer_frames(9_600);
        let launch_ctx = PostboxLaunchContext {
            store,
            keymap: Keymap::postbox_defaults(),
            version: "0.1.0".into(),
            started_at: std::time::Instant::now(),
            hub_status: crate::sync_bridge::HubConnectionStatus::NotConfigured {
                missing_url: true,
                missing_token: true,
                configured_url: None,
                detail: None,
            },
            sync_bridge: None,
            data_dir: data_dir.clone(),
            giphy_key_available: false,
            deepgram_key_available: false,
            llm_format_key_available: false,
            memory_platform: None,
            video_backend: Some(Arc::new(mock.clone())),
            audio_backend: Some(audio.clone()),
            video_thumb_cache: Some(VideoThumbnailCache::new(data_dir.join("hub-media"))),
            startup_link: None,
            last_exit_record: None,
            os_integration: false,
            release_source: None,
            restore_window: None,
        };

        let keymap = launch_ctx.keymap.clone();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::desktop::register_bundled_fonts(cx);
            crate::desktop::bind_postbox_keys(cx, &keymap);
            crate::desktop::apply_postbox_theme(cx, ThemeChoice::ZincDark, FontScale::default());
        });
        let (handle, shell) = cx.update(|cx| {
            let bounds = gpui_kit::Bounds {
                origin: gpui_kit::Point::default(),
                size: gpui_kit::size(px(1200.0), px(800.0)),
            };
            let (window, shell) = gpui_kit::open_window(
                gpui_kit::WindowOptions {
                    window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| PostboxShell::new(launch_ctx, window, cx)),
            )
            .expect("open Postbox test window");
            (window.downcast::<Root>().expect("Base Root"), shell)
        });

        // Register the downloaded video path exactly like `SyncEvent::MediaDownloaded` does.
        let chat_key = chat.key.clone();
        let video_for_vm = video_path.clone();
        cx.update_window(handle.into(), |_, window, cx| {
            shell.update(cx, |this, cx| {
                this.vm
                    .m3
                    .media_paths
                    .insert((chat_key.clone(), "vid1".into()), video_for_vm);
                this.sync_after_vm_change(window, cx);
            });
            window.activate_window();
        })
        .unwrap();
        cx.run_until_parked();

        Harness {
            handle,
            shell,
            chat: chat.key.clone(),
            mock,
            audio,
            data_dir,
            video_path,
        }
    }

    fn video_bubble_id_in(window: &mut gpui_kit::Window) -> Option<String> {
        (0..8).find_map(|ix| {
            let id = format!("msg-video-{ix}");
            window.try_find(id.clone()).map(|_| id)
        })
    }

    fn video_bubble_id(cx: &mut TestAppContext, h: &Harness) -> Option<String> {
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            (0..8).find_map(|ix| {
                let id = format!("msg-video-{ix}");
                window.try_find(id.clone()).map(|_| id)
            })
        })
        .unwrap()
    }

    fn loop_is_painted(window: &mut gpui_kit::Window) -> bool {
        (0..8).any(|ix| window.try_find(format!("msg-video-loop-{ix}")).is_some())
    }

    #[gpui_kit::test]
    fn gifs_and_short_silent_videos_loop_in_place_without_a_badge(cx: &mut TestAppContext) {
        for media_kind in [MediaKind::Gif, MediaKind::Video] {
            let config = MockVideoConfig {
                width: 320,
                height: 180,
                duration_ms: 2_000,
                has_audio: false,
                ..MockVideoConfig::default()
            };
            let h = open_harness_for(cx, config, media_kind);
            let key = video_loop_tex_key(&h.chat.id, "vid1", &h.video_path);
            cx.update(|cx| {
                let shell = h.shell.read(cx);
                let entry = shell.gpu_textures.peek(&key).expect("decoded loop");
                assert!(entry.is_animated);
                assert!(shell.has_visible_animated_gif());
            });
            cx.update_window(h.handle.into(), |_, window, cx| {
                window.render_frame(cx);
                assert!(loop_is_painted(window));
                assert!(window.try_find("video-play-badge").is_none());
            })
            .unwrap();

            // More photos than the texture budget holds must not push the loop out.
            cx.update_window(h.handle.into(), |_, window, cx| {
                h.shell.update(cx, |this, cx| {
                    let frame = VideoFrame::new(420, 250, 0, vec![0; 420 * 250 * 4]).unwrap();
                    let photo = video_frame_to_decoded(frame).unwrap();
                    for ix in 0..45 {
                        let photo_key = format!("{INLINE_MEDIA_KEY_PREFIX}filler:{ix}");
                        this.gpu_textures
                            .ensure_decoded_inserted(&photo_key, &photo, window, cx);
                    }
                    assert!(this.gpu_textures.peek(&key).is_some());
                });
            })
            .unwrap();

            // The full player takes the texture budget; closing it brings the loop back.
            cx.update_window(h.handle.into(), |_, window, cx| {
                h.shell.update(cx, |this, cx| {
                    assert!(this.open_video_player_for("vid1", window, cx));
                    assert!(this.gpu_textures.peek(&key).is_none());
                    assert!(this.close_video_player_ui(window, cx));
                });
            })
            .unwrap();
            cx.run_until_parked();
            cx.update(|cx| assert!(h.shell.read(cx).gpu_textures.peek(&key).is_some()));

            // Leaving the chat drops the loop.
            cx.update_window(h.handle.into(), |_, window, cx| {
                h.shell.update(cx, |this, cx| {
                    let bob = ChatKey::new(Provider::Slack, "T1", "slack:T1:C-bob");
                    this.vm.select_chat_key(&bob);
                    this.sync_after_vm_change(window, cx);
                });
            })
            .unwrap();
            cx.run_until_parked();
            cx.update(|cx| {
                let shell = h.shell.read(cx);
                assert!(shell.gpu_textures.peek(&key).is_none());
                assert!(shell.inline_video_loops.is_empty());
            });
            let _ = std::fs::remove_dir_all(&h.data_dir);
        }
    }

    #[gpui_kit::test]
    fn video_thumbnail_is_extracted_once_cached_and_painted_with_badge(cx: &mut TestAppContext) {
        let h = open_harness(cx);
        // The first refresh extracts and caches the thumbnail.
        cx.update(|cx| {
            let state = h
                .shell
                .read(cx)
                .vm
                .video_thumb_state(&h.chat, "vid1")
                .cloned();
            assert!(
                matches!(state, Some(crate::m6::VideoThumbState::Ready(_))),
                "thumbnail must be ready after extraction, got {state:?}"
            );
        });
        assert_eq!(h.mock.extract_count(), 1, "one extraction, never more");
        let thumb_path = cx.update(|cx| {
            match h
                .shell
                .read(cx)
                .vm
                .video_thumb_state(&h.chat, "vid1")
                .cloned()
            {
                Some(crate::m6::VideoThumbState::Ready(thumb)) => Some(thumb.path),
                _ => None,
            }
        });
        let thumb_path = thumb_path.expect("ready thumbnail");
        assert!(thumb_path.is_file(), "cached PNG must exist on disk");
        assert!(
            thumb_path.starts_with(h.data_dir.join("hub-media")),
            "thumbnail lives in the content-addressed media cache"
        );

        // Reopening the chat / re-rendering never re-extracts (disk cache hit).
        let video_path = h.video_path.clone();
        let chat_key = h.chat.clone();
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                this.vm
                    .m3
                    .media_paths
                    .insert((chat_key, "vid1".into()), video_path);
                this.sync_after_vm_change(window, cx);
                this.refresh_visible_gpu_textures(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            h.mock.extract_count(),
            1,
            "cache hit must skip re-extraction"
        );

        // And the bubble paints the thumbnail with its play badge + duration chip.
        let id = video_bubble_id(cx, &h);
        assert!(id.is_some(), "video bubble must render");
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("video-play-badge").is_some());
            assert!(window.try_find("video-duration-chip").is_some());
            assert!(!loop_is_painted(window), "a clip with sound never loops");
        })
        .unwrap();
        cx.update(|cx| {
            let shell = h.shell.read(cx);
            assert!(shell.inline_video_loops.is_empty());
            assert!(!shell.has_visible_animated_gif());
        });

        let _ = std::fs::remove_dir_all(&h.data_dir);
    }

    #[gpui_kit::test]
    fn double_click_opens_player_and_f11_escape_space_mute_scrub_all_work(cx: &mut TestAppContext) {
        let h = open_harness(cx);
        let id = video_bubble_id(cx, &h).expect("video bubble");
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.double_click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let player = h.shell.read(cx).vm.video_player().cloned();
            assert!(player.is_some(), "double-click must open the inline player");
            let player = player.unwrap();
            assert!(player.playing);
            assert_eq!(player.duration_ms, 60_000);
            assert!(
                player.hardware_accelerated,
                "mock reports Arc hardware decode"
            );
            assert!(player.frame_bytes > 0, "the first frame is presented");
        });
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("video-player-overlay").is_some());
            assert!(window.try_find("video-clock").is_some());
            assert!(window.try_find("video-hw-badge").is_some());
            assert!(window.try_find("video-scrub-seg-0").is_some());
        })
        .unwrap();

        // The `16 ms` presentation timer is armed only while playing.
        cx.update(|cx| assert!(h.shell.read(cx).video_timer_task.is_some()));

        // F11 toggles fullscreen; Esc exits fullscreen first and only closes on the second press.
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.press("f11", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(h.shell.read(cx).vm.video_player().unwrap().fullscreen);
        });
        assert!(os_fullscreen(cx, &h), "F11 fullscreens the window");
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let player = h.shell.read(cx).vm.video_player().cloned();
            assert!(player.is_some(), "Esc must exit fullscreen before closing");
            assert!(!player.unwrap().fullscreen);
        });
        assert!(!os_fullscreen(cx, &h), "Esc restores the window");
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(h.shell.read(cx).vm.video_player().is_none());
            assert!(h.shell.read(cx).video_runtime.is_none(), "decoder released");
            assert!(h.shell.read(cx).video_timer_task.is_none());
        });

        let _ = std::fs::remove_dir_all(&h.data_dir);
    }

    fn os_fullscreen(cx: &mut TestAppContext, h: &Harness) -> bool {
        cx.update_window(h.handle.into(), |_, window, _| window.is_fullscreen())
            .unwrap()
    }

    fn player(cx: &mut TestAppContext, h: &Harness) -> crate::m6::VideoPlayerUiState {
        cx.update(|cx| h.shell.read(cx).vm.video_player().cloned())
            .expect("player open")
    }

    /// Renders and returns the height of the picture area and whether `id` is on screen.
    fn surface_height(cx: &mut TestAppContext, h: &Harness, id: &'static str) -> (f32, bool) {
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let surface = window.find("video-surface").bounds();
            (
                f32::from(surface.size.height),
                window.try_find(id).is_some(),
            )
        })
        .unwrap()
    }

    fn press(cx: &mut TestAppContext, h: &Harness, key: &str) {
        cx.update_window(h.handle.into(), |_, window, cx| window.press(key, cx))
            .unwrap();
        cx.run_until_parked();
    }

    fn click(cx: &mut TestAppContext, h: &Harness, id: &'static str) {
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// PORU-52: the player grows and shrinks, goes truly fullscreen, saves to Downloads and
    /// opens in the external player, all from its own control bar and keys.
    #[gpui_kit::test]
    fn control_bar_resizes_fullscreens_downloads_and_opens_externally(cx: &mut TestAppContext) {
        let h = open_harness(cx);
        let downloads = h.data_dir.join("Downloads");
        let downloads_dir = downloads.clone();
        let _ = test_launcher::take();
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                this.external_launcher = test_launcher::record;
                this.vm.m3.downloads_dir = downloads_dir;
                assert!(this.open_video_player_for("vid1", window, cx));
            });
            window.render_frame(cx);
            for (id, label) in [
                ("video-play-pause", "Pause"),
                ("video-mute", "Mute"),
                ("video-size-down", "Smaller video"),
                ("video-size-reset", "Reset video size"),
                ("video-size-up", "Larger video"),
                ("video-download", "Download video"),
                ("video-open-external", "Open in external player"),
                ("video-fullscreen", "Fullscreen"),
                ("video-close", "Close video"),
            ] {
                assert_eq!(window.find(id).label(), Some(label), "{id}");
            }
        })
        .unwrap();
        cx.run_until_parked();
        // 1280x720 in the 1200x800 window: 420 px tall at 100%.
        assert_eq!(surface_height(cx, &h, "video-size-up"), (420.0, true));

        // `=` and `+` grow, `-` shrinks, `0` resets, in 25% steps.
        for (key, pct, height) in [("=", 125, 525.0), ("-", 100, 420.0), ("-", 75, 315.0)] {
            press(cx, &h, key);
            assert_eq!(player(cx, &h).size_pct, pct, "after {key}");
            let (shown_h, _) = surface_height(cx, &h, "video-size-up");
            assert_eq!(shown_h, height, "after {key}");
        }
        press(cx, &h, "0");
        assert_eq!(player(cx, &h).size_pct, 100);
        click(cx, &h, "video-size-up");
        assert_eq!(player(cx, &h).size_pct, 125);

        // `F` fills the whole window above the bar and puts the window in fullscreen.
        press(cx, &h, "f");
        assert!(player(cx, &h).fullscreen);
        assert!(os_fullscreen(cx, &h));
        assert_eq!(surface_height(cx, &h, "video-size-up"), (736.0, false));
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let overlay = window.find("video-player-overlay").bounds();
            assert_eq!(overlay.size, gpui_kit::size(px(1200.0), px(800.0)));
            let fullscreen = window.find("video-fullscreen");
            assert_eq!(fullscreen.label(), Some("Exit fullscreen"));
        })
        .unwrap();

        // The fullscreen button leaves fullscreen without closing the player.
        click(cx, &h, "video-fullscreen");
        assert!(!player(cx, &h).fullscreen);
        assert!(!os_fullscreen(cx, &h));
        assert_eq!(surface_height(cx, &h, "video-size-up"), (525.0, true));

        // A double-click on the picture toggles fullscreen; Esc comes back.
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.double_click("video-surface", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(player(cx, &h).fullscreen);
        assert!(os_fullscreen(cx, &h));
        press(cx, &h, "escape");
        assert!(!player(cx, &h).fullscreen);
        assert!(!os_fullscreen(cx, &h));

        // Download saves the original file and says so over the picture.
        click(cx, &h, "video-download");
        let saved = std::fs::read(downloads.join("clip.mp4")).unwrap();
        assert_eq!(saved, b"fake-mp4-bytes");
        let notice = player(cx, &h).notice;
        assert_eq!(notice.as_deref(), Some("Saved to Downloads"));
        assert!(surface_height(cx, &h, "video-notice").1);

        // Open externally pauses the inline copy and its sound, then hands the file over.
        assert!(player(cx, &h).playing);
        click(cx, &h, "video-open-external");
        let after = player(cx, &h);
        assert!(!after.playing, "the inline copy pauses");
        let notice = after.notice.unwrap_or_default();
        assert_eq!(notice, "Opened in your video player");
        let launched = test_launcher::take();
        assert_eq!(launched, [(h.video_path.clone(), ExternalMedia::Video)]);
        assert!(h.audio.render_snapshots().iter().any(|s| s.paused));

        // Closing from fullscreen also gives the window back.
        press(cx, &h, "f");
        assert!(os_fullscreen(cx, &h));
        click(cx, &h, "video-close");
        cx.update(|cx| {
            let shell = h.shell.read(cx);
            assert!(shell.vm.video_player().is_none());
            assert!(!shell.video_entered_os_fullscreen);
        });
        assert!(!os_fullscreen(cx, &h));
        std::fs::remove_dir_all(&h.data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn a_window_the_user_made_fullscreen_stays_fullscreen(cx: &mut TestAppContext) {
        let h = open_harness(cx);
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.toggle_fullscreen();
            h.shell.update(cx, |this, cx| {
                assert!(this.open_video_player_for("vid1", window, cx));
                assert!(this.toggle_video_fullscreen_ui(window, cx));
                assert!(!this.video_entered_os_fullscreen);
                assert!(this.handle_video_escape(window, cx));
                assert!(this.vm.video_player_is_open());
                this.close_video_player_ui(window, cx);
            });
            assert!(window.is_fullscreen(), "the user's fullscreen stays");
        })
        .unwrap();
        std::fs::remove_dir_all(&h.data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn space_pause_mute_and_scrubber_drive_the_shared_state(cx: &mut TestAppContext) {
        let h = open_harness(cx);
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                this.open_video_player_for("vid1", window, cx)
            });
        })
        .unwrap();
        cx.run_until_parked();

        // Space pauses, then resumes.
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.press("space", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(!h.shell.read(cx).vm.video_player().unwrap().playing);
            assert!(h.shell.read(cx).video_timer_task.is_none());
        });
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.press("space", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert!(h.shell.read(cx).vm.video_player().unwrap().playing));

        // The scrubber seeks to a fraction of the clip (last segment ~= 97.5%).
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("video-scrub-seg-19", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let player = h.shell.read(cx).vm.video_player().unwrap();
            assert!(
                player.position_ms >= 55_000,
                "scrubber seek landed at {} ms",
                player.position_ms
            );
        });

        // Mute flips the badge/clock source and pauses the WASAPI render stream.
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("video-mute", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(h.shell.read(cx).vm.video_player().unwrap().muted);
            let snapshots = h.audio.render_snapshots();
            assert!(!snapshots.is_empty(), "audio render stream was opened");
            assert!(
                snapshots.iter().any(|s| s.paused),
                "muting pauses the stream"
            );
        });

        let _ = std::fs::remove_dir_all(&h.data_dir);
    }

    #[gpui_kit::test]
    fn silent_and_muted_timer_ticks_do_not_jump_to_eof(cx: &mut TestAppContext) {
        for has_audio in [false, true] {
            let h = open_harness_with(
                cx,
                MockVideoConfig {
                    width: 32,
                    height: 24,
                    duration_ms: 60_000,
                    has_audio,
                    ..MockVideoConfig::default()
                },
            );
            cx.update_window(h.handle.into(), |_, window, cx| {
                h.shell.update(cx, |this, cx| {
                    assert!(this.open_video_player_for("vid1", window, cx));
                    if has_audio {
                        this.toggle_video_mute_ui(cx);
                    }
                    this.started_at -= Duration::from_millis(VIDEO_PLAYER_TICK_MS);
                });
            })
            .unwrap();
            cx.run_until_parked();
            cx.background_executor
                .advance_clock(Duration::from_millis(VIDEO_PLAYER_TICK_MS));
            cx.run_until_parked();
            cx.update_window(h.handle.into(), |_, window, cx| {
                h.shell.update(cx, |this, cx| {
                    let player = this.vm.video_player().unwrap();
                    assert!(player.playing);
                    assert!(!player.is_at_end());
                    assert!(player.position_ms >= VIDEO_PLAYER_TICK_MS);
                    assert!(player.position_ms < 5_000);
                    assert!(player.frames_presented >= 1);
                    assert!(player.frame_pts_ms <= player.position_ms);
                    this.close_video_player_ui(window, cx);
                });
            })
            .unwrap();
            std::fs::remove_dir_all(&h.data_dir).unwrap();
        }
    }

    #[gpui_kit::test]
    fn buffered_audio_clock_advances_only_as_the_device_plays(cx: &mut TestAppContext) {
        let h = open_harness_with(
            cx,
            MockVideoConfig {
                width: 1,
                height: 1,
                ..MockVideoConfig::default()
            },
        );
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                assert!(this.open_video_player_for("vid1", window, cx));
                let start = this.now_ms();
                assert_eq!(this.vm.video_player().unwrap().position_ms, 0);
                assert_eq!(h.audio.render_snapshots()[0].padding_frames, 5_760);
                for step in 1..=10 {
                    h.audio.advance_render_ms(16);
                    this.pump_video_player(start + step * 16, false, window, cx);
                    let player = this.vm.video_player().unwrap();
                    assert_eq!(player.position_ms, step * 16);
                    let snapshot = &h.audio.render_snapshots()[0];
                    assert!(snapshot.padding_frames >= 5_760);
                    assert!(snapshot.padding_frames < 6_720);
                    assert_eq!(
                        snapshot.samples.len() / 2 - snapshot.padding_frames,
                        step as usize * 768,
                    );
                }
                this.close_video_player_ui(window, cx);
            });
        })
        .unwrap();
        std::fs::remove_dir_all(&h.data_dir).unwrap();
    }

    struct ThirtyFpsSession {
        next: usize,
        reads: Arc<AtomicUsize>,
    }

    impl VideoPlaybackSession for ThirtyFpsSession {
        fn metadata(&self) -> VideoMetadata {
            VideoMetadata {
                width: 1,
                height: 1,
                duration_ms: 150,
                has_audio: false,
                hardware_accelerated: false,
            }
        }

        fn next_video_frame(&mut self) -> Result<Option<VideoFrame>, PlatformError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let pts = [0, 33, 66, 100].get(self.next).copied();
            self.next += 1;
            Ok(pts.and_then(|pts| VideoFrame::new(1, 1, pts, vec![0, 0, 0, 255])))
        }

        fn next_audio_chunk(&mut self) -> Result<Option<VideoAudioChunk>, PlatformError> {
            Ok(None)
        }

        fn seek_ms(&mut self, pts_ms: u64) -> Result<u64, PlatformError> {
            self.next = 0;
            Ok(pts_ms)
        }

        fn close(&mut self) {}
    }

    #[gpui_kit::test]
    fn thirty_fps_frames_wait_for_their_pts_without_decode_or_upload(cx: &mut TestAppContext) {
        let h = open_harness_with(
            cx,
            MockVideoConfig {
                width: 1,
                height: 1,
                has_audio: false,
                ..MockVideoConfig::default()
            },
        );
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                assert!(this.open_video_player_for("vid1", window, cx));
                let reads = Arc::new(AtomicUsize::new(0));
                let runtime = this.video_runtime.as_mut().unwrap();
                runtime.session = Box::new(ThirtyFpsSession {
                    next: 0,
                    reads: reads.clone(),
                });
                runtime.pending_frame = None;
                let start = this.now_ms();
                this.vm.tick_video_player(start);
                this.vm.seek_video_to_ms(0);
                this.pump_video_player(start, true, window, cx);
                assert_eq!(reads.load(Ordering::Relaxed), 2);
                let mut presentations = this.vm.video_player().unwrap().frames_presented;
                for (tick, expected_pts, expected_reads) in [
                    (16, 0, 2),
                    (32, 0, 2),
                    (33, 33, 3),
                    (48, 33, 3),
                    (64, 33, 3),
                    (66, 66, 4),
                    (80, 66, 4),
                    (96, 66, 4),
                ] {
                    let before = this.vm.video_player().unwrap().frame_pts_ms;
                    this.pump_video_player(start + tick, false, window, cx);
                    let player = this.vm.video_player().unwrap();
                    assert_eq!(player.frame_pts_ms, expected_pts);
                    assert_eq!(reads.load(Ordering::Relaxed), expected_reads);
                    if before != expected_pts {
                        presentations += 1;
                    }
                    assert_eq!(player.frames_presented, presentations);
                    let key = this
                        .video_runtime
                        .as_ref()
                        .unwrap()
                        .resident_key
                        .as_ref()
                        .unwrap();
                    assert_eq!(key, &video_player_tex_key("vid1", expected_pts));
                    assert!(this.gpu_textures.peek(key).is_some());
                }
                assert_eq!(
                    this.video_runtime
                        .as_ref()
                        .unwrap()
                        .pending_frame
                        .as_ref()
                        .unwrap()
                        .pts_ms,
                    100,
                );
                this.close_video_player_ui(window, cx);
            });
        })
        .unwrap();
        std::fs::remove_dir_all(&h.data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn eof_drains_audio_stops_the_timer_and_play_rewinds_the_decoder(cx: &mut TestAppContext) {
        let h = open_harness_with(
            cx,
            MockVideoConfig {
                width: 1,
                height: 1,
                duration_ms: 60,
                ..MockVideoConfig::default()
            },
        );
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                assert!(this.open_video_player_for("vid1", window, cx));
                let start = this.now_ms();
                for tick in [16, 32, 48] {
                    h.audio.advance_render_ms(16);
                    this.pump_video_player(start + tick, false, window, cx);
                    assert!(this.vm.video_player().unwrap().playing);
                }
                let runtime = this.video_runtime.as_ref().unwrap();
                assert!(runtime.video_eof);
                assert!(runtime.audio_eof);
                assert!(h.audio.render_snapshots()[0].padding_frames > 0);
                h.audio.advance_render_ms(16);
                this.pump_video_player(start + 64, false, window, cx);
                let player = this.vm.video_player().unwrap();
                assert!(!player.playing);
                assert!(player.is_at_end());
                assert!(this.video_timer_task.is_none());
                assert!(h.audio.render_snapshots()[0].paused);

                assert!(this.toggle_video_play_pause_ui(window, cx));
                let player = this.vm.video_player().unwrap();
                assert!(player.playing);
                assert_eq!(player.position_ms, 0);
                let runtime = this.video_runtime.as_ref().unwrap();
                assert!(!runtime.video_eof);
                assert!(!runtime.audio_eof);
                assert!(runtime.pending_pcm.is_empty());
                assert!(runtime.pending_frame.is_none());
                assert_eq!(runtime.clock.frames_written, 0);
                assert_eq!(h.audio.render_snapshots()[0].reset_count, 1);
                let now = this.now_ms();
                this.pump_video_player(now, false, window, cx);
                assert_eq!(this.vm.video_player().unwrap().frame_pts_ms, 0);
                assert!(this.video_timer_task.is_some());
                this.close_video_player_ui(window, cx);
            });
        })
        .unwrap();
        std::fs::remove_dir_all(&h.data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn paused_scrub_presents_the_target_frame_without_buffering(cx: &mut TestAppContext) {
        let h = open_harness(cx);
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                assert!(this.open_video_player_for("vid1", window, cx));
                this.toggle_video_play_pause_ui(window, cx);
                let before = this.vm.video_player().unwrap().frames_presented;
                let now = this.now_ms();
                this.seek_video_fraction_ui(0.5, now, window, cx);
                let player = this.vm.video_player().unwrap();
                assert!(!player.playing);
                assert_eq!(player.position_ms, 30_000);
                let frame_interval_ms = 1_000 / postbox_platform::video::MOCK_FPS;
                assert!(player.frame_pts_ms <= 30_000);
                assert!(30_000 - player.frame_pts_ms < frame_interval_ms);
                assert!(player.frames_presented > before);
                let key = this
                    .video_runtime
                    .as_ref()
                    .unwrap()
                    .resident_key
                    .as_ref()
                    .unwrap();
                assert_eq!(key, &video_player_tex_key("vid1", player.frame_pts_ms));
                assert!(this.gpu_textures.peek(key).is_some());
                assert!(this.video_timer_task.is_none());
                let snapshots = h.audio.render_snapshots();
                assert!(
                    snapshots[0].paused,
                    "paused seek must pause WASAPI after reset"
                );
                assert_eq!(snapshots[0].reset_count, 1);
                assert_eq!(snapshots[0].padding_frames, 0);
            });
            window.render_frame(cx);
            assert!(window.try_find("video-player-frame-placeholder").is_none());
        })
        .unwrap();
        std::fs::remove_dir_all(&h.data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn unmuting_while_paused_clears_stale_decode_state_and_keeps_audio_paused(
        cx: &mut TestAppContext,
    ) {
        let h = open_harness(cx);
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                assert!(this.open_video_player_for("vid1", window, cx));
                assert!(this.toggle_video_play_pause_ui(window, cx));
                assert!(this.toggle_video_mute_ui(cx));
                let position = this.vm.video_player().unwrap().position_ms;
                let runtime = this.video_runtime.as_mut().unwrap();
                runtime.pending_pcm = vec![0.1; 8];
                runtime.pending_pcm_offset = 2;
                runtime.audio_eof = true;
                runtime.video_eof = true;
                assert!(runtime.pending_frame.is_some());
                assert!(this.toggle_video_mute_ui(cx));
                let runtime = this.video_runtime.as_ref().unwrap();
                assert!(runtime.pending_pcm.is_empty());
                assert_eq!(runtime.pending_pcm_offset, 0);
                assert!(runtime.pending_frame.is_none());
                assert!(!runtime.audio_eof);
                assert!(!runtime.video_eof);
                assert_eq!(runtime.clock.base_ms, position);
                assert_eq!(runtime.clock.frames_written, 0);
                assert!(!this.vm.video_player().unwrap().playing);
                assert!(h.audio.render_snapshots()[0].paused);
                assert_eq!(h.audio.render_snapshots()[0].padding_frames, 0);
                assert!(this.video_timer_task.is_none());
                this.close_video_player_ui(window, cx);
            });
        })
        .unwrap();
        std::fs::remove_dir_all(&h.data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn closing_and_dismissing_video_restore_message_focus(cx: &mut TestAppContext) {
        let h = open_harness(cx);
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                for dismiss in [false, true] {
                    assert!(this.open_video_player_for("vid1", window, cx));
                    assert_eq!(this.vm.focus(), crate::viewmodel::FocusTarget::VideoPlayer);
                    if dismiss {
                        this.vm.dismiss_all_modals();
                        this.sync_after_vm_change(window, cx);
                    } else {
                        this.close_video_player_ui(window, cx);
                    }
                    assert!(!this.vm.video_player_is_open());
                    assert_eq!(this.vm.focus(), crate::viewmodel::FocusTarget::MessageList);
                    assert!(this.video_runtime.is_none());
                    assert!(this.video_timer_task.is_none());
                }
            });
        })
        .unwrap();
        std::fs::remove_dir_all(&h.data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn refocus_reloads_video_thumbnail_after_idle_trim(cx: &mut TestAppContext) {
        let h = open_harness(cx);
        let key = cx
            .update_window(h.handle.into(), |_, window, cx| {
                h.shell.update(cx, |this, cx| {
                    let Some(crate::m6::VideoThumbState::Ready(thumb)) =
                        this.vm.video_thumb_state(&h.chat, "vid1")
                    else {
                        panic!("cached thumbnail must be ready");
                    };
                    let key = video_thumb_tex_key(&h.chat.id, "vid1", &thumb.path);
                    let decoded = postbox_media::decode::decode_file_sync(
                        &thumb.path,
                        PREVIEW_MAX_W,
                        PREVIEW_MAX_H,
                        false,
                    )
                    .unwrap();
                    this.gpu_textures
                        .ensure_decoded_inserted(&key, &decoded, window, cx);
                    assert!(this.gpu_textures.peek(&key).is_some());
                    key
                })
            })
            .unwrap();
        let mut visual = gpui_kit::VisualTestContext::from_window(h.handle.into(), cx);
        visual.deactivate_window();
        cx.run_until_parked();
        cx.update(|cx| assert!(h.shell.read(cx).gpu_textures.peek(&key).is_none()));
        cx.update_window(h.handle.into(), |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert!(h.shell.read(cx).gpu_textures.peek(&key).is_some()));
        assert_eq!(h.mock.extract_count(), 1);
        std::fs::remove_dir_all(&h.data_dir).unwrap();
    }

    #[gpui_kit::test]
    fn audio_clock_drives_presentation_and_occlusion_pauses_playback(cx: &mut TestAppContext) {
        let h = open_harness(cx);
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                this.open_video_player_for("vid1", window, cx)
            });
        })
        .unwrap();
        cx.run_until_parked();

        // Pump a few ticks: PCM reaches the render stream and the audio clock drives the clock.
        for step in 1..=4u64 {
            h.audio.advance_render_ms(20);
            cx.update_window(h.handle.into(), |_, window, cx| {
                h.shell.update(cx, |this, cx| {
                    this.pump_video_player(step * 20, false, window, cx)
                });
            })
            .unwrap();
            cx.run_until_parked();
        }
        cx.update(|cx| {
            let player = h.shell.read(cx).vm.video_player().unwrap();
            assert!(player.audio_clock_ms.is_some(), "audio clock is reported");
            assert!(
                player.position_ms > 0,
                "presentation follows the audio clock, got {}",
                player.position_ms
            );
            assert!(!h.audio.render_snapshots().is_empty());
        });

        // Minimize/occlude: playback pauses, the timer stops, audio stream pauses.
        let mut visual = gpui_kit::VisualTestContext::from_window(h.handle.into(), cx);
        visual.deactivate_window();
        cx.run_until_parked();
        cx.update(|cx| {
            let player = h.shell.read(cx).vm.video_player().cloned().unwrap();
            assert!(!player.playing, "occluded playback pauses");
            assert!(player.occluded);
            assert!(h.shell.read(cx).video_timer_task.is_none());
            assert!(h.audio.render_snapshots().iter().any(|s| s.paused));
        });

        let _ = std::fs::remove_dir_all(&h.data_dir);
    }

    #[gpui_kit::test]
    fn switching_chats_stops_the_player_and_releases_its_frame(cx: &mut TestAppContext) {
        let h = open_harness(cx);
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                this.open_video_player_for("vid1", window, cx)
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let shell = h.shell.read(cx);
            assert!(shell.vm.video_player_is_open());
            assert!(shell.video_runtime.is_some());
            let player_keys = shell
                .gpu_textures
                .resident_keys()
                .into_iter()
                .filter(|k| k.starts_with(VIDEO_PLAYER_KEY_PREFIX))
                .count();
            assert_eq!(player_keys, 1, "exactly one player frame is resident");
        });

        // Selecting the other (Bob) chat must stop the render stream and drop the player.
        cx.update_window(h.handle.into(), |_, window, cx| {
            h.shell.update(cx, |this, cx| {
                let bob = this
                    .vm
                    .chats()
                    .iter()
                    .find(|c| c.key.provider == Provider::Slack)
                    .map(|c| c.key.clone());
                if let Some(bob) = bob {
                    this.vm.select_chat_key(&bob);
                }
                this.sync_after_vm_change(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let shell = h.shell.read(cx);
            assert!(
                shell.vm.video_player().is_none(),
                "player closed on chat switch"
            );
            assert!(
                shell.video_runtime.is_none(),
                "decoder + render stream released"
            );
            assert!(
                shell
                    .gpu_textures
                    .resident_keys()
                    .iter()
                    .all(|k| !k.starts_with(VIDEO_PLAYER_KEY_PREFIX)),
                "no player frame survives the chat switch"
            );
            assert!(h.audio.render_snapshots().iter().any(|s| s.stopped));
        });

        let _ = std::fs::remove_dir_all(&h.data_dir);
    }

    #[gpui_kit::test]
    fn failing_decoder_marks_the_thumbnail_failed_and_never_opens_a_player(
        cx: &mut TestAppContext,
    ) {
        let h = open_harness_with(
            cx,
            MockVideoConfig {
                fail_extract: true,
                ..MockVideoConfig::default()
            },
        );
        cx.update(|cx| {
            let shell = h.shell.read(cx);
            assert!(
                matches!(
                    shell.vm.video_thumb_state(&h.chat, "vid1"),
                    Some(crate::m6::VideoThumbState::Failed { .. })
                ),
                "a failing decoder must not leave the bubble stuck on Extracting"
            );
            assert_eq!(h.mock.extract_count(), 1);
            // Opening the player for a video that cannot decode does nothing at all.
            assert!(shell.vm.video_player().is_none());
        });
        cx.update_window(h.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("video-play-badge").is_none(),
                "no play badge without a thumbnail"
            );
            // The bubble falls back to the ordinary attachment pill, which still lets the user
            // retry the download by clicking it.
            assert!(window.try_find("msg-attach-1").is_some());
            assert!(video_bubble_id_in(window).is_none());
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(
                h.shell.read(cx).vm.video_player().is_none(),
                "failed video never opens a player"
            );
        });
        let _ = std::fs::remove_dir_all(&h.data_dir);
    }
}
