use super::boot::Boot;
use super::state::UiState;
use crate::lane::terminal::TermCmd;
use crate::webview::push_main;

pub(super) fn paste_text(_ui: &mut UiState, boot: &Boot, text: String) {
    if text.is_empty() {
        tracing::debug!("PasteText empty (clipboard 空 or 取得失敗)、 skip");
    } else {
        push_main::deliver_paste(&boot.webview, &text);
    }
}

pub(super) fn terminal_output(
    _ui: &mut UiState,
    boot: &Boot,
    lane: String,
    session: u32,
    data: String,
    live: bool,
) {
    let script = format!(
        "window.vpTerminal && window.vpTerminal.handleOutput({}, {}, {}, {})",
        serde_json::to_string(&lane).unwrap_or_else(|_| "\"\"".into()),
        session,
        serde_json::to_string(&data).unwrap_or_else(|_| "\"\"".into()),
        live,
    );
    if let Err(e) = boot.webview.evaluate_script(&script) {
        tracing::warn!("vpTerminal.handleOutput 失敗 (lane={}): {}", lane, e);
    }
}

pub(super) fn terminal_write(
    ui: &mut UiState,
    _boot: &Boot,
    lane: String,
    session: u32,
    data: String,
) {
    vp_paths::term_trace("A:app-dispatch(b64)", &lane, data.as_bytes());
    if let Some(term) = ui.sessions.terminal_sessions.get(&lane) {
        let _ = term.cmd_tx.send(TermCmd::Write(session, data));
    }
}

pub(super) fn terminal_resize(
    ui: &mut UiState,
    _boot: &Boot,
    lane: String,
    session: u32,
    cols: u16,
    rows: u16,
) {
    if let Some(term) = ui.sessions.terminal_sessions.get(&lane) {
        let _ = term.cmd_tx.send(TermCmd::Resize(session, cols, rows));
    }
}
