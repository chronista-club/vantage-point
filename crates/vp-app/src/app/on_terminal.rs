use super::state::UiState;
use crate::lane::terminal::TermCmd;

pub(super) fn terminal_output(
    ui: &mut UiState,
    lane: String,
    _session: u32,
    data: String,
    _live: bool,
) {
    *ui.last_terminal_bytes.entry(lane).or_insert(0) += data.len();
}

pub(super) fn terminal_write(ui: &mut UiState, lane: String, session: u32, data: String) {
    vp_paths::term_trace("A:app-dispatch(b64)", &lane, data.as_bytes());
    if let Some(term) = ui.sessions.terminal_sessions.get(&lane) {
        let _ = term.cmd_tx.send(TermCmd::Write(session, data));
    }
}

pub(super) fn terminal_resize(ui: &mut UiState, lane: String, session: u32, cols: u16, rows: u16) {
    if let Some(term) = ui.sessions.terminal_sessions.get(&lane) {
        let _ = term.cmd_tx.send(TermCmd::Resize(session, cols, rows));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::persist::Persist;
    use crate::session_state::SessionState;
    use crate::settings::Settings;

    #[test]
    fn terminal_output_accumulates_byte_count_per_lane() {
        let mut ui = UiState::new(
            Settings::default(),
            Persist::from_session(SessionState::default()),
            false,
            None,
        );
        terminal_output(&mut ui, "vp/lane/lead".into(), 1, "abc".into(), true);
        terminal_output(&mut ui, "vp/lane/lead".into(), 1, "defg".into(), true);
        assert_eq!(ui.last_terminal_bytes.get("vp/lane/lead"), Some(&7));
    }
}
