use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags as CellFlags;
use alacritty_terminal::term::{Config as TermConfig, Term};
use alacritty_terminal::vte;
use vte::ansi::{Color, NamedColor, Rgb};

#[derive(Debug, Clone)]
pub struct CellSnapshot {
    pub ch: char,
    pub fg: (u8, u8, u8),
    pub bg: (u8, u8, u8),
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub wide: bool,
    pub wide_spacer: bool,
}

pub struct GridSnapshot {
    pub cells: Vec<Vec<CellSnapshot>>,
    pub cols: usize,
    pub lines: usize,
    pub cursor: (usize, usize),
    pub cursor_visible: bool,
}

pub struct TerminalState {
    term: Term<EventProxy>,
    parser: vte::ansi::Processor,
    cols: usize,
    lines: usize,
}

struct EventProxy;

impl EventListener for EventProxy {
    fn send_event(&self, _event: alacritty_terminal::event::Event) {}
}

const SCROLLBACK_LINES: usize = 10_000;

struct TermDimensions {
    cols: usize,
    lines: usize,
}

impl Dimensions for TermDimensions {
    fn columns(&self) -> usize {
        self.cols
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn total_lines(&self) -> usize {
        self.lines + SCROLLBACK_LINES
    }
}

mod arctic_colors {
    use super::NamedColor;

    #[allow(non_snake_case)]
    pub fn named_to_rgb(color: &NamedColor) -> (u8, u8, u8) {
        match color {
            NamedColor::Black => (11, 17, 32),
            NamedColor::Red => (191, 97, 106),
            NamedColor::Green => (163, 190, 140),
            NamedColor::Yellow => (235, 203, 139),
            NamedColor::Blue => (129, 161, 193),
            NamedColor::Magenta => (180, 142, 173),
            NamedColor::Cyan => (136, 192, 208),
            NamedColor::White => (216, 222, 233),

            NamedColor::BrightBlack => (76, 86, 106),
            NamedColor::BrightRed => (208, 115, 125),
            NamedColor::BrightGreen => (183, 210, 160),
            NamedColor::BrightYellow => (245, 224, 169),
            NamedColor::BrightBlue => (155, 185, 213),
            NamedColor::BrightMagenta => (200, 167, 193),
            NamedColor::BrightCyan => (163, 214, 226),
            NamedColor::BrightWhite => (236, 239, 244),

            NamedColor::DimBlack => (7, 12, 22),
            NamedColor::DimRed => (140, 70, 77),
            NamedColor::DimGreen => (120, 140, 103),
            NamedColor::DimYellow => (172, 148, 101),
            NamedColor::DimBlue => (94, 118, 141),
            NamedColor::DimMagenta => (132, 104, 127),
            NamedColor::DimCyan => (100, 141, 152),
            NamedColor::DimWhite => (158, 163, 170),

            NamedColor::Foreground => (216, 222, 233),
            NamedColor::Background => (11, 17, 32),
            NamedColor::Cursor => (136, 192, 208),
            NamedColor::BrightForeground => (236, 239, 244),
            NamedColor::DimForeground => (158, 163, 170),
        }
    }
}

fn indexed_to_rgb(index: u8) -> (u8, u8, u8) {
    match index {
        0..=15 => {
            let named = match index {
                0 => NamedColor::Black,
                1 => NamedColor::Red,
                2 => NamedColor::Green,
                3 => NamedColor::Yellow,
                4 => NamedColor::Blue,
                5 => NamedColor::Magenta,
                6 => NamedColor::Cyan,
                7 => NamedColor::White,
                8 => NamedColor::BrightBlack,
                9 => NamedColor::BrightRed,
                10 => NamedColor::BrightGreen,
                11 => NamedColor::BrightYellow,
                12 => NamedColor::BrightBlue,
                13 => NamedColor::BrightMagenta,
                14 => NamedColor::BrightCyan,
                15 => NamedColor::BrightWhite,
                _ => unreachable!(),
            };
            arctic_colors::named_to_rgb(&named)
        }
        16..=231 => {
            let idx = index - 16;
            let r = (idx / 36) * 51;
            let g = ((idx % 36) / 6) * 51;
            let b = (idx % 6) * 51;
            (r, g, b)
        }
        232..=255 => {
            let v = 8 + (index - 232) * 10;
            (v, v, v)
        }
    }
}

impl TerminalState {
    pub fn new(cols: usize, lines: usize) -> Self {
        let config = TermConfig::default();
        let dims = TermDimensions { cols, lines };
        let term = Term::new(config, &dims, EventProxy);
        let parser = vte::ansi::Processor::new();

        Self {
            term,
            parser,
            cols,
            lines,
        }
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    pub fn snapshot(&self) -> GridSnapshot {
        let grid = self.term.grid();
        let display_offset = grid.display_offset();
        let mut cells = Vec::with_capacity(self.lines);

        for line_idx in 0..self.lines {
            let line = Line(line_idx as i32 - display_offset as i32);
            let mut row = Vec::with_capacity(self.cols);

            for col_idx in 0..self.cols {
                let cell = &grid[line][Column(col_idx)];

                let mut fg = resolve_color(&cell.fg);
                let mut bg = resolve_color(&cell.bg);

                if cell.flags.contains(CellFlags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                }

                row.push(CellSnapshot {
                    ch: cell.c,
                    fg,
                    bg,
                    bold: cell.flags.contains(CellFlags::BOLD),
                    italic: cell.flags.contains(CellFlags::ITALIC),
                    underline: cell.flags.contains(CellFlags::UNDERLINE),
                    wide: cell.flags.contains(CellFlags::WIDE_CHAR),
                    wide_spacer: cell.flags.contains(CellFlags::WIDE_CHAR_SPACER),
                });
            }

            cells.push(row);
        }

        let cursor_point = grid.cursor.point;
        let cursor_row = cursor_point.line.0 as usize;
        let cursor_col = cursor_point.column.0;

        // スクロール中はカーソルが表示領域外にあるため非表示にする
        let cursor_visible = if display_offset > 0 {
            false
        } else {
            self.cursor_visible()
        };

        GridSnapshot {
            cells,
            cols: self.cols,
            lines: self.lines,
            cursor: (cursor_row, cursor_col),
            cursor_visible,
        }
    }

    pub fn resize(&mut self, cols: usize, lines: usize) {
        let dims = TermDimensions { cols, lines };
        self.cols = cols;
        self.lines = lines;
        self.term.resize(dims);
    }

    pub fn app_cursor_mode(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste_mode(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    pub fn cursor_visible(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term.mode().contains(TermMode::SHOW_CURSOR)
    }

    pub fn scroll_display(&mut self, scroll: Scroll) {
        self.term.scroll_display(scroll);
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn lines(&self) -> usize {
        self.lines
    }
}

fn resolve_color(color: &Color) -> (u8, u8, u8) {
    match color {
        Color::Named(named) => arctic_colors::named_to_rgb(named),
        Color::Spec(Rgb { r, g, b }) => (*r, *g, *b),
        Color::Indexed(idx) => indexed_to_rgb(*idx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_terminal_state_new() {
        let state = TerminalState::new(80, 24);
        assert_eq!(state.cols(), 80);
        assert_eq!(state.lines(), 24);
    }

    #[test]
    fn test_feed_plain_text() {
        let mut state = TerminalState::new(80, 24);
        state.feed_bytes(b"Hello, World!");

        let snap = state.snapshot();
        assert_eq!(snap.cells[0][0].ch, 'H');
        assert_eq!(snap.cells[0][1].ch, 'e');
        assert_eq!(snap.cells[0][4].ch, 'o');
    }

    #[test]
    fn test_feed_ansi_colors() {
        let mut state = TerminalState::new(80, 24);
        state.feed_bytes(b"\x1b[31mRed");

        let snap = state.snapshot();
        assert_eq!(snap.cells[0][0].ch, 'R');
        assert_eq!(snap.cells[0][0].fg, (191, 97, 106));
    }

    #[test]
    fn test_feed_bold() {
        let mut state = TerminalState::new(80, 24);
        state.feed_bytes(b"\x1b[1mBold");

        let snap = state.snapshot();
        assert!(snap.cells[0][0].bold);
    }

    #[test]
    fn test_resize() {
        let mut state = TerminalState::new(80, 24);
        state.resize(120, 40);
        assert_eq!(state.cols(), 120);
        assert_eq!(state.lines(), 40);
    }

    #[test]
    fn test_snapshot_default_colors() {
        let state = TerminalState::new(80, 24);
        let snap = state.snapshot();
        let default_fg = arctic_colors::named_to_rgb(&NamedColor::Foreground);
        assert_eq!(snap.cells[0][0].fg, default_fg);
    }

    #[test]
    fn test_snapshot_cursor_visible() {
        let state = TerminalState::new(80, 24);
        let snap = state.snapshot();
        assert!(snap.cursor_visible);
    }

    #[test]
    fn test_cursor_hidden_by_dectcem() {
        let mut state = TerminalState::new(80, 24);
        state.feed_bytes(b"\x1b[?25l");
        let snap = state.snapshot();
        assert!(!snap.cursor_visible);

        state.feed_bytes(b"\x1b[?25h");
        let snap = state.snapshot();
        assert!(snap.cursor_visible);
    }

    #[test]
    fn test_arctic_color_palette() {
        assert_eq!(
            arctic_colors::named_to_rgb(&NamedColor::Black),
            (11, 17, 32)
        );
        assert_eq!(
            arctic_colors::named_to_rgb(&NamedColor::Cyan),
            (136, 192, 208)
        );
        assert_eq!(
            arctic_colors::named_to_rgb(&NamedColor::BrightWhite),
            (236, 239, 244)
        );
    }
}
