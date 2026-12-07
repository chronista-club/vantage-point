//! 統合 ipc_handler の dispatch 判定 — main（terminal / pane）IPC か sidebar IPC か。
//! ⚠️ main 側の tag allowlist は `terminal_ipc::handle_ipc_message` の match arm と対。片側だけ足すと
//! sidebar IPC へ流れて「unknown variant」で silent drop になる。新 tag は両方に足す。

pub(crate) fn is_main_ipc_tag(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    matches!(
        v.get("t").and_then(|t| t.as_str()),
        Some(
            "midi:use"
                | "ready"
                | "term:write"
                | "term:resize"
                | "copy"
                | "paste:request"
                | "debug"
                | "osc:notification"
                | "board:delete"
                | "board:clear"
                | "board:cursor"
                | "console"
                | "open-url"
                | "conversation:submit"
                | "conversation:codex_input"
                | "conversation:respond"
                | "conversation:interrupt"
                | "conversation:set_permission_mode"
                | "conversation:session_focus"
                | "conversation:session_remove"
                | "conversation:agents_fetch"
                | "conversation:demand_start"
                | "session:set_mode"
                | "console:new_session"
                | "console:switch_root"
                | "conversation:set_settings"
                | "ink:snapshot"
                | "debuglog:watch"
                | "debuglog:unwatch"
                | "shell:layout"
                | "pane:stow"
                | "code:list"
                | "code:read"
                | "lane:prs_fetch"
                | "voice:start"
                | "voice:stop"
        )
    )
}

#[cfg(test)]
mod ipc_tag_tests {
    use super::is_main_ipc_tag;

    #[test]
    fn session_tab_tags_route_to_main_ipc() {
        for t in [
            "conversation:session_focus",
            "conversation:session_remove",
            "conversation:agents_fetch",
            "conversation:demand_start",
            "console:switch_root",
            "ready",
            "ink:snapshot",
            "board:cursor",
            "session:set_mode",
            "debuglog:watch",
            "debuglog:unwatch",
            "shell:layout",
            "code:list",
            "code:read",
            "lane:prs_fetch",
            "voice:start",
            "voice:stop",
        ] {
            let msg = format!(r#"{{"t":"{t}","lane":"vp/root"}}"#);
            assert!(
                is_main_ipc_tag(&msg),
                "{t} は main IPC に振り分けられるべき（sidebar に流すと unknown variant で drop）"
            );
        }
        assert!(!is_main_ipc_tag(r#"{"t":"lane:select","lane":"x"}"#));
        assert!(!is_main_ipc_tag(r#"{"t":"agents:fetch","path":"x"}"#));
    }
}
