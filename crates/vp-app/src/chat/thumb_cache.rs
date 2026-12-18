//! Safe downscaled image thumbnail generation and lightweight `scratch/chat-thumbs` replay cache.
//!
//! - Calculations:
//!   - [`build_thumbnail_png`]: inspects dimensions before decoding (`<= 8192px` per side) and
//!     downscales supported raster formats (PNG / JPEG / WebP / GIF) to `<= 160px` PNG bytes.
//!   - [`gpui_image_from_png`]: wraps PNG bytes into a shared `Arc<gpui::Image>`.
//!   - [`session_dir_key`]: maps `(lane, session_key)` to a path-traversal-proof 16-hex directory name.
//! - Actions:
//!   - [`ThumbCacheStore`]: persists up to [`MAX_MANIFEST_ENTRIES`] (50) image-bearing user prompts
//!     per `(lane, session_key)` under `<base_dir>/<key>/` with atomic `tmp -> rename` writes and
//!     automatic orphan PNG cleanup.
//!   - [`ThumbReplayCursor`]: matches `ReplayStart .. ReplayEnd` `UserMessage` events in
//!     chronological order to restore `thumbnails` and `image_count` across `vp-app` restarts.

use std::collections::HashSet;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum width or height (in pixels) of a generated thumbnail PNG.
pub const MAX_THUMB_SIDE_PX: u32 = 160;

/// Maximum source width or height (in pixels) allowed before decoding is skipped
/// (decompression-bomb guard).
pub const MAX_SOURCE_SIDE_PX: u32 = 8192;

/// Maximum raw input byte length accepted by [`build_thumbnail_png`].
pub const MAX_THUMB_INPUT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum cached thumbnail PNG size read back from disk (`1 MiB` safety cap).
const MAX_CACHED_PNG_BYTES: u64 = 1024 * 1024;

/// Maximum `manifest.json` size read back from disk (`1 MiB` safety cap).
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Maximum decode allocation budget (256 MiB) enforced via `image::Limits`.
const MAX_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum number of image-bearing user message entries retained per `(lane, session_key)`.
pub const MAX_MANIFEST_ENTRIES: usize = 50;

/// Synthetic line emitted by `CodexHistory` (`vendor/agent-chat/crates/host/src/codex_history.rs`)
/// for each non-text (image) content block in a Codex `userMessage`.
pub const CODEX_OMITTED_NON_TEXT_PLACEHOLDER: &str = "［テキスト以外の入力は省略されています］";

/// Strip leading and trailing Codex non-text placeholder lines (`［テキスト以外の入力は省略されています］`),
/// returning `(remaining_trimmed_text, stripped_placeholder_count)`.
#[must_use]
pub fn strip_codex_omitted_placeholders(text: &str) -> (&str, usize) {
    let mut rest = text.trim();
    let mut count = 0usize;
    while let Some(before) = rest.strip_suffix(CODEX_OMITTED_NON_TEXT_PLACEHOLDER) {
        count += 1;
        rest = before.trim_end_matches(['\r', '\n']).trim();
    }
    while let Some(after) = rest.strip_prefix(CODEX_OMITTED_NON_TEXT_PLACEHOLDER) {
        count += 1;
        rest = after.trim_start_matches(['\r', '\n']).trim();
    }
    (rest, count)
}

static NEXT_THUMB_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_supported_raster_format(format: image::ImageFormat) -> bool {
    matches!(
        format,
        image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::WebP
            | image::ImageFormat::Gif
    )
}

/// Inspect raster image bytes without allocating full pixel buffers, enforcing size,
/// format allowlist (PNG / JPEG / WebP / GIF), and [`MAX_SOURCE_SIDE_PX`] guards.
#[must_use]
pub fn inspect_safe_raster_header(
    bytes: &[u8],
    max_input_bytes: usize,
) -> Option<(image::ImageFormat, u32, u32)> {
    if bytes.is_empty() || bytes.len() > max_input_bytes {
        return None;
    }
    let guessed = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let format = guessed.format()?;
    if !is_supported_raster_format(format) {
        return None;
    }
    let (w, h) = image::ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .ok()?;
    if w == 0 || h == 0 || w > MAX_SOURCE_SIDE_PX || h > MAX_SOURCE_SIDE_PX {
        return None;
    }
    Some((format, w, h))
}

/// Safely decode raster image bytes with size, header-dimension, and decode-allocation guards.
#[must_use]
pub fn decode_safe_raster(bytes: &[u8], max_input_bytes: usize) -> Option<image::DynamicImage> {
    let (format, _, _) = inspect_safe_raster_header(bytes, max_input_bytes)?;

    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE_PX);
    limits.max_image_height = Some(MAX_SOURCE_SIDE_PX);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);

    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    if decoded.width() == 0
        || decoded.height() == 0
        || decoded.width() > MAX_SOURCE_SIDE_PX
        || decoded.height() > MAX_SOURCE_SIDE_PX
    {
        return None;
    }
    Some(decoded)
}

/// Downscale raw raster image bytes (PNG / JPEG / WebP / GIF) into an 8-bit RGBA PNG
/// whose longer side is at most `max_side_px`.
#[must_use]
pub fn build_scaled_png(
    bytes: &[u8],
    max_side_px: u32,
    max_input_bytes: usize,
) -> Option<Arc<[u8]>> {
    if max_side_px == 0 {
        return None;
    }
    let decoded = decode_safe_raster(bytes, max_input_bytes)?;
    let scaled = if decoded.width() > max_side_px || decoded.height() > max_side_px {
        decoded.resize(
            max_side_px,
            max_side_px,
            image::imageops::FilterType::CatmullRom,
        )
    } else {
        decoded
    };

    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(scaled.into_rgba8())
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(Arc::from(out))
}

/// Downscale raw raster image bytes (PNG / JPEG / WebP / GIF) into an 8-bit RGBA PNG
/// whose longer side is at most [`MAX_THUMB_SIDE_PX`].
///
/// Returns `None` without error when the input is empty, exceeds size/dimension guards,
/// uses an unsupported format, or fails to decode.
#[must_use]
pub fn build_thumbnail_png(bytes: &[u8]) -> Option<Arc<[u8]>> {
    build_scaled_png(bytes, MAX_THUMB_SIDE_PX, MAX_THUMB_INPUT_BYTES)
}

/// Construct a shared [`gpui::Image`] from PNG bytes.
#[must_use]
pub fn gpui_image_from_png(png: &Arc<[u8]>) -> Arc<gpui::Image> {
    Arc::new(gpui::Image::from_bytes(
        gpui::ImageFormat::Png,
        png.to_vec(),
    ))
}

/// Derive a path-safe 16-character lowercase hex directory key for `(lane, session_key)`.
#[must_use]
pub fn session_dir_key(lane: &str, session_key: u32) -> String {
    let mut hasher = Sha256::new();
    hasher.update((lane.len() as u64).to_le_bytes());
    hasher.update(lane.as_bytes());
    hasher.update(session_key.to_le_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for &b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn is_safe_thumb_filename(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".png") else {
        return false;
    };
    !stem.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn read_regular_file_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > cap {
        return None;
    }
    let mut out = Vec::new();
    let file = fs::File::open(path).ok()?;
    file.take(cap + 1).read_to_end(&mut out).ok()?;
    (out.len() as u64 <= cap).then_some(out)
}

fn validate_cached_png(bytes: &[u8]) -> bool {
    if bytes.is_empty() || (bytes.len() as u64) > MAX_CACHED_PNG_BYTES {
        return false;
    }
    let Ok((w, h)) = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png)
        .into_dimensions()
    else {
        return false;
    };
    if w == 0 || h == 0 || w > MAX_THUMB_SIDE_PX || h > MAX_THUMB_SIDE_PX {
        return false;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_THUMB_SIDE_PX);
    limits.max_image_height = Some(MAX_THUMB_SIDE_PX);
    limits.max_alloc = Some(4 * 1024 * 1024);
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    reader.limits(limits);
    reader.decode().is_ok()
}

fn atomic_write_file(dir: &Path, target_name: &str, contents: &[u8]) -> std::io::Result<()> {
    let seq = NEXT_THUMB_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = dir.join(format!(".{target_name}.tmp-{pid}-{seq:x}"));
    let target_path = dir.join(target_name);
    if let Err(err) = fs::write(&tmp_path, contents) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, &target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Single persisted user-message thumbnail entry in `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbManifestEntry {
    #[serde(default)]
    pub entry_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub text_trimmed: String,
    pub image_count: usize,
    #[serde(default)]
    pub thumb_files: Vec<String>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbManifest {
    #[serde(default)]
    pub entries: Vec<ThumbManifestEntry>,
}

/// Restored thumbnail metadata for a replayed `ChatItem::User`.
#[derive(Debug, Clone, Default)]
pub struct RestoredThumbnails {
    pub image_count: usize,
    pub thumbnails: Vec<Arc<gpui::Image>>,
}

/// Filesystem-backed thumbnail cache scoped to a configurable base directory.
#[derive(Debug, Clone)]
pub struct ThumbCacheStore {
    base_dir: PathBuf,
    boot_id: Arc<str>,
}

fn current_process_boot_id() -> Arc<str> {
    static BOOT_ID: std::sync::OnceLock<Arc<str>> = std::sync::OnceLock::new();
    Arc::clone(
        BOOT_ID.get_or_init(|| Arc::from(format!("{}-{:x}", std::process::id(), now_epoch_ms()))),
    )
}

impl ThumbCacheStore {
    /// Create a store rooted at `base_dir` (pass a temporary directory in all tests).
    #[must_use]
    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            boot_id: current_process_boot_id(),
        }
    }

    #[cfg(test)]
    #[must_use]
    fn with_boot_id(mut self, boot_id: &str) -> Self {
        self.boot_id = Arc::from(boot_id);
        self
    }

    /// Production store rooted at `<state_dir>/scratch/chat-thumbs` (7-day `vp tidy` TTL).
    #[must_use]
    pub fn default_state_dir() -> Self {
        Self::new(vp_paths::vp_state_dir().join("scratch").join("chat-thumbs"))
    }

    #[must_use]
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    #[must_use]
    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    #[must_use]
    pub fn session_dir(&self, lane: &str, session_key: u32) -> PathBuf {
        self.base_dir.join(session_dir_key(lane, session_key))
    }

    /// Persist a submitted user prompt's thumbnails (`image_count > 0`) and rotate past 50 entries.
    pub fn record_submission(
        &self,
        lane: &str,
        session_key: u32,
        client_id: Option<&str>,
        text: &str,
        image_count: usize,
        thumb_pngs: &[Option<Arc<[u8]>>],
    ) {
        if image_count == 0 {
            return;
        }
        let dir = self.session_dir(lane, session_key);
        if fs::create_dir_all(&dir).is_err() {
            return;
        }

        let created_at_ms = now_epoch_ms();
        let seq = NEXT_THUMB_SEQ.fetch_add(1, Ordering::Relaxed);
        let entry_id = format!("{created_at_ms:012x}-{seq:04x}");

        let mut thumb_files = Vec::new();
        for (idx, maybe_png) in thumb_pngs.iter().enumerate() {
            let Some(png) = maybe_png else {
                continue;
            };
            let fname = format!("{entry_id}-{idx}.png");
            if is_safe_thumb_filename(&fname) && atomic_write_file(&dir, &fname, png).is_ok() {
                thumb_files.push(fname);
            }
        }

        let mut manifest = self.load_manifest(lane, session_key);
        manifest.entries.push(ThumbManifestEntry {
            entry_id,
            boot_id: Some(self.boot_id.to_string()),
            client_id: client_id.filter(|s| !s.is_empty()).map(str::to_string),
            text_trimmed: text.trim().to_string(),
            image_count,
            thumb_files: thumb_files.clone(),
            created_at_ms,
        });
        if manifest.entries.len() > MAX_MANIFEST_ENTRIES {
            let overflow = manifest.entries.len() - MAX_MANIFEST_ENTRIES;
            manifest.entries.drain(0..overflow);
        }

        if !self.save_manifest_and_gc(&dir, &manifest) {
            for fname in &thumb_files {
                let _ = fs::remove_file(dir.join(fname));
            }
        }
    }

    /// Remove the most recent entry (and its PNG files) created during the current process boot
    /// matching `client_id` when a submission RPC fails.
    pub fn remove_by_client_id(&self, lane: &str, session_key: u32, client_id: &str) {
        if client_id.is_empty() {
            return;
        }
        let dir = self.session_dir(lane, session_key);
        if !dir.exists() {
            return;
        }
        let mut manifest = self.load_manifest(lane, session_key);
        if let Some(pos) = manifest.entries.iter().rposition(|entry| {
            entry.client_id.as_deref() == Some(client_id)
                && entry.boot_id.as_deref() == Some(&*self.boot_id)
        }) {
            manifest.entries.remove(pos);
            let _ = self.save_manifest_and_gc(&dir, &manifest);
        }
    }

    fn save_manifest_and_gc(&self, dir: &Path, manifest: &ThumbManifest) -> bool {
        let Ok(json_bytes) = serde_json::to_vec_pretty(manifest) else {
            return false;
        };
        if atomic_write_file(dir, "manifest.json", &json_bytes).is_err() {
            return false;
        }
        let referenced: HashSet<&str> = manifest
            .entries
            .iter()
            .flat_map(|e| e.thumb_files.iter().map(String::as_str))
            .collect();
        if let Ok(read_dir) = fs::read_dir(dir) {
            for entry in read_dir.flatten() {
                let fname = entry.file_name();
                let Some(name) = fname.to_str() else {
                    continue;
                };
                if !name.starts_with('.') && name.ends_with(".png") && !referenced.contains(name) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        true
    }

    /// Load the current [`ThumbManifest`] for `(lane, session_key)` (empty on missing/corrupt file).
    #[must_use]
    pub fn load_manifest(&self, lane: &str, session_key: u32) -> ThumbManifest {
        let path = self.session_dir(lane, session_key).join("manifest.json");
        let Some(bytes) = read_regular_file_capped(&path, MAX_MANIFEST_BYTES) else {
            return ThumbManifest::default();
        };
        serde_json::from_slice::<ThumbManifest>(&bytes).unwrap_or_default()
    }

    /// Create a fresh replay cursor positioned at the start of `(lane, session_key)`'s manifest.
    #[must_use]
    pub fn begin_replay(&self, lane: &str, session_key: u32) -> ThumbReplayCursor {
        ThumbReplayCursor {
            lane: lane.to_string(),
            session_key,
            boot_id: Arc::clone(&self.boot_id),
            entries: self.load_manifest(lane, session_key).entries,
            cursor: 0,
        }
    }

    /// Load valid cached PNG thumbnails listed in `entry.thumb_files` from disk.
    #[must_use]
    pub fn load_entry_thumbnails(
        &self,
        lane: &str,
        session_key: u32,
        entry: &ThumbManifestEntry,
    ) -> RestoredThumbnails {
        let dir = self.session_dir(lane, session_key);
        let mut thumbnails = Vec::with_capacity(entry.thumb_files.len());
        for fname in &entry.thumb_files {
            if !is_safe_thumb_filename(fname) {
                continue;
            }
            let path = dir.join(fname);
            let Some(bytes) = read_regular_file_capped(&path, MAX_CACHED_PNG_BYTES) else {
                continue;
            };
            if !validate_cached_png(&bytes) {
                continue;
            }
            let arc_png: Arc<[u8]> = Arc::from(bytes);
            thumbnails.push(gpui_image_from_png(&arc_png));
        }
        RestoredThumbnails {
            image_count: entry.image_count.max(thumbnails.len()),
            thumbnails,
        }
    }
}

/// Chronological cursor matching replayed `UserMessage` events against a session's manifest.
#[derive(Debug, Clone)]
pub struct ThumbReplayCursor {
    lane: String,
    session_key: u32,
    boot_id: Arc<str>,
    entries: Vec<ThumbManifestEntry>,
    cursor: usize,
}

impl ThumbReplayCursor {
    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.cursor >= self.entries.len()
    }

    /// Match the next replayed user message by current-boot `client_id` + text (if present) or
    /// forward chronological `entry.text_trimmed == text.trim()`, advancing the cursor only on a hit.
    #[must_use]
    pub fn match_next(
        &mut self,
        text: &str,
        client_id: Option<&str>,
        store: &ThumbCacheStore,
    ) -> Option<RestoredThumbnails> {
        if self.is_exhausted() {
            return None;
        }
        let trimmed = text.trim();
        let (stripped, placeholder_count) = strip_codex_omitted_placeholders(trimmed);
        let text_matches = |entry_text: &str| {
            entry_text == trimmed || (placeholder_count > 0 && entry_text == stripped)
        };
        if let Some(cid) = client_id.filter(|s| !s.is_empty())
            && let Some(rel_idx) = self.entries[self.cursor..].iter().position(|entry| {
                entry.client_id.as_deref() == Some(cid)
                    && entry.boot_id.as_deref() == Some(&*self.boot_id)
                    && text_matches(&entry.text_trimmed)
            })
        {
            let matched_idx = self.cursor + rel_idx;
            self.cursor = matched_idx + 1;
            return Some(store.load_entry_thumbnails(
                &self.lane,
                self.session_key,
                &self.entries[matched_idx],
            ));
        }

        let rel_idx = self.entries[self.cursor..]
            .iter()
            .position(|entry| text_matches(&entry.text_trimmed))?;
        let matched_idx = self.cursor + rel_idx;
        self.cursor = matched_idx + 1;
        Some(store.load_entry_thumbnails(&self.lane, self.session_key, &self.entries[matched_idx]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn make_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Jpeg)
            .unwrap();
        out
    }

    fn make_gif(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Gif)
            .unwrap();
        out
    }

    fn make_webp(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::WebP)
            .unwrap();
        out
    }

    /// Craft a 33-byte PNG header with arbitrary `width x height` in IHDR without allocating pixels.
    fn fake_png_header(width: u32, height: u32) -> Vec<u8> {
        let mut buf = Vec::with_capacity(33);
        buf.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        buf.extend_from_slice(&13u32.to_be_bytes()); // IHDR length
        buf.extend_from_slice(b"IHDR");
        buf.extend_from_slice(&width.to_be_bytes());
        buf.extend_from_slice(&height.to_be_bytes());
        buf.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        buf.extend_from_slice(&0u32.to_be_bytes()); // dummy CRC
        buf
    }

    #[test]
    fn build_thumbnail_png_downscales_png_jpeg_webp_and_gif_within_160px() {
        let large_png = make_png(640, 320, [20, 140, 220, 255]);
        let thumb_png = build_thumbnail_png(&large_png).expect("640x320 PNG must produce thumb");
        let (tw, th) =
            image::ImageReader::with_format(Cursor::new(&*thumb_png), image::ImageFormat::Png)
                .into_dimensions()
                .expect("output must be valid PNG");
        assert_eq!((tw, th), (160, 80));

        let large_jpeg = make_jpeg(400, 500, [220, 60, 40]);
        let thumb_jpg = build_thumbnail_png(&large_jpeg).expect("400x500 JPEG must produce thumb");
        let (jw, jh) =
            image::ImageReader::with_format(Cursor::new(&*thumb_jpg), image::ImageFormat::Png)
                .into_dimensions()
                .expect("JPEG thumb output must be valid PNG");
        assert_eq!((jw, jh), (128, 160));

        let large_webp = make_webp(320, 160, [80, 180, 90, 255]);
        let thumb_webp = build_thumbnail_png(&large_webp).expect("320x160 WebP must produce thumb");
        let (ww, wh) =
            image::ImageReader::with_format(Cursor::new(&*thumb_webp), image::ImageFormat::Png)
                .into_dimensions()
                .unwrap();
        assert_eq!((ww, wh), (160, 80));

        let large_gif = make_gif(200, 400, [240, 200, 20, 255]);
        let thumb_gif = build_thumbnail_png(&large_gif).expect("200x400 GIF must produce thumb");
        let (gw, gh) =
            image::ImageReader::with_format(Cursor::new(&*thumb_gif), image::ImageFormat::Png)
                .into_dimensions()
                .unwrap();
        assert_eq!((gw, gh), (80, 160));

        // Small <=160px PNG stays valid and un-enlarged.
        let small_png = make_png(48, 32, [10, 20, 30, 255]);
        let small_thumb = build_thumbnail_png(&small_png).expect("48x32 PNG must produce thumb");
        let (sw, sh) =
            image::ImageReader::with_format(Cursor::new(&*small_thumb), image::ImageFormat::Png)
                .into_dimensions()
                .unwrap();
        assert_eq!((sw, sh), (48, 32));

        let gpui_img = gpui_image_from_png(&small_thumb);
        assert_eq!(gpui_img.format, gpui::ImageFormat::Png);
        assert_eq!(gpui_img.bytes(), &*small_thumb);
    }

    #[test]
    fn build_thumbnail_png_rejects_huge_headers_and_corrupt_bytes_safely() {
        // Decompression bomb headers (> 8192px) must be rejected before pixel allocation.
        assert!(build_thumbnail_png(&fake_png_header(8193, 64)).is_none());
        assert!(build_thumbnail_png(&fake_png_header(64, 9000)).is_none());
        assert!(build_thumbnail_png(&fake_png_header(0, 100)).is_none());
        // Truncated valid-dimension header with missing IDAT must also return None (not broken PNG).
        assert!(build_thumbnail_png(&fake_png_header(64, 64)).is_none());
        // Dummy bytes used by clipboard unit tests must safely return None.
        assert!(build_thumbnail_png(&[1, 2, 3, 4]).is_none());
        assert!(build_thumbnail_png(&[]).is_none());
    }

    #[test]
    fn session_dir_key_is_16_hex_collision_resistant_and_traversal_proof() {
        let k1 = session_dir_key("../../etc/passwd", 1);
        assert_eq!(k1.len(), 16);
        assert!(k1.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert_ne!(k1, session_dir_key("../../etc/passwd", 2));
        assert_ne!(
            session_dir_key("vp/lane/lead", 1),
            session_dir_key("vp/lane/sub", 1)
        );
    }

    #[test]
    fn store_persists_rotates_at_50_cleans_orphan_pngs_and_removes_failed_client_id() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ThumbCacheStore::new(tmp.path().join("chat-thumbs"));
        let thumb_a = build_thumbnail_png(&make_png(32, 32, [255, 0, 0, 255])).unwrap();
        let thumb_b = build_thumbnail_png(&make_png(32, 32, [0, 255, 0, 255])).unwrap();

        // Plant an orphan .png before rotation to verify cleanup removes unreferenced PNGs.
        let sdir = store.session_dir("vp/lane/lead", 1);
        fs::create_dir_all(&sdir).unwrap();
        fs::write(sdir.join("orphan-stale.png"), b"stale").unwrap();

        for i in 0..55u32 {
            store.record_submission(
                "vp/lane/lead",
                1,
                Some(&format!("cid-{i}")),
                &format!("  msg {i}  "),
                2,
                &[Some(Arc::clone(&thumb_a)), Some(Arc::clone(&thumb_b))],
            );
        }

        let manifest = store.load_manifest("vp/lane/lead", 1);
        assert_eq!(manifest.entries.len(), MAX_MANIFEST_ENTRIES);
        assert_eq!(manifest.entries[0].text_trimmed, "msg 5");
        assert_eq!(manifest.entries[49].text_trimmed, "msg 54");

        // Exactly 50 * 2 = 100 PNG files + 1 manifest.json must exist (no .tmp, no evicted, no orphan).
        let files: HashSet<String> = fs::read_dir(&sdir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(files.contains("manifest.json"));
        assert!(!files.contains("orphan-stale.png"));
        assert!(!files.iter().any(|f| f.contains(".tmp")));
        let png_count = files.iter().filter(|f| f.ends_with(".png")).count();
        assert_eq!(png_count, MAX_MANIFEST_ENTRIES * 2);

        // Failed submission cleanup removes the entry and its PNGs.
        store.remove_by_client_id("vp/lane/lead", 1, "cid-54");
        let after_rm = store.load_manifest("vp/lane/lead", 1);
        assert_eq!(after_rm.entries.len(), 49);
        assert_eq!(after_rm.entries.last().unwrap().text_trimmed, "msg 53");
        let png_after_rm = fs::read_dir(&sdir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".png")
            })
            .count();
        assert_eq!(png_after_rm, 49 * 2);
    }

    #[test]
    fn replay_cursor_matches_chronologically_with_duplicates_non_image_turns_and_missing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ThumbCacheStore::new(tmp.path().join("chat-thumbs"));
        let red = build_thumbnail_png(&make_png(24, 24, [250, 10, 10, 255])).unwrap();
        let blue = build_thumbnail_png(&make_png(24, 24, [10, 10, 250, 255])).unwrap();
        let green = build_thumbnail_png(&make_png(24, 24, [10, 250, 10, 255])).unwrap();

        // 1) Old entry that gets truncated from daemon replay
        store.record_submission(
            "vp/lane/lead",
            1,
            Some("c-old"),
            "古いスクショ",
            1,
            &[Some(Arc::clone(&red))],
        );
        // 2) First "これ見て" (1 image: red)
        store.record_submission(
            "vp/lane/lead",
            1,
            Some("c-1"),
            "これ見て",
            1,
            &[Some(Arc::clone(&red))],
        );
        // 3) Empty text (image-only)
        store.record_submission(
            "vp/lane/lead",
            1,
            Some("c-empty"),
            "   ",
            1,
            &[Some(Arc::clone(&green))],
        );
        // 4) Second "これ見て" (2 images: blue + None fallback)
        store.record_submission(
            "vp/lane/lead",
            1,
            Some("c-2"),
            "  これ見て \n",
            2,
            &[Some(Arc::clone(&blue)), None],
        );

        let mut cursor = store.begin_replay("vp/lane/lead", 1);

        // Text-only turn before any image turn must NOT consume or break cursor.
        assert!(
            cursor
                .match_next("テキストのみの発言", None, &store)
                .is_none()
        );

        // First "これ見て" skips truncated "古いスクショ" and matches entry #2 (red, count 1).
        let r1 = cursor
            .match_next("これ見て", None, &store)
            .expect("first これ見て must match");
        assert_eq!(r1.image_count, 1);
        assert_eq!(r1.thumbnails.len(), 1);
        assert_eq!(r1.thumbnails[0].bytes(), &*red);

        // Truncated "古いスクショ" cannot match out-of-order later!
        assert!(cursor.match_next("古いスクショ", None, &store).is_none());

        // Another text-only turn in between.
        assert!(cursor.match_next("了解ありがとう", None, &store).is_none());

        // Empty text matches entry #3 (green).
        let r_empty = cursor
            .match_next("", None, &store)
            .expect("empty text image turn must match");
        assert_eq!(r_empty.image_count, 1);
        assert_eq!(r_empty.thumbnails.len(), 1);
        assert_eq!(r_empty.thumbnails[0].bytes(), &*green);

        // Second "これ見て" matches entry #4 (blue, image_count 2 even though 2nd thumb was None).
        let r2 = cursor
            .match_next("これ見て", None, &store)
            .expect("second これ見て must match");
        assert_eq!(r2.image_count, 2);
        assert_eq!(r2.thumbnails.len(), 1);
        assert_eq!(r2.thumbnails[0].bytes(), &*blue);
        assert!(cursor.is_exhausted());

        // Simulate deleted PNG files on disk -> degrades gracefully (no panic, image_count kept).
        let sdir = store.session_dir("vp/lane/lead", 1);
        for entry in fs::read_dir(&sdir).unwrap().flatten() {
            if entry.file_name().to_string_lossy().ends_with(".png") {
                fs::remove_file(entry.path()).unwrap();
            }
        }
        let mut cursor_missing_png = store.begin_replay("vp/lane/lead", 1);
        let degraded = cursor_missing_png
            .match_next("これ見て", None, &store)
            .expect("manifest entry still restores image_count when PNGs were cleaned");
        assert_eq!(degraded.image_count, 1);
        assert!(degraded.thumbnails.is_empty());

        // Simulate corrupt manifest.json -> degrades gracefully to empty manifest.
        fs::write(sdir.join("manifest.json"), b"{corrupt json").unwrap();
        let mut cursor_corrupt = store.begin_replay("vp/lane/lead", 1);
        assert!(
            cursor_corrupt
                .match_next("これ見て", None, &store)
                .is_none()
        );
    }

    #[test]
    fn cross_boot_reused_client_id_never_deletes_or_hijacks_prior_boot_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("chat-thumbs");
        let boot1 = ThumbCacheStore::new(base.clone()).with_boot_id("boot-1");
        let boot2 = ThumbCacheStore::new(base).with_boot_id("boot-2");
        let red = build_thumbnail_png(&make_png(20, 20, [240, 10, 10, 255])).unwrap();
        let blue = build_thumbnail_png(&make_png(20, 20, [10, 10, 240, 255])).unwrap();

        // Boot 1 sends image message with gpui-req-1 ("boot1の画像").
        boot1.record_submission(
            "vp/lane/lead",
            1,
            Some("gpui-req-1"),
            "boot1の画像",
            1,
            std::slice::from_ref(&Some(Arc::clone(&red))),
        );

        // Boot 2 restarts NEXT_CHAT_REQ_ID from 1: a failed submission with gpui-req-1 in Boot 2
        // MUST NOT delete Boot 1's persisted gpui-req-1 entry or its PNG!
        boot2.remove_by_client_id("vp/lane/lead", 1, "gpui-req-1");
        assert_eq!(boot2.load_manifest("vp/lane/lead", 1).entries.len(), 1);

        // Boot 2 now succeeds with gpui-req-1 ("boot2の画像").
        boot2.record_submission(
            "vp/lane/lead",
            1,
            Some("gpui-req-1"),
            "boot2の画像",
            1,
            std::slice::from_ref(&Some(Arc::clone(&blue))),
        );
        assert_eq!(boot2.load_manifest("vp/lane/lead", 1).entries.len(), 2);

        // In Boot 2 replay, an earlier text-only turn that happens to carry client_id "gpui-req-1"
        // with different text ("画像なしの発言") MUST NOT hijack either image entry!
        let mut cursor = boot2.begin_replay("vp/lane/lead", 1);
        assert!(
            cursor
                .match_next("画像なしの発言", Some("gpui-req-1"), &boot2)
                .is_none(),
            "client_id match must also verify boot_id and text_trimmed"
        );
        let r1 = cursor
            .match_next("boot1の画像", None, &boot2)
            .expect("boot1 entry must still match chronologically");
        assert_eq!(r1.thumbnails[0].bytes(), &*red);
        let r2 = cursor
            .match_next("boot2の画像", Some("gpui-req-1"), &boot2)
            .expect("boot2 entry must match its own boot_id + client_id + text");
        assert_eq!(r2.thumbnails[0].bytes(), &*blue);
    }
}
