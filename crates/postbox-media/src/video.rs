//! Disk-cached video thumbnails (Milestone 6, Feature #33).
//!
//! A video message never decodes twice. The first time a video finishes auto-downloading (or
//! the first time a chat with an already-cached video is opened) the backend extracts one still
//! frame at `THUMBNAIL_SEEK_MS`, fits it into `PREVIEW_MAX_W` x `PREVIEW_MAX_H`, encodes it as
//! PNG, and stores it in the content-addressed media cache keyed by the **video's** SHA-256.
//! Reopening the chat - or reopening the app - only reads that PNG.
//!
//! The `media_cache` row gives the thumbnail the same 14-day LRU eviction the rest of the media
//! cache uses, and the small JSON sidecar carries the duration chip and the hardware badge
//! without re-probing the container.

use crate::decode::{DecodedFrame, DecodedImage, rgba_to_bgra_in_place};
use crate::{MediaError, PREVIEW_MAX_H, PREVIEW_MAX_W};
use postbox_core::MediaKind;
use postbox_platform::{
    VideoBackend, VideoFrame, VideoPlaybackSession, downscale_rgba, fit_thumbnail_box,
};
pub use postbox_store::VIDEO_THUMB_CACHE_PREFIX;
use postbox_store::{MediaCacheEntry, Store};
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Sub-directory inside the Hub media cache root that holds video thumbnails.
pub const VIDEO_THUMB_DIR: &str = "video-thumbs-v2";
/// Encoded thumbnail format (lossless, tiny at preview size).
pub const VIDEO_THUMB_MIME: &str = "image/png";

/// Longest silent video that auto-plays inline as a loop. Longer silent files are treated as
/// films and keep the click-to-play thumbnail.
pub const MAX_INLINE_LOOP_DURATION_MS: u64 = 60_000;
/// Max frames decoded for one inline looping video/GIF clip.
pub const MAX_INLINE_VIDEO_FRAMES: usize = 48;
/// Shortest gap between two kept frames of an inline loop.
pub const INLINE_VIDEO_MIN_STEP_MS: u64 = 100;
/// RAM cap per inline looping video clip, so two loops fit inside the 16 MiB GPU texture LRU.
pub const MAX_INLINE_VIDEO_BYTES: usize = 6 * 1024 * 1024;
/// Bounding box for inline looping video frames.
pub const INLINE_VIDEO_MAX_W: u32 = 280;
pub const INLINE_VIDEO_MAX_H: u32 = 220;
/// Source frames read for one loop (60 s at 60 fps), so a corrupt stream cannot spin forever.
const MAX_INLINE_VIDEO_SOURCE_FRAMES: usize = 3_600;

/// Whether a video attachment plays inline as a muted loop instead of showing a play button.
/// MP4 GIFs always do. Other videos do when they are silent and at most
/// `MAX_INLINE_LOOP_DURATION_MS` long (`0` means the container omits the duration).
pub fn should_autoplay_inline_video(
    media_kind: Option<MediaKind>,
    has_audio: bool,
    duration_ms: u64,
) -> bool {
    if media_kind == Some(MediaKind::Gif) {
        return true;
    }
    !has_audio && duration_ms <= MAX_INLINE_LOOP_DURATION_MS
}

/// Stable `media_cache` key for one video's thumbnail.
pub fn video_thumbnail_cache_key(video_sha256: &str) -> String {
    format!("{VIDEO_THUMB_CACHE_PREFIX}{video_sha256}")
}

/// Cache-relative PNG path, sharded on the first two hex characters so one busy inbox does not
/// put thousands of files in a single directory.
pub fn video_thumbnail_rel_path(video_sha256: &str) -> String {
    let shard = video_sha256.get(0..2).unwrap_or("00");
    format!("{VIDEO_THUMB_DIR}/{shard}/{video_sha256}.png")
}

/// Cache-relative sidecar path carrying duration + hardware metadata.
pub fn video_thumbnail_meta_rel_path(video_sha256: &str) -> String {
    let shard = video_sha256.get(0..2).unwrap_or("00");
    format!("{VIDEO_THUMB_DIR}/{shard}/{video_sha256}.json")
}

/// Whether a media MIME type is a video (drives thumbnail extraction after auto-download).
pub fn is_video_mime(mime: &str) -> bool {
    let lower = mime.trim().to_ascii_lowercase();
    lower.starts_with("video/")
}

/// `.f4v` / `.f4p` are MP4-shaped but Media Foundation's byte-stream handler rejects them, so
/// they need an `.mp4` alias (`video_alias.zig:9-20`).
pub fn needs_mp4_alias(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("f4v") | Some("f4p")
    )
}

/// `clip.f4v` -> `clip.f4v.mp4` (appended; the original bytes are never modified).
pub fn mp4_alias_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".mp4");
    PathBuf::from(os)
}

/// `m:ss` under an hour, `h:mm:ss` above (`media_layout.zig` clock shape).
pub fn format_duration_chip(duration_ms: u64) -> String {
    let total_secs = duration_ms / 1_000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3_600;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

/// Duration + decode properties cached beside the thumbnail (no re-probe on reopen).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoThumbMeta {
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub hardware_accelerated: bool,
    /// `None` only in sidecars written before inline loops existed.
    #[serde(default)]
    pub has_audio: Option<bool>,
}

/// A thumbnail that is ready to feed into the GPU texture pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedVideoThumbnail {
    pub path: PathBuf,
    pub meta: VideoThumbMeta,
    /// True when the PNG came from the disk cache (no decode happened this call).
    pub from_cache: bool,
}

impl CachedVideoThumbnail {
    /// Duration chip text for the video bubble (`1:04`).
    pub fn duration_label(&self) -> String {
        format_duration_chip(self.meta.duration_ms)
    }
}

/// A decoded thumbnail awaiting the (fast, main-thread) disk cache write. Decoding and PNG
/// encoding happen off the UI thread; only the small file write happens on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedVideoThumb {
    pub frame: VideoFrame,
    pub meta: VideoThumbMeta,
}

/// Decodes and fits one thumbnail without touching the disk (safe to run off the UI thread).
pub fn prepare_video_thumbnail(
    backend: &dyn VideoBackend,
    video_path: &Path,
    max_w: u32,
    max_h: u32,
) -> Result<Option<PreparedVideoThumb>, MediaError> {
    let metadata = backend
        .probe_metadata(video_path)
        .map_err(|e| MediaError::DecodeFailed(format!("probe_metadata: {e}")))?;
    let Some(frame) = backend
        .extract_thumbnail(video_path, max_w, max_h)
        .map_err(|e| MediaError::DecodeFailed(format!("extract_thumbnail: {e}")))?
    else {
        return Ok(None);
    };
    let meta = VideoThumbMeta {
        width: frame.width,
        height: frame.height,
        duration_ms: metadata.duration_ms,
        hardware_accelerated: metadata.hardware_accelerated,
        has_audio: Some(metadata.has_audio),
    };
    Ok(Some(PreparedVideoThumb { frame, meta }))
}

/// Decodes a clip into a bounded set of evenly spaced frames covering its whole length. Every
/// frame carries the measured spacing as `delay_ms`, so the loop runs at real speed however few
/// frames fit the byte cap. Blocking: run it off the UI thread.
pub fn extract_inline_video_loop(
    backend: &dyn VideoBackend,
    video_path: &Path,
    max_w: u32,
    max_h: u32,
) -> Result<Option<DecodedImage>, MediaError> {
    let mut session = backend
        .open_software_session(video_path)
        .map_err(|e| MediaError::DecodeFailed(format!("open_software_session: {e}")))?;
    let decoded = decode_inline_loop(session.as_mut(), max_w, max_h);
    session.close();
    decoded
}

fn decode_inline_loop(
    session: &mut dyn VideoPlaybackSession,
    max_w: u32,
    max_h: u32,
) -> Result<Option<DecodedImage>, MediaError> {
    let metadata = session.metadata();
    let (fit_w, fit_h) = fit_thumbnail_box(metadata.width, metadata.height, max_w, max_h);
    let frame_bytes = fit_w as usize * fit_h as usize * 4;
    let frame_cap = (MAX_INLINE_VIDEO_BYTES / frame_bytes).clamp(1, MAX_INLINE_VIDEO_FRAMES);
    let step_ms = metadata
        .duration_ms
        .min(MAX_INLINE_LOOP_DURATION_MS)
        .div_ceil(frame_cap as u64)
        .max(INLINE_VIDEO_MIN_STEP_MS);

    let mut frames: Vec<DecodedFrame> = Vec::new();
    let mut total_bytes = 0usize;
    let mut first_pts_ms = 0u64;
    let mut last_kept_pts_ms = 0u64;
    let mut last_read_pts_ms = None;
    for _ in 0..MAX_INLINE_VIDEO_SOURCE_FRAMES {
        let frame = match session.next_video_frame() {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            // A broken tail still leaves a playable loop.
            Err(_) if !frames.is_empty() => break,
            Err(e) => return Err(MediaError::DecodeFailed(format!("next_video_frame: {e}"))),
        };
        if frame.pts_ms > MAX_INLINE_LOOP_DURATION_MS {
            break;
        }
        // Streams without usable timestamps repeat one value; keep their frames in order.
        let clock_stalled = last_read_pts_ms == Some(frame.pts_ms);
        last_read_pts_ms = Some(frame.pts_ms);
        let due = frames.is_empty() || frame.pts_ms >= last_kept_pts_ms.saturating_add(step_ms);
        if !due && !clock_stalled {
            continue;
        }

        let (width, height) = fit_thumbnail_box(frame.width, frame.height, max_w, max_h);
        let mut bgra = downscale_rgba(&frame.rgba, frame.width, frame.height, width, height)
            .ok_or_else(|| MediaError::DecodeFailed("inline_loop_frame_shape".into()))?;
        if !frames.is_empty() && total_bytes + bgra.len() > MAX_INLINE_VIDEO_BYTES {
            break;
        }
        rgba_to_bgra_in_place(&mut bgra);
        total_bytes += bgra.len();
        if frames.is_empty() {
            first_pts_ms = frame.pts_ms;
        }
        last_kept_pts_ms = frame.pts_ms;
        frames.push(DecodedFrame {
            width,
            height,
            bgra,
            delay_ms: 0,
        });
        if frames.len() >= frame_cap {
            break;
        }
    }

    let Some(first) = frames.first() else {
        return Ok(None);
    };
    let (width, height) = (first.width, first.height);
    let gaps = frames.len() as u64 - 1;
    let delay_ms = last_kept_pts_ms
        .saturating_sub(first_pts_ms)
        .checked_div(gaps)
        .filter(|gap_ms| *gap_ms > 0)
        .unwrap_or(step_ms);
    let delay_ms = u32::try_from(delay_ms).unwrap_or(u32::MAX);
    for frame in &mut frames {
        frame.delay_ms = delay_ms;
    }
    Ok(Some(DecodedImage {
        src_width: metadata.width.max(width),
        src_height: metadata.height.max(height),
        width,
        height,
        is_animated_gif: frames.len() > 1,
        frames,
    }))
}

/// Content-addressed on-disk thumbnail cache rooted at the Hub media cache directory.
#[derive(Debug, Clone)]
pub struct VideoThumbnailCache {
    root: PathBuf,
}

impl VideoThumbnailCache {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Cached thumbnail for `video_sha256`, touching its 14-day LRU row and file mtime. A sidecar
    /// that is missing or predates `has_audio` is a miss, so the caller's background extraction
    /// rewrites it once.
    pub fn lookup(&self, store: &Store, video_sha256: &str) -> Option<CachedVideoThumbnail> {
        let key = video_thumbnail_cache_key(video_sha256);
        let entry = store.get_media_cache(&key).ok().flatten()?;
        let path = self.root.join(&entry.rel_path);
        if !path.is_file() {
            let _ = store.delete_media_cache(&key);
            return None;
        }
        let meta = self
            .read_meta(video_sha256)
            .filter(|meta| meta.has_audio.is_some())?;
        let _ = store.touch_media_cache(&key, crate::age::now_unix_secs());
        crate::age::touch_file_mtime(&path);
        Some(CachedVideoThumbnail {
            path,
            meta,
            from_cache: true,
        })
    }

    /// Returns the cached thumbnail, or extracts, encodes and caches it exactly once.
    pub fn ensure(
        &self,
        store: &Store,
        backend: &dyn VideoBackend,
        video_sha256: &str,
        video_path: &Path,
    ) -> Result<Option<CachedVideoThumbnail>, MediaError> {
        self.ensure_with_max(
            store,
            backend,
            video_sha256,
            video_path,
            PREVIEW_MAX_W,
            PREVIEW_MAX_H,
        )
    }

    /// Same as `ensure` with explicit preview bounds (tests assert the fit box).
    pub fn ensure_with_max(
        &self,
        store: &Store,
        backend: &dyn VideoBackend,
        video_sha256: &str,
        video_path: &Path,
        max_w: u32,
        max_h: u32,
    ) -> Result<Option<CachedVideoThumbnail>, MediaError> {
        if video_sha256.is_empty() {
            return Err(MediaError::InvalidRequest("empty_video_sha256".into()));
        }
        if let Some(hit) = self.lookup(store, video_sha256) {
            return Ok(Some(hit));
        }

        let Some(prepared) = prepare_video_thumbnail(backend, video_path, max_w, max_h)? else {
            return Ok(None);
        };
        self.store_prepared(store, video_sha256, &prepared)
            .map(Some)
    }

    /// Writes an already decoded thumbnail (PNG + sidecar + LRU row). Cheap enough for the UI
    /// thread; the decode itself belongs on the background pool.
    pub fn store_prepared(
        &self,
        store: &Store,
        video_sha256: &str,
        prepared: &PreparedVideoThumb,
    ) -> Result<CachedVideoThumbnail, MediaError> {
        if video_sha256.is_empty() {
            return Err(MediaError::InvalidRequest("empty_video_sha256".into()));
        }
        let bytes = encode_png(&prepared.frame)?;
        let rel_path = video_thumbnail_rel_path(video_sha256);
        let full_path = self.root.join(&rel_path);
        write_atomically(&full_path, &bytes)?;

        let meta = prepared.meta;
        if let Ok(json) = serde_json::to_vec(&meta) {
            let meta_path = self.root.join(video_thumbnail_meta_rel_path(video_sha256));
            let _ = write_atomically(&meta_path, &json);
        }

        store
            .upsert_media_cache(&MediaCacheEntry {
                cache_key: video_thumbnail_cache_key(video_sha256),
                sha256: video_sha256.to_owned(),
                rel_path,
                mime_type: VIDEO_THUMB_MIME.to_owned(),
                byte_size: bytes.len() as u64,
                last_accessed_at: crate::age::now_unix_secs(),
            })
            .map_err(MediaError::from)?;

        Ok(CachedVideoThumbnail {
            path: full_path,
            meta,
            from_cache: false,
        })
    }

    fn read_meta(&self, video_sha256: &str) -> Option<VideoThumbMeta> {
        let path = self.root.join(video_thumbnail_meta_rel_path(video_sha256));
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

/// Encodes one RGBA frame as PNG.
pub fn encode_png(frame: &VideoFrame) -> Result<Vec<u8>, MediaError> {
    let image = image::RgbaImage::from_raw(frame.width, frame.height, frame.rgba.clone())
        .ok_or_else(|| MediaError::DecodeFailed("thumbnail_rgba_shape".into()))?;
    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|e| MediaError::DecodeFailed(format!("png_encode: {e}")))?;
    Ok(out)
}

fn rename_with_retry(tmp: &Path, path: &Path) -> std::io::Result<()> {
    for attempt in 0..20 {
        match std::fs::rename(tmp, path) {
            Ok(()) => return Ok(()),
            Err(err)
                if attempt < 19
                    && (err.kind() == std::io::ErrorKind::PermissionDenied
                        || err.raw_os_error() == Some(32)) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

/// Writes `bytes` to `path` through a sibling temp file + rename, so a crash never leaves a
/// half-written PNG that the cache would serve forever.
fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), MediaError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "thumb".to_owned());
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let result = std::fs::write(&tmp, bytes).and_then(|()| rename_with_retry(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use postbox_platform::{MockVideoBackend, MockVideoConfig};

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "postbox-video-thumbs-{tag}-{}-{}",
            std::process::id(),
            crate::age::now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cache_keys_and_paths_are_content_addressed() {
        let sha = "abcd1234ef567890";
        assert_eq!(
            video_thumbnail_cache_key(sha),
            format!("{VIDEO_THUMB_CACHE_PREFIX}{sha}")
        );
        assert_eq!(
            video_thumbnail_rel_path(sha),
            format!("{VIDEO_THUMB_DIR}/ab/{sha}.png")
        );
        assert_eq!(
            video_thumbnail_meta_rel_path(sha),
            format!("{VIDEO_THUMB_DIR}/ab/{sha}.json")
        );
    }

    #[test]
    fn concurrent_writers_publish_complete_files_without_temp_collisions() {
        let root = temp_root("concurrent");
        let path = root.join("thumb.png");
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for value in 0..8u8 {
                let path = &path;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..16 {
                        write_atomically(path, &vec![value; 4_096]).unwrap();
                        let bytes = std::fs::read(path).unwrap();
                        assert_eq!(bytes.len(), 4_096);
                        assert!(bytes.iter().all(|b| *b == bytes[0]));
                    }
                });
            }
        });
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn duration_chip_matches_clock_shape() {
        assert_eq!(format_duration_chip(0), "0:00");
        assert_eq!(format_duration_chip(999), "0:00");
        assert_eq!(format_duration_chip(42_000), "0:42");
        assert_eq!(format_duration_chip(64_000), "1:04");
        assert_eq!(format_duration_chip(3_723_000), "1:02:03");
    }

    #[test]
    fn video_mime_and_mp4_alias_rules() {
        assert!(is_video_mime("video/mp4"));
        assert!(is_video_mime("  VIDEO/QUICKTIME "));
        assert!(!is_video_mime("image/png"));
        assert!(!is_video_mime("audio/ogg"));
        assert!(needs_mp4_alias(Path::new("a.f4v")));
        assert!(needs_mp4_alias(Path::new("a.F4P")));
        assert!(!needs_mp4_alias(Path::new("a.mp4")));
        assert_eq!(
            mp4_alias_path(Path::new("C:/m/a.f4v")),
            PathBuf::from("C:/m/a.f4v.mp4")
        );
    }

    #[test]
    fn first_call_extracts_and_caches_second_call_reads_disk() {
        let root = temp_root("ensure");
        let store = Store::open_in_memory().unwrap();
        let cache = VideoThumbnailCache::new(&root);
        let mock = MockVideoBackend::with_config(MockVideoConfig {
            width: 1280,
            height: 720,
            duration_ms: 65_000,
            ..MockVideoConfig::default()
        });
        let sha = "0011223344556677";

        let first = cache
            .ensure(&store, &mock, sha, Path::new("clip.mp4"))
            .unwrap()
            .unwrap();
        assert!(!first.from_cache);
        assert_eq!(mock.extract_count(), 1);
        assert!(first.path.is_file());
        assert_eq!(first.duration_label(), "1:05");
        assert!(first.meta.hardware_accelerated);
        // Fitted into the 420x250 preview box, never upscaled.
        assert_eq!((first.meta.width, first.meta.height), (420, 236));

        // Second call is a pure disk hit: no second extraction, no probe.
        let second = cache
            .ensure(&store, &mock, sha, Path::new("clip.mp4"))
            .unwrap()
            .unwrap();
        assert!(second.from_cache);
        assert_eq!(mock.extract_count(), 1);
        assert_eq!(second.path, first.path);
        assert_eq!(second.meta.duration_ms, 65_000);

        // The PNG decodes back to the fitted size (proves it is a real image).
        let decoded = image::open(&first.path).unwrap().to_rgba8();
        assert_eq!((decoded.width(), decoded.height()), (420, 236));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inline_autoplay_covers_gifs_and_short_silent_videos_only() {
        let gif = Some(MediaKind::Gif);
        let video = Some(MediaKind::Video);
        for (kind, has_audio, duration_ms, expected) in [
            (gif, false, 5_000, true),
            (gif, true, 5_000, true),
            (video, false, 12_000, true),
            (video, false, 60_000, true),
            (video, false, 0, true),
            (video, false, 60_001, false),
            (video, true, 5_000, false),
            (None, true, 5_000, false),
        ] {
            assert_eq!(
                should_autoplay_inline_video(kind, has_audio, duration_ms),
                expected,
                "{kind:?} has_audio={has_audio} duration_ms={duration_ms}"
            );
        }
    }

    fn mock_loop(width: u32, height: u32, duration_ms: u64) -> DecodedImage {
        let mock = MockVideoBackend::with_config(MockVideoConfig {
            width,
            height,
            duration_ms,
            has_audio: false,
            ..MockVideoConfig::default()
        });
        extract_inline_video_loop(
            &mock,
            Path::new("clip.mp4"),
            INLINE_VIDEO_MAX_W,
            INLINE_VIDEO_MAX_H,
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn inline_loop_is_animated_and_bounded() {
        let decoded = mock_loop(320, 180, 2_000);
        assert!(decoded.is_animated_gif);
        assert!((2..=MAX_INLINE_VIDEO_FRAMES).contains(&decoded.frames.len()));
        assert_eq!((decoded.width, decoded.height), (280, 157));
        assert_eq!((decoded.src_width, decoded.src_height), (320, 180));
        assert!(decoded.byte_size() <= MAX_INLINE_VIDEO_BYTES);
        assert_ne!(decoded.frames[0].bgra, decoded.frames[1].bgra);
    }

    #[test]
    fn byte_capped_inline_loop_still_covers_the_whole_clip_at_real_speed() {
        let decoded = mock_loop(320, 180, 12_000);
        assert!(decoded.byte_size() <= MAX_INLINE_VIDEO_BYTES);
        assert!(decoded.frames.len() < MAX_INLINE_VIDEO_FRAMES);
        let loop_ms: u64 = decoded.frames.iter().map(|f| u64::from(f.delay_ms)).sum();
        assert!(
            (11_000..=13_000).contains(&loop_ms),
            "a 12 s clip must loop in about 12 s, got {loop_ms} ms"
        );
    }

    #[test]
    fn inline_loop_without_frames_is_none_and_open_failures_are_errors() {
        let extract = |config: MockVideoConfig| {
            extract_inline_video_loop(
                &MockVideoBackend::with_config(config),
                Path::new("clip.mp4"),
                INLINE_VIDEO_MAX_W,
                INLINE_VIDEO_MAX_H,
            )
        };
        let empty = MockVideoConfig {
            duration_ms: 0,
            ..MockVideoConfig::default()
        };
        assert!(extract(empty).unwrap().is_none());
        let broken = MockVideoConfig {
            fail_open: true,
            ..MockVideoConfig::default()
        };
        assert!(extract(broken).is_err());
    }

    #[test]
    fn legacy_sidecar_without_has_audio_is_upgraded_once() {
        let root = temp_root("legacy");
        let store = Store::open_in_memory().unwrap();
        let cache = VideoThumbnailCache::new(&root);
        let mock = MockVideoBackend::with_config(MockVideoConfig {
            has_audio: false,
            ..MockVideoConfig::default()
        });
        let sha = "5566778899aabbcc";
        let first = cache
            .ensure(&store, &mock, sha, Path::new("clip.mp4"))
            .unwrap()
            .unwrap();
        assert_eq!(first.meta.has_audio, Some(false));
        let json = serde_json::to_vec(&first.meta).unwrap();
        let round_trip: VideoThumbMeta = serde_json::from_slice(&json).unwrap();
        assert_eq!(round_trip, first.meta);

        let legacy =
            br#"{"width":420,"height":236,"duration_ms":4000,"hardware_accelerated":true}"#;
        let parsed: VideoThumbMeta = serde_json::from_slice(legacy).unwrap();
        assert_eq!(parsed.has_audio, None);
        std::fs::write(root.join(video_thumbnail_meta_rel_path(sha)), legacy).unwrap();
        assert!(cache.lookup(&store, sha).is_none());

        let upgraded = cache
            .ensure(&store, &mock, sha, Path::new("clip.mp4"))
            .unwrap()
            .unwrap();
        assert_eq!(upgraded.meta.has_audio, Some(false));
        assert_eq!(mock.extract_count(), 2);
        assert!(cache.lookup(&store, sha).is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deleted_png_re_extracts_instead_of_serving_a_stale_row() {
        let root = temp_root("restore");
        let store = Store::open_in_memory().unwrap();
        let cache = VideoThumbnailCache::new(&root);
        let mock = MockVideoBackend::new();
        let sha = "ffeeddccbbaa9988";

        let first = cache
            .ensure(&store, &mock, sha, Path::new("clip.mp4"))
            .unwrap()
            .unwrap();
        assert_eq!(mock.extract_count(), 1);
        std::fs::remove_file(&first.path).unwrap();
        assert!(cache.lookup(&store, sha).is_none());

        let again = cache
            .ensure(&store, &mock, sha, Path::new("clip.mp4"))
            .unwrap()
            .unwrap();
        assert!(!again.from_cache);
        assert_eq!(mock.extract_count(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn expiring_the_lru_row_forces_one_fresh_extraction() {
        let root = temp_root("lru");
        let store = Store::open_in_memory().unwrap();
        let cache = VideoThumbnailCache::new(&root);
        let mock = MockVideoBackend::new();
        let sha = "0123456789abcdef";

        cache
            .ensure(&store, &mock, sha, Path::new("clip.mp4"))
            .unwrap()
            .unwrap();
        let key = video_thumbnail_cache_key(sha);
        assert!(store.touch_media_cache(&key, 1).unwrap());
        assert!(store.evict_expired_media_older_than(2).unwrap().len() == 1);
        assert!(cache.lookup(&store, sha).is_none());
        cache
            .ensure(&store, &mock, sha, Path::new("clip.mp4"))
            .unwrap()
            .unwrap();
        assert_eq!(mock.extract_count(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failing_backends_and_empty_sha_surface_errors() {
        let root = temp_root("errors");
        let store = Store::open_in_memory().unwrap();
        let cache = VideoThumbnailCache::new(&root);
        let mock = MockVideoBackend::with_config(MockVideoConfig {
            fail_extract: true,
            ..MockVideoConfig::default()
        });
        assert!(matches!(
            cache.ensure(&store, &mock, "", Path::new("clip.mp4")),
            Err(MediaError::InvalidRequest(_))
        ));
        assert!(
            cache
                .ensure(&store, &mock, "aabbccdd", Path::new("clip.mp4"))
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
