//! Chat 本文のローカルファイル参照（`file://` リンク・`![alt](path)`・素の `file:///` URL）を拾い、
//! メディア棚・ライトボックス・Board へのピン・外部で開く、を支える。
//!
//! - Calculations（純粋）:
//!   - [`classify_local_file_kind`]: 拡張子で Image / Drawio / Html / Other に分ける
//!   - [`local_path_from_reference`]: リンク先 / 画像 src をローカル絶対 path にする（UNC・NUL・遠隔 host を拒否）
//!   - [`extract_local_file_refs`]: Markdown 本文から参照を出現順・path 重複は先勝ちで集める
//!   - [`media_shelf_entries`]: 棚に出すもの（実在する Image / Drawio / Html）だけに絞る
//!   - [`build_board_image_thumb_data_uri`] / [`decode_image_data_uri`] / [`image_show_body`] / [`html_show_body`]:
//!     Board の `show`（`Content::Image` / `Content::Html`）とフォールバック thumb 復元
//!   - [`default_open_command`]: OS 既定アプリで開くコマンド
//! - Actions（I/O。UI スレッドで呼ばない）:
//!   - [`read_capped`] / [`image_file_key`] / [`load_local_image_for_display`] / [`load_shelf_thumbnail`] / [`open_with_default_app`]

use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, TextMergeStream};
use serde_json::Value;

use super::thumb_cache::{
    build_scaled_png, decode_safe_raster, gpui_image_from_png, inspect_safe_raster_header,
};
use crate::ui::buffer::{MarkdownLinkTarget, classify_markdown_link, find_bare_file_urls};

/// 1 メッセージの棚に並べる上限（巨大なログ貼り付けで棚が画面を埋めないように）。
pub const MAX_SHELF_ENTRIES: usize = 12;

/// 原寸表示・縮小生成のためにローカル画像ファイルを読む時の安全上限（64 MiB）。
pub const MAX_DISPLAY_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

/// SVG をそのまま読み込むときの上限（4 MiB）。
pub const MAX_SVG_DISPLAY_BYTES: u64 = 4 * 1024 * 1024;

/// Board へ SVG を送るときの生ファイル上限（768 KiB。base64 後に 1 MiB data URI 上限へ収まる最大値）。
pub const MAX_BOARD_SVG_SOURCE_BYTES: usize = 768 * 1024;

/// メディア棚カードの縮小サムネイル長辺（カード幅 200px・Retina 2x 考慮で 320px）。
pub const SHELF_THUMB_MAX_SIDE_PX: u32 = 320;

/// Board へ送る `Content::Image.thumb` の長辺目安。
pub const BOARD_IMAGE_THUMB_MAX_SIDE_PX: u32 = 1280;

/// Board へ送る `Content::Image.thumb`（data URI）の目標サイズ（384 KiB）。
/// PNG で超える写真系は JPEG へ落として複数枚ピンでも Unison 8 MiB 上限へ余裕を残す。
pub const BOARD_IMAGE_THUMB_TARGET_BYTES: usize = 384 * 1024;

/// Board へ送る `Content::Image.thumb`（data URI）の厳格上限（daemon 側 `MAX_BOARD_IMAGE_THUMB_BYTES` と同一 = 1 MiB）。
pub const MAX_BOARD_IMAGE_THUMB_DATA_URI_BYTES: usize = 1024 * 1024;

/// Board へ HTML を送るときの上限。
pub const MAX_BOARD_HTML_BYTES: u64 = 4 * 1024 * 1024;

/// ファイルの内容同一性を判定する軽量キー（同パス上書き時のキャッシュ無効化に使う）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageFileKey {
    pub path: PathBuf,
    pub modified: Option<SystemTime>,
    pub len: u64,
}

/// ローカルファイルの種類（Chat のメディア棚と Board 連携の振り分け）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalFileKind {
    /// `.png` / `.jpg` / `.jpeg` / `.webp` / `.svg`
    Image,
    /// `.drawio` / `.drawio.svg` / `.drawio.xml`（draw.io として扱う方を優先）
    Drawio,
    /// `.html` / `.htm`
    Html,
    /// 上記以外（棚に出さない・外部でも開かない）
    Other,
}

impl LocalFileKind {
    /// 棚・Board・外部で開く、の対象になる種類か。
    #[must_use]
    pub fn is_media(self) -> bool {
        !matches!(self, Self::Other)
    }
}

/// 拡張子で種類を決める（大文字小文字は区別しない）。
#[must_use]
pub fn classify_local_file_kind(path: &Path) -> LocalFileKind {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return LocalFileKind::Other;
    };
    if crate::drawio::is_drawio_path(name) {
        return LocalFileKind::Drawio;
    }
    let lower = name.to_ascii_lowercase();
    let Some((stem, ext)) = lower.rsplit_once('.') else {
        return LocalFileKind::Other;
    };
    if stem.is_empty() {
        // `.png` のような拡張子だけの名前は画像として扱わない
        return LocalFileKind::Other;
    }
    match ext {
        "png" | "jpg" | "jpeg" | "webp" | "svg" => LocalFileKind::Image,
        "html" | "htm" => LocalFileKind::Html,
        _ => LocalFileKind::Other,
    }
}

/// 画像の MIME（Board の data URI 用）。
#[must_use]
pub fn image_mime(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

/// リンク先 / 画像 src をローカル絶対 path にする。
///
/// - `file://` は既存の [`classify_markdown_link`]（パーセントデコード・`#L..` 除去・NUL / UNC /
///   遠隔 host 拒否）にそのまま任せ、サニタイズ方針を二重に持たない
/// - スキーム無しの絶対 path（`![alt](/Users/me/a.png)`）はデコードせずに受ける
/// - 相対 path・他のスキーム（`https:` / `data:` / `javascript:` 等）は対象外
#[must_use]
pub fn local_path_from_reference(dest: &str) -> Option<PathBuf> {
    let t = dest.trim();
    if t.is_empty() || t.chars().any(char::is_control) {
        return None;
    }
    if t.get(..7)
        .is_some_and(|h| h.eq_ignore_ascii_case("file://"))
    {
        return match classify_markdown_link(t) {
            MarkdownLinkTarget::FilePath { path, .. } => Some(path),
            _ => None,
        };
    }
    if t.contains("://")
        || t.starts_with("//")
        || t.starts_with("\\\\")
        || t.starts_with("/\\")
        || t.starts_with("\\/")
    {
        return None;
    }
    // `C:` のような 1 文字以外のスキーム（`data:` / `javascript:` / `mailto:`）は弾く
    if let Some((scheme, _)) = t.split_once(':')
        && scheme.len() > 1
        && !scheme.contains(['/', '\\'])
    {
        return None;
    }
    let path = PathBuf::from(t);
    (path.is_absolute() && path.file_name().is_some()).then_some(path)
}

/// 本文で見つかったローカルファイル参照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFileRef {
    pub path: PathBuf,
    pub kind: LocalFileKind,
}

/// Markdown 本文からローカルファイル参照を出現順に集める（path 重複は先勝ち）。
///
/// 拾うもの: `[label](file:///…)`、`![alt](file:///…)` / `![alt](/abs/path)`、本文中の素の `file:///…`。
/// コードブロック・インラインコードの中は拾わない（例示の path を棚に出さない）。
#[must_use]
pub fn extract_local_file_refs(md: &str) -> Vec<LocalFileRef> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut found: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        if !found.contains(&path) {
            found.push(path);
        }
    };
    let mut in_code_block = false;
    let mut link_depth = 0usize;
    // 描画側（`parse_markdown_ast`）と同じく Text を結合してから見る。結合しないと `_` / `[` で
    // 分かれた断片ごとに素の URL を探し、`file:///s/_a.png` を `file:///s/` で切ってしまう。
    for event in TextMergeStream::new(Parser::new_ext(md, opts)) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Start(Tag::Link { dest_url, .. }) => {
                link_depth = link_depth.saturating_add(1);
                // 通常リンクは `file://` のみ拾う（クリック時の `open_markdown_link` と対象を一致させる）
                if let MarkdownLinkTarget::FilePath { path, .. } = classify_markdown_link(&dest_url)
                {
                    push(path);
                }
            }
            Event::End(TagEnd::Link) => {
                link_depth = link_depth.saturating_sub(1);
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                if let Some(path) = local_path_from_reference(&dest_url) {
                    push(path);
                }
            }
            Event::Text(text) if !in_code_block && link_depth == 0 => {
                for url in find_bare_file_urls(&text) {
                    if let Some(path) = local_path_from_reference(url) {
                        push(path);
                    }
                }
            }
            _ => {}
        }
    }
    found
        .into_iter()
        .map(|path| LocalFileRef {
            kind: classify_local_file_kind(&path),
            path,
        })
        .collect()
}

/// 棚に出すもの: 実在する（`exists` が真）Image / Drawio / Html だけ、上限 [`MAX_SHELF_ENTRIES`]。
/// 実在確認は呼び出し側から差し込む（テストでは fs に触れない）。
#[must_use]
pub fn media_shelf_entries(
    refs: Vec<LocalFileRef>,
    exists: impl Fn(&Path) -> bool,
) -> Vec<LocalFileRef> {
    refs.into_iter()
        .filter(|r| r.kind.is_media() && exists(&r.path))
        .take(MAX_SHELF_ENTRIES)
        .collect()
}

/// 表示用のファイル名（取れなければ path 全体）。
#[must_use]
pub fn display_file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    )
}

pub fn is_svg_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
}

pub(crate) fn is_unc_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    raw.starts_with("//")
        || raw.starts_with("\\\\")
        || raw.starts_with("/\\")
        || raw.starts_with("\\/")
}

/// ローカル画像を読む前の正規化・種類確認（symlink 越しに任意ファイルを読ませない）。
fn canonicalize_local_image(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("絶対 path ではありません: {}", path.display()));
    }
    if is_unc_path(path) {
        return Err(format!(
            "UNC / ネットワーク path は読み込めません: {}",
            path.display()
        ));
    }
    let canonical = dunce::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if is_unc_path(&canonical) {
        return Err(format!(
            "UNC / ネットワーク path は読み込めません: {}",
            canonical.display()
        ));
    }
    if classify_local_file_kind(&canonical) != LocalFileKind::Image {
        return Err(format!(
            "画像ファイルではありません: {}",
            canonical.display()
        ));
    }
    Ok(canonical)
}

fn gpui_format_from_image_format(fmt: image::ImageFormat) -> Option<gpui::ImageFormat> {
    match fmt {
        image::ImageFormat::Png => Some(gpui::ImageFormat::Png),
        image::ImageFormat::Jpeg => Some(gpui::ImageFormat::Jpeg),
        image::ImageFormat::WebP => Some(gpui::ImageFormat::Webp),
        image::ImageFormat::Gif => Some(gpui::ImageFormat::Gif),
        _ => None,
    }
}

fn rgba_to_rgb_over_white(rgba: &image::RgbaImage) -> image::RgbImage {
    let mut rgb = image::RgbImage::new(rgba.width(), rgba.height());
    for (x, y, px) in rgba.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        let alpha = u16::from(a);
        let inv = 255 - alpha;
        let blend = |c: u8| ((u16::from(c) * alpha + 255 * inv + 127) / 255) as u8;
        rgb.put_pixel(x, y, image::Rgb([blend(r), blend(g), blend(b)]));
    }
    rgb
}

fn encode_jpeg_data_uri(img: &image::DynamicImage, max_side: u32, quality: u8) -> Option<String> {
    use base64::Engine as _;
    let scaled = if img.width() > max_side || img.height() > max_side {
        img.resize(max_side, max_side, image::imageops::FilterType::CatmullRom)
    } else {
        img.clone()
    };
    let rgb = rgba_to_rgb_over_white(&scaled.into_rgba8());
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    encoder.encode_image(&rgb).ok()?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(out);
    Some(format!("data:image/jpeg;base64,{b64}"))
}

/// Board の `Content::Image.thumb` 用に縮小 data URI を作る（calculation）。
///
/// - SVG はそのまま `data:image/svg+xml;base64,…` にする（1 MiB 上限）。
/// - ラスタ画像は [`decode_safe_raster`] の爆弾ガード（8192px / 256 MiB）を通し、長辺 1280px 以下に
///   縮小した PNG を作る。384 KiB を超える写真系は JPEG へ段階的に落として 1 MiB 以内へ収める。
pub fn build_board_image_thumb_data_uri(path: &Path, bytes: &[u8]) -> Result<String, String> {
    use base64::Engine as _;
    if bytes.is_empty() {
        return Err(format!("空の画像ファイルです: {}", path.display()));
    }
    if is_svg_path(path) {
        if bytes.len() > MAX_BOARD_SVG_SOURCE_BYTES {
            return Err(format!(
                "SVG が Board サムネイル上限（生 {} KiB / data URI {} KiB）を超えています",
                MAX_BOARD_SVG_SOURCE_BYTES / 1024,
                MAX_BOARD_IMAGE_THUMB_DATA_URI_BYTES / 1024
            ));
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        let uri = format!("data:image/svg+xml;base64,{b64}");
        if uri.len() > MAX_BOARD_IMAGE_THUMB_DATA_URI_BYTES {
            return Err(format!(
                "SVG が Board サムネイル上限（{} KiB）を超えています",
                MAX_BOARD_IMAGE_THUMB_DATA_URI_BYTES / 1024
            ));
        }
        return Ok(uri);
    }

    let decoded = decode_safe_raster(bytes, MAX_DISPLAY_IMAGE_BYTES as usize).ok_or_else(|| {
        format!(
            "画像を安全にデコードできません（非対応形式・壊れたデータ・または 8192px 超）: {}",
            path.display()
        )
    })?;
    let scaled = if decoded.width() > BOARD_IMAGE_THUMB_MAX_SIDE_PX
        || decoded.height() > BOARD_IMAGE_THUMB_MAX_SIDE_PX
    {
        decoded.resize(
            BOARD_IMAGE_THUMB_MAX_SIDE_PX,
            BOARD_IMAGE_THUMB_MAX_SIDE_PX,
            image::imageops::FilterType::CatmullRom,
        )
    } else {
        decoded
    };
    let mut png_out = Vec::new();
    if image::DynamicImage::ImageRgba8(scaled.to_rgba8())
        .write_to(&mut Cursor::new(&mut png_out), image::ImageFormat::Png)
        .is_ok()
    {
        let uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png_out)
        );
        if uri.len() <= BOARD_IMAGE_THUMB_TARGET_BYTES {
            return Ok(uri);
        }
    }

    for (side, quality) in [(BOARD_IMAGE_THUMB_MAX_SIDE_PX, 82), (960, 78), (640, 72)] {
        if let Some(uri) = encode_jpeg_data_uri(&scaled, side, quality)
            && uri.len() <= BOARD_IMAGE_THUMB_TARGET_BYTES
        {
            return Ok(uri);
        }
    }
    // 極めて高周波な画像でも 1 MiB の厳格上限に収まる最小縮小を試す
    if let Some(uri) = encode_jpeg_data_uri(&scaled, 512, 65)
        && uri.len() <= MAX_BOARD_IMAGE_THUMB_DATA_URI_BYTES
    {
        return Ok(uri);
    }
    Err(format!(
        "縮小サムネイルを上限内に収められませんでした: {}",
        path.display()
    ))
}

/// Board の `Content::Image.thumb` data URI を [`gpui::Image`] へ安全にデコードする（calculation）。
pub fn decode_image_data_uri(uri: &str) -> Result<Arc<gpui::Image>, String> {
    use base64::Engine as _;
    if uri.is_empty() {
        return Err("サムネイルデータが空です".to_string());
    }
    if uri.len() > MAX_BOARD_IMAGE_THUMB_DATA_URI_BYTES {
        return Err("サムネイルデータが上限を超えています".to_string());
    }
    let (expected_svg, rest) = if let Some(r) = uri.strip_prefix("data:image/svg+xml;base64,") {
        (true, r)
    } else if let Some(r) = [
        "data:image/png;base64,",
        "data:image/jpeg;base64,",
        "data:image/webp;base64,",
        "data:image/gif;base64,",
    ]
    .iter()
    .find_map(|p| uri.strip_prefix(p))
    {
        (false, r)
    } else {
        return Err("未対応の画像 data URI 形式です".to_string());
    };

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(rest.as_bytes())
        .map_err(|e| format!("base64 デコード失敗: {e}"))?;
    if bytes.is_empty() {
        return Err("画像データが空です".to_string());
    }
    if expected_svg {
        return Ok(Arc::new(gpui::Image::from_bytes(
            gpui::ImageFormat::Svg,
            bytes,
        )));
    }
    let (fmt, _, _) = inspect_safe_raster_header(&bytes, MAX_BOARD_IMAGE_THUMB_DATA_URI_BYTES)
        .ok_or_else(|| "画像ヘッダの検証に失敗しました".to_string())?;
    if decode_safe_raster(&bytes, MAX_BOARD_IMAGE_THUMB_DATA_URI_BYTES).is_none() {
        return Err("サムネイル画像データが破損しているか上限を超えています".to_string());
    }
    let gpui_fmt = gpui_format_from_image_format(fmt)
        .ok_or_else(|| "未対応の画像フォーマットです".to_string())?;
    Ok(Arc::new(gpui::Image::from_bytes(gpui_fmt, bytes)))
}

/// daemon `show` に渡す画像の RepoMessage（`protocol::RepoMessage::Show` + `Content::Image` の wire 形）。
#[must_use]
pub fn image_show_body(
    source_path: &Path,
    thumb: String,
    title: Option<String>,
    lane: Option<String>,
) -> Value {
    let mut body = serde_json::json!({
        "type": "show",
        "pane_id": "main",
        "content": { "image": {
            "source_path": source_path.to_string_lossy(),
            "thumb": thumb,
        } },
        "append": false,
    });
    if let Some(title) = title {
        body["title"] = Value::String(title);
    }
    if let Some(lane) = lane {
        body["lane"] = Value::String(lane);
    }
    body
}

/// daemon `show` に渡す HTML の RepoMessage（`protocol::RepoMessage::Show` + `Content::Html` の wire 形）。
#[must_use]
pub fn html_show_body(html: String, title: Option<String>, lane: Option<String>) -> Value {
    let mut body = serde_json::json!({
        "type": "show",
        "pane_id": "main",
        "content": { "html": html },
        "append": false,
    });
    if let Some(title) = title {
        body["title"] = Value::String(title);
    }
    if let Some(lane) = lane {
        body["lane"] = Value::String(lane);
    }
    body
}

/// ファイルの正規化 path・更新時刻・サイズからキャッシュキーを取る（I/O。UI スレッドで呼ばない）。
/// UNC / ネットワーク path および非画像への symlink は拒否する。
pub fn image_file_key(path: &Path) -> Result<ImageFileKey, String> {
    let canonical = canonicalize_local_image(path)?;
    let meta =
        std::fs::metadata(&canonical).map_err(|e| format!("{}: {e}", canonical.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "通常ファイルではありません: {}",
            canonical.display()
        ));
    }
    Ok(ImageFileKey {
        path: canonical,
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

/// ローカル画像を原寸表示用の [`gpui::Image`] として安全に読み込む（I/O。UI スレッドで呼ばない）。
///
/// 返した `Arc<gpui::Image>` は表示終了・置換時に呼び出し側で [`gpui::Image::remove_asset`] を呼び、
/// GPUI のデコード済みアセットキャッシュ（`App::loading_assets`）からも明示的に解放する。
pub fn load_local_image_for_display(
    path: &Path,
) -> Result<(ImageFileKey, Arc<gpui::Image>), String> {
    let key = image_file_key(path)?;
    let canonical = &key.path;
    if is_svg_path(canonical) {
        let bytes = read_capped(canonical, MAX_SVG_DISPLAY_BYTES)?;
        if bytes.is_empty() {
            return Err(format!("空の SVG ファイルです: {}", canonical.display()));
        }
        return Ok((
            key,
            Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Svg, bytes)),
        ));
    }
    let bytes = read_capped(canonical, MAX_DISPLAY_IMAGE_BYTES)?;
    let (fmt, _, _) = inspect_safe_raster_header(&bytes, MAX_DISPLAY_IMAGE_BYTES as usize)
        .ok_or_else(|| {
            format!(
                "画像を読み込めません（非対応形式・壊れたデータ・または 8192px 超）: {}",
                canonical.display()
            )
        })?;
    // IHDR だけ正常で途中切れのファイルを原寸表示へ通さないよう、blocking pool でデコード検証も行う
    if decode_safe_raster(&bytes, MAX_DISPLAY_IMAGE_BYTES as usize).is_none() {
        return Err(format!(
            "画像データが破損しているか上限を超えています: {}",
            canonical.display()
        ));
    }
    let gpui_fmt = gpui_format_from_image_format(fmt)
        .ok_or_else(|| format!("未対応の画像フォーマットです: {}", canonical.display()))?;
    Ok((key, Arc::new(gpui::Image::from_bytes(gpui_fmt, bytes))))
}

/// メディア棚カード用の縮小サムネイルを作る（I/O。UI スレッドで呼ばない）。
///
/// ラスタ画像は [`build_scaled_png`]（8192px 爆弾ガード付き）で長辺 [`SHELF_THUMB_MAX_SIDE_PX`] へ縮小し、
/// 棚に原寸バイト列を常駐させない。
pub fn load_shelf_thumbnail(path: &Path) -> Result<(ImageFileKey, Arc<gpui::Image>), String> {
    let key = image_file_key(path)?;
    let canonical = &key.path;
    if is_svg_path(canonical) {
        let bytes = read_capped(canonical, MAX_SVG_DISPLAY_BYTES)?;
        if bytes.is_empty() {
            return Err(format!("空の SVG ファイルです: {}", canonical.display()));
        }
        return Ok((
            key,
            Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Svg, bytes)),
        ));
    }
    let bytes = read_capped(canonical, MAX_DISPLAY_IMAGE_BYTES)?;
    let png = build_scaled_png(
        &bytes,
        SHELF_THUMB_MAX_SIDE_PX,
        MAX_DISPLAY_IMAGE_BYTES as usize,
    )
    .ok_or_else(|| {
        format!(
            "サムネイルを作成できません（非対応形式・壊れたデータ・または 8192px 超）: {}",
            canonical.display()
        )
    })?;
    Ok((key, gpui_image_from_png(&png)))
}

/// OS 既定アプリで開くコマンド（実行ファイルと引数）。path は 1 引数で渡し、shell は通さない。
#[must_use]
pub fn default_open_command(path: &Path) -> (OsString, Vec<OsString>) {
    let target = path.as_os_str().to_owned();
    if cfg!(target_os = "macos") {
        ("open".into(), vec![target])
    } else if cfg!(windows) {
        ("explorer.exe".into(), vec![target])
    } else {
        ("xdg-open".into(), vec![target])
    }
}

/// 上限付きで読む（I/O）。実在する通常ファイルで、`cap` 以下のときだけ中身を返す。
pub fn read_capped(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("通常ファイルではありません: {}", path.display()));
    }
    if meta.len() > cap {
        return Err(format!(
            "大きすぎます（{} bytes > {cap} bytes）: {}",
            meta.len(),
            path.display()
        ));
    }
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(cap + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if buf.len() as u64 > cap {
        return Err(format!("読み込み中に上限を超えました: {}", path.display()));
    }
    Ok(buf)
}

/// OS 既定アプリで開く（I/O。UI スレッドで呼ばない）。
///
/// 実在する通常ファイルで、種類が Image / Drawio / Html のときだけ開く。それ以外（`.command` /
/// `.app` / 実行ファイル等）は Chat のリンク 1 クリックで実行させないために拒否する。
/// draw.io は専用アプリを優先する既存の [`crate::drawio::open_externally`] に任せる。
pub fn open_with_default_app(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("絶対 path ではありません: {}", path.display()));
    }
    if is_unc_path(path) {
        return Err(format!(
            "UNC / ネットワーク path は開けません: {}",
            path.display()
        ));
    }
    let canonical = dunce::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if is_unc_path(&canonical) {
        return Err(format!(
            "UNC / ネットワーク path は開けません: {}",
            canonical.display()
        ));
    }
    let kind = classify_local_file_kind(&canonical);
    match kind {
        LocalFileKind::Other => {
            return Err(format!(
                "外部で開く対象ではありません: {}",
                canonical.display()
            ));
        }
        LocalFileKind::Drawio => return crate::drawio::open_externally(&canonical),
        LocalFileKind::Image | LocalFileKind::Html => {}
    }
    let meta =
        std::fs::metadata(&canonical).map_err(|e| format!("{}: {e}", canonical.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "通常ファイルではありません: {}",
            canonical.display()
        ));
    }
    let (program, args) = default_open_command(&canonical);
    match std::process::Command::new(&program)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(status) if status.success() => Ok(()),
        // explorer.exe は開けても終了コード 1 を返すことが多い。起動できた時点で成功とみなす。
        Ok(_) if program == "explorer.exe" => Ok(()),
        Ok(status) => Err(format!("{program:?} が {status} で終了")),
        Err(e) => Err(format!("{program:?} を起動できません: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn classify_kind_by_extension_case_insensitive() {
        for name in ["a.png", "a.PNG", "a.jpg", "a.JPEG", "a.webp", "a.svg"] {
            assert_eq!(
                classify_local_file_kind(&p(&format!("/x/{name}"))),
                LocalFileKind::Image,
                "{name}"
            );
        }
        assert_eq!(
            classify_local_file_kind(&p("/x/arch.drawio")),
            LocalFileKind::Drawio
        );
        // draw.io の閲覧用 SVG は draw.io として扱う（既存の Board ピンと同じ扱い）
        assert_eq!(
            classify_local_file_kind(&p("/x/arch.drawio.svg")),
            LocalFileKind::Drawio
        );
        assert_eq!(
            classify_local_file_kind(&p("/x/report.html")),
            LocalFileKind::Html
        );
        assert_eq!(
            classify_local_file_kind(&p("/x/report.HTM")),
            LocalFileKind::Html
        );
        for other in [
            "/x/lib.rs",
            "/x/run.command",
            "/x/Foo.app",
            "/x/.png",
            "/x/noext",
        ] {
            assert_eq!(
                classify_local_file_kind(&p(other)),
                LocalFileKind::Other,
                "{other}"
            );
        }
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn reference_file_url_strips_fragment_and_decodes() {
        assert_eq!(
            local_path_from_reference("file:///Users/me/shots/01%20dark.png#L10-L20"),
            Some(p("/Users/me/shots/01 dark.png"))
        );
        assert_eq!(
            local_path_from_reference("file://localhost/tmp/a.png"),
            Some(p("/tmp/a.png"))
        );
    }

    #[test]
    fn reference_rejects_unsafe_and_non_local() {
        for bad in [
            "",
            "file://evil.example/share/a.png",
            "file:////evil.example/share/a.png",
            "file:///%5c%5cevil%5cshare%5ca.png",
            "file:///tmp/bad%00name.png",
            "//evil.example/share/a.png",
            "\\\\evil\\share\\a.png",
            "https://example.com/a.png",
            "data:image/png;base64,AAAA",
            "javascript:alert(1)",
            "relative/a.png",
            "a.png",
            "/tmp/a\u{0}.png",
            "/",
        ] {
            assert_eq!(local_path_from_reference(bad), None, "{bad:?}");
        }
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn reference_accepts_plain_absolute_path() {
        assert_eq!(
            local_path_from_reference("/Users/me/a.png"),
            Some(p("/Users/me/a.png"))
        );
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn extract_collects_links_images_and_bare_urls_in_order_dedup_first_wins() {
        let md = "見て [01-dark.png](file:///s/01-dark.png) と ![shot](file:///s/02.png)\n\n\
                  素の file:///s/arch.drawio もある。もう一度 [again](file:///s/01-dark.png#L3)\n\n\
                  ![abs](/s/03.webp) [r](file:///s/report.html) [code](file:///s/lib.rs)";
        let refs = extract_local_file_refs(md);
        let got: Vec<(&str, LocalFileKind)> = refs
            .iter()
            .map(|r| (r.path.to_str().unwrap(), r.kind))
            .collect();
        assert_eq!(
            got,
            vec![
                ("/s/01-dark.png", LocalFileKind::Image),
                ("/s/02.png", LocalFileKind::Image),
                ("/s/arch.drawio", LocalFileKind::Drawio),
                ("/s/03.webp", LocalFileKind::Image),
                ("/s/report.html", LocalFileKind::Html),
                ("/s/lib.rs", LocalFileKind::Other),
            ]
        );
    }

    // pulldown-cmark は `_` / `[` 等の区切り文字で Text イベントを分けるので、素の URL が途中で切れないこと
    #[cfg(unix)]
    #[test]
    fn extract_bare_urls_survive_markdown_delimiter_characters() {
        let md = "保存先 file:///s/_internal/shot_01.png と file:///s/routes/[id]/view.html を見て";
        let paths: Vec<PathBuf> = extract_local_file_refs(md)
            .into_iter()
            .map(|r| r.path)
            .collect();
        assert_eq!(
            paths,
            vec![p("/s/_internal/shot_01.png"), p("/s/routes/[id]/view.html")]
        );
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn extract_ignores_code_blocks_inline_code_and_remote() {
        let md = "```\nfile:///s/in-block.png\n```\n\n`file:///s/inline.png` \
                  ![remote](https://example.com/a.png) [x](file://evil.example/a.png)";
        assert!(extract_local_file_refs(md).is_empty());
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn shelf_keeps_existing_media_only_and_caps() {
        let refs = extract_local_file_refs(
            "[a](file:///s/a.png) [b](file:///s/missing.png) [c](file:///s/c.rs) [d](file:///s/d.html)",
        );
        let shelf = media_shelf_entries(refs, |path| path != Path::new("/s/missing.png"));
        let paths: Vec<_> = shelf.iter().map(|r| r.path.clone()).collect();
        assert_eq!(paths, vec![p("/s/a.png"), p("/s/d.html")]);

        let many: String = (0..30)
            .map(|i| format!("[i](file:///s/{i}.png) "))
            .collect();
        let shelf = media_shelf_entries(extract_local_file_refs(&many), |_| true);
        assert_eq!(shelf.len(), MAX_SHELF_ENTRIES);
        assert_eq!(shelf[0].path, p("/s/0.png"));
    }

    #[test]
    fn board_image_thumb_downscales_and_decodes_roundtrip() {
        let mut raw = Vec::new();
        image::RgbaImage::from_pixel(2400, 1200, image::Rgba([20, 140, 200, 255]))
            .write_to(&mut Cursor::new(&mut raw), image::ImageFormat::Png)
            .unwrap();
        let uri = build_board_image_thumb_data_uri(&p("/tmp/shot.png"), &raw).unwrap();
        assert!(
            uri.starts_with("data:image/png;base64,") || uri.starts_with("data:image/jpeg;base64,")
        );
        assert!(uri.len() <= MAX_BOARD_IMAGE_THUMB_DATA_URI_BYTES);
        let decoded = decode_image_data_uri(&uri).unwrap();
        let (w, h) = image::ImageReader::new(Cursor::new(&decoded.bytes))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert!(w <= BOARD_IMAGE_THUMB_MAX_SIDE_PX && h <= BOARD_IMAGE_THUMB_MAX_SIDE_PX);
        assert_eq!(w, BOARD_IMAGE_THUMB_MAX_SIDE_PX);
        assert_eq!(h, BOARD_IMAGE_THUMB_MAX_SIDE_PX / 2);
    }

    #[test]
    fn board_image_thumb_accepts_svg_and_rejects_bad_data_uri() {
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"></svg>";
        let uri = build_board_image_thumb_data_uri(&p("/tmp/a.svg"), svg).unwrap();
        assert!(uri.starts_with("data:image/svg+xml;base64,"));
        assert!(decode_image_data_uri(&uri).is_ok());
        assert!(decode_image_data_uri("data:text/html;base64,AAAA").is_err());
        assert!(decode_image_data_uri("").is_err());
    }

    #[test]
    fn image_show_body_matches_repo_message_show_wire() {
        let body = image_show_body(
            &p("/tmp/shot.png"),
            "data:image/png;base64,AAAA".into(),
            Some("shot.png".into()),
            Some("feat".into()),
        );
        assert_eq!(body["type"], "show");
        assert_eq!(body["pane_id"], "main");
        assert_eq!(body["content"]["image"]["source_path"], "/tmp/shot.png");
        assert_eq!(
            body["content"]["image"]["thumb"],
            "data:image/png;base64,AAAA"
        );
        assert_eq!(body["append"], false);
        assert_eq!(body["title"], "shot.png");
        assert_eq!(body["lane"], "feat");
    }

    #[test]
    fn load_shelf_thumbnail_shrinks_and_tracks_file_key() {
        let dir = std::env::temp_dir().join(format!("vp-media-thumb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("big.png");
        let mut raw = Vec::new();
        image::RgbaImage::from_pixel(1600, 800, image::Rgba([90, 200, 120, 255]))
            .write_to(&mut Cursor::new(&mut raw), image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&file, &raw).unwrap();

        let (key1, thumb) = load_shelf_thumbnail(&file).unwrap();
        let (w, h) = image::ImageReader::new(Cursor::new(&thumb.bytes))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!(
            (w, h),
            (SHELF_THUMB_MAX_SIDE_PX, SHELF_THUMB_MAX_SIDE_PX / 2)
        );

        let (key_full, full) = load_local_image_for_display(&file).unwrap();
        assert_eq!(key1, key_full);
        let (fw, fh) = image::ImageReader::new(Cursor::new(&full.bytes))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!((fw, fh), (1600, 800));

        // 同じパスを別サイズで上書きするとキーが変わる
        let mut raw2 = Vec::new();
        image::RgbaImage::from_pixel(64, 64, image::Rgba([10, 10, 10, 255]))
            .write_to(&mut Cursor::new(&mut raw2), image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&file, &raw2).unwrap();
        let key2 = image_file_key(&file).unwrap();
        assert_ne!(key1, key2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn extract_ignores_plain_absolute_link_and_bare_url_inside_link_label() {
        let refs = extract_local_file_refs(
            "[lbl](/s/plain-link.png) [file:///s/in-label.png](https://example.com) ![alt](/s/plain-img.png)",
        );
        let paths: Vec<_> = refs.iter().map(|r| r.path.clone()).collect();
        assert_eq!(paths, vec![p("/s/plain-img.png")]);
    }

    #[test]
    fn unc_paths_oversized_svg_and_truncated_png_are_rejected() {
        assert!(image_file_key(&p("//evil/share/a.png")).is_err());
        assert!(image_file_key(&p(r"\\evil\share\a.png")).is_err());
        assert!(image_file_key(&p(r"/\evil/share/a.png")).is_err());
        assert!(image_file_key(&p(r"\/evil/share/a.png")).is_err());

        let huge_svg = vec![b'a'; MAX_BOARD_SVG_SOURCE_BYTES + 1];
        assert!(build_board_image_thumb_data_uri(&p("/tmp/big.svg"), &huge_svg).is_err());

        // IHDR だけ正常で途中切れの PNG は load_local_image_for_display で拒否する
        let dir = std::env::temp_dir().join(format!("vp-media-trunc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let trunc = dir.join("trunc.png");
        let mut valid = Vec::new();
        image::RgbaImage::from_pixel(32, 32, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut Cursor::new(&mut valid), image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&trunc, &valid[..40]).unwrap();
        assert!(load_local_image_for_display(&trunc).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn image_loaders_reject_symlink_to_non_image() {
        let dir = std::env::temp_dir().join(format!("vp-media-img-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "<svg>not really</svg>").unwrap();
        let fake_svg = dir.join("fake.svg");
        std::os::unix::fs::symlink(&secret, &fake_svg).unwrap();

        assert!(load_local_image_for_display(&fake_svg).is_err());
        assert!(load_shelf_thumbnail(&fake_svg).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn image_mime_maps_supported_extensions() {
        assert_eq!(image_mime(&p("/a.PNG")), Some("image/png"));
        assert_eq!(image_mime(&p("/a.jpeg")), Some("image/jpeg"));
        assert_eq!(image_mime(&p("/a.svg")), Some("image/svg+xml"));
        assert_eq!(image_mime(&p("/a.webp")), Some("image/webp"));
        assert_eq!(image_mime(&p("/a.gif")), None);
    }

    #[test]
    fn html_show_body_matches_repo_message_show_wire() {
        let body = html_show_body(
            "<p>x</p>".into(),
            Some("r.html".into()),
            Some("feat".into()),
        );
        assert_eq!(body["type"], "show");
        assert_eq!(body["pane_id"], "main");
        assert_eq!(body["content"]["html"], "<p>x</p>");
        assert_eq!(body["append"], false);
        assert_eq!(body["title"], "r.html");
        assert_eq!(body["lane"], "feat");
        let root = html_show_body("<p>x</p>".into(), None, None);
        assert!(root.get("lane").is_none());
        assert!(root.get("title").is_none());
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn default_open_command_passes_path_as_single_arg() {
        let (_program, args) = default_open_command(&p("/s/a b&c.png"));
        assert_eq!(args, vec![OsString::from("/s/a b&c.png")]);
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn open_with_default_app_refuses_non_media_and_missing() {
        assert!(open_with_default_app(&p("relative.png")).is_err());
        assert!(open_with_default_app(&p("/definitely/missing/a.png")).is_err());
        // 実在しても Other（実行され得る種類）は開かない
        let dir = std::env::temp_dir().join(format!("vp-media-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("run.command");
        std::fs::write(&script, "echo hi").unwrap();
        let err = open_with_default_app(&script).unwrap_err();
        assert!(err.contains("外部で開く対象ではありません"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_capped_rejects_oversize_and_non_file() {
        let dir = std::env::temp_dir().join(format!("vp-media-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.html");
        std::fs::write(&f, "0123456789").unwrap();
        assert_eq!(read_capped(&f, 10).unwrap().len(), 10);
        assert!(read_capped(&f, 9).is_err());
        assert!(read_capped(&dir, 100).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
