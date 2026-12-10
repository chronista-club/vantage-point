//! Pure-Rust VT100/xterm terminal emulator wrapper around `alacritty_terminal` (Apache-2.0).
//!
//! Zero GPUI window dependency — fully unit-testable in headless Rust tests.

use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event as AlacrittyEvent, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as AlacPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags as CellFlags;
use alacritty_terminal::term::color::{COUNT as COLOR_COUNT, Colors as TermColors};
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::{
    self, ClearMode, Color, CursorShape, Handler as _, NamedColor, Rgb as VteRgb,
};
use base64::Engine as _;
use creo_ui::CreoTheme;

pub const DEFAULT_COLS: usize = 80;
pub const DEFAULT_ROWS: usize = 24;
pub const SCROLLBACK_LINES: usize = 10_000;
pub const MIN_PTY_DIM: u16 = 1;
pub const MAX_PTY_DIM: u16 = 1000;
/// Safety bound for OSC 52 clipboard payloads (4 MiB).
pub const MAX_CLIPBOARD_STORE_BYTES: usize = 4 * 1024 * 1024;
const MAX_OSC_NOTIFICATION_BYTES: usize = 4096;

/// 8-bit RGB triple used in render snapshots (UI-framework agnostic).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb8 {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb8 {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub const fn from_creo(rgb: creo_ui::tokens::Rgb) -> Self {
        Self {
            r: rgb.r,
            g: rgb.g,
            b: rgb.b,
        }
    }

    pub fn to_vte(self) -> VteRgb {
        VteRgb {
            r: self.r,
            g: self.g,
            b: self.b,
        }
    }

    /// Blend `self` toward `target` by `factor` in `0.0..=1.0`.
    #[must_use]
    pub fn blend(self, target: Self, factor: f32) -> Self {
        let f = factor.clamp(0.0, 1.0);
        let mix = |a: u8, b: u8| -> u8 {
            ((f32::from(a) * (1.0 - f)) + (f32::from(b) * f))
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Self {
            r: mix(self.r, target.r),
            g: mix(self.g, target.g),
            b: mix(self.b, target.b),
        }
    }

    /// Relative perceptual luminance in `0.0..=255.0` (Rec. 709).
    #[must_use]
    pub fn luma(self) -> f32 {
        0.2126 * f32::from(self.r) + 0.7152 * f32::from(self.g) + 0.0722 * f32::from(self.b)
    }
}

/// Terminal color palette derived from the active [`CreoTheme`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalPalette {
    pub is_dark: bool,
    pub default_fg: Rgb8,
    pub default_bg: Rgb8,
    pub cursor: Rgb8,
    pub ansi: [Rgb8; 16],
}

impl TerminalPalette {
    /// Build a high-contrast ANSI + semantic palette harmonized with `theme`.
    #[must_use]
    pub fn from_creo_theme(theme: &CreoTheme) -> Self {
        let default_bg = Rgb8::from_creo(theme.surface_bg_base);
        let default_fg = Rgb8::from_creo(theme.text_primary);
        let cursor = Rgb8::from_creo(theme.brand_primary);
        let is_dark = default_bg.luma() < 128.0;

        let ansi = if is_dark {
            // Harmonized Arctic / Catppuccin-inspired dark ANSI palette tuned for #0F1128 & dark Creo themes.
            [
                Rgb8::new(28, 32, 56),    // 0: Black
                Rgb8::new(243, 139, 168), // 1: Red
                Rgb8::new(166, 227, 161), // 2: Green
                Rgb8::new(249, 226, 175), // 3: Yellow
                Rgb8::new(137, 180, 250), // 4: Blue
                Rgb8::new(203, 166, 247), // 5: Magenta
                Rgb8::new(148, 226, 213), // 6: Cyan
                Rgb8::new(205, 214, 244), // 7: White
                Rgb8::new(108, 112, 134), // 8: BrightBlack
                Rgb8::new(255, 162, 185), // 9: BrightRed
                Rgb8::new(186, 238, 182), // 10: BrightGreen
                Rgb8::new(253, 236, 198), // 11: BrightYellow
                Rgb8::new(166, 200, 255), // 12: BrightBlue
                Rgb8::new(220, 190, 252), // 13: BrightMagenta
                Rgb8::new(172, 238, 228), // 14: BrightCyan
                Rgb8::new(240, 244, 255), // 15: BrightWhite
            ]
        } else {
            // High-contrast ink ANSI palette for light Creo themes.
            [
                Rgb8::new(40, 44, 58),    // 0: Black
                Rgb8::new(196, 42, 66),   // 1: Red
                Rgb8::new(36, 134, 62),   // 2: Green
                Rgb8::new(172, 112, 14),  // 3: Yellow
                Rgb8::new(30, 102, 214),  // 4: Blue
                Rgb8::new(136, 57, 209),  // 5: Magenta
                Rgb8::new(20, 130, 148),  // 6: Cyan
                Rgb8::new(108, 114, 134), // 7: White
                Rgb8::new(92, 98, 118),   // 8: BrightBlack
                Rgb8::new(218, 56, 82),   // 9: BrightRed
                Rgb8::new(46, 156, 76),   // 10: BrightGreen
                Rgb8::new(194, 130, 20),  // 11: BrightYellow
                Rgb8::new(48, 122, 235),  // 12: BrightBlue
                Rgb8::new(158, 76, 228),  // 13: BrightMagenta
                Rgb8::new(24, 152, 172),  // 14: BrightCyan
                Rgb8::new(62, 68, 86),    // 15: BrightWhite
            ]
        };

        Self {
            is_dark,
            default_fg,
            default_bg,
            cursor,
            ansi,
        }
    }

    /// Resolve an `alacritty_terminal` color to an 8-bit RGB triple.
    #[must_use]
    pub fn resolve(&self, color: Color) -> Rgb8 {
        match color {
            Color::Named(named) => self.resolve_named(named),
            Color::Spec(VteRgb { r, g, b }) => Rgb8::new(r, g, b),
            Color::Indexed(idx) => self.resolve_indexed(idx),
        }
    }

    #[must_use]
    pub fn resolve_named(&self, named: NamedColor) -> Rgb8 {
        match named {
            NamedColor::Black => self.ansi[0],
            NamedColor::Red => self.ansi[1],
            NamedColor::Green => self.ansi[2],
            NamedColor::Yellow => self.ansi[3],
            NamedColor::Blue => self.ansi[4],
            NamedColor::Magenta => self.ansi[5],
            NamedColor::Cyan => self.ansi[6],
            NamedColor::White => self.ansi[7],
            NamedColor::BrightBlack => self.ansi[8],
            NamedColor::BrightRed => self.ansi[9],
            NamedColor::BrightGreen => self.ansi[10],
            NamedColor::BrightYellow => self.ansi[11],
            NamedColor::BrightBlue => self.ansi[12],
            NamedColor::BrightMagenta => self.ansi[13],
            NamedColor::BrightCyan => self.ansi[14],
            NamedColor::BrightWhite => self.ansi[15],
            NamedColor::DimBlack => self.ansi[0].blend(self.default_bg, 0.35),
            NamedColor::DimRed => self.ansi[1].blend(self.default_bg, 0.35),
            NamedColor::DimGreen => self.ansi[2].blend(self.default_bg, 0.35),
            NamedColor::DimYellow => self.ansi[3].blend(self.default_bg, 0.35),
            NamedColor::DimBlue => self.ansi[4].blend(self.default_bg, 0.35),
            NamedColor::DimMagenta => self.ansi[5].blend(self.default_bg, 0.35),
            NamedColor::DimCyan => self.ansi[6].blend(self.default_bg, 0.35),
            NamedColor::DimWhite => self.ansi[7].blend(self.default_bg, 0.35),
            NamedColor::Foreground => self.default_fg,
            NamedColor::Background => self.default_bg,
            NamedColor::Cursor => self.cursor,
            NamedColor::BrightForeground => self.default_fg.blend(
                if self.is_dark {
                    Rgb8::new(255, 255, 255)
                } else {
                    Rgb8::new(0, 0, 0)
                },
                0.15,
            ),
            NamedColor::DimForeground => self.default_fg.blend(self.default_bg, 0.35),
        }
    }

    #[must_use]
    pub fn resolve_indexed(&self, index: u8) -> Rgb8 {
        match index {
            0..=15 => self.ansi[usize::from(index)],
            16..=231 => {
                // Standard xterm 6×6×6 color cube levels.
                const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let idx = usize::from(index - 16);
                let r = CUBE[idx / 36];
                let g = CUBE[(idx % 36) / 6];
                let b = CUBE[idx % 6];
                Rgb8::new(r, g, b)
            }
            232..=255 => {
                let v = 8u8.saturating_add((index - 232).saturating_mul(10));
                Rgb8::new(v, v, v)
            }
        }
    }

    /// Resolve an `alacritty_terminal` color to an 8-bit RGB triple, honoring dynamic OSC 4/10/11/12
    /// overrides stored in `Term::colors()`.
    #[must_use]
    pub fn resolve_with_overrides(&self, color: Color, overrides: &TermColors) -> Rgb8 {
        match color {
            Color::Named(named) => overrides[named]
                .map(|VteRgb { r, g, b }| Rgb8::new(r, g, b))
                .unwrap_or_else(|| self.resolve_named(named)),
            Color::Spec(VteRgb { r, g, b }) => Rgb8::new(r, g, b),
            Color::Indexed(idx) => overrides[usize::from(idx)]
                .map(|VteRgb { r, g, b }| Rgb8::new(r, g, b))
                .unwrap_or_else(|| self.resolve_indexed(idx)),
        }
    }

    /// Resolve `Event::ColorRequest(index, ..)` index (0..255 indexed, 256=fg, 257=bg, 258=cursor),
    /// honoring dynamic OSC 4/10/11/12 overrides stored in `Term::colors()`.
    #[must_use]
    pub fn resolve_color_index_with_overrides(&self, index: usize, overrides: &TermColors) -> Rgb8 {
        if index < COLOR_COUNT
            && let Some(VteRgb { r, g, b }) = overrides[index]
        {
            return Rgb8::new(r, g, b);
        }
        self.resolve_color_index(index)
    }

    /// Resolve `Event::ColorRequest(index, ..)` index (0..255 indexed, 256=fg, 257=bg, 258=cursor).
    #[must_use]
    pub fn resolve_color_index(&self, index: usize) -> Rgb8 {
        if index < 256 {
            self.resolve_indexed(index as u8)
        } else if index == NamedColor::Foreground as usize {
            self.default_fg
        } else if index == NamedColor::Background as usize {
            self.default_bg
        } else if index == NamedColor::Cursor as usize {
            self.cursor
        } else {
            self.default_fg
        }
    }
}

impl Default for TerminalPalette {
    fn default() -> Self {
        Self::from_creo_theme(&CreoTheme::MINT_DARK)
    }
}

/// Side-effect events emitted by the VT state machine during `feed_bytes`.
pub enum TerminalEmulatedEvent {
    /// Device status / attribute / query response bytes that must be written back to the PTY.
    PtyWrite(String),
    /// OSC 52 clipboard write request.
    ClipboardStore(String),
    /// OSC 0/2 window/tab title update.
    Title(String),
    /// Reset title to default.
    ResetTitle,
    /// BEL (`\x07`).
    Bell,
    /// OSC 9 or OSC 99 notification (code = 9 or 99).
    OscNotification(u32),
    /// OSC 4 / 10 / 11 / 12 color query.
    ColorRequest {
        index: usize,
        formatter: Arc<dyn Fn(VteRgb) -> String + Send + Sync>,
    },
    /// CSI 14t / 18t window size query.
    TextAreaSizeRequest(Arc<dyn Fn(WindowSize) -> String + Send + Sync>),
}

impl std::fmt::Debug for TerminalEmulatedEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PtyWrite(s) => f.debug_tuple("PtyWrite").field(s).finish(),
            Self::ClipboardStore(s) => f
                .debug_tuple("ClipboardStore")
                .field(&format!("{} bytes", s.len()))
                .finish(),
            Self::Title(s) => f.debug_tuple("Title").field(s).finish(),
            Self::ResetTitle => f.write_str("ResetTitle"),
            Self::Bell => f.write_str("Bell"),
            Self::OscNotification(code) => f.debug_tuple("OscNotification").field(code).finish(),
            Self::ColorRequest { index, .. } => f
                .debug_struct("ColorRequest")
                .field("index", index)
                .finish(),
            Self::TextAreaSizeRequest(_) => f.write_str("TextAreaSizeRequest"),
        }
    }
}

#[derive(Clone, Default)]
struct EventCollector {
    queue: Arc<Mutex<Vec<TerminalEmulatedEvent>>>,
}

impl EventCollector {
    fn drain(&self) -> Vec<TerminalEmulatedEvent> {
        let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }
}

impl EventListener for EventCollector {
    fn send_event(&self, event: AlacrittyEvent) {
        let mapped = match event {
            AlacrittyEvent::PtyWrite(text) => Some(TerminalEmulatedEvent::PtyWrite(text)),
            AlacrittyEvent::ClipboardStore(_, text) => {
                Some(TerminalEmulatedEvent::ClipboardStore(text))
            }
            AlacrittyEvent::Title(title) => Some(TerminalEmulatedEvent::Title(title)),
            AlacrittyEvent::ResetTitle => Some(TerminalEmulatedEvent::ResetTitle),
            AlacrittyEvent::Bell => Some(TerminalEmulatedEvent::Bell),
            AlacrittyEvent::ColorRequest(index, formatter) => {
                Some(TerminalEmulatedEvent::ColorRequest { index, formatter })
            }
            AlacrittyEvent::TextAreaSizeRequest(formatter) => {
                Some(TerminalEmulatedEvent::TextAreaSizeRequest(formatter))
            }
            AlacrittyEvent::MouseCursorDirty
            | AlacrittyEvent::ClipboardLoad(_, _)
            | AlacrittyEvent::CursorBlinkingChange
            | AlacrittyEvent::Wakeup
            | AlacrittyEvent::Exit
            | AlacrittyEvent::ChildExit(_) => None,
        };
        if let Some(ev) = mapped {
            let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            guard.push(ev);
        }
    }
}

/// Stateful byte scanner for OSC 9 (`\x1b]9;...`) and OSC 99 (`\x1b]99;...`) notifications,
/// which `alacritty_terminal`'s VTE handler does not surface as events.
#[derive(Debug, Default)]
struct OscNotificationScanner {
    state: OscScanState,
    buf: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum OscScanState {
    #[default]
    Ground,
    Esc,
    OscBody,
    OscEsc,
}

impl OscNotificationScanner {
    fn reset(&mut self) {
        self.state = OscScanState::Ground;
        self.buf.clear();
    }

    fn scan(&mut self, bytes: &[u8]) -> Vec<u32> {
        let mut codes = Vec::new();
        for &b in bytes {
            match self.state {
                OscScanState::Ground => {
                    if b == 0x1b {
                        self.state = OscScanState::Esc;
                    }
                }
                OscScanState::Esc => {
                    if b == b']' {
                        self.buf.clear();
                        self.state = OscScanState::OscBody;
                    } else if b == 0x1b {
                        self.state = OscScanState::Esc;
                    } else {
                        self.state = OscScanState::Ground;
                    }
                }
                OscScanState::OscBody => {
                    if b == 0x07 {
                        if let Some(code) = Self::classify_osc(&self.buf) {
                            codes.push(code);
                        }
                        self.reset();
                    } else if b == 0x1b {
                        self.state = OscScanState::OscEsc;
                    } else if self.buf.len() < MAX_OSC_NOTIFICATION_BYTES {
                        self.buf.push(b);
                    } else {
                        // Unterminated or oversized OSC — drop back to ground to stay bounded.
                        self.reset();
                    }
                }
                OscScanState::OscEsc => {
                    if b == b'\\' {
                        if let Some(code) = Self::classify_osc(&self.buf) {
                            codes.push(code);
                        }
                        self.reset();
                    } else if b == b']' {
                        self.buf.clear();
                        self.state = OscScanState::OscBody;
                    } else {
                        self.reset();
                    }
                }
            }
        }
        codes
    }

    fn classify_osc(body: &[u8]) -> Option<u32> {
        // OSC 9;... (iTerm2 / ConEmu notification; ignore ConEmu progress subcommands `9;4;...`)
        if let Some(rest) = body.strip_prefix(b"9;") {
            if rest.starts_with(b"4;") || rest.is_empty() {
                return None;
            }
            return Some(9);
        }
        // OSC 99;... (Kitty desktop notification)
        if let Some(rest) = body.strip_prefix(b"99;")
            && !rest.is_empty()
        {
            return Some(99);
        }
        None
    }
}

#[derive(Debug, Clone)]
pub struct RenderCell {
    pub ch: char,
    pub zerowidth: Option<String>,
    pub fg: Rgb8,
    pub bg: Rgb8,
    pub is_default_bg: bool,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    pub hidden: bool,
    pub wide: bool,
    pub wide_spacer: bool,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct RenderRow {
    pub cells: Vec<RenderCell>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorRenderInfo {
    pub row: usize,
    pub col: usize,
    pub shape: CursorShape,
    pub visible: bool,
    pub wide: bool,
}

#[derive(Debug, Clone)]
pub struct RenderSnapshot {
    pub cols: usize,
    pub rows: usize,
    pub display_offset: usize,
    pub history_size: usize,
    pub title: Option<String>,
    pub default_bg: Rgb8,
    pub default_fg: Rgb8,
    pub cursor_color: Rgb8,
    pub cursor: CursorRenderInfo,
    pub rows_data: Vec<RenderRow>,
    pub has_selection: bool,
}

struct TermDims {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermDims {
    fn columns(&self) -> usize {
        self.cols
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn total_lines(&self) -> usize {
        self.rows + SCROLLBACK_LINES
    }
}

/// Clamp proposed PTY dimensions to the daemon's accepted `[1..=1000]` range.
#[must_use]
pub fn clamp_pty_dims(cols: usize, rows: usize) -> (u16, u16) {
    let c = cols.clamp(usize::from(MIN_PTY_DIM), usize::from(MAX_PTY_DIM)) as u16;
    let r = rows.clamp(usize::from(MIN_PTY_DIM), usize::from(MAX_PTY_DIM)) as u16;
    (c, r)
}

/// Decode standard Base64 PTY payload from daemon `AppEvent::TerminalOutput`.
pub fn decode_pty_base64(data_b64: &str) -> Result<Vec<u8>, base64::DecodeError> {
    base64::engine::general_purpose::STANDARD.decode(data_b64)
}

/// Encode raw PTY input bytes to standard Base64 for `TermCmd::Write`.
#[must_use]
pub fn encode_pty_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Stateful VT terminal emulator for a single `(lane, session)` console.
pub struct TerminalEmulator {
    term: Term<EventCollector>,
    parser: ansi::Processor,
    collector: EventCollector,
    osc_scanner: OscNotificationScanner,
    cols: usize,
    rows: usize,
    title: Option<String>,
    /// Monotonic revision bumped on every mutation (for lightweight change tracking).
    generation: u64,
    /// Last measured pixel cell dimensions for CSI 14t size queries.
    cell_size_px: (u16, u16),
}

impl TerminalEmulator {
    #[must_use]
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.clamp(usize::from(MIN_PTY_DIM), usize::from(MAX_PTY_DIM));
        let rows = rows.clamp(usize::from(MIN_PTY_DIM), usize::from(MAX_PTY_DIM));
        let config = TermConfig {
            scrolling_history: SCROLLBACK_LINES,
            ..TermConfig::default()
        };
        let collector = EventCollector::default();
        let dims = TermDims { cols, rows };
        let term = Term::new(config, &dims, collector.clone());
        Self {
            term,
            parser: ansi::Processor::new(),
            collector,
            osc_scanner: OscNotificationScanner::default(),
            cols,
            rows,
            title: None,
            generation: 0,
            cell_size_px: (8, 16),
        }
    }

    #[must_use]
    pub fn cols(&self) -> usize {
        self.cols
    }

    #[must_use]
    pub fn rows(&self) -> usize {
        self.rows
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    #[must_use]
    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    #[must_use]
    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    #[must_use]
    pub fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    /// Resolve a `ColorRequest` index against the emulator's dynamic OSC 4/10/11/12 table first,
    /// falling back to `palette`.
    #[must_use]
    pub fn resolve_color_index(&self, index: usize, palette: &TerminalPalette) -> Rgb8 {
        palette.resolve_color_index_with_overrides(index, self.term.colors())
    }

    pub fn set_cell_size_px(&mut self, width: u16, height: u16) {
        self.cell_size_px = (width.max(1), height.max(1));
    }

    #[must_use]
    pub fn window_size(&self) -> WindowSize {
        WindowSize {
            num_lines: self.rows.min(u16::MAX as usize) as u16,
            num_cols: self.cols.min(u16::MAX as usize) as u16,
            cell_width: self.cell_size_px.0,
            cell_height: self.cell_size_px.1,
        }
    }

    /// Handle a `RecvError::Lagged` marker (`data.is_empty() && !live`): reset both the VTE
    /// parser and the OSC scanner so chunks dropped across a lag gap can never splice partial
    /// control sequences (such as OSC 52 clipboard writes or OSC 9/99 notifications) together.
    pub fn on_lagged_gap(&mut self) {
        self.parser = ansi::Processor::new();
        self.osc_scanner.reset();
    }

    /// Advance the VT state machine with raw PTY bytes and return any side-effect events.
    ///
    /// Title updates are applied immediately to `self.title` regardless of `live`.
    /// OSC 9/99 notification scanning only emits events when `live == true` so replayed
    /// historical output never re-triggers notifications.
    pub fn feed_bytes(&mut self, bytes: &[u8], live: bool) -> Vec<TerminalEmulatedEvent> {
        if bytes.is_empty() {
            return Vec::new();
        }
        self.parser.advance(&mut self.term, bytes);
        let mut events = self.collector.drain();
        for ev in &events {
            match ev {
                TerminalEmulatedEvent::Title(title) => {
                    self.title = (!title.is_empty()).then(|| title.clone());
                }
                TerminalEmulatedEvent::ResetTitle => {
                    self.title = None;
                }
                _ => {}
            }
        }
        if live {
            for code in self.osc_scanner.scan(bytes) {
                events.push(TerminalEmulatedEvent::OscNotification(code));
            }
        } else {
            // Keep scanner clean across replay boundaries.
            self.osc_scanner.reset();
        }
        self.generation = self.generation.wrapping_add(1);
        events
    }

    /// Decode a standard Base64 payload from daemon `TerminalOutput` and feed it to the emulator.
    ///
    /// Empty non-live frames (`Lagged` markers) reset the OSC scanner safely without error.
    pub fn feed_base64(
        &mut self,
        data_b64: &str,
        live: bool,
    ) -> Result<Vec<TerminalEmulatedEvent>, base64::DecodeError> {
        if data_b64.is_empty() {
            if !live {
                self.on_lagged_gap();
            }
            return Ok(Vec::new());
        }
        let bytes = decode_pty_base64(data_b64)?;
        Ok(self.feed_bytes(&bytes, live))
    }

    /// Resize the terminal grid if dimensions changed; returns `true` if resized.
    pub fn resize(&mut self, cols: usize, rows: usize) -> bool {
        let (c, r) = clamp_pty_dims(cols, rows);
        let (c, r) = (usize::from(c), usize::from(r));
        if c == self.cols && r == self.rows {
            return false;
        }
        self.cols = c;
        self.rows = r;
        let dims = TermDims { cols: c, rows: r };
        self.term.resize(dims);
        // Clear selection across reflow/resize so stale column coordinates cannot point off-grid.
        self.term.selection = None;
        self.generation = self.generation.wrapping_add(1);
        true
    }

    pub fn scroll_display(&mut self, scroll: Scroll) {
        let before = self.display_offset();
        self.term.scroll_display(scroll);
        if self.display_offset() != before {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_display(Scroll::Bottom);
    }

    /// Clear scrollback history and snap viewport to bottom (paired with `\x0c` on `Cmd+K`).
    pub fn clear_scrollback(&mut self) {
        self.term.clear_screen(ClearMode::Saved);
        self.term.scroll_display(Scroll::Bottom);
        self.term.selection = None;
        self.generation = self.generation.wrapping_add(1);
    }

    // ---- Selection (backed natively by `Term::selection` so scroll_up rotates coordinates) ----

    #[must_use]
    pub fn has_selection(&self) -> bool {
        self.term
            .selection
            .as_ref()
            .is_some_and(|sel| !sel.is_empty())
    }

    fn viewport_to_point(&self, viewport_row: usize, viewport_col: usize) -> AlacPoint {
        let clamped_row = viewport_row.min(self.rows.saturating_sub(1));
        let clamped_col = viewport_col.min(self.cols.saturating_sub(1));
        let line = Line(clamped_row as i32 - self.display_offset() as i32);
        AlacPoint::new(line, Column(clamped_col))
    }

    pub fn start_selection_with_side(
        &mut self,
        viewport_row: usize,
        viewport_col: usize,
        side: Side,
    ) {
        let pt = self.viewport_to_point(viewport_row, viewport_col);
        self.term.selection = Some(Selection::new(SelectionType::Simple, pt, side));
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn update_selection_with_side(
        &mut self,
        viewport_row: usize,
        viewport_col: usize,
        side: Side,
    ) {
        let head = self.viewport_to_point(viewport_row, viewport_col);
        if let Some(sel) = self.term.selection.as_mut() {
            sel.update(head, side);
        } else {
            self.term.selection = Some(Selection::new(SelectionType::Simple, head, side));
        }
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn start_selection(&mut self, viewport_row: usize, viewport_col: usize) {
        self.start_selection_with_side(viewport_row, viewport_col, Side::Left);
    }

    /// Update an active selection directly on `Term::selection` without overwriting `alacritty`'s
    /// scroll-rotated anchor.
    pub fn update_selection(&mut self, viewport_row: usize, viewport_col: usize) {
        let head = self.viewport_to_point(viewport_row, viewport_col);
        let side = match self
            .term
            .selection
            .as_ref()
            .and_then(|s| s.to_range(&self.term))
        {
            Some(range) if head < range.start => Side::Left,
            _ => Side::Right,
        };
        self.update_selection_with_side(viewport_row, viewport_col, side);
    }

    /// Select the word token under `(viewport_row, viewport_col)` (double-click).
    pub fn select_word_at(&mut self, viewport_row: usize, viewport_col: usize) {
        if self.cols == 0 || self.rows == 0 {
            return;
        }
        let pt = self.viewport_to_point(viewport_row, viewport_col);
        self.term.selection = Some(Selection::new(SelectionType::Semantic, pt, Side::Left));
        self.generation = self.generation.wrapping_add(1);
    }

    /// Select the entire logical row at `viewport_row` (triple-click).
    pub fn select_line_at(&mut self, viewport_row: usize) {
        if self.cols == 0 || self.rows == 0 {
            return;
        }
        let pt = self.viewport_to_point(viewport_row, 0);
        self.term.selection = Some(Selection::new(SelectionType::Lines, pt, Side::Left));
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn clear_selection(&mut self) {
        if self.term.selection.take().is_some() {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Extract selected text via `alacritty_terminal`'s native selection serializer
    /// (trims trailing spaces on non-wrapped lines, joins `WRAPLINE` continuations, and
    /// tracks scrolling automatically).
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|s| !s.is_empty())
    }

    // ---- URL detection ----

    /// Look up an OSC 8 hyperlink or `http(s)://` URL token covering `(viewport_row, viewport_col)`.
    /// Handles URLs wrapped across consecutive `WRAPLINE` rows.
    #[must_use]
    pub fn url_at(&self, viewport_row: usize, viewport_col: usize) -> Option<String> {
        if self.cols == 0
            || self.rows == 0
            || viewport_row >= self.rows
            || viewport_col >= self.cols
        {
            return None;
        }
        let grid = self.term.grid();
        let min_line = -(grid.history_size() as i32);
        let max_line = self.rows as i32 - 1;
        let target_line = viewport_row as i32 - self.display_offset() as i32;
        if target_line < min_line || target_line > max_line {
            return None;
        }

        // 1. Check explicit OSC 8 hyperlink on the hovered cell first (only http/https).
        let direct_cell = &grid[Line(target_line)][Column(viewport_col)];
        if let Some(link) = direct_cell.hyperlink() {
            let uri = link.uri().trim();
            if uri.starts_with("https://") || uri.starts_with("http://") {
                return Some(uri.to_string());
            }
        }

        // 2. Walk backward and forward across WRAPLINE-joined rows to reconstruct the logical line.
        let mut first_line = target_line;
        while first_line > min_line {
            let prev = &grid[Line(first_line - 1)];
            if prev[Column(self.cols - 1)]
                .flags
                .contains(CellFlags::WRAPLINE)
            {
                first_line -= 1;
            } else {
                break;
            }
        }
        let mut last_line = target_line;
        while last_line < max_line {
            let cur = &grid[Line(last_line)];
            if cur[Column(self.cols - 1)]
                .flags
                .contains(CellFlags::WRAPLINE)
            {
                last_line += 1;
            } else {
                break;
            }
        }

        let mut logical = String::new();
        let mut target_byte_offset: Option<usize> = None;
        let mut last_char_offset = 0usize;
        for line_idx in first_line..=last_line {
            let row = &grid[Line(line_idx)];
            for col_idx in 0..self.cols {
                let cell = &row[Column(col_idx)];
                let is_spacer = cell.flags.contains(CellFlags::WIDE_CHAR_SPACER)
                    || cell.flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER);
                if line_idx == target_line && col_idx == viewport_col {
                    target_byte_offset = Some(if is_spacer {
                        last_char_offset
                    } else {
                        logical.len()
                    });
                }
                if is_spacer {
                    continue;
                }
                last_char_offset = logical.len();
                logical.push(cell.c);
            }
        }
        let target_offset = target_byte_offset?;
        find_url_at_byte_offset(&logical, target_offset)
    }

    // ---- Render snapshot ----

    /// Produce a self-contained render snapshot resolved against `palette` and `Term::colors()`.
    #[must_use]
    pub fn snapshot(&self, palette: &TerminalPalette) -> RenderSnapshot {
        let sel_range = self
            .term
            .selection
            .as_ref()
            .and_then(|s| s.to_range(&self.term));
        let overrides = *self.term.colors();
        let default_bg =
            palette.resolve_with_overrides(Color::Named(NamedColor::Background), &overrides);
        let default_fg =
            palette.resolve_with_overrides(Color::Named(NamedColor::Foreground), &overrides);
        let cursor_color =
            palette.resolve_with_overrides(Color::Named(NamedColor::Cursor), &overrides);
        let grid = self.term.grid();
        let display_offset = grid.display_offset();
        let history_size = grid.history_size();
        let mut rows_data = Vec::with_capacity(self.rows);

        for row_idx in 0..self.rows {
            let line_i32 = row_idx as i32 - display_offset as i32;
            let row = &grid[Line(line_i32)];
            let mut cells = Vec::with_capacity(self.cols);

            for col_idx in 0..self.cols {
                let cell = &row[Column(col_idx)];
                let flags = cell.flags;

                let mut fg = palette.resolve_with_overrides(cell.fg, &overrides);
                let mut bg = palette.resolve_with_overrides(cell.bg, &overrides);
                let mut is_default_bg = cell.bg == Color::Named(NamedColor::Background)
                    && !flags.contains(CellFlags::INVERSE);

                if flags.contains(CellFlags::DIM) {
                    fg = fg.blend(default_bg, 0.35);
                }
                if flags.contains(CellFlags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                    is_default_bg = false;
                }
                let hidden = flags.contains(CellFlags::HIDDEN);
                if hidden {
                    fg = bg;
                }

                let selected = sel_range
                    .is_some_and(|r| r.contains(AlacPoint::new(Line(line_i32), Column(col_idx))));

                let zerowidth = cell
                    .zerowidth()
                    .filter(|zw| !zw.is_empty())
                    .map(|zw| zw.iter().copied().collect::<String>());

                cells.push(RenderCell {
                    ch: cell.c,
                    zerowidth,
                    fg,
                    bg,
                    is_default_bg,
                    bold: flags.contains(CellFlags::BOLD),
                    italic: flags.contains(CellFlags::ITALIC),
                    underline: flags.intersects(CellFlags::ALL_UNDERLINES),
                    strikeout: flags.contains(CellFlags::STRIKEOUT),
                    hidden,
                    wide: flags.contains(CellFlags::WIDE_CHAR),
                    wide_spacer: flags.contains(CellFlags::WIDE_CHAR_SPACER)
                        || flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER),
                    selected,
                });
            }

            rows_data.push(RenderRow { cells });
        }

        let cursor_point = grid.cursor.point;
        let cursor_row = cursor_point.line.0.max(0) as usize;
        let cursor_col = cursor_point.column.0.min(self.cols.saturating_sub(1));
        let cursor_shape = self.term.cursor_style().shape;
        let cursor_visible = display_offset == 0
            && self.term.mode().contains(TermMode::SHOW_CURSOR)
            && cursor_shape != CursorShape::Hidden
            && cursor_row < self.rows;
        let cursor_wide = cursor_row < self.rows
            && cursor_col < self.cols
            && rows_data[cursor_row].cells[cursor_col].wide;

        RenderSnapshot {
            cols: self.cols,
            rows: self.rows,
            display_offset,
            history_size,
            title: self.title.clone(),
            default_bg,
            default_fg,
            cursor_color,
            cursor: CursorRenderInfo {
                row: cursor_row,
                col: cursor_col,
                shape: cursor_shape,
                visible: cursor_visible,
                wide: cursor_wide,
            },
            rows_data,
            has_selection: sel_range.is_some(),
        }
    }
}

/// Extract an `http://` or `https://` URL covering `target_offset` in `line`, trimming balanced
/// trailing punctuation.
#[must_use]
pub fn find_url_at_byte_offset(line: &str, target_offset: usize) -> Option<String> {
    if target_offset >= line.len() {
        return None;
    }
    let mut search_from = 0;
    while search_from < line.len() {
        let rest = &line[search_from..];
        let next_https = rest.find("https://");
        let next_http = rest.find("http://");
        let rel_start = match (next_https, next_http) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let start = search_from + rel_start;
        let mut end = start;
        for (idx, ch) in line[start..].char_indices() {
            if ch.is_whitespace()
                || ch.is_control()
                || matches!(ch, '"' | '\'' | '<' | '>' | '`' | '{' | '}' | '|')
            {
                break;
            }
            end = start + idx + ch.len_utf8();
        }
        let candidate = trim_trailing_url_punctuation(&line[start..end]);
        let trimmed_end = start + candidate.len();
        if target_offset >= start
            && target_offset < trimmed_end
            && candidate.len() > "http://".len()
            && candidate != "https://"
        {
            return Some(candidate.to_string());
        }
        search_from = end.max(start + 1);
    }
    None
}

fn trim_trailing_url_punctuation(mut url: &str) -> &str {
    while let Some(last) = url.chars().last() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => {
                let opens = url.chars().filter(|&c| c == '(').count();
                let closes = url.chars().filter(|&c| c == ')').count();
                closes > opens
            }
            ']' => {
                let opens = url.chars().filter(|&c| c == '[').count();
                let closes = url.chars().filter(|&c| c == ']').count();
                closes > opens
            }
            _ => false,
        };
        if strip {
            url = &url[..url.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decode_and_vte_advance_renders_ansi_truecolor_and_cjk_wide_chars() {
        let mut emu = TerminalEmulator::new(40, 10);
        let palette = TerminalPalette::from_creo_theme(&CreoTheme::MINT_DARK);

        let raw = "\x1b[1;31mRed\x1b[0m \x1b[38;2;12;34;56mTC\x1b[0m 日本語";
        let b64 = encode_pty_base64(raw.as_bytes());
        let events = emu.feed_base64(&b64, true).expect("base64 decode");
        assert!(events.is_empty());

        let snap = emu.snapshot(&palette);
        assert_eq!(snap.rows_data[0].cells[0].ch, 'R');
        assert!(snap.rows_data[0].cells[0].bold);
        assert_eq!(snap.rows_data[0].cells[0].fg, palette.ansi[1]);

        // "Red " = 4 cols, then TrueColor "TC" at col 4..6
        assert_eq!(snap.rows_data[0].cells[4].ch, 'T');
        assert_eq!(snap.rows_data[0].cells[4].fg, Rgb8::new(12, 34, 56));

        // "Red TC " = 7 cols, then CJK '日' at col 7 (wide) + spacer at col 8
        let cjk = &snap.rows_data[0].cells[7];
        let spacer = &snap.rows_data[0].cells[8];
        assert_eq!(cjk.ch, '日');
        assert!(cjk.wide);
        assert!(!cjk.wide_spacer);
        assert!(spacer.wide_spacer);
        assert_eq!(snap.rows_data[0].cells[9].ch, '本');
        assert!(snap.rows_data[0].cells[9].wide);
        assert!(snap.rows_data[0].cells[10].wide_spacer);
    }

    #[test]
    fn replay_clear_prefix_resets_screen_idempotently() {
        let mut emu = TerminalEmulator::new(40, 10);
        let palette = TerminalPalette::default();

        emu.feed_bytes(b"stale-line-1\r\nstale-line-2", true);
        let mut replay = b"\x1b[H\x1b[2J\x1b[3J".to_vec();
        replay.extend_from_slice(b"fresh-after-replay");
        let b64 = encode_pty_base64(&replay);
        emu.feed_base64(&b64, false).expect("replay decode");

        let snap = emu.snapshot(&palette);
        let row0: String = snap.rows_data[0]
            .cells
            .iter()
            .take("fresh-after-replay".len())
            .map(|c| c.ch)
            .collect();
        assert_eq!(row0, "fresh-after-replay");
        assert_eq!(snap.rows_data[1].cells[0].ch, ' ');
    }

    #[test]
    fn dsr_device_status_report_emits_pty_write_response() {
        let mut emu = TerminalEmulator::new(80, 24);
        // Move cursor to row 3, col 5 (1-based: 3;5) then query DSR (\x1b[6n).
        let events = emu.feed_bytes(b"\x1b[3;5H\x1b[6n", true);
        let pty_writes: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                TerminalEmulatedEvent::PtyWrite(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(pty_writes, vec!["\x1b[3;5R"]);
    }

    #[test]
    fn osc52_clipboard_and_osc2_title_and_osc9_notifications_are_extracted() {
        let mut emu = TerminalEmulator::new(80, 24);
        let clip_b64 = encode_pty_base64(b"hello clipboard");
        let seq =
            format!("\x1b]2;my-shell-title\x07\x1b]52;c;{clip_b64}\x07\x1b]9;build finished\x07");
        let events = emu.feed_bytes(seq.as_bytes(), true);
        assert_eq!(emu.title(), Some("my-shell-title"));
        assert!(events.iter().any(|e| matches!(
            e,
            TerminalEmulatedEvent::ClipboardStore(s) if s == "hello clipboard"
        )));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, TerminalEmulatedEvent::OscNotification(9)))
        );
    }

    #[test]
    fn replay_does_not_emit_osc_notifications_and_lagged_gap_resets_partial_osc() {
        let mut emu = TerminalEmulator::new(80, 24);
        let replay_events = emu.feed_bytes(b"\x1b]9;old notice\x07", false);
        assert!(
            !replay_events
                .iter()
                .any(|e| matches!(e, TerminalEmulatedEvent::OscNotification(_)))
        );

        // Partial OSC 9 interrupted by a Lagged gap (empty non-live frame) must not fire.
        let _ = emu.feed_bytes(b"\x1b]9;half", true);
        emu.feed_base64("", false).expect("empty lagged frame");
        let after = emu.feed_bytes(b"rest\x07", true);
        assert!(
            !after
                .iter()
                .any(|e| matches!(e, TerminalEmulatedEvent::OscNotification(_)))
        );

        // Partial OSC 52 interrupted by a Lagged gap must also reset the VTE parser so
        // trailing bytes after the gap cannot splice into a clipboard write.
        let _ = emu.feed_bytes(b"\x1b]52;c;", true);
        emu.feed_base64("", false).expect("empty lagged frame");
        let after_osc52 = emu.feed_bytes(b"YQ==\x07", true);
        assert!(
            !after_osc52
                .iter()
                .any(|e| matches!(e, TerminalEmulatedEvent::ClipboardStore(_))),
            "Lagged gap must reset VTE parser to prevent spliced OSC 52 clipboard writes"
        );
    }

    #[test]
    fn selection_tracks_lines_scrolling_into_history_on_new_output() {
        let mut emu = TerminalEmulator::new(10, 3);
        emu.feed_bytes(b"AAA\r\nBBB\r\nCCC", true);
        // Start dragging on row 1 ("BBB"), then scroll up by 1 line while dragging continues.
        emu.start_selection_with_side(1, 0, Side::Left);
        emu.feed_bytes(b"\r\nDDD", true);
        // "BBB" moved from row 1 to row 0; continuing the drag on row 0 col 2 must keep anchor on "BBB".
        emu.update_selection_with_side(0, 2, Side::Right);
        assert_eq!(
            emu.selected_text().as_deref(),
            Some("BBB"),
            "active drag anchor must follow scroll-rotated Term::selection instead of jumping to CCC"
        );

        // Reverse drag (right-to-left) using cell sides must select inclusively.
        emu.start_selection_with_side(2, 2, Side::Right);
        emu.update_selection_with_side(2, 0, Side::Left);
        assert_eq!(emu.selected_text().as_deref(), Some("DDD"));
    }

    #[test]
    fn hidden_sgr8_sets_hidden_flag_on_render_cells() {
        let mut emu = TerminalEmulator::new(20, 3);
        let palette = TerminalPalette::default();
        emu.feed_bytes(b"\x1b[8msecret\x1b[0m", true);
        let snap = emu.snapshot(&palette);
        assert!(snap.rows_data[0].cells[0].hidden);
        assert_eq!(snap.rows_data[0].cells[0].fg, snap.rows_data[0].cells[0].bg);
    }

    #[test]
    fn dynamic_osc_4_and_11_color_overrides_apply_to_snapshot_and_color_queries() {
        let mut emu = TerminalEmulator::new(20, 3);
        let palette = TerminalPalette::default();
        // Set ANSI color 1 (Red) to pure green #00ff00, set bg (OSC 11) to #112233, print 'X', and query OSC 4;1;?.
        let events = emu.feed_bytes(
            b"\x1b]4;1;rgb:00/ff/00\x07\x1b]11;rgb:11/22/33\x07\x1b[31mX\x1b[0m\x1b]4;1;?\x07",
            true,
        );
        let snap = emu.snapshot(&palette);
        assert_eq!(snap.rows_data[0].cells[0].ch, 'X');
        assert_eq!(snap.rows_data[0].cells[0].fg, Rgb8::new(0, 255, 0));
        assert_eq!(snap.default_bg, Rgb8::new(0x11, 0x22, 0x33));

        let reply = events
            .iter()
            .find_map(|ev| match ev {
                TerminalEmulatedEvent::ColorRequest { index, formatter } => {
                    let rgb = emu.resolve_color_index(*index, &palette);
                    Some(formatter(rgb.to_vte()))
                }
                _ => None,
            })
            .expect("ColorRequest event");
        assert!(
            reply.contains("rgb:0000/ffff/0000"),
            "OSC 4;1;? query must return overridden green, got {reply:?}"
        );
    }

    #[test]
    fn drag_back_to_start_cell_clears_selection() {
        let mut emu = TerminalEmulator::new(20, 3);
        emu.feed_bytes(b"hello world", true);
        emu.start_selection_with_side(0, 0, Side::Left);
        emu.update_selection_with_side(0, 4, Side::Right);
        assert!(emu.has_selection());
        assert_eq!(emu.selected_text().as_deref(), Some("hello"));

        // Dragging back to the exact origin cell + side makes selection empty.
        emu.update_selection_with_side(0, 0, Side::Left);
        assert!(!emu.has_selection());
        assert_eq!(emu.selected_text(), None);
    }

    #[test]
    fn scrollback_delta_and_bottom_follow_history() {
        let mut emu = TerminalEmulator::new(40, 4);
        let palette = TerminalPalette::default();
        for i in 0..20 {
            emu.feed_bytes(format!("line-{i:02}\r\n").as_bytes(), true);
        }
        assert_eq!(emu.display_offset(), 0);
        assert!(emu.history_size() >= 15);

        emu.scroll_display(Scroll::Delta(5));
        assert_eq!(emu.display_offset(), 5);
        let scrolled_snap = emu.snapshot(&palette);
        assert!(
            !scrolled_snap.cursor.visible,
            "cursor must be hidden while viewing scrollback"
        );

        emu.scroll_to_bottom();
        assert_eq!(emu.display_offset(), 0);
        let bottom_snap = emu.snapshot(&palette);
        assert!(bottom_snap.cursor.visible);
    }

    #[test]
    fn cell_selection_trims_trailing_spaces_and_joins_wrapped_lines() {
        let mut emu = TerminalEmulator::new(10, 5);
        // First line is 14 chars -> wraps onto row 1 with WRAPLINE.
        // Row 2 is a separate newline-delimited line with trailing blanks.
        emu.feed_bytes(b"ABCDEFGHIJKLMN\r\nhello", true);

        // Select from (0, 0) to (2, 9)
        emu.start_selection(0, 0);
        emu.update_selection(2, 9);
        assert_eq!(
            emu.selected_text().as_deref(),
            Some("ABCDEFGHIJKLMN\nhello")
        );

        // Selection over CJK wide characters must not duplicate spacer cells.
        let mut cjk = TerminalEmulator::new(20, 4);
        cjk.feed_bytes("あいうえお".as_bytes(), true);
        cjk.start_selection(0, 0);
        cjk.update_selection(0, 9);
        assert_eq!(cjk.selected_text().as_deref(), Some("あいうえお"));
    }

    #[test]
    fn url_detection_handles_punctuation_balanced_parens_and_wrapped_lines() {
        let mut emu = TerminalEmulator::new(20, 4);
        emu.feed_bytes(b"See (https://example.com/a_(b)/path?x=1).", true);

        // 'h' starts at col 5 on row 0 and wraps onto row 1.
        let from_row0 = emu.url_at(0, 8);
        let from_row1 = emu.url_at(1, 5);
        assert_eq!(
            from_row0.as_deref(),
            Some("https://example.com/a_(b)/path?x=1")
        );
        assert_eq!(from_row1, from_row0);
        assert_eq!(emu.url_at(0, 0), None);
    }

    #[test]
    fn light_and_dark_themes_produce_distinct_palettes_and_color_request_resolution() {
        let dark = TerminalPalette::from_creo_theme(&CreoTheme::MINT_DARK);
        let light = TerminalPalette::from_creo_theme(&CreoTheme::MINT_LIGHT);
        assert!(dark.is_dark);
        assert!(!light.is_dark);
        assert_ne!(dark.default_bg, light.default_bg);
        assert_eq!(
            dark.resolve_color_index(NamedColor::Background as usize),
            dark.default_bg
        );
        assert_eq!(
            light.resolve_color_index(NamedColor::Foreground as usize),
            light.default_fg
        );
    }

    #[test]
    fn dim_and_inverse_flags_transform_colors() {
        let mut emu = TerminalEmulator::new(20, 4);
        let palette = TerminalPalette::from_creo_theme(&CreoTheme::MINT_DARK);
        emu.feed_bytes(b"\x1b[7mINV\x1b[0m\x1b[2mDIM", true);
        let snap = emu.snapshot(&palette);
        assert_eq!(snap.rows_data[0].cells[0].fg, palette.default_bg);
        assert_eq!(snap.rows_data[0].cells[0].bg, palette.default_fg);
        assert!(!snap.rows_data[0].cells[0].is_default_bg);
        assert_eq!(
            snap.rows_data[0].cells[3].fg,
            palette.default_fg.blend(palette.default_bg, 0.35)
        );
    }
}
