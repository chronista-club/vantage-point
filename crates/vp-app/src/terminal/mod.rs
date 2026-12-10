//! Native GPUI PTY terminal console (Wave 4 — clean-room Apache-2.0 / MIT).
//!
//! Layers:
//! - [`emulator`]: Pure-Rust `alacritty_terminal` VT state machine, Base64 decode, ANSI/256/TrueColor
//!   palette derived from `CreoTheme`, OSC 9/99 notification scanner, scrollback, selection, and URL lookup.
//! - [`input`]: Pure-Rust keyboard & bracketed-paste encoder (respecting `TermMode` flags and
//!   sanitizing `\x1b[201~`).
//! - [`view`]: GPUI `TerminalSessionView` entity with `EntityInputHandler` (Japanese IME),
//!   batched background quads, CJK cell-snapped text rendering, mouse selection, wheel scrollback,
//!   and `Cmd/Ctrl+Click` URL opening.

pub mod emulator;
pub mod input;
pub mod view;

/// GPUI key context active while focus is inside the native terminal console pane.
///
/// Used by `ui::bind_shell_keys` on non-macOS platforms so shell-critical control keys
/// (`Ctrl+D` EOF, `Ctrl+[` ESC, `Ctrl+]` GS, `Ctrl+Q` XON) reach the PTY instead of
/// triggering global shell actions.
pub const TERMINAL_PANE_KEY_CONTEXT: &str = "TerminalPane";
