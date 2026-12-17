//! Native GPUI Terminal Console view (`TerminalSessionView`) with:
//! - `EntityInputHandler` for native Japanese/CJK IME composition & cursor-anchored candidate window
//! - Batched background quad painting and CJK cell-snapped text rendering (0px column drift)
//! - Mouse selection (click-drag, double-click word, triple-click line), scrollback wheel, and
//!   `Cmd/Ctrl+Click` URL opening.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::Side;
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::CursorShape;
use creo_ui_gpui::{
    CreoAppThemeExt, FontPlatform, build_mono_font_for_platform, on_solid_fill, to_hsla, to_rgba,
};
use gpui::{
    App, BorderStyle, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, Font, FontStyle,
    FontWeight, GlobalElementId, Hsla, InteractiveElement, IntoElement, KeyDownEvent, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, ParentElement, Pixels,
    Point, Render, Rgba, ScrollDelta, ScrollEvent, ShapedLine, SharedString, StrikethroughStyle,
    Style, Styled, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, div, fill, outline,
    point, px, relative, size,
};

use super::TERMINAL_PANE_KEY_CONTEXT;
use super::emulator::{
    MAX_PTY_DIM, RenderCell, RenderSnapshot, Rgb8, TerminalEmulator, TerminalPalette,
    clamp_pty_dims, encode_pty_base64,
};
use super::input::{KeyModifiers, TerminalKeyAction, encode_key_event, encode_paste_bytes};
use crate::event_proxy::EventLoopProxy;
use crate::events::AppEvent;

pub const DEFAULT_TERMINAL_FONT_SIZE_PX: f32 = 13.5;
pub const TERMINAL_FONT_SIZE_MIN: f64 = 11.0;
pub const TERMINAL_FONT_SIZE_MAX: f64 = 20.0;
const LINE_HEIGHT_RATIO: f32 = 1.25;
const TERMINAL_PADDING_X: f32 = 10.0;
const TERMINAL_PADDING_Y: f32 = 8.0;
const MIN_LAYOUT_COLS: usize = 2;
const MIN_LAYOUT_ROWS: usize = 2;

/// Compute terminal grid `(cols, rows)` from logical content bounds and measured cell dimensions.
#[must_use]
pub fn compute_grid_dimensions(
    content_width: f32,
    content_height: f32,
    cell_width: f32,
    cell_height: f32,
) -> (usize, usize) {
    if cell_width <= 0.0 || cell_height <= 0.0 || content_width <= 0.0 || content_height <= 0.0 {
        return (MIN_LAYOUT_COLS, MIN_LAYOUT_ROWS);
    }
    let cols = (content_width / cell_width)
        .floor()
        .clamp(MIN_LAYOUT_COLS as f32, f32::from(MAX_PTY_DIM)) as usize;
    let rows = (content_height / cell_height)
        .floor()
        .clamp(MIN_LAYOUT_ROWS as f32, f32::from(MAX_PTY_DIM)) as usize;
    (cols, rows)
}

/// Compute layout grid dimensions only when the viewport can fit at least one cell; returns `None`
/// during transient 0px / collapsed layout passes so we never send a spurious `(2, 2)` PTY resize.
#[must_use]
pub fn compute_layout_grid_dimensions(
    content_width: f32,
    content_height: f32,
    cell_width: f32,
    cell_height: f32,
) -> Option<(usize, usize)> {
    if cell_width <= 0.0
        || cell_height <= 0.0
        || content_width < cell_width
        || content_height < cell_height
    {
        return None;
    }
    Some(compute_grid_dimensions(
        content_width,
        content_height,
        cell_width,
        cell_height,
    ))
}

/// Compute `(thumb_y_offset, thumb_height)` for the scrollback scrollbar without panicking when
/// `track_height < 24.0` or `track_height <= 1.0`.
#[must_use]
pub fn compute_scrollbar_thumb(
    track_height: f32,
    rows: usize,
    history_size: usize,
    display_offset: usize,
) -> Option<(f32, f32)> {
    if history_size == 0 || display_offset == 0 || track_height <= 1.0 {
        return None;
    }
    let total = (history_size + rows).max(1) as f32;
    let min_thumb = 24.0_f32.min(track_height);
    let thumb_h = ((rows as f32 / total) * track_height).clamp(min_thumb, track_height);
    let progress = 1.0 - (display_offset as f32 / history_size as f32).clamp(0.0, 1.0);
    let thumb_y = progress * (track_height - thumb_h);
    Some((thumb_y, thumb_h))
}

/// A contiguous horizontal span of cells sharing the same background color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BgRun {
    pub(crate) row: usize,
    pub(crate) start_col: usize,
    pub(crate) span_cols: usize,
    pub(crate) color: Rgb8,
}

/// A contiguous horizontal span of selected cells on a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelectionRun {
    pub(crate) row: usize,
    pub(crate) start_col: usize,
    pub(crate) span_cols: usize,
}

/// A text fragment positioned at an exact cell column.
///
/// Contiguous single-cell ASCII cells with identical style are coalesced into one segment;
/// non-ASCII / CJK / box-drawing / wide / combining glyphs are emitted individually at exact
/// cell X coordinates so full-width characters never drift out of column alignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextSegment {
    pub(crate) row: usize,
    pub(crate) start_col: usize,
    pub(crate) text: String,
    pub(crate) fg: Rgb8,
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) underline: bool,
    pub(crate) strikeout: bool,
    pub(crate) ascii_monospace: bool,
}

/// Batch non-default background colors and selection spans into minimal quads.
pub(crate) fn build_bg_and_selection_runs(
    snap: &RenderSnapshot,
) -> (Vec<BgRun>, Vec<SelectionRun>) {
    let mut bg_runs = Vec::new();
    let mut sel_runs = Vec::new();

    for (row_idx, row) in snap.rows_data.iter().enumerate() {
        let mut cur_bg: Option<(usize, usize, Rgb8)> = None;
        let mut cur_sel: Option<(usize, usize)> = None;

        for (col_idx, cell) in row.cells.iter().enumerate() {
            if !cell.is_default_bg {
                match &mut cur_bg {
                    Some((start, span, color))
                        if *start + *span == col_idx && *color == cell.bg =>
                    {
                        *span += 1;
                    }
                    Some((start, span, color)) => {
                        bg_runs.push(BgRun {
                            row: row_idx,
                            start_col: *start,
                            span_cols: *span,
                            color: *color,
                        });
                        cur_bg = Some((col_idx, 1, cell.bg));
                    }
                    None => cur_bg = Some((col_idx, 1, cell.bg)),
                }
            } else if let Some((start, span, color)) = cur_bg.take() {
                bg_runs.push(BgRun {
                    row: row_idx,
                    start_col: start,
                    span_cols: span,
                    color,
                });
            }

            if cell.selected {
                match &mut cur_sel {
                    Some((start, span)) if *start + *span == col_idx => {
                        *span += 1;
                    }
                    Some((start, span)) => {
                        sel_runs.push(SelectionRun {
                            row: row_idx,
                            start_col: *start,
                            span_cols: *span,
                        });
                        cur_sel = Some((col_idx, 1));
                    }
                    None => cur_sel = Some((col_idx, 1)),
                }
            } else if let Some((start, span)) = cur_sel.take() {
                sel_runs.push(SelectionRun {
                    row: row_idx,
                    start_col: start,
                    span_cols: span,
                });
            }
        }

        if let Some((start, span, color)) = cur_bg {
            bg_runs.push(BgRun {
                row: row_idx,
                start_col: start,
                span_cols: span,
                color,
            });
        }
        if let Some((start, span)) = cur_sel {
            sel_runs.push(SelectionRun {
                row: row_idx,
                start_col: start,
                span_cols: span,
            });
        }
    }

    (bg_runs, sel_runs)
}

fn cell_is_ascii_batchable(cell: &RenderCell) -> bool {
    cell.ch.is_ascii()
        && !cell.ch.is_ascii_control()
        && !cell.wide
        && !cell.wide_spacer
        && cell.zerowidth.is_none()
}

fn cell_is_skippable_space(cell: &RenderCell) -> bool {
    cell.ch == ' ' && !cell.underline && !cell.strikeout && cell.zerowidth.is_none()
}

/// Batch row cells into ASCII monospace runs + cell-snapped CJK / non-ASCII segments.
pub(crate) fn build_text_segments(snap: &RenderSnapshot) -> Vec<TextSegment> {
    let mut segments: Vec<TextSegment> = Vec::new();

    for (row_idx, row) in snap.rows_data.iter().enumerate() {
        let mut active: Option<TextSegment> = None;

        for (col_idx, cell) in row.cells.iter().enumerate() {
            if cell.wide_spacer || cell.hidden || cell_is_skippable_space(cell) {
                if let Some(seg) = active.take() {
                    segments.push(seg);
                }
                continue;
            }

            if cell_is_ascii_batchable(cell) {
                let can_extend = active.as_ref().is_some_and(|seg| {
                    seg.ascii_monospace
                        && seg.row == row_idx
                        && seg.start_col + seg.text.len() == col_idx
                        && seg.fg == cell.fg
                        && seg.bold == cell.bold
                        && seg.italic == cell.italic
                        && seg.underline == cell.underline
                        && seg.strikeout == cell.strikeout
                });
                if can_extend {
                    if let Some(seg) = &mut active {
                        seg.text.push(cell.ch);
                    }
                } else {
                    if let Some(seg) = active.take() {
                        segments.push(seg);
                    }
                    let mut text = String::with_capacity(16);
                    text.push(cell.ch);
                    active = Some(TextSegment {
                        row: row_idx,
                        start_col: col_idx,
                        text,
                        fg: cell.fg,
                        bold: cell.bold,
                        italic: cell.italic,
                        underline: cell.underline,
                        strikeout: cell.strikeout,
                        ascii_monospace: true,
                    });
                }
            } else {
                if let Some(seg) = active.take() {
                    segments.push(seg);
                }
                let mut text = String::with_capacity(4);
                text.push(cell.ch);
                if let Some(zw) = &cell.zerowidth {
                    text.push_str(zw);
                }
                segments.push(TextSegment {
                    row: row_idx,
                    start_col: col_idx,
                    text,
                    fg: cell.fg,
                    bold: cell.bold,
                    italic: cell.italic,
                    underline: cell.underline,
                    strikeout: cell.strikeout,
                    ascii_monospace: false,
                });
            }
        }

        if let Some(seg) = active.take() {
            segments.push(seg);
        }
    }

    segments
}

fn normalize_terminal_font_family(family: Option<SharedString>) -> Option<SharedString> {
    let raw = family?;
    let normalized = crate::settings::normalized_font_name(Some(raw.as_ref()))?;
    if normalized.len() == raw.len() {
        Some(raw)
    } else {
        Some(SharedString::from(normalized))
    }
}

fn terminal_font_for_platform(
    custom_family: Option<&SharedString>,
    platform: FontPlatform,
    bold: bool,
    italic: bool,
) -> Font {
    let normalized = normalize_terminal_font_family(custom_family.cloned());
    let mut resolved = build_mono_font_for_platform(normalized, platform);
    resolved.weight = if bold {
        FontWeight::BOLD
    } else {
        FontWeight::NORMAL
    };
    resolved.style = if italic {
        FontStyle::Italic
    } else {
        FontStyle::Normal
    };
    resolved
}

fn terminal_font(custom_family: Option<&SharedString>, bold: bool, italic: bool) -> Font {
    terminal_font_for_platform(custom_family, FontPlatform::current(), bold, italic)
}

fn rgb8_to_rgba(c: Rgb8) -> Rgba {
    Rgba {
        r: f32::from(c.r) / 255.0,
        g: f32::from(c.g) / 255.0,
        b: f32::from(c.b) / 255.0,
        a: 1.0,
    }
}

fn rgb8_to_hsla(c: Rgb8) -> Hsla {
    Hsla::from(rgb8_to_rgba(c))
}

fn offset_from_utf16(text: &str, offset_utf16: usize) -> usize {
    let mut utf8 = 0;
    let mut u16_count = 0;
    for ch in text.chars() {
        if u16_count >= offset_utf16 {
            break;
        }
        u16_count += ch.len_utf16();
        utf8 += ch.len_utf8();
    }
    utf8
}

fn offset_to_utf16(text: &str, offset_utf8: usize) -> usize {
    let mut u16_count = 0;
    let mut utf8 = 0;
    for ch in text.chars() {
        if utf8 >= offset_utf8 {
            break;
        }
        utf8 += ch.len_utf8();
        u16_count += ch.len_utf16();
    }
    u16_count
}

/// Interactive native GPUI terminal entity for a single `(lane, session)` PTY slot.
pub struct TerminalSessionView {
    lane: String,
    session: u32,
    emulator: Arc<Mutex<TerminalEmulator>>,
    proxy: EventLoopProxy<AppEvent>,
    rt_handle: tokio::runtime::Handle,
    focus_handle: FocusHandle,
    font_size_px: f32,
    font_family: Option<SharedString>,
    marked_text: String,
    marked_selected_range: Range<usize>,
    last_content_bounds: Option<Bounds<Pixels>>,
    last_cell_width: Pixels,
    last_cell_height: Pixels,
    last_cursor_cell: (usize, usize),
    last_sent_size: Option<(u16, u16)>,
    is_selecting: bool,
    drag_origin_cell: Option<(usize, usize, Side)>,
    scroll_pixel_accum: f32,
    hovered_url: Option<String>,
}

impl TerminalSessionView {
    pub fn new(
        lane: String,
        session: u32,
        emulator: Arc<Mutex<TerminalEmulator>>,
        proxy: EventLoopProxy<AppEvent>,
        rt_handle: tokio::runtime::Handle,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            lane,
            session,
            emulator,
            proxy,
            rt_handle,
            focus_handle: cx.focus_handle(),
            font_size_px: DEFAULT_TERMINAL_FONT_SIZE_PX,
            font_family: None,
            marked_text: String::new(),
            marked_selected_range: 0..0,
            last_content_bounds: None,
            last_cell_width: px(8.0),
            last_cell_height: px(17.0),
            last_cursor_cell: (0, 0),
            last_sent_size: None,
            is_selecting: false,
            drag_origin_cell: None,
            scroll_pixel_accum: 0.0,
            hovered_url: None,
        }
    }

    pub fn shares_emulator(&self, other: &Arc<Mutex<TerminalEmulator>>) -> bool {
        Arc::ptr_eq(&self.emulator, other)
    }

    /// Update terminal font size; returns `true` if the clamped size changed so callers can `cx.notify()`.
    pub fn set_font_size(&mut self, font_size_px: f32) -> bool {
        let clamped =
            font_size_px.clamp(TERMINAL_FONT_SIZE_MIN as f32, TERMINAL_FONT_SIZE_MAX as f32);
        if (self.font_size_px - clamped).abs() > 0.05 {
            self.font_size_px = clamped;
            true
        } else {
            false
        }
    }

    /// Update terminal monospace font family; returns `true` if the normalized family changed so
    /// callers can `cx.notify()`.
    pub fn set_font_family(&mut self, family: Option<SharedString>) -> bool {
        let next = normalize_terminal_font_family(family);
        if self.font_family != next {
            self.font_family = next;
            true
        } else {
            false
        }
    }

    pub fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let text = {
            let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
            let selected = emu.selected_text();
            if selected.is_some() {
                emu.clear_selection();
            }
            selected
        };
        if let Some(text) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.paste_text(&text, cx);
        }
    }

    pub fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        let mode = {
            let emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
            emu.mode()
        };
        let bytes = encode_paste_bytes(text, mode);
        self.write_pty_bytes(&bytes, cx);
    }

    pub fn clear_scrollback_and_redraw(&mut self, cx: &mut Context<Self>) {
        {
            let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
            emu.clear_scrollback();
        }
        self.write_pty_bytes(&[0x0c], cx);
    }

    pub fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        {
            let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
            emu.scroll_to_bottom();
        }
        cx.notify();
    }

    fn write_pty_bytes(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if bytes.is_empty() {
            return;
        }
        {
            let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
            if emu.display_offset() > 0 {
                emu.scroll_to_bottom();
            }
            emu.clear_selection();
        }
        let b64 = encode_pty_base64(bytes);
        let _ = self.proxy.send_event(AppEvent::TerminalWrite {
            lane: self.lane.clone(),
            session: self.session,
            data: b64,
        });
        cx.notify();
    }

    fn emit_resize_if_needed(&mut self, cols: usize, rows: usize) {
        let (cols_u16, rows_u16) = clamp_pty_dims(cols, rows);
        if self.last_sent_size == Some((cols_u16, rows_u16)) {
            return;
        }
        self.last_sent_size = Some((cols_u16, rows_u16));
        let _ = self.proxy.send_event(AppEvent::TerminalResize {
            lane: self.lane.clone(),
            session: self.session,
            cols: cols_u16,
            rows: rows_u16,
        });
    }

    fn cell_and_side_for_mouse_position(
        &self,
        position: Point<Pixels>,
    ) -> Option<(usize, usize, Side)> {
        let bounds = self.last_content_bounds?;
        let cw = f32::from(self.last_cell_width);
        let ch = f32::from(self.last_cell_height);
        if cw <= 0.0 || ch <= 0.0 {
            return None;
        }
        let emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
        let max_col = emu.cols().saturating_sub(1);
        let max_row = emu.rows().saturating_sub(1);
        let rel_x = (f32::from(position.x) - f32::from(bounds.origin.x)).max(0.0);
        let rel_y = (f32::from(position.y) - f32::from(bounds.origin.y)).max(0.0);
        let raw_col = (rel_x / cw).floor() as usize;
        let col = raw_col.min(max_col);
        let row = ((rel_y / ch).floor() as usize).min(max_row);
        let side = if raw_col > max_col || (rel_x - (col as f32 * cw)) >= cw * 0.5 {
            Side::Right
        } else {
            Side::Left
        };
        Some((row, col, side))
    }

    fn url_click_modifier(modifiers: gpui::Modifiers) -> bool {
        #[cfg(target_os = "macos")]
        {
            modifiers.platform && !modifiers.control && !modifiers.alt
        }
        #[cfg(not(target_os = "macos"))]
        {
            modifiers.control && !modifiers.platform && !modifiers.alt
        }
    }

    fn open_url(&self, url: String) {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return;
        }
        self.rt_handle.spawn_blocking(move || {
            if let Err(err) = webbrowser::open(&url) {
                tracing::warn!(url = %url, error = %err, "failed to open terminal URL");
            }
        });
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let (mode, has_selection) = {
            let emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
            (emu.mode(), emu.has_selection())
        };
        let mods = KeyModifiers {
            control: event.keystroke.modifiers.control,
            alt: event.keystroke.modifiers.alt,
            shift: event.keystroke.modifiers.shift,
            platform: event.keystroke.modifiers.platform,
            is_macos: cfg!(target_os = "macos"),
            prefer_character_input: event.prefer_character_input,
        };
        let action = encode_key_event(
            &event.keystroke.key,
            event.keystroke.key_char.as_deref(),
            mods,
            mode,
            has_selection,
            !self.marked_text.is_empty(),
        );
        match action {
            TerminalKeyAction::SendBytes(bytes) => {
                self.write_pty_bytes(&bytes, cx);
                cx.stop_propagation();
            }
            TerminalKeyAction::Copy => {
                self.copy_selection(cx);
                cx.stop_propagation();
            }
            TerminalKeyAction::Paste => {
                self.paste_from_clipboard(cx);
                cx.stop_propagation();
            }
            TerminalKeyAction::ClearScrollbackAndRedraw => {
                self.clear_scrollback_and_redraw(cx);
                cx.stop_propagation();
            }
            TerminalKeyAction::ScrollPageUp => {
                {
                    let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
                    emu.scroll_display(Scroll::PageUp);
                }
                cx.notify();
                cx.stop_propagation();
            }
            TerminalKeyAction::ScrollPageDown => {
                {
                    let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
                    emu.scroll_display(Scroll::PageDown);
                }
                cx.notify();
                cx.stop_propagation();
            }
            TerminalKeyAction::PassThrough => {}
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let Some((row, col, side)) = self.cell_and_side_for_mouse_position(event.position) else {
            cx.notify();
            return;
        };
        if Self::url_click_modifier(event.modifiers) {
            let url = {
                let emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
                emu.url_at(row, col)
            };
            if let Some(url) = url {
                self.open_url(url);
                cx.stop_propagation();
                return;
            }
        }
        match event.click_count {
            c if c >= 3 => {
                self.is_selecting = false;
                self.drag_origin_cell = None;
                let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
                emu.select_line_at(row);
            }
            2 => {
                self.is_selecting = false;
                self.drag_origin_cell = None;
                let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
                emu.select_word_at(row, col);
            }
            _ => {
                self.is_selecting = true;
                self.drag_origin_cell = Some((row, col, side));
                let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
                emu.clear_selection();
            }
        }
        cx.notify();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            if let Some((row, col, side)) = self.cell_and_side_for_mouse_position(event.position) {
                let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((r0, c0, s0)) = self.drag_origin_cell {
                    if !emu.has_selection() && (row, col, side) != (r0, c0, s0) {
                        emu.start_selection_with_side(r0, c0, s0);
                        emu.update_selection_with_side(row, col, side);
                        drop(emu);
                        cx.notify();
                    } else if emu.has_selection() {
                        emu.update_selection_with_side(row, col, side);
                        drop(emu);
                        cx.notify();
                    }
                }
            }
            return;
        }

        let next_url = if Self::url_click_modifier(event.modifiers) {
            self.cell_and_side_for_mouse_position(event.position)
                .and_then(|(row, col, _)| {
                    let emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
                    emu.url_at(row, col)
                })
        } else {
            None
        };
        if next_url != self.hovered_url {
            self.hovered_url = next_url;
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        self.is_selecting = false;
        self.drag_origin_cell = None;
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let lines: i32 = match event.delta {
            ScrollDelta::Lines(pt) => {
                let raw = (pt.y * 3.0).round() as i32;
                if raw == 0 && pt.y.abs() > 0.01 {
                    if pt.y > 0.0 { 1 } else { -1 }
                } else {
                    raw
                }
            }
            ScrollDelta::Pixels(pt) => {
                let ch = f32::from(self.last_cell_height).max(12.0);
                self.scroll_pixel_accum += f32::from(pt.y);
                let step = (self.scroll_pixel_accum / ch).trunc() as i32;
                self.scroll_pixel_accum -= (step as f32) * ch;
                step
            }
        };
        if lines == 0 {
            return;
        }
        let mode = {
            let emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
            emu.mode()
        };
        if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            let app_cursor = mode.contains(TermMode::APP_CURSOR);
            let seq: &[u8] = if lines > 0 {
                if app_cursor { b"\x1bOA" } else { b"\x1b[A" }
            } else if app_cursor {
                b"\x1bOB"
            } else {
                b"\x1b[B"
            };
            let count = lines.unsigned_abs().min(5) as usize;
            let mut bytes = Vec::with_capacity(seq.len() * count);
            for _ in 0..count {
                bytes.extend_from_slice(seq);
            }
            self.write_pty_bytes(&bytes, cx);
            cx.stop_propagation();
            return;
        }
        {
            let mut emu = self.emulator.lock().unwrap_or_else(|e| e.into_inner());
            emu.scroll_display(Scroll::Delta(lines));
        }
        cx.notify();
        cx.stop_propagation();
    }
}

impl Focusable for TerminalSessionView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EntityInputHandler for TerminalSessionView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let start = offset_from_utf16(&self.marked_text, range_utf16.start);
        let end = offset_from_utf16(&self.marked_text, range_utf16.end);
        let clamped_start = start.min(self.marked_text.len());
        let clamped_end = end.clamp(clamped_start, self.marked_text.len());
        let clamped = clamped_start..clamped_end;
        adjusted_range.replace(
            offset_to_utf16(&self.marked_text, clamped.start)
                ..offset_to_utf16(&self.marked_text, clamped.end),
        );
        Some(self.marked_text[clamped].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let start = offset_to_utf16(&self.marked_text, self.marked_selected_range.start);
        let end = offset_to_utf16(&self.marked_text, self.marked_selected_range.end);
        Some(UTF16Selection {
            range: start..end,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        (!self.marked_text.is_empty()).then(|| 0..self.marked_text.encode_utf16().count())
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.marked_text.is_empty() {
            self.marked_text.clear();
            self.marked_selected_range = 0..0;
            window.notify_text_input_changed(&self.focus_handle);
            cx.notify();
        }
    }

    fn paste(&mut self, item: ClipboardItem, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste_text(&text, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text.clear();
        self.marked_selected_range = 0..0;
        if !text.is_empty() {
            self.write_pty_bytes(text.as_bytes(), cx);
        }
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(range) = range_utf16 {
            let start = offset_from_utf16(&self.marked_text, range.start);
            let end = offset_from_utf16(&self.marked_text, range.end);
            let clamped_start = start.min(self.marked_text.len());
            let clamped_end = end.clamp(clamped_start, self.marked_text.len());
            self.marked_text
                .replace_range(clamped_start..clamped_end, new_text);
        } else {
            self.marked_text = new_text.to_string();
        }

        self.marked_selected_range = match new_selected_range_utf16 {
            Some(sel) => {
                let s = offset_from_utf16(&self.marked_text, sel.start);
                let e = offset_from_utf16(&self.marked_text, sel.end);
                s.min(self.marked_text.len())..e.clamp(s, self.marked_text.len())
            }
            None => self.marked_text.len()..self.marked_text.len(),
        };

        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let origin = self
            .last_content_bounds
            .map_or(element_bounds.origin, |b| b.origin);
        let (cursor_row, cursor_col) = self.last_cursor_cell;
        let cw = self.last_cell_width;
        let ch = self.last_cell_height;
        let extra_cols = if self.marked_text.is_empty() {
            0usize
        } else {
            let byte_end = offset_from_utf16(&self.marked_text, range_utf16.start);
            self.marked_text[..byte_end.min(self.marked_text.len())]
                .chars()
                .map(|c| if c.is_ascii() { 1 } else { 2 })
                .sum()
        };
        let x = (origin.x + cw * ((cursor_col + extra_cols) as f32))
            .min(element_bounds.right() - cw)
            .max(element_bounds.left());
        let y = (origin.y + ch * (cursor_row as f32))
            .min(element_bounds.bottom() - ch)
            .max(element_bounds.top());
        Some(Bounds::new(point(x, y), size(cw, ch)))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, element_bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.marked_text.encode_utf16().count())
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.marked_text.encode_utf16().count())
    }
}

struct TerminalGridElement {
    view: Entity<TerminalSessionView>,
}

struct ShapedSegment {
    origin: Point<Pixels>,
    line: ShapedLine,
}

struct ImeOverlay {
    bg_quad: PaintQuad,
    origin: Point<Pixels>,
    line: ShapedLine,
}

struct GridPrepaint {
    content_bounds: Bounds<Pixels>,
    cell_width: Pixels,
    cell_height: Pixels,
    cursor_cell: (usize, usize),
    viewport_bg: Rgba,
    bg_quads: Vec<PaintQuad>,
    sel_quads: Vec<PaintQuad>,
    text_segments: Vec<ShapedSegment>,
    cursor_quad: Option<PaintQuad>,
    cursor_glyph: Option<ShapedSegment>,
    ime_overlay: Option<ImeOverlay>,
    scrollbar_quad: Option<PaintQuad>,
}

impl Element for TerminalGridElement {
    type RequestLayoutState = ();
    type PrepaintState = GridPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let theme = cx.creo_theme_for_window(window);
        let palette = TerminalPalette::from_creo_theme(&theme);

        let (emulator, font_size_px, font_family, focus_handle, marked_text) = {
            let v = self.view.read(cx);
            (
                v.emulator.clone(),
                v.font_size_px,
                v.font_family.clone(),
                v.focus_handle.clone(),
                v.marked_text.clone(),
            )
        };
        let is_focused = focus_handle.is_focused(window);

        let font_size = px(font_size_px);
        let base_font = terminal_font(font_family.as_ref(), false, false);
        let measure_run = [TextRun {
            len: 1,
            font: base_font.clone(),
            color: rgb8_to_hsla(palette.default_fg),
            background_color: None,
            underline: None,
            strikethrough: None,
        }];
        let measured =
            window
                .text_system()
                .shape_line(SharedString::from("M"), font_size, &measure_run, None);
        let cell_width = measured.width.max(px(4.0));
        let cell_height = px((font_size_px * LINE_HEIGHT_RATIO).ceil().max(10.0));

        let pad_x = px(TERMINAL_PADDING_X);
        let pad_y = px(TERMINAL_PADDING_Y);
        let content_width = (bounds.size.width - pad_x * 2.0).max(px(0.0));
        let content_height = (bounds.size.height - pad_y * 2.0).max(px(0.0));
        let content_bounds = Bounds::new(
            point(bounds.origin.x + pad_x, bounds.origin.y + pad_y),
            size(content_width, content_height),
        );

        let layout_dims = compute_layout_grid_dimensions(
            f32::from(content_width),
            f32::from(content_height),
            f32::from(cell_width),
            f32::from(cell_height),
        );

        let snap = {
            let mut emu = emulator.lock().unwrap_or_else(|e| e.into_inner());
            emu.set_cell_size_px(
                f32::from(cell_width).round().max(1.0) as u16,
                f32::from(cell_height).round().max(1.0) as u16,
            );
            if let Some((cols, rows)) = layout_dims {
                emu.resize(cols, rows);
            }
            emu.snapshot(&palette)
        };

        if let Some((cols, rows)) = layout_dims {
            self.view.update(cx, |view, _cx| {
                view.emit_resize_if_needed(cols, rows);
            });
        }

        let origin = content_bounds.origin;
        let (bg_runs, sel_runs) = build_bg_and_selection_runs(&snap);
        let bg_quads: Vec<PaintQuad> = bg_runs
            .into_iter()
            .map(|run| {
                let x = origin.x + cell_width * (run.start_col as f32);
                let y = origin.y + cell_height * (run.row as f32);
                let w = cell_width * (run.span_cols as f32);
                fill(
                    Bounds::new(point(x, y), size(w, cell_height)),
                    rgb8_to_rgba(run.color),
                )
            })
            .collect();

        let mut sel_rgba = to_rgba(theme.brand_primary);
        sel_rgba.a = if palette.is_dark { 0.30 } else { 0.24 };
        let sel_quads: Vec<PaintQuad> = sel_runs
            .into_iter()
            .map(|run| {
                let x = origin.x + cell_width * (run.start_col as f32);
                let y = origin.y + cell_height * (run.row as f32);
                let w = cell_width * (run.span_cols as f32);
                fill(Bounds::new(point(x, y), size(w, cell_height)), sel_rgba)
            })
            .collect();

        let raw_segments = build_text_segments(&snap);
        let mut text_segments = Vec::with_capacity(raw_segments.len());
        let text_system = window.text_system();

        for seg in raw_segments {
            let seg_origin = point(
                origin.x + cell_width * (seg.start_col as f32),
                origin.y + cell_height * (seg.row as f32),
            );
            let fg_hsla = rgb8_to_hsla(seg.fg);
            let run = TextRun {
                len: seg.text.len(),
                font: terminal_font(font_family.as_ref(), seg.bold, seg.italic),
                color: fg_hsla,
                background_color: None,
                underline: seg.underline.then_some(UnderlineStyle {
                    color: Some(fg_hsla),
                    thickness: px(1.0),
                    wavy: false,
                }),
                strikethrough: seg.strikeout.then_some(StrikethroughStyle {
                    color: Some(fg_hsla),
                    thickness: px(1.0),
                }),
            };
            let force_w = seg.ascii_monospace.then_some(cell_width);
            let line =
                text_system.shape_line(SharedString::from(seg.text), font_size, &[run], force_w);
            text_segments.push(ShapedSegment {
                origin: seg_origin,
                line,
            });
        }

        // Cursor quad (filled when focused, hollow outline when unfocused).
        let (cursor_quad, cursor_glyph) = if snap.cursor.visible {
            let cw_mult = if snap.cursor.wide { 2.0 } else { 1.0 };
            let cx_pos = origin.x + cell_width * (snap.cursor.col as f32);
            let cy_pos = origin.y + cell_height * (snap.cursor.row as f32);
            let full_cell = Bounds::new(
                point(cx_pos, cy_pos),
                size(cell_width * cw_mult, cell_height),
            );
            let cursor_rgba = rgb8_to_rgba(snap.cursor_color);
            let cursor_hsla = Hsla::from(cursor_rgba);

            if !is_focused {
                (
                    Some(outline(full_cell, cursor_hsla, BorderStyle::Solid)),
                    None,
                )
            } else {
                match snap.cursor.shape {
                    CursorShape::Beam => (
                        Some(fill(
                            Bounds::new(point(cx_pos, cy_pos), size(px(2.0), cell_height)),
                            cursor_rgba,
                        )),
                        None,
                    ),
                    CursorShape::Underline => (
                        Some(fill(
                            Bounds::new(
                                point(cx_pos, cy_pos + cell_height - px(2.0)),
                                size(cell_width * cw_mult, px(2.0)),
                            ),
                            cursor_rgba,
                        )),
                        None,
                    ),
                    CursorShape::HollowBlock => (
                        Some(outline(full_cell, cursor_hsla, BorderStyle::Solid)),
                        None,
                    ),
                    CursorShape::Hidden => (None, None),
                    CursorShape::Block => {
                        let glyph = snap
                            .rows_data
                            .get(snap.cursor.row)
                            .and_then(|r| r.cells.get(snap.cursor.col))
                            .filter(|c| !c.wide_spacer && !c.hidden && c.ch != ' ')
                            .map(|cell| {
                                let mut txt = String::with_capacity(4);
                                txt.push(cell.ch);
                                if let Some(zw) = &cell.zerowidth {
                                    txt.push_str(zw);
                                }
                                let contrast_fg = Hsla::from(on_solid_fill(theme.brand_primary));
                                let run = TextRun {
                                    len: txt.len(),
                                    font: terminal_font(
                                        font_family.as_ref(),
                                        cell.bold,
                                        cell.italic,
                                    ),
                                    color: contrast_fg,
                                    background_color: None,
                                    underline: None,
                                    strikethrough: None,
                                };
                                let line = text_system.shape_line(
                                    SharedString::from(txt),
                                    font_size,
                                    &[run],
                                    None,
                                );
                                ShapedSegment {
                                    origin: point(cx_pos, cy_pos),
                                    line,
                                }
                            });
                        (Some(fill(full_cell, cursor_rgba)), glyph)
                    }
                }
            }
        } else {
            (None, None)
        };

        // Japanese/CJK IME inline preedit overlay anchored at the active cursor cell.
        let ime_overlay = if !marked_text.is_empty() {
            let safe_text = marked_text.replace(['\r', '\n'], " ");
            let run = TextRun {
                len: safe_text.len(),
                font: base_font,
                color: to_hsla(theme.text_primary),
                background_color: None,
                underline: Some(UnderlineStyle {
                    color: Some(to_hsla(theme.brand_primary)),
                    thickness: px(2.0),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let line =
                text_system.shape_line(SharedString::from(safe_text), font_size, &[run], None);
            let overlay_w = (line.width + px(4.0)).max(cell_width);
            let raw_x = origin.x + cell_width * (snap.cursor.col as f32);
            let clamped_x = raw_x
                .min(content_bounds.right() - overlay_w)
                .max(content_bounds.left());
            let raw_y = origin.y + cell_height * (snap.cursor.row as f32);
            let clamped_y = raw_y
                .min(content_bounds.bottom() - cell_height)
                .max(content_bounds.top());
            let bg_rect = Bounds::new(point(clamped_x, clamped_y), size(overlay_w, cell_height));
            let bg_quad = fill(bg_rect, to_rgba(theme.surface_bg_emphasis));
            Some(ImeOverlay {
                bg_quad,
                origin: point(clamped_x + px(2.0), clamped_y),
                line,
            })
        } else {
            None
        };

        // Subtle right-edge scrollback thumb when viewing scrollback history.
        let scrollbar_quad = compute_scrollbar_thumb(
            f32::from(bounds.size.height),
            snap.rows,
            snap.history_size,
            snap.display_offset,
        )
        .map(|(thumb_offset_y, thumb_h)| {
            let thumb_y = f32::from(bounds.origin.y) + thumb_offset_y;
            let mut thumb_color = to_rgba(theme.brand_primary);
            thumb_color.a = 0.55;
            fill(
                Bounds::new(
                    point(bounds.right() - px(5.0), px(thumb_y)),
                    size(px(3.0), px(thumb_h)),
                ),
                thumb_color,
            )
        });

        GridPrepaint {
            content_bounds,
            cell_width,
            cell_height,
            cursor_cell: (snap.cursor.row, snap.cursor.col),
            viewport_bg: rgb8_to_rgba(snap.default_bg),
            bg_quads,
            sel_quads,
            text_segments,
            cursor_quad,
            cursor_glyph,
            ime_overlay,
            scrollbar_quad,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.view.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(prepaint.content_bounds, self.view.clone()),
            cx,
        );

        let cell_height = prepaint.cell_height;
        window.paint_quad(fill(bounds, prepaint.viewport_bg));

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for quad in prepaint.bg_quads.drain(..) {
                window.paint_quad(quad);
            }
            for quad in prepaint.sel_quads.drain(..) {
                window.paint_quad(quad);
            }
            for seg in &prepaint.text_segments {
                let _ = seg
                    .line
                    .paint(seg.origin, cell_height, TextAlign::Left, None, window, cx);
            }
            if let Some(cursor_quad) = prepaint.cursor_quad.take() {
                window.paint_quad(cursor_quad);
            }
            if let Some(ref glyph) = prepaint.cursor_glyph {
                let _ =
                    glyph
                        .line
                        .paint(glyph.origin, cell_height, TextAlign::Left, None, window, cx);
            }
            if let Some(ime) = prepaint.ime_overlay.take() {
                window.paint_quad(ime.bg_quad);
                let _ = ime
                    .line
                    .paint(ime.origin, cell_height, TextAlign::Left, None, window, cx);
            }
            if let Some(sb) = prepaint.scrollbar_quad.take() {
                window.paint_quad(sb);
            }
        });

        let content_bounds = prepaint.content_bounds;
        let cell_width = prepaint.cell_width;
        let cursor_cell = prepaint.cursor_cell;
        let is_focused = focus_handle.is_focused(window);
        self.view.update(cx, |view, _cx| {
            view.last_content_bounds = Some(content_bounds);
            view.last_cell_width = cell_width;
            view.last_cell_height = cell_height;
            view.last_cursor_cell = cursor_cell;
            if !is_focused && !view.marked_text.is_empty() {
                view.marked_text.clear();
                view.marked_selected_range = 0..0;
            }
        });
    }
}

impl Render for TerminalSessionView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cursor_style = if self.hovered_url.is_some() {
            CursorStyle::PointingHand
        } else {
            CursorStyle::IBeam
        };

        div()
            .id(SharedString::from(format!(
                "vp-term-{}-{}",
                self.lane, self.session
            )))
            .key_context(TERMINAL_PANE_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .cursor(cursor_style)
            .size_full()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(TerminalGridElement { view: cx.entity() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::emulator::{TerminalEmulator, TerminalPalette};

    #[test]
    fn grid_dimensions_clamp_safely_within_daemon_bounds() {
        assert_eq!(compute_grid_dimensions(0.0, 0.0, 8.0, 16.0), (2, 2));
        assert_eq!(compute_grid_dimensions(800.0, 400.0, 8.0, 16.0), (100, 25));
        assert_eq!(
            compute_grid_dimensions(50_000.0, 50_000.0, 8.0, 16.0),
            (1000, 1000)
        );

        // Transient collapsed/0px layout must NOT emit a spurious (2, 2) resize.
        assert_eq!(compute_layout_grid_dimensions(0.0, 400.0, 8.0, 16.0), None);
        assert_eq!(compute_layout_grid_dimensions(4.0, 10.0, 8.0, 16.0), None);
        assert_eq!(
            compute_layout_grid_dimensions(800.0, 400.0, 8.0, 16.0),
            Some((100, 25))
        );
    }

    #[test]
    fn scrollbar_thumb_handles_tiny_viewport_without_panicking() {
        assert_eq!(compute_scrollbar_thumb(0.0, 24, 100, 10), None);
        assert_eq!(compute_scrollbar_thumb(1.0, 24, 100, 10), None);
        assert_eq!(compute_scrollbar_thumb(200.0, 24, 100, 0), None);
        // Track height < 24px used to panic in clamp(24.0, track_h).
        let (y, h) = compute_scrollbar_thumb(20.0, 24, 100, 10).expect("tiny thumb");
        assert!(h <= 20.0 && h > 0.0);
        assert!(y >= 0.0 && y + h <= 20.01);
    }

    #[test]
    fn background_runs_coalesce_adjacent_identical_colors() {
        let mut emu = TerminalEmulator::new(20, 3);
        let palette = TerminalPalette::default();
        emu.feed_bytes(b"\x1b[44mAAA\x1b[41mBB\x1b[0m   ", true);
        let snap = emu.snapshot(&palette);
        let (bg_runs, sel_runs) = build_bg_and_selection_runs(&snap);
        assert!(sel_runs.is_empty());
        assert_eq!(bg_runs.len(), 2);
        assert_eq!(bg_runs[0].start_col, 0);
        assert_eq!(bg_runs[0].span_cols, 3);
        assert_eq!(bg_runs[0].color, palette.ansi[4]);
        assert_eq!(bg_runs[1].start_col, 3);
        assert_eq!(bg_runs[1].span_cols, 2);
        assert_eq!(bg_runs[1].color, palette.ansi[1]);
    }

    #[test]
    fn text_segments_batch_ascii_and_cell_snap_cjk_wide_chars() {
        let mut emu = TerminalEmulator::new(20, 3);
        let palette = TerminalPalette::default();
        emu.feed_bytes("abc日本語xy".as_bytes(), true);
        let snap = emu.snapshot(&palette);
        let segs = build_text_segments(&snap);

        assert_eq!(segs.len(), 5);
        assert_eq!(segs[0].start_col, 0);
        assert_eq!(segs[0].text, "abc");
        assert!(segs[0].ascii_monospace);

        assert_eq!(segs[1].start_col, 3);
        assert_eq!(segs[1].text, "日");
        assert!(!segs[1].ascii_monospace);

        assert_eq!(segs[2].start_col, 5);
        assert_eq!(segs[2].text, "本");
        assert!(!segs[2].ascii_monospace);

        assert_eq!(segs[3].start_col, 7);
        assert_eq!(segs[3].text, "語");
        assert!(!segs[3].ascii_monospace);

        assert_eq!(segs[4].start_col, 9);
        assert_eq!(segs[4].text, "xy");
        assert!(segs[4].ascii_monospace);
    }

    #[test]
    fn text_segments_omit_sgr8_hidden_cells() {
        let mut emu = TerminalEmulator::new(20, 2);
        let palette = TerminalPalette::default();
        emu.feed_bytes(b"ok\x1b[8msecret\x1b[0m!", true);
        let snap = emu.snapshot(&palette);
        let segs = build_text_segments(&snap);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].text, "ok");
        assert_eq!(segs[1].text, "!");
    }

    #[test]
    fn utf16_offset_helpers_handle_cjk_and_surrogate_pair_emoji() {
        let s = "あ🌍い";
        // 'あ' = 3 UTF-8 / 1 UTF-16; '🌍' = 4 UTF-8 / 2 UTF-16; 'い' = 3 UTF-8 / 1 UTF-16
        assert_eq!(offset_to_utf16(s, 0), 0);
        assert_eq!(offset_to_utf16(s, 3), 1);
        assert_eq!(offset_to_utf16(s, 7), 3);
        assert_eq!(offset_to_utf16(s, 10), 4);
        assert_eq!(offset_from_utf16(s, 1), 3);
        assert_eq!(offset_from_utf16(s, 3), 7);
        assert_eq!(offset_from_utf16(s, 4), 10);
    }

    #[test]
    fn terminal_font_supports_custom_family_and_platform_mono_fallbacks() {
        let custom = SharedString::from("  UDEV Gothic NF  ");
        let mac_custom = terminal_font_for_platform(Some(&custom), FontPlatform::MacOs, true, true);
        assert_eq!(mac_custom.family.as_ref(), "UDEV Gothic NF");
        assert_eq!(mac_custom.weight, FontWeight::BOLD);
        assert_eq!(mac_custom.style, FontStyle::Italic);
        assert_eq!(
            mac_custom
                .fallbacks
                .as_ref()
                .expect("fallbacks")
                .fallback_list(),
            &[
                "Menlo".to_string(),
                "SF Mono".to_string(),
                "Hiragino Sans".to_string(),
                "Apple Symbols".to_string(),
                "Apple Color Emoji".to_string(),
            ]
        );

        let win_default = terminal_font_for_platform(None, FontPlatform::Windows, false, false);
        assert_eq!(win_default.family.as_ref(), "Consolas");
        assert_eq!(win_default.weight, FontWeight::NORMAL);
        assert_eq!(win_default.style, FontStyle::Normal);
        assert_eq!(
            win_default
                .fallbacks
                .as_ref()
                .expect("fallbacks")
                .fallback_list()[0],
            "Consolas"
        );

        let hidden = SharedString::from(".SystemUIFont");
        let linux_fallback =
            terminal_font_for_platform(Some(&hidden), FontPlatform::Other, false, false);
        assert_eq!(linux_fallback.family.as_ref(), "DejaVu Sans Mono");
        assert_eq!(
            linux_fallback
                .fallbacks
                .as_ref()
                .expect("fallbacks")
                .fallback_list()[0],
            "DejaVu Sans Mono"
        );
    }
}
