//! Chat メッセージ直下のメディア棚とライトボックス（GPUI の描画と、Board / 外部で開くの Action）。
//!
//! 計算は [`super::media`]。ここは「描く」と「押されたら動かす」だけを持つ。
//!
//! - 画像カード: 本体クリックでライトボックス。ヘッダ帯に Board / 外部で開く のアイコンを常時表示する
//!   （hover で出し入れしない = レイアウトを動かさない。hover は背景色だけ）
//! - draw.io / HTML: ファイル名 + Board / 外部で開く のコンパクトなチップ
//! - ライトボックス: 画像本体 + ファイル名 + Board へ送る / 外部で開く / 閉じる。Esc・背景クリックで閉じる

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use creo_ui_gpui::{
    CreoIcon, CreoIconName, CreoIconSize, CreoTheme, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ObjectFit,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, div, img,
};

use super::media::{
    LocalFileKind, LocalFileRef, MAX_BOARD_HTML_BYTES, MAX_BOARD_IMAGE_BYTES,
    classify_local_file_kind, display_file_name, extract_local_file_refs, html_show_body,
    image_board_html, image_mime, media_shelf_entries, open_with_default_app, read_capped,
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
    (w > 0 && h > 0).then(|| w as f32 / h as f32)
}

/// 送信した添付画像の元画像を、タイムラインの縮小サムネイル（`Arc` の同一性）から引けるように持つ。
///
/// 元画像は送信後に手放す設計（再起動後はディスクの縮小版から復元）なので、拡大表示のために
/// 新しい順に [`MAX_ORIGINAL_IMAGES`] 件だけ残す。古いもの・再起動後のものは縮小版を拡大する。
#[derive(Default)]
pub struct OriginalImageStore {
    entries: std::collections::VecDeque<(Arc<gpui::Image>, Arc<gpui::Image>)>,
}

/// 元画像を残す件数（1 枚 5 MiB 上限 × この件数がメモリの上限の目安）。
pub const MAX_ORIGINAL_IMAGES: usize = 24;

impl OriginalImageStore {
    pub fn remember(&mut self, thumb: Arc<gpui::Image>, original: Arc<gpui::Image>) {
        self.entries.retain(|(t, _)| !Arc::ptr_eq(t, &thumb));
        if self.entries.len() >= MAX_ORIGINAL_IMAGES {
            self.entries.pop_front();
        }
        self.entries.push_back((thumb, original));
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
    frame.child(img(image).size_full().object_fit(ObjectFit::Contain))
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
    // Center 右上の Board トグルと同じ正本アイコン（Phosphor `chalkboard-simple`）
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
        .child(
            img(path.to_path_buf())
                .size_full()
                .object_fit(ObjectFit::Contain),
        );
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
pub(crate) fn render_media_shelf(
    refs: &[LocalFileRef],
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
            images = images.child(render_image_card(&id_base, &file.path, theme, cx));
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
    let path = shell.chat_ui.media_lightbox.clone()?;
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
                .child(img(path).size_full().object_fit(ObjectFit::Contain)),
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

impl VpShell {
    /// 画像をライトボックスで拡大する（Esc・背景クリックで閉じる）。
    pub(crate) fn open_media_lightbox(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.board_ui.hide_webview();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.chat_ui.media_lightbox_focus = Some(focus);
        self.chat_ui.media_lightbox = Some(path);
        cx.notify();
    }

    pub(crate) fn close_media_lightbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.chat_ui.media_lightbox.take().is_none() {
            return;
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
    /// - HTML → 中身を読んで `content_type = html`
    /// - 画像 → data URI の `<img>` を `html` で（Board の HTML WebView の CSP は `img-src data: blob:`）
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
        let job = self.runtime.rt_handle.spawn_blocking(move || {
            let title = display_file_name(&read_path);
            let html = if kind == LocalFileKind::Html {
                let bytes = read_capped(&read_path, MAX_BOARD_HTML_BYTES)?;
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                use base64::Engine as _;
                let mime = image_mime(&read_path)
                    .ok_or_else(|| format!("画像の種類が分かりません: {}", read_path.display()))?;
                let bytes = read_capped(&read_path, MAX_BOARD_IMAGE_BYTES)?;
                let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                image_board_html(&title, mime, &b64)
            };
            Ok::<_, String>(html_show_body(html, Some(title), lane_arg))
        });
        cx.spawn(async move |this, cx| {
            let body = match job.await {
                Ok(Ok(body)) => body,
                Ok(Err(e)) => {
                    tracing::warn!(path = %path.display(), %e, "Board へ送れませんでした");
                    return;
                }
                Err(e) => {
                    tracing::warn!(%e, "Board への読み込みが中断されました");
                    return;
                }
            };
            let _ = this.update(cx, |shell, cx| {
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
}
