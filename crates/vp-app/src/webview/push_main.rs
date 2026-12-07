use wry::WebView;

use crate::generated::push::{
    BoardMessage, CodeEntries, CodeFile, ConsoleAgents, ConsoleEvent, ConsoleModeApplied,
    ConsoleSessionList, DebuglogLines, DevicesRender, InkSnapshot, InkSnapshotError, LanePrs,
    PushEventEnvelope, ShellLayout, TermEnsureLane, TermPaste, TermRemoveLane, TermRemoveSession,
    TermShowLane, VoiceError, VoiceText,
};

/// `window.vpDispatch &&` の guard は消さない: bundle 評価前に撃つ窓があり、その取りこぼしは `AppEvent::WebviewReady` の replay が埋める。
fn push(main_view: &WebView, msg: &PushEventEnvelope) {
    let json = match serde_json::to_string(msg) {
        Ok(j) => j,
        Err(e) => {
            tracing::error!("push envelope の serialize に失敗: {e}");
            return;
        }
    };
    let script = format!("window.vpDispatch && window.vpDispatch({json})");
    if let Err(e) = main_view.evaluate_script(&script) {
        tracing::warn!("vpDispatch script failed: {e}");
    }
}

pub(crate) fn ensure_lane(main_view: &WebView, address: &str, session: u32, is_root: bool) {
    push(
        main_view,
        &PushEventEnvelope::TermEnsureLane(TermEnsureLane {
            lane: address.to_string(),
            session: i64::from(session),
            is_root,
        }),
    );
}

pub(crate) fn remove_lane_session(main_view: &WebView, address: &str, session: u32) {
    push(
        main_view,
        &PushEventEnvelope::TermRemoveSession(TermRemoveSession {
            lane: address.to_string(),
            session: i64::from(session),
        }),
    );
}

/// `is_chat` を渡さないと、xterm を持たない chat lane を JS が「内容無し」と誤判定して placeholder を被せる。
pub(crate) fn show_lane(main_view: &WebView, address: Option<&str>, is_chat: bool) {
    push(
        main_view,
        &PushEventEnvelope::TermShowLane(TermShowLane {
            lane: address.map(str::to_string),
            is_chat: address.is_some() && is_chat,
        }),
    );
}

pub(crate) fn remove_lane(main_view: &WebView, address: &str) {
    push(
        main_view,
        &PushEventEnvelope::TermRemoveLane(TermRemoveLane {
            lane: address.to_string(),
        }),
    );
}

pub(crate) fn deliver_paste(main_view: &WebView, text: &str) {
    push(
        main_view,
        &PushEventEnvelope::TermPaste(TermPaste {
            text: text.to_string(),
        }),
    );
}

pub(crate) fn render_devices(main_view: &WebView, devices: &[crate::pane::DeviceSnapshot]) {
    let devices = devices
        .iter()
        .filter_map(|d| match serde_json::to_value(d) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("device の serialize に失敗（この 1 件を省く）: {e}");
                None
            }
        })
        .collect();
    push(
        main_view,
        &PushEventEnvelope::DevicesRender(DevicesRender { devices }),
    );
}

/// 保存が無ければ呼ばない（既定値を webview 側の 1 箇所だけに置くため）。
pub(crate) fn shell_layout(main_view: &WebView, l: &crate::session_state::ShellLayout) {
    use crate::session_state::SidebarForm;
    push(
        main_view,
        &PushEventEnvelope::ShellLayout(ShellLayout {
            sidebar_width: l.sidebar_width as i64,
            sidebar_form: match l.sidebar_form {
                SidebarForm::Slim => "slim".to_string(),
                SidebarForm::Full => "full".to_string(),
            },
            right_sidebar_open: l.right_sidebar_open,
            right_sidebar_pct: l.right_sidebar_pct.map(|p| p.round() as i64),
        }),
    );
}

pub(crate) fn console_session_list(main_view: &WebView, lane: &str, payload: serde_json::Value) {
    push(
        main_view,
        &PushEventEnvelope::ConsoleSessionList(ConsoleSessionList {
            lane: lane.to_string(),
            payload,
        }),
    );
}

pub(crate) fn console_event(
    main_view: &WebView,
    lane: &str,
    event: serde_json::Value,
    session: u32,
) {
    push(
        main_view,
        &PushEventEnvelope::ConsoleEvent(ConsoleEvent {
            lane: lane.to_string(),
            event,
            session: i64::from(session),
        }),
    );
}

pub(crate) fn console_mode_applied(main_view: &WebView, lane: &str, session: u32, mode: &str) {
    push(
        main_view,
        &PushEventEnvelope::ConsoleModeApplied(ConsoleModeApplied {
            lane: lane.to_string(),
            session: i64::from(session),
            mode: mode.to_string(),
        }),
    );
}

pub(crate) fn console_stands(
    main_view: &WebView,
    lane: &str,
    payload: serde_json::Value,
    req: Option<String>,
) {
    push(
        main_view,
        &PushEventEnvelope::ConsoleAgents(ConsoleAgents {
            lane: lane.to_string(),
            payload,
            req,
        }),
    );
}

pub(crate) fn ink_snapshot(main_view: &WebView, path: String) {
    push(
        main_view,
        &PushEventEnvelope::InkSnapshot(InkSnapshot { path }),
    );
}

pub(crate) fn voice_text(main_view: &WebView, lane: String, session: u32, text: String) {
    push(
        main_view,
        &PushEventEnvelope::VoiceText(VoiceText {
            lane,
            session: session.into(),
            text,
        }),
    );
}

pub(crate) fn voice_error(main_view: &WebView, lane: String, session: u32, message: String) {
    push(
        main_view,
        &PushEventEnvelope::VoiceError(VoiceError {
            lane,
            session: session.into(),
            message,
        }),
    );
}

pub(crate) fn ink_snapshot_error(main_view: &WebView, message: String) {
    push(
        main_view,
        &PushEventEnvelope::InkSnapshotError(InkSnapshotError { message }),
    );
}

pub(crate) fn board_message(main_view: &WebView, message: serde_json::Value) {
    push(
        main_view,
        &PushEventEnvelope::BoardMessage(BoardMessage { message }),
    );
}

pub(crate) fn code_entries(
    main_view: &WebView,
    lane: &str,
    entries: &[crate::webview::file_explorer::Entry],
    truncated: bool,
) {
    let entries = entries
        .iter()
        .filter_map(|e| match serde_json::to_value(e) {
            Ok(v) => Some(v),
            Err(err) => {
                tracing::warn!("code entry の serialize に失敗（この 1 件を省く）: {err}");
                None
            }
        })
        .collect();
    push(
        main_view,
        &PushEventEnvelope::CodeEntries(CodeEntries {
            lane: lane.to_string(),
            entries,
            truncated,
        }),
    );
}

pub(crate) fn code_file(
    main_view: &WebView,
    lane: &str,
    rel_path: &str,
    payload: &serde_json::Value,
) {
    push(
        main_view,
        &PushEventEnvelope::CodeFile(CodeFile {
            lane: lane.to_string(),
            rel_path: rel_path.to_string(),
            payload: payload.clone(),
        }),
    );
}

pub(crate) fn code_toggle(main_view: &WebView) {
    push(main_view, &PushEventEnvelope::CodeToggle);
}

pub(crate) fn debuglog_lines(main_view: &WebView, source: &str, reset: bool, lines: Vec<String>) {
    push(
        main_view,
        &PushEventEnvelope::DebuglogLines(DebuglogLines {
            source: source.to_string(),
            reset,
            lines,
        }),
    );
}

pub(crate) fn lane_prs(main_view: &WebView, lane: &str, payload: serde_json::Value) {
    push(
        main_view,
        &PushEventEnvelope::LanePrs(LanePrs {
            lane: lane.to_string(),
            payload,
        }),
    );
}

/// ウィンドウごとの pane 状態を roster / focus の再送より先に復元する。
pub(crate) fn pane_stow(
    main_view: &WebView,
    lanes: &std::collections::HashMap<String, serde_json::Value>,
) {
    push(
        main_view,
        &PushEventEnvelope::PaneStowRestore(crate::generated::push::PaneStowRestore {
            payload: serde_json::json!(lanes),
        }),
    );
}
