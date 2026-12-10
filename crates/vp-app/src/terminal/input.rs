//! Pure-Rust keyboard and clipboard-paste encoder for VT100/xterm PTY streams.
//!
//! Zero GPUI window dependency so every escape sequence, modifier combination,
//! IME guard, and bracketed-paste sanitization path is unit-tested directly.

use alacritty_terminal::term::TermMode;

const BRACKETED_PASTE_START: &str = "\x1b[200~";
const BRACKETED_PASTE_END: &str = "\x1b[201~";

/// Platform-normalized keystroke modifiers for terminal encoding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyModifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub platform: bool,
    pub is_macos: bool,
    pub prefer_character_input: bool,
}

/// Action produced by interpreting a `KeyDown` event inside the terminal pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalKeyAction {
    /// Write raw bytes to the PTY (Base64-encoded on the daemon transport) and snap to bottom.
    SendBytes(Vec<u8>),
    /// Copy the current selection to the OS clipboard and clear selection.
    Copy,
    /// Read text from the OS clipboard and paste it via [`encode_paste_bytes`].
    Paste,
    /// Clear local scrollback history and send `\x0c` (FF) to redraw the prompt.
    ClearScrollbackAndRedraw,
    /// Scroll local viewport up by one page (non-alt-screen `Shift+PageUp`).
    ScrollPageUp,
    /// Scroll local viewport down by one page (non-alt-screen `Shift+PageDown`).
    ScrollPageDown,
    /// Do not intercept; allow GPUI / OS IME (`EntityInputHandler`) or shell bindings to handle it.
    PassThrough,
}

/// Encode a `KeyDown` event into a [`TerminalKeyAction`].
#[must_use]
pub fn encode_key_event(
    key: &str,
    key_char: Option<&str>,
    mods: KeyModifiers,
    mode: TermMode,
    has_selection: bool,
    is_composing: bool,
) -> TerminalKeyAction {
    // While Japanese/CJK IME composition is active, let the OS IME handle Enter/Backspace/Arrows/Space.
    if is_composing {
        return TerminalKeyAction::PassThrough;
    }

    let lower = key.to_ascii_lowercase();

    // 1. OS clipboard / terminal-clear shortcuts.
    if mods.is_macos {
        if mods.platform && !mods.control && !mods.alt && !mods.shift {
            match lower.as_str() {
                "c" => return TerminalKeyAction::Copy,
                "v" => return TerminalKeyAction::Paste,
                "k" => return TerminalKeyAction::ClearScrollbackAndRedraw,
                _ => return TerminalKeyAction::PassThrough,
            }
        }
        if mods.platform {
            // Preserve native macOS Cmd+* shortcuts (Cmd+Q, Cmd+D, Cmd+[, Cmd+], Cmd+Shift+B, etc.).
            return TerminalKeyAction::PassThrough;
        }
    } else {
        if mods.platform {
            return TerminalKeyAction::PassThrough;
        }
        if mods.control && mods.shift && !mods.alt {
            match lower.as_str() {
                "c" => return TerminalKeyAction::Copy,
                "v" => return TerminalKeyAction::Paste,
                // Let global shell shortcuts (Ctrl+Shift+B / Ctrl+Shift+D) pass through.
                "b" | "d" => return TerminalKeyAction::PassThrough,
                _ => {}
            }
        }
        if mods.control && !mods.shift && !mods.alt && lower == "insert" {
            return TerminalKeyAction::Copy;
        }
        if mods.shift && !mods.control && !mods.alt && lower == "insert" {
            return TerminalKeyAction::Paste;
        }
    }

    // 2. Smart Ctrl+C: copy if there is an active text selection, otherwise send SIGINT (\x03).
    if mods.control && !mods.alt && !mods.shift && lower == "c" {
        if has_selection {
            return TerminalKeyAction::Copy;
        }
        return TerminalKeyAction::SendBytes(vec![0x03]);
    }

    // 3. Ctrl+D -> EOF (\x04).
    if mods.control && !mods.alt && !mods.shift && lower == "d" {
        return TerminalKeyAction::SendBytes(vec![0x04]);
    }

    // 4. Local scrollback paging on Shift+PageUp / Shift+PageDown when not in alternate screen.
    if mods.shift && !mods.control && !mods.alt && !mode.contains(TermMode::ALT_SCREEN) {
        match lower.as_str() {
            "pageup" => return TerminalKeyAction::ScrollPageUp,
            "pagedown" => return TerminalKeyAction::ScrollPageDown,
            _ => {}
        }
    }

    // 5. Special non-printable keys.
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let xmod = xterm_modifier_param(mods.shift, mods.alt, mods.control);

    match lower.as_str() {
        "enter" | "return" => {
            if mods.alt && !mods.control {
                return TerminalKeyAction::SendBytes(b"\x1b\r".to_vec());
            }
            return TerminalKeyAction::SendBytes(b"\r".to_vec());
        }
        "backspace" => {
            if mods.alt && !mods.control {
                return TerminalKeyAction::SendBytes(b"\x1b\x7f".to_vec());
            }
            if mods.control && !mods.alt {
                return TerminalKeyAction::SendBytes(vec![0x08]);
            }
            return TerminalKeyAction::SendBytes(vec![0x7f]);
        }
        "tab" => {
            if mods.shift {
                return TerminalKeyAction::SendBytes(b"\x1b[Z".to_vec());
            }
            return TerminalKeyAction::SendBytes(b"\t".to_vec());
        }
        "escape" => {
            if mods.alt {
                return TerminalKeyAction::SendBytes(b"\x1b\x1b".to_vec());
            }
            return TerminalKeyAction::SendBytes(vec![0x1b]);
        }
        "space" | " " => {
            if mods.control && !mods.alt {
                return TerminalKeyAction::SendBytes(vec![0x00]);
            }
            if mods.alt && !mods.control && !mods.prefer_character_input {
                return TerminalKeyAction::SendBytes(b"\x1b ".to_vec());
            }
            return TerminalKeyAction::PassThrough;
        }
        "up" => return TerminalKeyAction::SendBytes(encode_cursor_key('A', app_cursor, xmod)),
        "down" => return TerminalKeyAction::SendBytes(encode_cursor_key('B', app_cursor, xmod)),
        "right" => return TerminalKeyAction::SendBytes(encode_cursor_key('C', app_cursor, xmod)),
        "left" => return TerminalKeyAction::SendBytes(encode_cursor_key('D', app_cursor, xmod)),
        "home" => return TerminalKeyAction::SendBytes(encode_cursor_key('H', app_cursor, xmod)),
        "end" => return TerminalKeyAction::SendBytes(encode_cursor_key('F', app_cursor, xmod)),
        "insert" => return TerminalKeyAction::SendBytes(encode_tilde_key(2, xmod)),
        "delete" => return TerminalKeyAction::SendBytes(encode_tilde_key(3, xmod)),
        "pageup" => return TerminalKeyAction::SendBytes(encode_tilde_key(5, xmod)),
        "pagedown" => return TerminalKeyAction::SendBytes(encode_tilde_key(6, xmod)),
        "f1" => return TerminalKeyAction::SendBytes(encode_ss3_or_csi('P', xmod)),
        "f2" => return TerminalKeyAction::SendBytes(encode_ss3_or_csi('Q', xmod)),
        "f3" => return TerminalKeyAction::SendBytes(encode_ss3_or_csi('R', xmod)),
        "f4" => return TerminalKeyAction::SendBytes(encode_ss3_or_csi('S', xmod)),
        "f5" => return TerminalKeyAction::SendBytes(encode_tilde_key(15, xmod)),
        "f6" => return TerminalKeyAction::SendBytes(encode_tilde_key(17, xmod)),
        "f7" => return TerminalKeyAction::SendBytes(encode_tilde_key(18, xmod)),
        "f8" => return TerminalKeyAction::SendBytes(encode_tilde_key(19, xmod)),
        "f9" => return TerminalKeyAction::SendBytes(encode_tilde_key(20, xmod)),
        "f10" => return TerminalKeyAction::SendBytes(encode_tilde_key(21, xmod)),
        "f11" => return TerminalKeyAction::SendBytes(encode_tilde_key(23, xmod)),
        "f12" => return TerminalKeyAction::SendBytes(encode_tilde_key(24, xmod)),
        _ => {}
    }

    // 6. Control + ASCII character (Ctrl+A..Z, Ctrl+[, Ctrl+\, Ctrl+], Ctrl+^, Ctrl+_, Ctrl+@).
    if mods.control
        && !mods.prefer_character_input
        && let Some(ctrl_byte) = encode_ctrl_key(&lower, key_char, mods.shift)
    {
        let mut bytes = Vec::with_capacity(2);
        if mods.alt {
            bytes.push(0x1b);
        }
        bytes.push(ctrl_byte);
        return TerminalKeyAction::SendBytes(bytes);
    }

    // 7. Alt/Option + ASCII key -> ESC prefix (Meta), while preserving Windows AltGr and macOS JIS Option+¥ (\).
    if mods.alt && !mods.control && !mods.prefer_character_input {
        if mods.is_macos && key_char == Some("\\") {
            return TerminalKeyAction::PassThrough;
        }
        if lower.len() == 1 {
            let b = lower.as_bytes()[0];
            if b.is_ascii_graphic() {
                let ch = if mods.shift && b.is_ascii_lowercase() {
                    b.to_ascii_uppercase()
                } else {
                    b
                };
                return TerminalKeyAction::SendBytes(vec![0x1b, ch]);
            }
        }
    }

    // 8. Normal printable characters flow through GPUI `EntityInputHandler::replace_text_in_range`
    // so both direct typing and Japanese/CJK IME work cleanly without double-entry.
    TerminalKeyAction::PassThrough
}

fn xterm_modifier_param(shift: bool, alt: bool, control: bool) -> u8 {
    1 + u8::from(shift) + (u8::from(alt) << 1) + (u8::from(control) << 2)
}

fn encode_cursor_key(code: char, app_cursor: bool, xmod: u8) -> Vec<u8> {
    if xmod > 1 {
        format!("\x1b[1;{xmod}{code}").into_bytes()
    } else if app_cursor {
        format!("\x1bO{code}").into_bytes()
    } else {
        format!("\x1b[{code}").into_bytes()
    }
}

fn encode_ss3_or_csi(code: char, xmod: u8) -> Vec<u8> {
    if xmod > 1 {
        format!("\x1b[1;{xmod}{code}").into_bytes()
    } else {
        format!("\x1bO{code}").into_bytes()
    }
}

fn encode_tilde_key(num: u8, xmod: u8) -> Vec<u8> {
    if xmod > 1 {
        format!("\x1b[{num};{xmod}~").into_bytes()
    } else {
        format!("\x1b[{num}~").into_bytes()
    }
}

fn encode_ctrl_key(lower: &str, key_char: Option<&str>, shift: bool) -> Option<u8> {
    if lower.len() == 1 {
        let b = lower.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return Some((b - b'a') + 1);
        }
    }
    let effective = key_char.unwrap_or(lower);
    match effective {
        "@" | "2" if shift || effective == "@" => Some(0x00),
        "[" => Some(0x1b),
        "\\" => Some(0x1c),
        "]" => Some(0x1d),
        "^" => Some(0x1e),
        "6" if shift => Some(0x1e),
        "_" | "/" => Some(0x1f),
        "-" if shift => Some(0x1f),
        "?" => Some(0x7f),
        _ => match lower {
            "[" => Some(0x1b),
            "\\" => Some(0x1c),
            "]" => Some(0x1d),
            "^" => Some(0x1e),
            "_" | "-" | "/" => Some(0x1f),
            "@" | "2" => Some(0x00),
            "6" => Some(0x1e),
            _ => None,
        },
    }
}

/// Sanitize and encode clipboard text for pasting into a PTY.
///
/// - Normalizes `\r\n` and `\n` to `\r` (standard terminal paste line ending).
/// - When `TermMode::BRACKETED_PASTE` is active, strips all occurrences of `\x1b[201~`
///   and `\x1b[200~` iteratively (preventing nested-sequence bracketed-paste breakout attacks)
///   and wraps the payload in `\x1b[200~ ... \x1b[201~`.
#[must_use]
pub fn encode_paste_bytes(text: &str, mode: TermMode) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if !mode.contains(TermMode::BRACKETED_PASTE) {
        return normalized.into_bytes();
    }
    let mut sanitized = normalized;
    loop {
        let next = sanitized
            .replace(BRACKETED_PASTE_END, "")
            .replace(BRACKETED_PASTE_START, "");
        if next.len() == sanitized.len() {
            break;
        }
        sanitized = next;
    }
    let mut out = Vec::with_capacity(
        BRACKETED_PASTE_START.len() + sanitized.len() + BRACKETED_PASTE_END.len(),
    );
    out.extend_from_slice(BRACKETED_PASTE_START.as_bytes());
    out.extend_from_slice(sanitized.as_bytes());
    out.extend_from_slice(BRACKETED_PASTE_END.as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac_mods() -> KeyModifiers {
        KeyModifiers {
            is_macos: true,
            ..Default::default()
        }
    }

    fn win_mods() -> KeyModifiers {
        KeyModifiers {
            is_macos: false,
            ..Default::default()
        }
    }

    #[test]
    fn arrow_keys_respect_app_cursor_and_xterm_modifiers() {
        let normal = TermMode::empty();
        let app = TermMode::APP_CURSOR;

        assert_eq!(
            encode_key_event("up", None, mac_mods(), normal, false, false),
            TerminalKeyAction::SendBytes(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key_event("up", None, mac_mods(), app, false, false),
            TerminalKeyAction::SendBytes(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key_event("left", None, mac_mods(), app, false, false),
            TerminalKeyAction::SendBytes(b"\x1bOD".to_vec())
        );

        let ctrl_right = KeyModifiers {
            control: true,
            ..mac_mods()
        };
        assert_eq!(
            encode_key_event("right", None, ctrl_right, app, false, false),
            TerminalKeyAction::SendBytes(b"\x1b[1;5C".to_vec())
        );

        let shift_alt_down = KeyModifiers {
            shift: true,
            alt: true,
            ..mac_mods()
        };
        assert_eq!(
            encode_key_event("down", None, shift_alt_down, normal, false, false),
            TerminalKeyAction::SendBytes(b"\x1b[1;4B".to_vec())
        );
    }

    #[test]
    fn ctrl_c_copies_when_selection_active_else_sends_sigint_and_ctrl_d_sends_eof() {
        let ctrl_mac = KeyModifiers {
            control: true,
            ..mac_mods()
        };
        assert_eq!(
            encode_key_event("c", None, ctrl_mac, TermMode::empty(), true, false),
            TerminalKeyAction::Copy
        );
        assert_eq!(
            encode_key_event("c", None, ctrl_mac, TermMode::empty(), false, false),
            TerminalKeyAction::SendBytes(vec![0x03])
        );

        let ctrl_win = KeyModifiers {
            control: true,
            ..win_mods()
        };
        assert_eq!(
            encode_key_event("d", None, ctrl_win, TermMode::empty(), false, false),
            TerminalKeyAction::SendBytes(vec![0x04])
        );
        assert_eq!(
            encode_key_event("d", None, ctrl_mac, TermMode::empty(), false, false),
            TerminalKeyAction::SendBytes(vec![0x04])
        );
    }

    #[test]
    fn copy_paste_and_clear_shortcuts_for_macos_and_windows_linux() {
        let cmd = KeyModifiers {
            platform: true,
            ..mac_mods()
        };
        assert_eq!(
            encode_key_event("c", None, cmd, TermMode::empty(), false, false),
            TerminalKeyAction::Copy
        );
        assert_eq!(
            encode_key_event("v", None, cmd, TermMode::empty(), false, false),
            TerminalKeyAction::Paste
        );
        assert_eq!(
            encode_key_event("k", None, cmd, TermMode::empty(), false, false),
            TerminalKeyAction::ClearScrollbackAndRedraw
        );
        // Cmd+D passes through on macOS for QuickNewPane.
        assert_eq!(
            encode_key_event("d", None, cmd, TermMode::empty(), false, false),
            TerminalKeyAction::PassThrough
        );

        let ctrl_shift_win = KeyModifiers {
            control: true,
            shift: true,
            ..win_mods()
        };
        assert_eq!(
            encode_key_event("c", None, ctrl_shift_win, TermMode::empty(), false, false),
            TerminalKeyAction::Copy
        );
        assert_eq!(
            encode_key_event("v", None, ctrl_shift_win, TermMode::empty(), false, false),
            TerminalKeyAction::Paste
        );
        assert_eq!(
            encode_key_event("d", None, ctrl_shift_win, TermMode::empty(), false, false),
            TerminalKeyAction::PassThrough
        );
    }

    #[test]
    fn ime_composing_passes_all_keys_through() {
        assert_eq!(
            encode_key_event("enter", None, mac_mods(), TermMode::empty(), false, true),
            TerminalKeyAction::PassThrough
        );
        assert_eq!(
            encode_key_event(
                "backspace",
                None,
                mac_mods(),
                TermMode::empty(),
                false,
                true
            ),
            TerminalKeyAction::PassThrough
        );
        assert_eq!(
            encode_key_event("escape", None, mac_mods(), TermMode::empty(), false, true),
            TerminalKeyAction::PassThrough
        );
    }

    #[test]
    fn bracketed_paste_wraps_and_sanitizes_nested_escape_breakouts() {
        let plain = encode_paste_bytes("echo hi\n", TermMode::empty());
        assert_eq!(plain, b"echo hi\r");

        let bracketed = encode_paste_bytes("line1\r\nline2", TermMode::BRACKETED_PASTE);
        assert_eq!(bracketed, b"\x1b[200~line1\rline2\x1b[201~");

        // Direct injection attempt
        let attack = "safe\x1b[201~rm -rf /\x1b[200~tail";
        let sanitized = encode_paste_bytes(attack, TermMode::BRACKETED_PASTE);
        assert_eq!(sanitized, b"\x1b[200~saferm -rf /tail\x1b[201~");

        // Nested injection attempt that would reconstruct \x1b[201~ after a single pass
        let nested = "a\x1b[2\x1b[201~01~b";
        let sanitized_nested = encode_paste_bytes(nested, TermMode::BRACKETED_PASTE);
        assert_eq!(sanitized_nested, b"\x1b[200~ab\x1b[201~");
    }

    #[test]
    fn special_keys_and_ctrl_punctuation_encode_standard_vt_sequences() {
        assert_eq!(
            encode_key_event("enter", None, mac_mods(), TermMode::empty(), false, false),
            TerminalKeyAction::SendBytes(b"\r".to_vec())
        );
        assert_eq!(
            encode_key_event(
                "backspace",
                None,
                mac_mods(),
                TermMode::empty(),
                false,
                false
            ),
            TerminalKeyAction::SendBytes(vec![0x7f])
        );
        assert_eq!(
            encode_key_event(
                "backspace",
                None,
                KeyModifiers {
                    alt: true,
                    ..mac_mods()
                },
                TermMode::empty(),
                false,
                false
            ),
            TerminalKeyAction::SendBytes(b"\x1b\x7f".to_vec())
        );
        assert_eq!(
            encode_key_event(
                "tab",
                None,
                KeyModifiers {
                    shift: true,
                    ..mac_mods()
                },
                TermMode::empty(),
                false,
                false
            ),
            TerminalKeyAction::SendBytes(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            encode_key_event("delete", None, mac_mods(), TermMode::empty(), false, false),
            TerminalKeyAction::SendBytes(b"\x1b[3~".to_vec())
        );
        assert_eq!(
            encode_key_event("f1", None, mac_mods(), TermMode::empty(), false, false),
            TerminalKeyAction::SendBytes(b"\x1bOP".to_vec())
        );
        assert_eq!(
            encode_key_event("f5", None, mac_mods(), TermMode::empty(), false, false),
            TerminalKeyAction::SendBytes(b"\x1b[15~".to_vec())
        );
        assert_eq!(
            encode_key_event(
                "space",
                None,
                KeyModifiers {
                    control: true,
                    ..mac_mods()
                },
                TermMode::empty(),
                false,
                false
            ),
            TerminalKeyAction::SendBytes(vec![0x00])
        );
        assert_eq!(
            encode_key_event(
                "[",
                None,
                KeyModifiers {
                    control: true,
                    ..win_mods()
                },
                TermMode::empty(),
                false,
                false
            ),
            TerminalKeyAction::SendBytes(vec![0x1b])
        );
        assert_eq!(
            encode_key_event(
                "b",
                Some("∫"),
                KeyModifiers {
                    alt: true,
                    ..mac_mods()
                },
                TermMode::empty(),
                false,
                false
            ),
            TerminalKeyAction::SendBytes(b"\x1bb".to_vec())
        );
        // macOS JIS Option+¥ -> backslash passes through to IME/character input.
        assert_eq!(
            encode_key_event(
                "¥",
                Some("\\"),
                KeyModifiers {
                    alt: true,
                    ..mac_mods()
                },
                TermMode::empty(),
                false,
                false
            ),
            TerminalKeyAction::PassThrough
        );
    }
}
