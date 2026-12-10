use super::state::UiState;
use crate::lane::terminal::TermCmd;
use crate::terminal::emulator::{
    MAX_CLIPBOARD_STORE_BYTES, TerminalEmulatedEvent, clamp_pty_dims, encode_pty_base64,
};

pub(super) fn terminal_output(
    ui: &mut UiState,
    lane: String,
    session: u32,
    data: String,
    live: bool,
) {
    if !ui.accepts_terminal_output(&lane) {
        return;
    }
    *ui.last_terminal_bytes.entry(lane.clone()).or_insert(0) += data.len();

    let palette = ui.terminal_palette;
    let emulator = ui.ensure_terminal_emulator(&lane, session);
    let (events, window_size, color_replies) = {
        let mut emu = emulator.lock().unwrap_or_else(|e| e.into_inner());
        let events = match emu.feed_base64(&data, live) {
            Ok(ev) => ev,
            Err(err) => {
                tracing::warn!(
                    lane = %lane,
                    session = session,
                    error = %err,
                    "terminal_output: base64 decode failed"
                );
                return;
            }
        };
        let color_replies: Vec<String> = if live {
            events
                .iter()
                .filter_map(|ev| match ev {
                    TerminalEmulatedEvent::ColorRequest { index, formatter } => {
                        let rgb = emu.resolve_color_index(*index, &palette);
                        let reply = formatter(rgb.to_vte());
                        (!reply.is_empty()).then_some(reply)
                    }
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        (events, emu.window_size(), color_replies)
    };

    if !live {
        // Replay frames restore screen & title only; suppress side-effectful PTY responses,
        // clipboard writes, and notifications so historical bytes never re-trigger actions.
        return;
    }

    for reply in color_replies {
        let b64 = encode_pty_base64(reply.as_bytes());
        terminal_write(ui, lane.clone(), session, b64);
    }

    for ev in events {
        match ev {
            TerminalEmulatedEvent::PtyWrite(reply) => {
                if !reply.is_empty() {
                    let b64 = encode_pty_base64(reply.as_bytes());
                    terminal_write(ui, lane.clone(), session, b64);
                }
            }
            TerminalEmulatedEvent::ColorRequest { .. } => {}
            TerminalEmulatedEvent::TextAreaSizeRequest(formatter) => {
                let reply = formatter(window_size);
                if !reply.is_empty() {
                    let b64 = encode_pty_base64(reply.as_bytes());
                    terminal_write(ui, lane.clone(), session, b64);
                }
            }
            TerminalEmulatedEvent::ClipboardStore(text) => {
                if !text.is_empty() && text.len() <= MAX_CLIPBOARD_STORE_BYTES {
                    ui.pending_clipboard_writes.push(text);
                }
            }
            TerminalEmulatedEvent::OscNotification(_code) => {
                super::on_conversation::osc_notification(ui, lane.clone());
            }
            TerminalEmulatedEvent::Title(_)
            | TerminalEmulatedEvent::ResetTitle
            | TerminalEmulatedEvent::Bell => {}
        }
    }
}

pub(super) fn terminal_write(ui: &mut UiState, lane: String, session: u32, data: String) {
    vp_paths::term_trace("A:app-dispatch(b64)", &lane, data.as_bytes());
    if let Some(term) = ui.sessions.terminal_sessions.get(&lane) {
        let _ = term.cmd_tx.send(TermCmd::Write(session, data));
    }
}

pub(super) fn terminal_resize(ui: &mut UiState, lane: String, session: u32, cols: u16, rows: u16) {
    let (cols, rows) = clamp_pty_dims(usize::from(cols), usize::from(rows));
    if let Some(term) = ui.sessions.terminal_sessions.get(&lane) {
        let _ = term.cmd_tx.send(TermCmd::Resize(session, cols, rows));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::persist::Persist;
    use crate::lane::terminal::LaneTerminal;
    use crate::session_state::SessionState;
    use crate::settings::Settings;
    use crate::terminal::emulator::{TerminalPalette, decode_pty_base64, encode_pty_base64};

    fn test_ui() -> UiState {
        UiState::new(
            Settings::default(),
            Persist::from_session(SessionState::default()),
            false,
            None,
        )
    }

    #[test]
    fn terminal_output_accumulates_byte_count_and_feeds_emulator() {
        let mut ui = test_ui();
        let b1 = encode_pty_base64(b"hello ");
        let b2 = encode_pty_base64(b"world");
        let expected_len = b1.len() + b2.len();
        terminal_output(&mut ui, "vp/lane/lead".into(), 1, b1, true);
        terminal_output(&mut ui, "vp/lane/lead".into(), 1, b2, true);
        assert_eq!(
            ui.last_terminal_bytes.get("vp/lane/lead"),
            Some(&expected_len)
        );

        let emu = ui
            .terminal_emulators
            .get(&("vp/lane/lead".to_string(), 1))
            .expect("emulator created");
        let snap = emu.lock().unwrap().snapshot(&TerminalPalette::default());
        let text: String = snap.rows_data[0]
            .cells
            .iter()
            .take(11)
            .map(|c| c.ch)
            .collect();
        assert_eq!(text, "hello world");
    }

    #[test]
    fn live_dsr_query_writes_response_back_to_pty_while_replay_suppresses_side_effects() {
        let mut ui = test_ui();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ui.sessions
            .terminal_sessions
            .insert("vp/lane/lead".into(), LaneTerminal { cmd_tx: tx });
        ui.sidebar_state.active_lane_address = Some("vp/lane/other".into());

        // Replay frame with DSR + OSC 52 + OSC 9 must NOT trigger writeback, clipboard, or awaiting_input.
        let clip_b64 = encode_pty_base64(b"stale-clip");
        let replay_payload = format!("\x1b[2;4H\x1b[6n\x1b]52;c;{clip_b64}\x07\x1b]9;old\x07");
        terminal_output(
            &mut ui,
            "vp/lane/lead".into(),
            2,
            encode_pty_base64(replay_payload.as_bytes()),
            false,
        );
        assert!(rx.try_recv().is_err(), "replay must not send PtyWrite");
        assert!(ui.pending_clipboard_writes.is_empty());
        assert!(!ui.sidebar_state.awaiting_input.contains_key("vp/lane/lead"));

        // Live frame MUST send DSR response, queue clipboard write, and mark awaiting_input.
        let live_clip_b64 = encode_pty_base64(b"fresh-clip");
        let live_payload = format!("\x1b[4;7H\x1b[6n\x1b]52;c;{live_clip_b64}\x07\x1b]9;done\x07");
        terminal_output(
            &mut ui,
            "vp/lane/lead".into(),
            2,
            encode_pty_base64(live_payload.as_bytes()),
            true,
        );
        match rx.try_recv().expect("DSR writeback") {
            TermCmd::Write(sess, data_b64) => {
                assert_eq!(sess, 2);
                assert_eq!(decode_pty_base64(&data_b64).unwrap(), b"\x1b[4;7R");
            }
            other => panic!("unexpected cmd: {other:?}"),
        }
        assert_eq!(ui.pending_clipboard_writes, vec!["fresh-clip"]);
        assert_eq!(
            ui.sidebar_state.awaiting_input.get("vp/lane/lead"),
            Some(&true)
        );
    }

    #[test]
    fn terminal_resize_clamps_out_of_range_dims() {
        let mut ui = test_ui();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ui.sessions
            .terminal_sessions
            .insert("vp/lane/lead".into(), LaneTerminal { cmd_tx: tx });
        terminal_resize(&mut ui, "vp/lane/lead".into(), 1, 0, 5000);
        match rx.try_recv().expect("resize cmd") {
            TermCmd::Resize(sess, cols, rows) => {
                assert_eq!(sess, 1);
                assert_eq!(cols, 1);
                assert_eq!(rows, 1000);
            }
            other => panic!("unexpected cmd: {other:?}"),
        }
    }

    #[test]
    fn terminal_output_rejects_removed_lanes_but_accepts_gui_to_tui_and_new_slot_early_output() {
        let mut ui = test_ui();
        let lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "cwd": "/repos/vp",
            "sessions": {
                "root": 1,
                "focused": 1,
                "sessions": [
                    {"key": 1, "agent": "claude", "mode": "gui", "chat_capable": true}
                ]
            }
        }))
        .unwrap();
        ui.sidebar_state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![lane]);

        let payload = encode_pty_base64(b"fresh-bytes");
        // Removed lane -> must not resurrect emulator.
        terminal_output(&mut ui, "vp/lane/deleted".into(), 1, payload.clone(), true);
        assert!(
            !ui.terminal_emulators
                .contains_key(&("vp/lane/deleted".to_string(), 1))
        );

        // Session 1 switching GUI->TUI on daemon before LanesLoaded/SessionModeApplied arrives
        // MUST NOT drop initial replay/live bytes.
        terminal_output(&mut ui, "vp/lane/lead".into(), 1, payload.clone(), false);
        assert!(
            ui.terminal_emulators
                .contains_key(&("vp/lane/lead".to_string(), 1))
        );

        // Brand-new session 3 (from UI or CLI slot-new, racing ahead of LanesLoaded) IS accepted.
        terminal_output(&mut ui, "vp/lane/lead".into(), 3, payload, true);
        assert!(
            ui.terminal_emulators
                .contains_key(&("vp/lane/lead".to_string(), 3))
        );
    }
}
