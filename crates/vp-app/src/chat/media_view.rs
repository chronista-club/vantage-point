//! Chat メッセージ直下のメディア棚とライトボックス（GPUI の描画と、Board / 外部で開くの Action）。
//!
//! 計算は [`super::media`]。ここは「描く」と「押されたら動かす」だけを持つ。
//!
//! - 画像カード: 本体クリックでライトボックス。ヘッダ帯に Board / 外部で開く のアイコンを常時表示する
//!   （hover で出し入れしない = レイアウトを動かさない。hover は背景色だけ）
//! - draw.io / HTML: ファイル名 + Board / 外部で開く のコンパクトなチップ
//! - ライトボックス: 画像本体 + ファイル名 + Board へ送る / 外部で開く / 閉じる。Esc・背景クリックで閉じる

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use creo_ui_gpui::{
    CreoIcon, CreoIconName, CreoIconSize, CreoTheme, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ObjectFit,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, div, img,
};

use super::media::{
    ImageFileKey, LocalFileKind, LocalFileRef, MAX_BOARD_HTML_BYTES, MAX_BOARD_SVG_SOURCE_BYTES,
    MAX_DISPLAY_IMAGE_BYTES, build_board_image_thumb_data_uri, classify_local_file_kind,
    display_file_name, extract_local_file_refs, html_show_body, image_file_key, image_show_body,
    is_svg_path, is_unc_path, load_local_image_for_display, load_shelf_thumbnail,
    media_shelf_entries, open_with_default_app, read_capped,
};
use crate::ui::VpShell;

/// 画像カードの幅と、画像部分の高さ（ヘッダ帯と合わせて 1 カード約 172px）。
const CARD_W_PX: f32 = 200.0;
const CARD_IMAGE_H_PX: f32 = 150.0;
const CARD_HEADER_H_PX: f32 = 22.0;
/// アイコンボタンの一辺。
const ICON_BTN_PX: f32 = 18.0;
/// 棚キャッシュの上限（超えたら丸ごと捨てて取り直す。描画中の本文だけがすぐ戻る）。
const MAX_SHELF_CACHE_ENTRIES: usize = 4096;
/// 棚カードの縮小サムネイル保持上限（320px PNG × 64 枚 ≈ 数 MB 程度）。
pub const MAX_SHELF_THUMB_CACHE: usize = 64;
/// 同パス上書き（スクショ撮り直し等）を検知する再照合間隔。
const SHELF_THUMB_RECHECK_INTERVAL: Duration = Duration::from_secs(2);

struct ShelfThumbEntry {
    file_key: Option<ImageFileKey>,
    image: Option<Arc<gpui::Image>>,
    checked_at: Instant,
}

/// メディア棚カード用の有界縮小サムネイルキャッシュ（key = path、内容照合 = `ImageFileKey`）。
///
/// `gpui::img(PathBuf)` の永久・原寸キャッシュを使わず、UI スレッド外で安全に縮小した `Arc<gpui::Image>`
/// だけを上限付きで保持する。
#[derive(Default)]
pub struct MediaThumbCache {
    entries: HashMap<PathBuf, ShelfThumbEntry>,
    order: VecDeque<PathBuf>,
    in_flight: HashSet<PathBuf>,
}

impl MediaThumbCache {
    #[must_use]
    pub fn get(&self, path: &Path) -> Option<Arc<gpui::Image>> {
        self.entries
            .get(path)
            .and_then(|entry| entry.image.as_ref().map(Arc::clone))
    }

    #[must_use]
    pub fn needs_refresh(&self, path: &Path, now: Instant) -> bool {
        if self.in_flight.contains(path) {
            return false;
        }
        match self.entries.get(path) {
            None => true,
            Some(entry) => {
                now.saturating_duration_since(entry.checked_at) >= SHELF_THUMB_RECHECK_INTERVAL
            }
        }
    }

    pub fn begin_refresh(&mut self, path: &Path) -> Option<ImageFileKey> {
        self.in_flight.insert(path.to_path_buf());
        self.entries
            .get(path)
            .and_then(|entry| entry.file_key.clone())
    }

    pub fn finish_unchanged(&mut self, path: &Path, now: Instant) {
        self.in_flight.remove(path);
        if let Some(entry) = self.entries.get_mut(path) {
            entry.checked_at = now;
        }
    }

    /// キャッシュへ書き込み、追い出した／差し替えた古い画像（GPUI `remove_asset` 対象）と
    /// 見た目が変わったか（`None -> None` の連続失敗は `false`）を返す。
    pub fn finish_loaded(
        &mut self,
        path: PathBuf,
        file_key: Option<ImageFileKey>,
        image: Option<Arc<gpui::Image>>,
        now: Instant,
    ) -> (Vec<Arc<gpui::Image>>, bool) {
        self.in_flight.remove(&path);
        self.order.retain(|p| p != &path);
        let mut released = Vec::new();
        while self.entries.len() >= MAX_SHELF_THUMB_CACHE && !self.entries.contains_key(&path) {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(removed) = self.entries.remove(&oldest)
                    && let Some(img) = removed.image
                {
                    released.push(img);
                }
            } else {
                break;
            }
        }
        let had_image = self
            .entries
            .get(&path)
            .is_some_and(|prev| prev.image.is_some());
        let has_image = image.is_some();
        self.order.push_back(path.clone());
        if let Some(prev) = self.entries.insert(
            path,
            ShelfThumbEntry {
                file_key,
                image,
                checked_at: now,
            },
        ) && let Some(old_img) = prev.image
        {
            released.push(old_img);
        }
        (released, had_image || has_image)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) -> Vec<Arc<gpui::Image>> {
        self.order.clear();
        self.in_flight.clear();
        self.entries
            .drain()
            .filter_map(|(_, entry)| entry.image)
            .collect()
    }
}

/// 1 タイムライン内でサムネイルを読み込む画像パスの作業集合を、新しい順に最大 `limit` 件へ絞る（calculation）。
///
/// Chat のタイムラインは仮想スクロールせず全件を描画するため、1 セッションに `MAX_SHELF_THUMB_CACHE` を
/// 超える画像が並ぶと追い出し → 再描画 → 再読込の無限スラッシングが起きる。新しい順に上限以内だけを
/// ロード対象にすることでスラッシングを構造的に防ぐ（古いカードもクリックで原寸ライトボックスが開く）。
#[must_use]
pub fn select_hydrated_image_paths<'a>(
    newest_first_shelves: impl IntoIterator<Item = &'a [LocalFileRef]>,
    limit: usize,
) -> HashSet<PathBuf> {
    let mut selected = HashSet::with_capacity(limit);
    for refs in newest_first_shelves {
        for r in refs.iter().rev() {
            if r.kind != LocalFileKind::Image {
                continue;
            }
            if selected.len() >= limit {
                return selected;
            }
            selected.insert(r.path.clone());
        }
    }
    selected
}

/// ライトボックスの表示状態（開いている間だけ原寸を持ち、閉じたら `None` で解放する）。
pub struct MediaLightboxState {
    pub path: PathBuf,
    pub generation: u64,
    pub image: MediaLightboxImage,
}

pub enum MediaLightboxImage {
    Loading,
    Ready(Arc<gpui::Image>),
    Failed(String),
}

impl MediaLightboxState {
    pub(crate) fn take_image(&mut self) -> Option<Arc<gpui::Image>> {
        match std::mem::replace(&mut self.image, MediaLightboxImage::Loading) {
            MediaLightboxImage::Ready(img) => Some(img),
            _ => None,
        }
    }
}

/// 本文ごとのメディア棚キャッシュ（key = 描画 prefix、値 = 本文 hash と棚）。
pub type MediaShelfCache = HashMap<String, (u64, Rc<Vec<LocalFileRef>>)>;

fn text_hash(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// 本文の棚を返す。本文が変わった時（streaming の追記を含む）だけ抽出と実在確認をやり直す。
pub(crate) fn shelf_refs_for(
    cache: &mut MediaShelfCache,
    key: &str,
    text: &str,
) -> Rc<Vec<LocalFileRef>> {
    let hash = text_hash(text);
    if let Some((cached_hash, refs)) = cache.get(key)
        && *cached_hash == hash
    {
        return Rc::clone(refs);
    }
    if cache.len() >= MAX_SHELF_CACHE_ENTRIES {
        cache.clear();
    }
    let refs = Rc::new(media_shelf_entries(
        extract_local_file_refs(text),
        Path::is_file,
    ));
    cache.insert(key.to_string(), (hash, Rc::clone(&refs)));
    refs
}

/// Chat の添付画像タイルの拡大段（押すたびに Tile → Medium → Full → Tile と巡る）。
/// 中身を確かめる用途なので、モーダルではなくタイムラインのその場で広げる。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThumbZoom {
    /// 64px のタイル（既定）
    #[default]
    Tile,
    /// ほどほど（幅 [`ZOOM_MEDIUM_W_PX`]・高さ [`ZOOM_MEDIUM_MAX_H_PX`] まで）
    Medium,
    /// Chat の横幅いっぱい（高さは縦横比なり）
    Full,
}

/// Medium 段の幅と高さの上限。
pub const ZOOM_MEDIUM_W_PX: f32 = 480.0;
pub const ZOOM_MEDIUM_MAX_H_PX: f32 = 360.0;

impl ThumbZoom {
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::Tile => Self::Medium,
            Self::Medium => Self::Full,
            Self::Full => Self::Tile,
        }
    }
}

/// 画像の縦横比（幅 / 高さ）をヘッダだけ読んで求める。縮小サムネイルでも比は元画像と同じ。
#[must_use]
pub fn image_aspect_ratio(image: &gpui::Image) -> Option<f32> {
    let (w, h) = image::ImageReader::new(std::io::Cursor::new(&image.bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    (w > 0 && h > 0).then_some(w as f32 / h as f32)
}

/// 送信した添付画像の元画像を、タイムラインの縮小サムネイル（`Arc` の同一性）から引けるように持つ。
///
/// 元画像は送信後に手放す設計（再起動後はディスクの縮小版から復元）なので、拡大表示のために
/// 新しい順に [`MAX_ORIGINAL_IMAGES`] 件だけ残す。古いもの・再起動後のものは縮小版を拡大する。
#[derive(Default)]
pub struct OriginalImageStore {
    entries: std::collections::VecDeque<(Arc<gpui::Image>, Arc<gpui::Image>)>,
    /// 上限超過で手放した元画像。呼び出し側が `drain_evicted` で `gpui::Image::remove_asset(cx)` を呼ぶ。
    evicted: Vec<Arc<gpui::Image>>,
}

/// 元画像を残す件数上限（縮小版を常駐し、拡大用の元画像は直近だけに絞る）。
pub const MAX_ORIGINAL_IMAGES: usize = 8;
/// 元画像の合計エンコードバイト数上限（32 MiB。これを超えたら古い方から手放す）。
pub const MAX_ORIGINAL_IMAGE_TOTAL_BYTES: usize = 32 * 1024 * 1024;

impl OriginalImageStore {
    pub fn remember(&mut self, thumb: Arc<gpui::Image>, original: Arc<gpui::Image>) {
        let mut i = 0;
        while i < self.entries.len() {
            if Arc::ptr_eq(&self.entries[i].0, &thumb) {
                if let Some((_, old)) = self.entries.remove(i)
                    && !Arc::ptr_eq(&old, &original)
                {
                    self.evicted.push(old);
                }
            } else {
                i += 1;
            }
        }
        self.entries.push_back((thumb, original));
        while self.entries.len() > MAX_ORIGINAL_IMAGES
            || (self.entries.len() > 1 && self.total_bytes() > MAX_ORIGINAL_IMAGE_TOTAL_BYTES)
        {
            if let Some((_, old)) = self.entries.pop_front() {
                self.evicted.push(old);
            }
        }
    }

    pub fn drain_evicted(&mut self) -> Vec<Arc<gpui::Image>> {
        std::mem::take(&mut self.evicted)
    }

    pub fn clear(&mut self) -> Vec<Arc<gpui::Image>> {
        let mut released = std::mem::take(&mut self.evicted);
        released.extend(self.entries.drain(..).map(|(_, orig)| orig));
        released
    }

    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.entries.iter().map(|(_, o)| o.bytes.len()).sum()
    }

    #[must_use]
    pub fn original_for(&self, thumb: &Arc<gpui::Image>) -> Option<Arc<gpui::Image>> {
        self.entries
            .iter()
            .find(|(t, _)| Arc::ptr_eq(t, thumb))
            .map(|(_, o)| Arc::clone(o))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 添付画像（base64）から元画像を作る。対応しない MIME・壊れた base64 は `None`。
#[must_use]
pub fn original_image_from_attachment(
    att: &super::model::AttachedImage,
) -> Option<Arc<gpui::Image>> {
    use base64::Engine as _;
    let format = gpui::ImageFormat::from_mime_type(&att.media_type)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(att.data_base64.as_bytes())
        .ok()?;
    Some(Arc::new(gpui::Image::from_bytes(format, bytes)))
}

/// 拡大段の添付画像（Medium / Full）。外側の箱に縦横比を持たせ、中の `img` を `Contain` で
/// 箱いっぱいに描く（`img` に横幅だけ渡すと高さが元画像の px に固定され、横長の余白が出るため）。
pub(crate) fn render_zoomed_attachment(
    image: Arc<gpui::Image>,
    aspect: f32,
    zoom: ThumbZoom,
    theme: &CreoTheme,
) -> gpui::Div {
    let frame = div()
        .flex_shrink_0()
        .overflow_hidden()
        .rounded(logical_px(tokens::RADIUS_S))
        .border_1()
        .border_color(to_rgba(theme.surface_border))
        .bg(to_rgba(theme.surface_bg_subtle))
        .max_w(gpui::relative(1.0))
        .aspect_ratio(aspect);
    let frame = match zoom {
        ThumbZoom::Full => frame.w_full(),
        _ => frame
            .w(logical_px(ZOOM_MEDIUM_W_PX))
            .max_h(logical_px(ZOOM_MEDIUM_MAX_H_PX)),
    };
    frame.child(
        img(image)
            .size_full()
            .object_fit(ObjectFit::Contain)
            .rounded(logical_px(tokens::RADIUS_S - 1.0)),
    )
}

fn icon_button(
    id: SharedString,
    label: &'static str,
    theme: &CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(SharedString::from(label))
        .flex_shrink_0()
        .size(logical_px(ICON_BTN_PX))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
}

fn board_icon(theme: &CreoTheme) -> CreoIcon {
    // Center 右上の Board トグルと同じ正本アイコン（Twin-Leg Billboard）
    CreoIcon::from_svg_bytes(crate::ui::board_pane::board_icon_svg())
        .size(CreoIconSize::Xs)
        .color(to_hsla(theme.text_tertiary))
}

fn external_icon(theme: &CreoTheme) -> CreoIcon {
    CreoIcon::new(CreoIconName::ExternalLink)
        .size(CreoIconSize::Xs)
        .rgb(theme.text_tertiary)
}

/// Board / 外部で開く のアイコン 2 つ（カードのヘッダ帯とファイルチップで共用）。
fn action_icons(
    id_base: &str,
    path: &Path,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> [AnyElement; 2] {
    let board_path = path.to_path_buf();
    let ext_path = path.to_path_buf();
    [
        icon_button(
            SharedString::from(format!("{id_base}-board")),
            "Board へ送る",
            theme,
        )
        .child(board_icon(theme))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell.pin_local_file_to_board(board_path.clone(), cx);
        }))
        .into_any_element(),
        icon_button(
            SharedString::from(format!("{id_base}-ext")),
            "外部で開く",
            theme,
        )
        .child(external_icon(theme))
        .on_click(cx.listener(move |shell, _ev, _win, _cx| {
            shell.open_local_file_externally(ext_path.clone());
        }))
        .into_any_element(),
    ]
}

fn render_image_card(
    id_base: &str,
    path: &Path,
    thumb: Option<Arc<gpui::Image>>,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let name = display_file_name(path);
    let lightbox_path = path.to_path_buf();
    let header = div()
        .h(logical_px(CARD_HEADER_H_PX))
        .px(logical_px(6.0))
        .flex()
        .items_center()
        .gap(logical_px(2.0))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(name.clone())),
        )
        .children(action_icons(id_base, path, theme, cx));
    let visual: AnyElement = match thumb {
        Some(image) => img(image)
            .size_full()
            .object_fit(ObjectFit::Contain)
            .rounded_b(logical_px(tokens::RADIUS_S - 1.0))
            .into_any_element(),
        None => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_tertiary))
            .child("…")
            .into_any_element(),
    };
    let image = div()
        .id(SharedString::from(format!("{id_base}-img")))
        .role(gpui::Role::Button)
        .aria_label(SharedString::from(format!("{name} を拡大")))
        .h(logical_px(CARD_IMAGE_H_PX))
        .w_full()
        .cursor_pointer()
        .on_click(cx.listener(move |shell, _ev, window, cx| {
            shell.open_media_lightbox(lightbox_path.clone(), window, cx);
        }))
        .child(visual);
    div()
        .flex_shrink_0()
        .w(logical_px(CARD_W_PX))
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded(logical_px(tokens::RADIUS_S))
        .border_1()
        .border_color(to_rgba(theme.surface_border))
        .bg(to_rgba(theme.surface_bg_subtle))
        .child(header)
        .child(image)
        .into_any_element()
}

fn render_file_chip(
    id_base: &str,
    file: &LocalFileRef,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let glyph = match file.kind {
        LocalFileKind::Drawio => CreoIconName::TreeStructure,
        _ => CreoIconName::Browser,
    };
    div()
        .flex_shrink_0()
        .max_w(logical_px(320.0))
        .h(logical_px(24.0))
        .pl(logical_px(6.0))
        .pr(logical_px(3.0))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .border_1()
        .border_color(to_rgba(theme.surface_border))
        .bg(to_rgba(theme.surface_bg_subtle))
        .child(
            CreoIcon::new(glyph)
                .size(CreoIconSize::Xs)
                .rgb(theme.text_tertiary),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(display_file_name(&file.path))),
        )
        .children(action_icons(id_base, &file.path, theme, cx))
        .into_any_element()
}

/// メッセージ直下のメディア棚。棚が空なら `None`（余白を足さない）。
///
/// `hydrated_images` に含まれる画像パスだけ縮小サムネイルをロードし、キャッシュ上限を超える古いカードは
/// プレースホルダのまま保つ（クリックすればライトボックスで原寸を開ける）。
pub(crate) fn render_media_shelf(
    shell: &mut VpShell,
    refs: &[LocalFileRef],
    hydrated_images: &HashSet<PathBuf>,
    id_prefix: &str,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    if refs.is_empty() {
        return None;
    }
    let wrap_row = || {
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_start()
            .gap(logical_px(tokens::SPACING_XS))
    };
    let mut images = wrap_row();
    let mut files = wrap_row();
    let (mut has_images, mut has_files) = (false, false);
    for (idx, file) in refs.iter().enumerate() {
        let id_base = format!("media:{id_prefix}:{idx}");
        if file.kind == LocalFileKind::Image {
            let thumb = if hydrated_images.contains(&file.path) {
                shell.resolve_shelf_thumbnail(&file.path, cx)
            } else {
                None
            };
            images = images.child(render_image_card(&id_base, &file.path, thumb, theme, cx));
            has_images = true;
        } else {
            files = files.child(render_file_chip(&id_base, file, theme, cx));
            has_files = true;
        }
    }
    let mut col = div()
        .w_full()
        .min_w_0()
        .mt(logical_px(tokens::SPACING_XS))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));
    if has_images {
        col = col.child(images);
    }
    if has_files {
        col = col.child(files);
    }
    Some(col.into_any_element())
}

fn lightbox_button(
    id: &'static str,
    icon: CreoIcon,
    label: &'static str,
    theme: &CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(SharedString::from(label))
        .flex_shrink_0()
        .h(logical_px(24.0))
        .px(logical_px(8.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(icon)
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(label),
        )
}

/// 画像のライトボックス（開いていなければ `None`）。Shell の最前面に重ねる。
pub(crate) fn render_media_lightbox(
    shell: &mut VpShell,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let (path, image_el) = {
        let lb = shell.chat_ui.media_lightbox.as_ref()?;
        let path = lb.path.clone();
        let theme = shell.creo_theme(cx);
        let el: AnyElement = match &lb.image {
            MediaLightboxImage::Ready(image) => img(Arc::clone(image))
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            MediaLightboxImage::Loading => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .text_color(to_rgba(theme.text_tertiary))
                .child("画像を読み込み中…")
                .into_any_element(),
            MediaLightboxImage::Failed(err) => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.semantic_error))
                .child(SharedString::from(err.clone()))
                .into_any_element(),
        };
        (path, el)
    };
    // native の Board WebView は GPUI の上に描かれるので、開いている間は隠す
    shell.board_ui.hide_webview();
    let theme = shell.creo_theme(cx);
    let name = display_file_name(&path);

    let board_path = path.clone();
    let ext_path = path.clone();
    let header = div()
        .flex_shrink_0()
        .h(logical_px(36.0))
        .px(logical_px(tokens::SPACING_S))
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(crate::ui::SESSION_TITLE_FONT_WEIGHT)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(name)),
        )
        .child(
            lightbox_button(
                "media-lightbox-board",
                board_icon(&theme),
                "Board へ送る",
                &theme,
            )
            .on_click(cx.listener(move |shell, _ev, window, cx| {
                shell.pin_local_file_to_board(board_path.clone(), cx);
                shell.close_media_lightbox(window, cx);
            })),
        )
        .child(
            lightbox_button(
                "media-lightbox-ext",
                external_icon(&theme),
                "外部で開く",
                &theme,
            )
            .on_click(cx.listener(move |shell, _ev, _win, _cx| {
                shell.open_local_file_externally(ext_path.clone());
            })),
        )
        .child(
            lightbox_button(
                "media-lightbox-close",
                CreoIcon::new(CreoIconName::Close)
                    .size(CreoIconSize::Xs)
                    .rgb(theme.text_tertiary),
                "閉じる",
                &theme,
            )
            .on_click(cx.listener(|shell, _ev, window, cx| {
                shell.close_media_lightbox(window, cx);
            })),
        );

    let card = div()
        .id("media-lightbox-card")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded(logical_px(tokens::RADIUS_M))
        .border_1()
        .border_color(to_rgba(theme.surface_border))
        .bg(to_rgba(theme.surface_surface))
        .shadow_lg()
        .child(header)
        .child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .p(logical_px(tokens::SPACING_S))
                .child(image_el),
        );

    let mut scrim = div()
        .id("media-lightbox-scrim")
        .key_context("MediaLightbox");
    if let Some(focus) = shell.chat_ui.media_lightbox_focus.as_ref() {
        scrim = scrim.track_focus(focus);
    }
    let scrim = scrim
        .on_key_down(cx.listener(|shell, ev: &KeyDownEvent, window, cx| {
            if ev.keystroke.key == "escape" {
                cx.stop_propagation();
                shell.close_media_lightbox(window, cx);
            }
        }))
        .absolute()
        .inset_0()
        .occlude()
        .bg(gpui::Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.6,
        })
        .p(logical_px(48.0))
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|shell, _ev, window, cx| {
                shell.close_media_lightbox(window, cx);
            }),
        )
        .child(card);
    Some(scrim.into_any_element())
}

enum ShelfThumbRefreshOutcome {
    Unchanged,
    Loaded(ImageFileKey, Arc<gpui::Image>),
    Failed,
}

/// ローカルファイル（HTML / Image）を canonicalize 後に種類再確認して Board `show` body を作る（I/O）。
///
/// symlink による別ファイル読み出し（例: `report.html -> ~/.ssh/id_rsa`）や、
/// SVG の 64 MiB 読み込みスパイクをここで止める。
pub(crate) fn prepare_board_pin_body(
    path: &Path,
    expected_kind: LocalFileKind,
    lane_arg: Option<String>,
) -> Result<serde_json::Value, String> {
    if !path.is_absolute() {
        return Err(format!("絶対 path ではありません: {}", path.display()));
    }
    if is_unc_path(path) {
        return Err(format!(
            "UNC / ネットワーク path は Board へ送れません: {}",
            path.display()
        ));
    }
    let canonical = dunce::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if is_unc_path(&canonical) {
        return Err(format!(
            "UNC / ネットワーク path は Board へ送れません: {}",
            canonical.display()
        ));
    }
    let actual_kind = classify_local_file_kind(&canonical);
    if actual_kind != expected_kind {
        return Err(format!(
            "Board へ送れない種類のファイルです: {}",
            canonical.display()
        ));
    }
    let title = display_file_name(&canonical);
    match actual_kind {
        LocalFileKind::Html => {
            let bytes = read_capped(&canonical, MAX_BOARD_HTML_BYTES)?;
            let html = String::from_utf8_lossy(&bytes).into_owned();
            Ok(html_show_body(html, Some(title), lane_arg))
        }
        LocalFileKind::Image => {
            let cap = if is_svg_path(&canonical) {
                MAX_BOARD_SVG_SOURCE_BYTES as u64
            } else {
                MAX_DISPLAY_IMAGE_BYTES
            };
            let bytes = read_capped(&canonical, cap)?;
            let thumb = build_board_image_thumb_data_uri(&canonical, &bytes)?;
            Ok(image_show_body(&canonical, thumb, Some(title), lane_arg))
        }
        LocalFileKind::Drawio | LocalFileKind::Other => Err(format!(
            "Board へ送れない種類のファイルです: {}",
            canonical.display()
        )),
    }
}

impl VpShell {
    /// 棚カード用の縮小サムネイルをキャッシュから返す。未生成または再照合間隔を過ぎていれば
    /// UI スレッド外（blocking pool）で `(path, mtime, size)` を確認・生成し、完了時に再描画する。
    pub(crate) fn resolve_shelf_thumbnail(
        &mut self,
        path: &Path,
        cx: &mut Context<Self>,
    ) -> Option<Arc<gpui::Image>> {
        let now = Instant::now();
        let cached = self.chat_ui.media_thumb_cache.get(path);
        if self.chat_ui.media_thumb_cache.needs_refresh(path, now) {
            let prev_key = self.chat_ui.media_thumb_cache.begin_refresh(path);
            let target_path = path.to_path_buf();
            let job_path = target_path.clone();
            let job = self.runtime.rt_handle.spawn_blocking(move || {
                if let Some(ref existing) = prev_key
                    && image_file_key(&job_path).ok().as_ref() == Some(existing)
                {
                    return ShelfThumbRefreshOutcome::Unchanged;
                }
                match load_shelf_thumbnail(&job_path) {
                    Ok((key, image)) => ShelfThumbRefreshOutcome::Loaded(key, image),
                    Err(_) => ShelfThumbRefreshOutcome::Failed,
                }
            });
            cx.spawn(async move |this, cx| {
                let outcome = job.await;
                let _ = this.update(cx, |shell, cx| {
                    let done_at = Instant::now();
                    match outcome {
                        Ok(ShelfThumbRefreshOutcome::Unchanged) => {
                            shell
                                .chat_ui
                                .media_thumb_cache
                                .finish_unchanged(&target_path, done_at);
                        }
                        Ok(ShelfThumbRefreshOutcome::Loaded(key, image)) => {
                            let (released, changed) = shell
                                .chat_ui
                                .media_thumb_cache
                                .finish_loaded(target_path, Some(key), Some(image), done_at);
                            for old in released {
                                old.remove_asset(cx);
                            }
                            if changed {
                                cx.notify();
                            }
                        }
                        Ok(ShelfThumbRefreshOutcome::Failed) | Err(_) => {
                            let (released, changed) = shell
                                .chat_ui
                                .media_thumb_cache
                                .finish_loaded(target_path, None, None, done_at);
                            for old in released {
                                old.remove_asset(cx);
                            }
                            if changed {
                                cx.notify();
                            }
                        }
                    }
                });
            })
            .detach();
        }
        cached
    }

    /// 画像をライトボックスで拡大する（開いている間だけ原寸を読み、閉じたら GPUI アセットも含め解放する）。
    pub(crate) fn open_media_lightbox(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(mut prev) = self.chat_ui.media_lightbox.take()
            && let Some(old_img) = prev.take_image()
        {
            old_img.remove_asset(cx);
        }
        self.board_ui.hide_webview();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.chat_ui.media_lightbox_focus = Some(focus);
        self.chat_ui.media_lightbox_gen = self.chat_ui.media_lightbox_gen.wrapping_add(1);
        let generation = self.chat_ui.media_lightbox_gen;
        let load_path = path.clone();
        self.chat_ui.media_lightbox = Some(MediaLightboxState {
            path,
            generation,
            image: MediaLightboxImage::Loading,
        });
        let job = self
            .runtime
            .rt_handle
            .spawn_blocking(move || load_local_image_for_display(&load_path));
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |shell, cx| {
                let Some(lb) = shell.chat_ui.media_lightbox.as_mut() else {
                    return;
                };
                if lb.generation != generation {
                    return;
                }
                if let Some(old_img) = lb.take_image() {
                    old_img.remove_asset(cx);
                }
                lb.image = match result {
                    Ok(Ok((_, image))) => MediaLightboxImage::Ready(image),
                    Ok(Err(err)) => MediaLightboxImage::Failed(err),
                    Err(err) => {
                        MediaLightboxImage::Failed(format!("読み込みが中断されました: {err}"))
                    }
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn close_media_lightbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut prev) = self.chat_ui.media_lightbox.take() else {
            return;
        };
        if let Some(old_img) = prev.take_image() {
            old_img.remove_asset(cx);
        }
        self.chat_ui.media_lightbox_focus = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// OS の既定アプリで開く（画像 / HTML / draw.io のみ。判定と起動は blocking スレッド）。
    pub(crate) fn open_local_file_externally(&self, path: PathBuf) {
        self.runtime.rt_handle.spawn_blocking(move || {
            if let Err(e) = open_with_default_app(&path) {
                tracing::warn!(path = %path.display(), %e, "外部で開けませんでした");
            }
        });
    }

    /// ローカルファイルを現在の lane の Board にピンして Board を開く。
    ///
    /// - draw.io → 既存の [`Self::pin_drawio_file_to_board`]（`content_type = drawio` + `source_path`）
    /// - HTML → canonicalize 後に HTML 種別を確認し中身を読んで `content_type = html`
    /// - 画像 → canonicalize 後に画像種別を確認し `Content::Image { source_path, thumb }`
    pub(crate) fn pin_local_file_to_board(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let kind = classify_local_file_kind(&path);
        if kind == LocalFileKind::Drawio {
            self.pin_drawio_file_to_board(path, cx);
            return;
        }
        if !matches!(kind, LocalFileKind::Image | LocalFileKind::Html) {
            return;
        }
        let Some(lane) = crate::ui::workspace::find_active_lane_in(&self.ui.sidebar_state)
            .map(|(_, l)| l.clone())
        else {
            tracing::debug!("board pin skip — active lane 無し");
            return;
        };
        let lane_addr = lane.address.key();
        let lane_arg = crate::ui::board_pane::board_rpc_lane_arg(&lane.address.name);
        let read_path = path.clone();
        let job = self
            .runtime
            .rt_handle
            .spawn_blocking(move || prepare_board_pin_body(&read_path, kind, lane_arg));
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |shell, cx| {
                let body = match result {
                    Ok(Ok(body)) => body,
                    Ok(Err(e)) => {
                        tracing::warn!(path = %path.display(), %e, "Board へ送れませんでした");
                        shell.board_ui.notice = Some(format!(
                            "Board へ送れませんでした（{}）: {e}",
                            display_file_name(&path)
                        ));
                        shell.open_board(cx);
                        return;
                    }
                    Err(e) => {
                        tracing::warn!(%e, "Board への読み込みが中断されました");
                        shell.board_ui.notice =
                            Some(format!("Board への読み込みが中断されました: {e}"));
                        shell.open_board(cx);
                        return;
                    }
                };
                shell.board_ui.notice = None;
                // 新しい item へ cursor が移るので、lane の手動選択は外して追従させる。
                shell.board_ui.selected_item_by_lane.remove(&lane_addr);
                crate::app::dispatch_window_event(
                    crate::events::AppEvent::BoardMutate {
                        method: "show".to_string(),
                        body,
                    },
                    &mut shell.ui,
                    &shell.runtime,
                );
                shell.open_board(cx);
            });
        })
        .detach();
    }
}

// `file:///…` を Unix の絶対 path で組み立てるため Unix のみ（Windows の CI は compile check のみ）
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn shelf_cache_recomputes_only_when_text_changes() {
        let mut cache = MediaShelfCache::new();
        // 実在しない path なので棚は空。キャッシュの出し入れだけを見る
        let a = shelf_refs_for(&mut cache, "k", "[x](file:///nope/a.png)");
        let b = shelf_refs_for(&mut cache, "k", "[x](file:///nope/a.png)");
        assert!(Rc::ptr_eq(&a, &b), "同じ本文は使い回す");
        let c = shelf_refs_for(&mut cache, "k", "[x](file:///nope/a.png) more");
        assert!(!Rc::ptr_eq(&a, &c), "本文が変わったら取り直す");
    }

    #[test]
    fn shelf_cache_lists_existing_image() {
        let dir = std::env::temp_dir().join(format!("vp-media-shelf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("shot.png");
        std::fs::write(&png, b"not really png").unwrap();
        let md = format!(
            "[shot](file://{}) [gone](file:///nope/x.png)",
            png.display()
        );
        let mut cache = MediaShelfCache::new();
        let refs = shelf_refs_for(&mut cache, "k", &md);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].path, png);
        assert_eq!(refs[0].kind, LocalFileKind::Image);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod zoom_tests {
    use super::*;

    fn image(id: u8) -> Arc<gpui::Image> {
        Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, vec![id]))
    }

    #[test]
    fn zoom_cycles_tile_medium_full_tile() {
        assert_eq!(ThumbZoom::default(), ThumbZoom::Tile);
        assert_eq!(ThumbZoom::Tile.next(), ThumbZoom::Medium);
        assert_eq!(ThumbZoom::Medium.next(), ThumbZoom::Full);
        assert_eq!(ThumbZoom::Full.next(), ThumbZoom::Tile);
    }

    #[test]
    fn aspect_ratio_comes_from_png_header() {
        let mut png = Vec::new();
        image::RgbaImage::new(40, 10)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let img = gpui::Image::from_bytes(gpui::ImageFormat::Png, png);
        assert_eq!(image_aspect_ratio(&img), Some(4.0));
        assert_eq!(image_aspect_ratio(&image(1)), None, "壊れたバイト列は None");
    }

    #[test]
    fn original_is_found_by_thumbnail_identity_not_content() {
        let mut store = OriginalImageStore::default();
        let thumb = image(1);
        let same_bytes_other_arc = image(1);
        let original = image(9);
        store.remember(Arc::clone(&thumb), Arc::clone(&original));
        assert!(Arc::ptr_eq(&store.original_for(&thumb).unwrap(), &original));
        assert!(store.original_for(&same_bytes_other_arc).is_none());
    }

    #[test]
    fn store_keeps_only_newest_entries() {
        let mut store = OriginalImageStore::default();
        let thumbs: Vec<_> = (0..(MAX_ORIGINAL_IMAGES + 3))
            .map(|i| image(i as u8))
            .collect();
        for t in &thumbs {
            store.remember(Arc::clone(t), image(0));
        }
        assert_eq!(store.len(), MAX_ORIGINAL_IMAGES);
        assert!(
            store.original_for(&thumbs[0]).is_none(),
            "古いものから捨てる"
        );
        assert!(store.original_for(thumbs.last().unwrap()).is_some());
        // 同じサムネイルを覚え直しても重複しない
        store.remember(Arc::clone(thumbs.last().unwrap()), image(0));
        assert_eq!(store.len(), MAX_ORIGINAL_IMAGES);
    }

    #[test]
    fn store_evicts_oldest_when_total_bytes_exceed_cap() {
        let mut store = OriginalImageStore::default();
        let big = |seed: u8| {
            Arc::new(gpui::Image::from_bytes(
                gpui::ImageFormat::Png,
                vec![seed; MAX_ORIGINAL_IMAGE_TOTAL_BYTES / 2 + 1024],
            ))
        };
        let t1 = image(1);
        let t2 = image(2);
        store.remember(Arc::clone(&t1), big(1));
        store.remember(Arc::clone(&t2), big(2));
        assert_eq!(
            store.len(),
            1,
            "合計バイト上限を超えたら古い元画像を解放する"
        );
        assert!(store.original_for(&t1).is_none());
        assert!(store.original_for(&t2).is_some());
    }

    #[test]
    fn media_thumb_cache_bounds_entries_and_rechecks_after_interval() {
        let mut cache = MediaThumbCache::default();
        let now = Instant::now();
        let mut released_count = 0usize;
        for i in 0..(MAX_SHELF_THUMB_CACHE + 5) {
            let p = PathBuf::from(format!("/tmp/thumb-{i}.png"));
            let (released, changed) = cache.finish_loaded(p, None, Some(image(i as u8)), now);
            assert!(changed);
            released_count += released.len();
        }
        assert_eq!(cache.len(), MAX_SHELF_THUMB_CACHE);
        assert_eq!(
            released_count, 5,
            "追い出した 5 枚を remove_asset 対象として返す"
        );
        assert!(
            cache.get(Path::new("/tmp/thumb-0.png")).is_none(),
            "最古から追い出す"
        );
        let newest = PathBuf::from(format!("/tmp/thumb-{}.png", MAX_SHELF_THUMB_CACHE + 4));
        assert!(cache.get(&newest).is_some());
        assert!(!cache.needs_refresh(&newest, now));
        assert!(cache.needs_refresh(&newest, now + SHELF_THUMB_RECHECK_INTERVAL));

        // 失敗の連続（None -> None）では changed == false を返す
        let missing = PathBuf::from("/tmp/missing-thumb.png");
        let (_, changed1) = cache.finish_loaded(missing.clone(), None, None, now);
        assert!(!changed1);
        let (_, changed2) = cache.finish_loaded(missing, None, None, now);
        assert!(!changed2);
    }

    #[test]
    fn select_hydrated_image_paths_caps_to_newest_entries_and_prevents_thrashing() {
        let shelves: Vec<Vec<LocalFileRef>> = (0..75)
            .map(|i| {
                vec![
                    LocalFileRef {
                        path: PathBuf::from(format!("/tmp/img-{i}.png")),
                        kind: LocalFileKind::Image,
                    },
                    LocalFileRef {
                        path: PathBuf::from(format!("/tmp/doc-{i}.html")),
                        kind: LocalFileKind::Html,
                    },
                ]
            })
            .collect();
        let selected = select_hydrated_image_paths(
            shelves.iter().rev().map(Vec::as_slice),
            MAX_SHELF_THUMB_CACHE,
        );
        assert_eq!(selected.len(), MAX_SHELF_THUMB_CACHE);
        assert!(selected.contains(Path::new("/tmp/img-74.png")));
        assert!(selected.contains(Path::new("/tmp/img-11.png")));
        assert!(
            !selected.contains(Path::new("/tmp/img-0.png")),
            "上限を超える古い画像パスはロード対象外にしてスラッシングを防ぐ"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_board_pin_rejects_symlink_to_non_matching_kind() {
        let dir = std::env::temp_dir().join(format!("vp-media-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "TOP SECRET").unwrap();
        let fake_html = dir.join("report.html");
        std::os::unix::fs::symlink(&secret, &fake_html).unwrap();

        let err = prepare_board_pin_body(&fake_html, LocalFileKind::Html, None).unwrap_err();
        assert!(err.contains("Board へ送れない種類"), "{err}");

        let real_html = dir.join("ok.html");
        std::fs::write(&real_html, "<p>ok</p>").unwrap();
        let ok = prepare_board_pin_body(&real_html, LocalFileKind::Html, None).unwrap();
        assert_eq!(ok["content"]["html"], "<p>ok</p>");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
