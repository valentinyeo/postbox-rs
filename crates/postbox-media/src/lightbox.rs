use postbox_core::{ChatKey, ExtraMediaItem, MediaKind, Message};
use postbox_platform::{
    MAX_CLIPBOARD_BYTES, external_image_extension_allowed, external_video_extension_allowed,
};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Default click-close debounce matching Windows `GetDoubleClickTime()` (`500 ms`,
/// `image_viewer.zig:278-306`).
pub const LIGHTBOX_CLICK_DEBOUNCE_MS: u64 = 500;
pub const LIGHTBOX_HORIZONTAL_GUTTER_PX: i32 = 112;
pub const LIGHTBOX_VERTICAL_GUTTER_PX: i32 = 64;
/// Fit-to-window zoom. Pan is always `(0, 0)` here.
pub const LIGHTBOX_MIN_ZOOM_PCT: u16 = 100;
pub const LIGHTBOX_MAX_ZOOM_PCT: u16 = 400;
pub const LIGHTBOX_ZOOM_STEP_PCT: u16 = 25;
/// Double-click target, as in macOS Preview and WhatsApp Desktop.
pub const LIGHTBOX_TOGGLE_ZOOM_PCT: u16 = 200;
/// Highest `name (n).ext` suffix tried before a save gives up.
const MAX_SAVE_COLLISION_SUFFIX: u32 = 999;
/// Longest file stem kept from a sender-supplied name, in chars.
const MAX_SAVED_STEM_CHARS: usize = 120;

/// Exact port of `image_viewer.viewerTargetSize` (`image_viewer.zig:29-41`):
/// fits image inside `(max_w, max_h)`, allowing upscaling up to `<= 2.0x`.
pub fn viewer_target_size(src_w: u32, src_h: u32, max_w: i32, max_h: i32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (1, 1);
    }
    if max_w <= 0 || max_h <= 0 {
        return (src_w, src_h);
    }
    let mut scale = (max_w as f32 / src_w as f32).min(max_h as f32 / src_h as f32);
    if scale > 2.0 {
        scale = 2.0;
    }
    if scale <= 0.0 {
        scale = 1.0;
    }
    let w = ((src_w as f32 * scale) as u32).max(1);
    let h = ((src_h as f32 * scale) as u32).max(1);
    (w, h)
}

/// Computes available image viewport box inside full-window lightbox (`(vp_w - 112) × (vp_h - 64)`).
pub fn lightbox_viewport_bounds(vp_w: i32, vp_h: i32) -> (i32, i32) {
    (
        (vp_w - LIGHTBOX_HORIZONTAL_GUTTER_PX).max(1),
        (vp_h - LIGHTBOX_VERTICAL_GUTTER_PX).max(1),
    )
}

/// Exact gallery inclusion predicate (`main.zig:8631-8633`):
/// includes `Image`, `Sticker`, and non-video `Gif` (excludes `video/*` GIFs, videos, docs, audio).
pub fn is_viewer_image(msg: &Message) -> bool {
    if msg.deleted {
        return false;
    }
    let is_video_mime = msg
        .mime_type
        .as_deref()
        .is_some_and(|m| m.to_ascii_lowercase().starts_with("video/"));
    match msg.media_kind {
        Some(MediaKind::Image | MediaKind::Sticker) => true,
        Some(MediaKind::Gif) => !is_video_mime,
        _ => {
            !is_video_mime
                && msg
                    .mime_type
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case("image/gif"))
        }
    }
}

fn is_extra_viewer_image(extra: &ExtraMediaItem) -> bool {
    let is_video_mime = extra
        .mime_type
        .as_deref()
        .is_some_and(|m| m.to_ascii_lowercase().starts_with("video/"));
    match extra.media_kind {
        MediaKind::Image | MediaKind::Sticker => true,
        MediaKind::Gif => !is_video_mime,
        _ => {
            !is_video_mime
                && extra
                    .mime_type
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case("image/gif"))
        }
    }
}

/// Strict external preview extension allowlist (`attachments.zig:3-12`).
pub fn external_preview_allowed(path: &Path) -> bool {
    external_image_extension_allowed(path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalleryItem {
    pub msg_id: String,
    pub chat: ChatKey,
    pub filename: Option<String>,
    pub local_path: Option<PathBuf>,
    pub is_animated_gif: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LightboxState {
    pub chat: ChatKey,
    pub items: Vec<GalleryItem>,
    pub index: usize,
    pub opened_at_ms: u64,
    pub decode_failed: bool,
    /// `100..=400`; `100` fits the photo inside the window.
    pub zoom_pct: u16,
    /// Pixel offset of the zoomed photo from the window centre. `(0, 0)` at `100%`.
    pub pan_x: i32,
    pub pan_y: i32,
    /// Save confirmation or error shown in the control bar, cleared when the photo changes.
    pub notice: Option<String>,
}

impl LightboxState {
    /// Builds a lightbox gallery from all viewer-eligible images in `messages` (chronological chat
    /// order), including any extra viewer images from `extra_media` immediately after each
    /// message's primary image, selecting `target_msg_id`.
    pub fn open_for_message_with_extras(
        chat: &ChatKey,
        messages: &[Message],
        extra_media: &std::collections::HashMap<String, Vec<ExtraMediaItem>>,
        target_msg_id: &str,
        media_paths: &std::collections::HashMap<String, PathBuf>,
        now_ms: u64,
    ) -> Option<Self> {
        let mut items = Vec::new();
        let mut target_index = None;
        for msg in messages {
            if is_viewer_image(msg) {
                if msg.msg_id == target_msg_id {
                    target_index = Some(items.len());
                }
                let is_animated_gif = msg.media_kind == Some(MediaKind::Gif)
                    || msg
                        .mime_type
                        .as_deref()
                        .is_some_and(|m| m.eq_ignore_ascii_case("image/gif"));
                items.push(GalleryItem {
                    msg_id: msg.msg_id.clone(),
                    chat: chat.clone(),
                    filename: msg.filename.clone(),
                    local_path: media_paths.get(&msg.msg_id).cloned(),
                    is_animated_gif,
                });
            }
            if !msg.deleted
                && let Some(extras) = extra_media.get(&msg.msg_id)
            {
                for extra in extras {
                    if !is_extra_viewer_image(extra) {
                        continue;
                    }
                    if extra.media_id == target_msg_id {
                        target_index = Some(items.len());
                    }
                    let is_animated_gif = extra.media_kind == MediaKind::Gif
                        || extra
                            .mime_type
                            .as_deref()
                            .is_some_and(|m| m.eq_ignore_ascii_case("image/gif"));
                    items.push(GalleryItem {
                        msg_id: extra.media_id.clone(),
                        chat: chat.clone(),
                        filename: extra.filename.clone(),
                        local_path: media_paths.get(&extra.media_id).cloned(),
                        is_animated_gif,
                    });
                }
            }
        }
        let index = target_index?;
        Some(Self {
            chat: chat.clone(),
            items,
            index,
            opened_at_ms: now_ms,
            decode_failed: false,
            zoom_pct: LIGHTBOX_MIN_ZOOM_PCT,
            pan_x: 0,
            pan_y: 0,
            notice: None,
        })
    }

    /// Builds a lightbox gallery from all viewer-eligible images in `messages` (chronological chat
    /// order), selecting `target_msg_id`.
    pub fn open_for_message(
        chat: &ChatKey,
        messages: &[Message],
        target_msg_id: &str,
        media_paths: &std::collections::HashMap<String, PathBuf>,
        now_ms: u64,
    ) -> Option<Self> {
        let empty = std::collections::HashMap::new();
        Self::open_for_message_with_extras(
            chat,
            messages,
            &empty,
            target_msg_id,
            media_paths,
            now_ms,
        )
    }

    pub fn current(&self) -> Option<&GalleryItem> {
        self.items.get(self.index)
    }

    pub fn has_prev(&self) -> bool {
        self.index > 0
    }

    pub fn has_next(&self) -> bool {
        self.index + 1 < self.items.len()
    }

    /// No-wrap previous navigation (`Left` / `<`). Returns `true` if index moved.
    pub fn step_prev(&mut self) -> bool {
        if self.has_prev() {
            self.index -= 1;
            self.on_photo_changed();
            true
        } else {
            false
        }
    }

    /// No-wrap next navigation (`Right` / `>`). Returns `true` if index moved.
    pub fn step_next(&mut self) -> bool {
        if self.has_next() {
            self.index += 1;
            self.on_photo_changed();
            true
        } else {
            false
        }
    }

    fn on_photo_changed(&mut self) {
        self.decode_failed = false;
        self.notice = None;
        self.reset_zoom();
    }

    /// Exact counter label `"{position} / {total}"` (`image_viewer.zig:263-275`).
    pub fn position_label(&self) -> String {
        if self.items.is_empty() {
            "0 / 0".to_owned()
        } else {
            format!("{} / {}", self.index + 1, self.items.len())
        }
    }

    /// Returns whether a backdrop click at `now_ms` should close the lightbox (debounced so the
    /// release/second-click of an opening gesture does not immediately close it).
    pub fn should_close_on_click(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.opened_at_ms) >= LIGHTBOX_CLICK_DEBOUNCE_MS
    }

    /// Fallback status label when decoded bitmap is unavailable (`image_viewer.zig:259-262`).
    pub fn fallback_status_label(&self) -> &'static str {
        if self.decode_failed {
            "Could not load image"
        } else if self.current().is_none() {
            "Image no longer in chat"
        } else {
            "Loading..."
        }
    }

    /// Updates local path when an on-demand download completes for an item in this gallery.
    pub fn update_local_path(&mut self, msg_id: &str, path: PathBuf) -> bool {
        if let Some(item) = self.items.iter_mut().find(|i| i.msg_id == msg_id) {
            item.local_path = Some(path);
            if self.current().is_some_and(|cur| cur.msg_id == msg_id) {
                self.decode_failed = false;
            }
            true
        } else {
            false
        }
    }

    /// Marks the current item's download/decode failed and returns `Some(path)` if safe external
    /// preview fallback is allowed by the 12-extension allowlist.
    pub fn mark_failed_and_check_external(&mut self, msg_id: &str) -> Option<PathBuf> {
        if self.current().is_some_and(|c| c.msg_id == msg_id) {
            self.decode_failed = true;
            if let Some(path) = self.current().and_then(|c| c.local_path.as_ref())
                && external_preview_allowed(path)
            {
                return Some(path.clone());
            }
        }
        None
    }

    /// Computes rendered size of the current image inside `(vp_w, vp_h)`.
    pub fn scale_for_viewport(&self, img_w: u32, img_h: u32, vp_w: i32, vp_h: i32) -> (u32, u32) {
        let (max_w, max_h) = lightbox_viewport_bounds(vp_w, vp_h);
        viewer_target_size(img_w, img_h, max_w, max_h)
    }

    pub fn can_zoom_in(&self) -> bool {
        self.zoom_pct < LIGHTBOX_MAX_ZOOM_PCT
    }

    /// Above fit-to-window: the photo can be dragged and zoomed out.
    pub fn is_zoomed(&self) -> bool {
        self.zoom_pct > LIGHTBOX_MIN_ZOOM_PCT
    }

    /// Steps up by `25%`, capped at `400%`. Returns `true` if anything changed.
    pub fn zoom_in(&mut self) -> bool {
        self.set_zoom(self.zoom_pct.saturating_add(LIGHTBOX_ZOOM_STEP_PCT))
    }

    /// Steps down by `25%`, floored at `100%` (which re-centres the photo).
    pub fn zoom_out(&mut self) -> bool {
        self.set_zoom(self.zoom_pct.saturating_sub(LIGHTBOX_ZOOM_STEP_PCT))
    }

    /// Back to fit-to-window, centred.
    pub fn reset_zoom(&mut self) -> bool {
        self.set_zoom(LIGHTBOX_MIN_ZOOM_PCT)
    }

    /// Double-click behaviour: fit-to-window goes to `200%`, any zoom goes back to fit.
    pub fn toggle_zoom(&mut self) -> bool {
        if self.zoom_pct == LIGHTBOX_MIN_ZOOM_PCT {
            self.set_zoom(LIGHTBOX_TOGGLE_ZOOM_PCT)
        } else {
            self.reset_zoom()
        }
    }

    /// Zooms about the window centre: the pan scales with the zoom so the spot in the middle
    /// stays in the middle, and fit-to-window re-centres.
    fn set_zoom(&mut self, pct: u16) -> bool {
        let pct = pct.clamp(LIGHTBOX_MIN_ZOOM_PCT, LIGHTBOX_MAX_ZOOM_PCT);
        let before = (self.zoom_pct, self.pan_x, self.pan_y);
        self.pan_x = scale_pan(self.pan_x, pct, self.zoom_pct);
        self.pan_y = scale_pan(self.pan_y, pct, self.zoom_pct);
        self.zoom_pct = pct;
        if pct == LIGHTBOX_MIN_ZOOM_PCT {
            self.pan_x = 0;
            self.pan_y = 0;
        }
        before != (self.zoom_pct, self.pan_x, self.pan_y)
    }

    /// Moves a zoomed photo by `(dx, dy)`, keeping the pan inside `-max..=max` on each axis.
    /// Does nothing at `100%`. `pan_by(0, 0, ..)` re-clamps after the limits shrink.
    pub fn pan_by(&mut self, dx: i32, dy: i32, max_x: i32, max_y: i32) -> bool {
        if self.zoom_pct <= LIGHTBOX_MIN_ZOOM_PCT {
            return false;
        }
        let (max_x, max_y) = (max_x.max(0), max_y.max(0));
        let before = (self.pan_x, self.pan_y);
        self.pan_x = self.pan_x.saturating_add(dx).clamp(-max_x, max_x);
        self.pan_y = self.pan_y.saturating_add(dy).clamp(-max_y, max_y);
        before != (self.pan_x, self.pan_y)
    }

    /// `"100%"` .. `"400%"`.
    pub fn zoom_label(&self) -> String {
        format!("{}%", self.zoom_pct)
    }

    /// The fit-to-window size from [`Self::scale_for_viewport`] times the zoom.
    pub fn display_size_for_viewport(
        &self,
        img_w: u32,
        img_h: u32,
        vp_w: i32,
        vp_h: i32,
    ) -> (u32, u32) {
        let (w, h) = self.scale_for_viewport(img_w, img_h, vp_w, vp_h);
        let zoom = self.zoom_pct;
        (scale_by_pct(w, zoom), scale_by_pct(h, zoom))
    }

    /// Largest pan on each axis that keeps the photo's edges outside the `(vp_w, vp_h)` window:
    /// half of how far the zoomed photo overflows it, or `0` when it fits.
    pub fn pan_limits_for_viewport(
        &self,
        img_w: u32,
        img_h: u32,
        vp_w: i32,
        vp_h: i32,
    ) -> (i32, i32) {
        let (w, h) = self.display_size_for_viewport(img_w, img_h, vp_w, vp_h);
        (half_overflow(w, vp_w), half_overflow(h, vp_h))
    }
}

fn scale_by_pct(value: u32, pct: u16) -> u32 {
    let scaled = u64::from(value) * u64::from(pct) / 100;
    u32::try_from(scaled).unwrap_or(u32::MAX).max(1)
}

fn scale_pan(pan: i32, new_pct: u16, old_pct: u16) -> i32 {
    let scaled = i64::from(pan) * i64::from(new_pct) / i64::from(old_pct.max(1));
    i32::try_from(scaled).unwrap_or(pan)
}

fn half_overflow(size: u32, viewport: i32) -> i32 {
    let size = i32::try_from(size).unwrap_or(i32::MAX);
    size.saturating_sub(viewport.max(0)).max(0) / 2
}

/// The user's `Downloads` folder: `%USERPROFILE%\Downloads` on Windows, `$HOME/Downloads`
/// elsewhere, and the temp folder when no home folder is known.
pub fn default_downloads_dir() -> PathBuf {
    let home = if cfg!(windows) {
        std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
    } else {
        std::env::var_os("HOME")
    };
    match home {
        Some(home) if !home.is_empty() => PathBuf::from(home).join("Downloads"),
        _ => std::env::temp_dir(),
    }
}

/// Kind of cached media a save names its fallback file after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedMediaKind {
    Photo,
    Video,
}

impl SavedMediaKind {
    fn fallback_prefix(self) -> &'static str {
        match self {
            Self::Photo => "postbox-photo",
            Self::Video => "postbox-video",
        }
    }
}

/// Saves a lightbox photo; see [`save_media_to_dir`].
pub fn save_lightbox_image_to_dir(
    src: &Path,
    preferred_name: Option<&str>,
    msg_id: &str,
    dest_dir: &Path,
) -> io::Result<PathBuf> {
    let kind = SavedMediaKind::Photo;
    save_media_to_dir(src, preferred_name, kind, msg_id, dest_dir)
}

/// Copies the untouched bytes of `src` into `dest_dir` and returns the path written.
///
/// The name comes from the sender's `preferred_name` when one survives sanitising, else
/// `postbox-photo-<msg_id>` or `postbox-video-<msg_id>`. The extension always comes from
/// `src`, the file Postbox decoded, so a sender cannot turn a photo into `evil.exe`. An
/// existing file is never overwritten: `photo.jpg` becomes `photo (1).jpg`, `photo (2).jpg`,
/// and so on.
pub fn save_media_to_dir(
    src: &Path,
    preferred_name: Option<&str>,
    kind: SavedMediaKind,
    msg_id: &str,
    dest_dir: &Path,
) -> io::Result<PathBuf> {
    let preferred = preferred_name.map(sanitize_file_name).unwrap_or_default();
    let preferred_stem = file_stem_of(&preferred);
    let prefix = kind.fallback_prefix();
    let stem = if preferred_stem.is_empty() {
        format!("{prefix}-{}", sanitize_file_name(msg_id))
    } else {
        preferred_stem.to_owned()
    };
    let mut stem = truncate_chars(&stem, MAX_SAVED_STEM_CHARS);
    if is_reserved_device_name(&stem) {
        stem.push('_');
    }
    let ext = safe_extension(src)
        .or_else(|| sender_media_extension(&preferred))
        .map(|ext| format!(".{ext}"))
        .unwrap_or_default();

    let mut source = File::open(src)?;
    std::fs::create_dir_all(dest_dir)?;
    let mut create_new = OpenOptions::new();
    create_new.write(true).create_new(true);
    for n in 0..=MAX_SAVE_COLLISION_SUFFIX {
        let name = if n == 0 {
            format!("{stem}{ext}")
        } else {
            format!("{stem} ({n}){ext}")
        };
        let dest = dest_dir.join(name);
        // `create_new` reserves the name atomically, so a file that appears between the
        // check and the write is never clobbered.
        let mut out = match create_new.open(&dest) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        if let Err(err) = io::copy(&mut source, &mut out) {
            drop(out);
            let _ = std::fs::remove_file(&dest);
            return Err(err);
        }
        return Ok(dest);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many files with this name in the folder",
    ))
}

/// Keeps only the last path component and replaces control characters and the characters
/// Windows forbids in file names with `_`. Leading and trailing dots and spaces are dropped.
fn sanitize_file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base.chars().map(replace_forbidden_char).collect();
    cleaned
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_owned()
}

fn replace_forbidden_char(c: char) -> char {
    if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
        '_'
    } else {
        c
    }
}

fn file_stem_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 => name[..idx].trim_end_matches(['.', ' ']),
        _ => name,
    }
}

/// Lower-case extension of `path` when it is short plain ASCII (`jpg`, `webp`, ...).
fn safe_extension(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?;
    if ext.is_empty() || ext.len() > 10 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// The extension of a sender-supplied name, only when it is on the image or video allowlist.
fn sender_media_extension(name: &str) -> Option<String> {
    let path = Path::new(name);
    if external_image_extension_allowed(path) || external_video_extension_allowed(path) {
        safe_extension(path)
    } else {
        None
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    let truncated: String = s.chars().take(max).collect();
    truncated.trim_end().to_owned()
}

/// Encoded PNG and Windows `CF_DIB` representations of one image for clipboard writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImagePayload {
    pub png_bytes: Vec<u8>,
    pub dib_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Decodes an image file into both PNG bytes and a bottom-up 32bpp `CF_DIB` payload so
/// Windows apps (including Clipboard History `Win+V`) and GPUI can paste it reliably.
pub fn encode_image_for_clipboard(path: &Path) -> Result<ClipboardImagePayload, String> {
    let meta = std::fs::metadata(path).map_err(|err| format!("read image metadata: {err}"))?;
    if meta.len() > MAX_CLIPBOARD_BYTES as u64 {
        return Err("image file is too large for clipboard".to_owned());
    }
    let raw = std::fs::read(path).map_err(|err| format!("read image: {err}"))?;
    let decoded = image::load_from_memory(&raw).map_err(|err| format!("decode image: {err}"))?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err("image has zero dimensions".to_owned());
    }
    let bi_width = i32::try_from(width).map_err(|_| "image width overflows".to_owned())?;
    let bi_height = i32::try_from(height).map_err(|_| "image height overflows".to_owned())?;
    let pixel_bytes_u64 = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "image dimensions overflow".to_owned())?;
    let dib_total = pixel_bytes_u64
        .checked_add(40)
        .ok_or_else(|| "image size overflows".to_owned())?;
    if dib_total > MAX_CLIPBOARD_BYTES as u64 {
        return Err("image is too large for clipboard".to_owned());
    }
    let bi_size_image =
        u32::try_from(pixel_bytes_u64).map_err(|_| "image size overflows".to_owned())?;

    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(rgba.clone())
        .write_to(
            &mut io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .map_err(|err| format!("encode png: {err}"))?;

    let mut dib_bytes = Vec::with_capacity(dib_total as usize);
    dib_bytes.extend_from_slice(&40u32.to_le_bytes());
    dib_bytes.extend_from_slice(&bi_width.to_le_bytes());
    dib_bytes.extend_from_slice(&bi_height.to_le_bytes());
    dib_bytes.extend_from_slice(&1u16.to_le_bytes());
    dib_bytes.extend_from_slice(&32u16.to_le_bytes());
    dib_bytes.extend_from_slice(&0u32.to_le_bytes());
    dib_bytes.extend_from_slice(&bi_size_image.to_le_bytes());
    dib_bytes.extend_from_slice(&0i32.to_le_bytes());
    dib_bytes.extend_from_slice(&0i32.to_le_bytes());
    dib_bytes.extend_from_slice(&0u32.to_le_bytes());
    dib_bytes.extend_from_slice(&0u32.to_le_bytes());

    for y in (0..height).rev() {
        for x in 0..width {
            let [r, g, b, a] = rgba.get_pixel(x, y).0;
            dib_bytes.extend_from_slice(&[b, g, r, a]);
        }
    }

    Ok(ClipboardImagePayload {
        png_bytes,
        dib_bytes,
        width,
        height,
    })
}

/// `CON.jpg`, `nul.png` and friends cannot be created on Windows.
fn is_reserved_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let numbered = upper.starts_with("COM") || upper.starts_with("LPT");
    numbered && upper.len() == 4 && upper.as_bytes()[3].is_ascii_digit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use postbox_core::{Provider, ReadStatus};
    use std::collections::HashMap;

    #[test]
    fn lightbox_gallery_navigation_scale_debounce_and_allowlist() {
        let chat = ChatKey::new(Provider::Whatsapp, "main", "1@s.whatsapp.net");
        let mk = |id: &str, kind: Option<MediaKind>, mime: Option<&str>| Message {
            chat: chat.clone(),
            msg_id: id.into(),
            sender_id: "u1".into(),
            sender_name: "Alice".into(),
            from_me: false,
            ts: "2026-11-26T10:00:00Z".into(),
            body: String::new(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind: kind,
            mime_type: mime.map(str::to_owned),
            filename: None,
            file_size: None,
            reactions: vec![],
            read_status: ReadStatus::None,
            deleted: false,
        };
        let msgs = vec![
            mk("m1", Some(MediaKind::Image), Some("image/png")),
            mk("m2", Some(MediaKind::Video), Some("video/mp4")), // excluded
            mk("m3", Some(MediaKind::Gif), Some("video/mp4")),   // video GIF excluded
            mk("m4", Some(MediaKind::Gif), Some("image/gif")),   // included!
            mk("m5", Some(MediaKind::Sticker), Some("image/webp")), // included!
        ];
        let paths = HashMap::new();
        let mut lb = LightboxState::open_for_message(&chat, &msgs, "m4", &paths, 1000).unwrap();
        assert_eq!(lb.items.len(), 3);
        assert_eq!(lb.position_label(), "2 / 3");
        assert!(lb.has_prev() && lb.has_next());

        // No wrap-around on step_prev/step_next
        assert!(lb.step_prev());
        assert_eq!(lb.position_label(), "1 / 3");
        assert!(!lb.step_prev());
        assert!(lb.step_next());
        assert!(lb.step_next());
        assert_eq!(lb.position_label(), "3 / 3");
        assert!(!lb.step_next());

        // <= 2.0x upscale cap inside (vp_w - 112) x (vp_h - 64)
        assert_eq!(lb.scale_for_viewport(100, 100, 1000, 800), (200, 200));
        assert_eq!(lb.scale_for_viewport(2000, 1000, 1112, 864), (1000, 500));

        // Debounce
        assert!(!lb.should_close_on_click(1200));
        assert!(lb.should_close_on_click(1500));

        // External preview allowlist
        assert!(external_preview_allowed(Path::new("cache/pic.webp")));
        assert!(!external_preview_allowed(Path::new("cache/pic.png.exe")));
        assert!(!external_preview_allowed(Path::new("cache/pic.png:ads")));
    }

    fn photo(chat: &ChatKey, id: &str) -> Message {
        Message {
            chat: chat.clone(),
            msg_id: id.into(),
            sender_id: "u1".into(),
            sender_name: "Alice".into(),
            from_me: false,
            ts: "2026-11-26T10:00:00Z".into(),
            body: String::new(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind: Some(MediaKind::Image),
            mime_type: Some("image/jpeg".into()),
            filename: None,
            file_size: None,
            reactions: vec![],
            read_status: ReadStatus::None,
            deleted: false,
        }
    }

    fn three_photo_lightbox() -> LightboxState {
        let chat = ChatKey::new(Provider::Whatsapp, "main", "1@s.whatsapp.net");
        let msgs = vec![photo(&chat, "p1"), photo(&chat, "p2"), photo(&chat, "p3")];
        LightboxState::open_for_message(&chat, &msgs, "p2", &HashMap::new(), 0).unwrap()
    }

    #[test]
    fn zoom_steps_by_25_and_clamps_to_100_through_400() {
        let mut lb = three_photo_lightbox();
        assert_eq!(lb.zoom_pct, LIGHTBOX_MIN_ZOOM_PCT);
        assert_eq!(lb.zoom_label(), "100%");
        assert!(!lb.zoom_out());
        assert!(!lb.is_zoomed());

        assert!(lb.zoom_in());
        assert_eq!(lb.zoom_label(), "125%");
        for _ in 0..20 {
            lb.zoom_in();
        }
        assert_eq!(lb.zoom_pct, LIGHTBOX_MAX_ZOOM_PCT);
        assert!(!lb.zoom_in());
        assert!(!lb.can_zoom_in());

        assert!(lb.zoom_out());
        assert_eq!(lb.zoom_pct, 375);
        assert!(lb.reset_zoom());
        assert_eq!(lb.zoom_pct, 100);
        assert!(!lb.reset_zoom());

        assert!(lb.toggle_zoom());
        assert_eq!(lb.zoom_pct, LIGHTBOX_TOGGLE_ZOOM_PCT);
        assert!(lb.zoom_in());
        assert!(lb.toggle_zoom());
        assert_eq!(lb.zoom_pct, 100);
    }

    #[test]
    fn pan_only_when_zoomed_clamped_and_cleared_at_fit() {
        let mut lb = three_photo_lightbox();
        assert!(!lb.pan_by(50, 50, 100, 100), "no pan at 100%");
        assert_eq!((lb.pan_x, lb.pan_y), (0, 0));

        lb.zoom_in();
        lb.zoom_in();
        assert!(lb.pan_by(500, -500, 120, 80));
        assert_eq!((lb.pan_x, lb.pan_y), (120, -80));
        assert!(lb.pan_by(-20, 10, 120, 80));
        assert_eq!((lb.pan_x, lb.pan_y), (100, -70));
        assert!(!lb.pan_by(0, 0, 120, 80));
        // Smaller limits after a zoom-out pull the photo back in.
        assert!(lb.pan_by(0, 0, 40, 40));
        assert_eq!((lb.pan_x, lb.pan_y), (40, -40));
        assert!(lb.pan_by(0, 0, -5, -5));
        assert_eq!((lb.pan_x, lb.pan_y), (0, 0));

        lb.pan_by(30, -30, 100, 100);
        assert!(lb.zoom_out());
        assert_eq!(lb.zoom_pct, 125);
        assert_eq!((lb.pan_x, lb.pan_y), (25, -25), "zoom keeps the centre");
        assert!(lb.zoom_out());
        assert_eq!(lb.zoom_pct, 100);
        assert_eq!((lb.pan_x, lb.pan_y), (0, 0));

        lb.toggle_zoom();
        lb.pan_by(30, 30, 100, 100);
        assert!(lb.toggle_zoom());
        assert_eq!((lb.zoom_pct, lb.pan_x, lb.pan_y), (100, 0, 0));
    }

    #[test]
    fn switching_photo_resets_zoom_pan_and_notice() {
        let mut lb = three_photo_lightbox();
        lb.toggle_zoom();
        lb.pan_by(10, -10, 50, 50);
        lb.notice = Some("Saved to Downloads".into());
        assert!(lb.step_next());
        assert_eq!((lb.zoom_pct, lb.pan_x, lb.pan_y), (100, 0, 0));
        assert_eq!(lb.notice, None);

        lb.zoom_in();
        lb.pan_by(10, -10, 50, 50);
        assert!(lb.step_prev());
        assert_eq!((lb.zoom_pct, lb.pan_x, lb.pan_y), (100, 0, 0));
    }

    #[test]
    fn display_size_scales_the_fit_box_and_bounds_the_pan() {
        let mut lb = three_photo_lightbox();
        let small = lb.display_size_for_viewport(100, 100, 1000, 800);
        assert_eq!(small, (200, 200), "fit keeps the 2x upscale cap");
        let wide_pan = lb.pan_limits_for_viewport(2000, 1000, 1112, 864);
        assert_eq!(wide_pan, (0, 0), "a fitted photo cannot move");

        lb.toggle_zoom();
        let small = lb.display_size_for_viewport(100, 100, 1000, 800);
        assert_eq!(small, (400, 400));
        let wide = lb.display_size_for_viewport(2000, 1000, 1112, 864);
        assert_eq!(wide, (2000, 1000));
        let wide_pan = lb.pan_limits_for_viewport(2000, 1000, 1112, 864);
        assert_eq!(wide_pan, (444, 68));
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let name = format!("postbox-lightbox-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cached_photo(dir: &Path, cache_name: &str) -> (PathBuf, Vec<u8>) {
        let cache = dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let src = cache.join(cache_name);
        let bytes: Vec<u8> = (0..=255u8).cycle().take(4099).collect();
        std::fs::write(&src, &bytes).unwrap();
        (src, bytes)
    }

    #[test]
    fn save_keeps_name_and_bytes_and_never_overwrites() {
        let dir = scratch_dir("collide");
        let (src, bytes) = cached_photo(&dir, "a1b2c3d4.jpg");
        let downloads = dir.join("Downloads");

        let mut saved = Vec::new();
        for _ in 0..3 {
            let path = save_lightbox_image_to_dir(&src, Some("photo.jpg"), "m1", &downloads);
            saved.push(path.unwrap());
        }
        let names: Vec<String> = saved
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["photo.jpg", "photo (1).jpg", "photo (2).jpg"]);
        for path in &saved {
            assert_eq!(path.parent(), Some(downloads.as_path()));
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_sanitizes_sender_names_and_keeps_the_real_extension() {
        let dir = scratch_dir("sanitize");
        let (png, bytes) = cached_photo(&dir, "f00d.png");
        let downloads = dir.join("Downloads");
        let save = |src: &Path, name: Option<&str>, msg_id: &str| {
            let path = save_lightbox_image_to_dir(src, name, msg_id, &downloads).unwrap();
            path.file_name().unwrap().to_string_lossy().into_owned()
        };

        let evil = save(&png, Some("../../evil:name?.png"), "m1");
        assert_eq!(evil, "evil_name_.png");
        assert_eq!(std::fs::read(downloads.join(&evil)).unwrap(), bytes);
        assert_eq!(save(&png, Some("..\\..\\run.exe"), "m1"), "run.png");
        assert_eq!(save(&png, Some("con.png"), "m1"), "con_.png");
        let dots_only = save(&png, Some("..."), "3EB0/AB");
        assert_eq!(dots_only, "postbox-photo-AB.png");
        let unnamed = save(&png, None, "3EB0:CD");
        assert_eq!(unnamed, "postbox-photo-3EB0_CD.png");

        let (bare, _) = cached_photo(&dir, "no-extension");
        assert_eq!(save(&bare, Some("cat.webp"), "m1"), "cat.webp");
        assert_eq!(save(&bare, Some("cat.exe"), "m1"), "cat");
        let missing = save_lightbox_image_to_dir(&dir.join("gone.jpg"), None, "m1", &downloads);
        assert!(missing.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn video_save_keeps_the_video_extension_and_suffixes_collisions() {
        let dir = scratch_dir("video");
        let (clip, bytes) = cached_photo(&dir, "9f8e7d.mp4");
        let downloads = dir.join("Downloads");
        let save = |src: &Path, name: Option<&str>, msg_id: &str| {
            let kind = SavedMediaKind::Video;
            let path = save_media_to_dir(src, name, kind, msg_id, &downloads).unwrap();
            path.file_name().unwrap().to_string_lossy().into_owned()
        };

        assert_eq!(save(&clip, Some("clip.mp4"), "m1"), "clip.mp4");
        assert_eq!(save(&clip, Some("clip.mp4"), "m1"), "clip (1).mp4");
        let saved = std::fs::read(downloads.join("clip (1).mp4")).unwrap();
        assert_eq!(saved, bytes);
        assert_eq!(save(&clip, Some("..\\clip?.exe"), "m1"), "clip_.mp4");
        assert_eq!(save(&clip, None, "3EB0:CD"), "postbox-video-3EB0_CD.mp4");

        let (bare, _) = cached_photo(&dir, "no-extension");
        assert_eq!(save(&bare, Some("talk.webm"), "m1"), "talk.webm");
        assert_eq!(save(&bare, Some("talk.bat"), "m1"), "talk");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encode_image_for_clipboard_outputs_valid_png_and_bottom_up_bgra_dib() {
        let dir = scratch_dir("clipboard-encode");
        let src = dir.join("sample.png");
        let mut img = image::RgbaImage::new(2, 2);
        img.put_pixel(0, 0, image::Rgba([255, 10, 20, 255]));
        img.put_pixel(1, 0, image::Rgba([30, 255, 40, 200]));
        img.put_pixel(0, 1, image::Rgba([50, 60, 255, 128]));
        img.put_pixel(1, 1, image::Rgba([100, 150, 200, 255]));
        img.save(&src).unwrap();

        let payload = encode_image_for_clipboard(&src).unwrap();
        assert_eq!((payload.width, payload.height), (2, 2));
        assert!(payload.png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = image::load_from_memory(&payload.png_bytes)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 10, 20, 255]);
        assert_eq!(decoded.get_pixel(1, 1).0, [100, 150, 200, 255]);

        assert_eq!(payload.dib_bytes.len(), 40 + 2 * 2 * 4);
        let dib = &payload.dib_bytes;
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(dib[12..14].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 32);
        assert_eq!(u32::from_le_bytes(dib[16..20].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(dib[20..24].try_into().unwrap()), 16);
        assert_eq!(
            &dib[40..],
            &[
                255, 60, 50, 128, // (0, 1) bottom-left as BGRA
                200, 150, 100, 255, // (1, 1) bottom-right as BGRA
                20, 10, 255, 255, // (0, 0) top-left as BGRA
                40, 255, 30, 200, // (1, 0) top-right as BGRA
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lightbox_gallery_includes_extra_images_and_navigates_between_them() {
        let chat = ChatKey::new(Provider::Slack, "T1", "slack:T1:C1");
        let msgs = vec![photo(&chat, "1700.1")];
        let mut extras = HashMap::new();
        extras.insert(
            "1700.1".to_owned(),
            vec![
                ExtraMediaItem {
                    media_id: "1700.1:file:1".into(),
                    file_index: 1,
                    media_kind: MediaKind::Image,
                    mime_type: Some("image/png".into()),
                    filename: Some("second.png".into()),
                    file_size: Some(2048),
                },
                ExtraMediaItem {
                    media_id: "1700.1:file:2".into(),
                    file_index: 2,
                    media_kind: MediaKind::Document,
                    mime_type: Some("application/pdf".into()),
                    filename: Some("ignore.pdf".into()),
                    file_size: Some(4096),
                },
            ],
        );
        let mut paths = HashMap::new();
        paths.insert("1700.1".to_owned(), PathBuf::from("one.jpg"));
        paths.insert("1700.1:file:1".to_owned(), PathBuf::from("two.png"));

        let mut lb = LightboxState::open_for_message_with_extras(
            &chat,
            &msgs,
            &extras,
            "1700.1:file:1",
            &paths,
            1000,
        )
        .expect("extra image must open lightbox");
        assert_eq!(lb.items.len(), 2);
        assert_eq!(lb.index, 1);
        assert_eq!(lb.position_label(), "2 / 2");
        assert_eq!(
            lb.current().map(|item| item.msg_id.as_str()),
            Some("1700.1:file:1")
        );
        assert_eq!(
            lb.current().and_then(|item| item.local_path.as_ref()),
            Some(&PathBuf::from("two.png"))
        );

        assert!(lb.step_prev());
        assert_eq!(lb.index, 0);
        assert_eq!(lb.position_label(), "1 / 2");
        assert_eq!(
            lb.current().map(|item| item.msg_id.as_str()),
            Some("1700.1")
        );
        assert!(!lb.step_prev());
        assert!(lb.step_next());
        assert_eq!(lb.index, 1);
    }
}
