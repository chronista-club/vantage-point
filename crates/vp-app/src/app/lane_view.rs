use crate::event_proxy::EventLoopProxy;

use super::persist::Persist;
use crate::daemon::conn::{SharedDaemonConn, daemon_repo_request};
use crate::events::AppEvent;
use crate::lane::conversation::{LaneConversation, spawn_conversation_session};
use crate::pane::SidebarState;

pub(crate) fn term_sessions_of(lane: &crate::daemon_wire::LaneInfo) -> Vec<(u32, bool)> {
    match &lane.sessions {
        Some(reg) if !reg.sessions.is_empty() => reg
            .sessions
            .iter()
            .filter(|s| s.mode != "gui")
            .map(|s| (s.key, s.key == reg.root))
            .collect(),
        _ => vec![(1, true)],
    }
}

pub(crate) fn roster_push_needed(
    last: &std::collections::HashMap<String, String>,
    addr: &str,
    payload: &serde_json::Value,
) -> bool {
    last.get(addr) != Some(&payload.to_string())
}

pub(crate) fn remember_roster_push(
    last: &mut std::collections::HashMap<String, String>,
    addr: &str,
    payload: &serde_json::Value,
) {
    last.insert(addr.to_string(), payload.to_string());
}

/// 消えた lane の指紋を落とす（同名再作成で「変化なし」と誤判定しないため）。
pub(crate) fn forget_roster_push(last: &mut std::collections::HashMap<String, String>, addr: &str) {
    last.remove(addr);
}

pub(crate) fn session_list_payload(
    lane: &str,
    sessions: &crate::daemon_wire::LaneSessionsWire,
) -> serde_json::Value {
    let entries: Vec<serde_json::Value> = sessions
        .sessions
        .iter()
        .map(|s| {
            serde_json::json!({
                "key": s.key,
                "agent": s.agent,
                "engine_session_id": s.conversation,
                "focused": s.key == sessions.focused,
                "root": s.key == sessions.root,
                "mode": s.mode,
                "chat_capable": s.chat_capable,
                "image_capable": s.image_capable,
                "model_choices": s.model_choices,
                "effort_choices": s.effort_choices,
                "output_style_choices": s.output_style_choices,
                "settings": s.settings,
                "permission_choices": s.permission_choices,
                "acp_config": s.acp_config,
            })
        })
        .collect();
    serde_json::json!({ "lane": lane, "focused": sessions.focused, "sessions": entries })
}

pub(crate) fn root_mode_of(lane: &crate::daemon_wire::LaneInfo) -> &str {
    lane.sessions
        .as_ref()
        .and_then(|reg| reg.sessions.iter().find(|s| s.key == reg.root))
        .map(|s| s.mode.as_str())
        .unwrap_or("tui")
}

/// chat lane は pid=None が正常形なので pid では判定できない。sessions 由来の root mode で判定する。
pub(crate) fn lane_is_chat(state: &SidebarState, address: &str) -> bool {
    state
        .lanes_by_repo
        .values()
        .flatten()
        .find(|l| l.address.key() == address)
        .map(|l| root_mode_of(l) == "gui")
        .unwrap_or(false)
}

pub(crate) fn focused_session_agent(payload: &serde_json::Value) -> Option<String> {
    let sessions = payload.get("sessions").and_then(|v| v.as_array())?;
    let focused_key = payload.get("focused").and_then(|v| v.as_u64());
    sessions
        .iter()
        .find(|s| s.get("focused").and_then(|v| v.as_bool()) == Some(true))
        .or_else(|| {
            focused_key.and_then(|k| {
                sessions
                    .iter()
                    .find(|s| s.get("key").and_then(|v| v.as_u64()) == Some(k))
            })
        })
        .or_else(|| sessions.first())
        .and_then(|s| s.get("agent").and_then(|v| v.as_str()).map(str::to_string))
}

/// 会話の event を受け取るだけの購読。engine は起こさず、寝かせるのも止めない（それは [`sync_conversation_view`]）。
/// now-line は TUI lane からも流れるので全 lane に張る。
pub(crate) fn ensure_conversation_attach(
    address: &str,
    sidebar_state: &SidebarState,
    conversation_sessions: &mut std::collections::HashMap<String, LaneConversation>,
    rt_handle: &tokio::runtime::Handle,
    proxy: &EventLoopProxy<AppEvent>,
    daemon_conn: &SharedDaemonConn,
) {
    let Some(repo_path) = resolve_repo_path_for_lane(sidebar_state, address) else {
        return;
    };
    // 畳んだ repo の lane は購読を外す。detach は now-line も止める。
    // 例外は main area に出している active lane（keeps_conversation_subscription）。
    if !keeps_conversation_subscription(sidebar_state, &repo_path, address) {
        if conversation_sessions.remove(address).is_some() {
            tracing::info!("conversation detach (repo collapsed): {}", address);
        }
        return;
    }
    if conversation_sessions.contains_key(address) {
        return;
    }
    tracing::info!("conversation attach (chat lane): {}", address);
    let session = spawn_conversation_session(
        rt_handle,
        proxy.clone(),
        daemon_conn.clone(),
        repo_path,
        address.to_string(),
    );
    conversation_sessions.insert(address.to_string(), session);
}

/// active lane だけを「表示中」にする。daemon は表示中の lane の engine を起こし、寝かせない。
/// active lane を変える経路は多いので、個々の経路でなく event 処理の終わりにまとめて合わせる。
pub(crate) fn sync_conversation_view(
    sidebar_state: &SidebarState,
    conversation_sessions: &std::collections::HashMap<String, LaneConversation>,
) {
    let active = sidebar_state.active_lane_address.as_deref();
    for (address, session) in conversation_sessions {
        session.set_in_view(active == Some(address.as_str()));
    }
}

#[cfg(test)]
pub(crate) fn header_lane_fields_changed(
    prev: &crate::daemon_wire::LaneInfo,
    next: &crate::daemon_wire::LaneInfo,
) -> bool {
    prev.engine_session_id != next.engine_session_id
        || prev.cwd != next.cwd
        || prev.agent != next.agent
        || prev.agent_name != next.agent_name
        || prev.address.name != next.address.name
        || root_mode_of(prev) != root_mode_of(next)
        || lane_branch(prev) != lane_branch(next)
}

pub(crate) fn lane_branch(l: &crate::daemon_wire::LaneInfo) -> Option<&str> {
    l.branch
        .as_deref()
        .or_else(|| l.sub_status.as_ref().and_then(|p| p.branch.as_deref()))
}

pub(crate) fn resolve_repo_path_for_lane(state: &SidebarState, address: &str) -> Option<String> {
    state
        .lanes_by_repo
        .iter()
        .find(|(_path, lanes)| lanes.iter().any(|l| l.address.key() == address))
        .map(|(path, _)| path.clone())
}

/// 未知の repo は開いている扱い（fail-open）。snapshot 未着の窓で購読を落とし、now-line や会話の event を取りこぼさないため。
pub(crate) fn repo_is_expanded(state: &SidebarState, repo_path: &str) -> bool {
    state
        .processes
        .iter()
        .find(|p| p.path == repo_path)
        .is_none_or(|p| p.expanded)
}

/// 畳んだ repo でも active lane の購読は外さない。外すと表示中の Chat に event が届かず、表示の demand も出せない。
pub(crate) fn keeps_conversation_subscription(
    state: &SidebarState,
    repo_path: &str,
    address: &str,
) -> bool {
    repo_is_expanded(state, repo_path) || state.active_lane_address.as_deref() == Some(address)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn activate_lane(
    address: &str,
    sidebar_state: &mut SidebarState,
    persist: &mut Persist,
    lane_respawn_triggered: &mut std::collections::HashSet<String>,
    rt_handle: &tokio::runtime::Handle,
    respawn_proxy: &EventLoopProxy<AppEvent>,
    conn: &SharedDaemonConn,
) {
    sidebar_state.active_lane_address = Some(address.to_string());
    sidebar_state.devices_active = false;

    persist.activate(address);

    sidebar_state.awaiting_input.remove(address);
    sidebar_state.canvas_unread.remove(address);

    maybe_respawn_dead_lane(
        address,
        sidebar_state,
        lane_respawn_triggered,
        rt_handle,
        respawn_proxy,
        conn,
    );
}

/// auto-respawn 対象は実体 PTY が死んだ TUI lane（`state == "dead"` かつ `pid == None` かつ `root_mode != "gui"`）のみ。
/// 未採用の軽量 worktree や起動途中の sub（`state == "spawning"`）、終了処理中（`"exiting"`）、稼働中（`"running"`）には撃たない。
pub(crate) fn should_auto_respawn_lane(lane: &crate::daemon_wire::LaneInfo) -> bool {
    lane.state == "dead" && lane.pid.is_none() && root_mode_of(lane) != "gui"
}

/// repo の lifecycle monitor は Dead lane を auto-respawn しないので、開いた時点で復活させる。
/// triggered set で連打を防ぎ、Running 復帰時と LaneRespawnFailed で解除する（失敗が永続 suppression にならないように）。
pub(crate) fn maybe_respawn_dead_lane(
    addr: &str,
    state: &SidebarState,
    triggered: &mut std::collections::HashSet<String>,
    rt_handle: &tokio::runtime::Handle,
    proxy: &EventLoopProxy<AppEvent>,
    conn: &SharedDaemonConn,
) {
    let repo_path = state.lanes_by_repo.iter().find_map(|(path, lanes)| {
        lanes
            .iter()
            .find(|l| l.address.key() == addr && should_auto_respawn_lane(l))
            .map(|_| path.clone())
    });
    let Some(repo_path) = repo_path else {
        return;
    };
    if !triggered.insert(addr.to_string()) {
        return;
    }
    let addr_owned = addr.to_string();
    let proxy = proxy.clone();
    tracing::info!("auto-respawn dead lane (on-demand): addr={}", addr_owned);
    let conn = conn.clone();
    rt_handle.spawn(async move {
        let payload = serde_json::json!({ "address": &addr_owned, "fresh": false });
        match daemon_repo_request(&conn, &repo_path, "lane_restart", payload).await {
            Ok(_) => {
                tracing::info!("auto-respawn lane_restart ok: {}", addr_owned);
            }
            Err(e) => {
                tracing::warn!("auto-respawn lane_restart failed: {}: {}", addr_owned, e);
                let _ = proxy.send_event(AppEvent::LaneRespawnFailed {
                    address: addr_owned,
                });
            }
        }
    });
}

/// 通知の単一 sink。tui は OSC 通知、gui は turn_completed（headless stream-json は Notification hook を発火しないため唯一のシグナル）。
pub(crate) fn mark_lane_awaiting_input(lane: &str, source: &str, sidebar_state: &mut SidebarState) {
    if sidebar_state.active_lane_address.as_deref() == Some(lane) {
        tracing::debug!("{source} skip (active lane): lane={lane}");
        return;
    }
    sidebar_state.awaiting_input.insert(lane.to_string(), true);
    tracing::info!("{source} lane={lane} awaiting_input");
}

pub(crate) fn lookup_lane_cwd_by_address(
    state: &SidebarState,
    address: &str,
) -> Option<std::path::PathBuf> {
    state
        .lanes_by_repo
        .values()
        .flatten()
        .find(|l| l.address.key() == address)
        .map(|l| std::path::PathBuf::from(&l.cwd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;
    use crate::pane::RepoPaneState;

    const REPO: &str = "/w/vp";
    const LEAD: &str = "vp/lane/lead";
    const SUB: &str = "vp/lane/sub-a";

    fn state(expanded: bool, active: Option<&str>) -> SidebarState {
        let mut p = RepoPaneState::new(REPO, "vp");
        p.expanded = expanded;
        SidebarState {
            processes: vec![p],
            active_lane_address: active.map(str::to_string),
            ..Default::default()
        }
    }

    fn lane_with(root: u32, sessions: serde_json::Value) -> LaneInfo {
        serde_json::from_value(serde_json::json!({
            "address": {"kind": "root", "repo": "vp"},
            "sessions": {"root": root, "focused": root, "sessions": sessions},
        }))
        .expect("LaneInfo deserialize")
    }

    fn s(key: u32, mode: &str) -> serde_json::Value {
        serde_json::json!({"key": key, "agent": "claude", "mode": mode})
    }

    fn lane_with_engine_session(engine_session_id: Option<&str>) -> LaneInfo {
        serde_json::from_value(serde_json::json!({
            "address": {"kind": "root", "repo": "vp"},
            "engine_session_id": engine_session_id,
        }))
        .expect("LaneInfo deserialize")
    }

    #[test]
    fn expanded_repo_keeps_every_lane_subscribed() {
        let s = state(true, None);
        assert!(keeps_conversation_subscription(&s, REPO, LEAD));
        assert!(keeps_conversation_subscription(&s, REPO, SUB));
    }

    #[test]
    fn collapsed_repo_keeps_only_the_active_lane_subscribed() {
        let s = state(false, Some(LEAD));
        assert!(keeps_conversation_subscription(&s, REPO, LEAD));
        assert!(!keeps_conversation_subscription(&s, REPO, SUB));
    }

    #[test]
    fn collapsed_repo_without_active_lane_drops_subscriptions() {
        let s = state(false, Some("other/lane/lead"));
        assert!(!keeps_conversation_subscription(&s, REPO, LEAD));
    }

    #[test]
    fn session_list_payload_matches_contract() {
        let lane = lane_with(
            16,
            serde_json::json!([
                {"key": 16, "agent": "claude", "mode": "gui",
                 "conversation": "conv-abc", "chat_capable": true, "image_capable": true,
                 "effort_choices": [{"value": "", "label": "Default"}, {"value": "high", "label": "high"}],
                 "settings": {"claude": {"effort": "high"}}},
                {"key": 24, "agent": "shell", "mode": "tui", "chat_capable": false},
                {"key": 25, "agent": "agy", "mode": "gui", "chat_capable": true,
                 "acp_config": {"options": [{"id": "thought_level", "name": "Thinking Level",
                   "current_value": "low", "choices": [{"value": "low", "name": "Low"}]}],
                   "error": "mode を plan にできません"}},
            ]),
        );
        let sessions = lane.sessions.as_ref().expect("roster");
        let payload = session_list_payload("vp/root", sessions);

        assert_eq!(payload["lane"], "vp/root");
        assert_eq!(payload["focused"], 16);
        let entries = payload["sessions"].as_array().expect("sessions array");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["key"], 16);
        assert_eq!(entries[0]["root"], true);
        assert_eq!(entries[0]["focused"], true);
        assert_eq!(entries[0]["mode"], "gui");
        assert_eq!(entries[0]["engine_session_id"], "conv-abc");
        assert_eq!(entries[0]["chat_capable"], true);
        assert_eq!(entries[0]["image_capable"], true);
        assert_eq!(entries[0]["effort_choices"][1]["value"], "high");
        assert_eq!(entries[0]["settings"]["claude"]["effort"], "high");
        assert_eq!(entries[1]["key"], 24);
        assert_eq!(entries[1]["root"], false);
        assert_eq!(entries[1]["focused"], false);
        assert_eq!(entries[1]["mode"], "tui");
        assert!(entries[1]["engine_session_id"].is_null());
        assert_eq!(entries[1]["chat_capable"], false);
        assert!(entries[1]["acp_config"].is_null());
        assert_eq!(
            entries[2]["acp_config"]["options"][0]["current_value"],
            "low"
        );
        assert_eq!(
            entries[2]["acp_config"]["error"],
            "mode を plan にできません"
        );
    }

    #[test]
    fn roster_push_gate_fires_on_change_only() {
        let lane = lane_with(
            16,
            serde_json::json!([{"key": 16, "agent": "claude", "mode": "gui"}]),
        );
        let payload = session_list_payload("vp/root", lane.sessions.as_ref().expect("roster"));
        let mut last: std::collections::HashMap<String, String> = std::collections::HashMap::new();

        assert!(roster_push_needed(&last, "vp/root", &payload));
        remember_roster_push(&mut last, "vp/root", &payload);
        assert!(!roster_push_needed(&last, "vp/root", &payload));

        let grown = lane_with(
            16,
            serde_json::json!([
                {"key": 16, "agent": "claude", "mode": "gui"},
                {"key": 24, "agent": "shell", "mode": "tui"},
            ]),
        );
        let grown_payload =
            session_list_payload("vp/root", grown.sessions.as_ref().expect("roster"));
        assert!(roster_push_needed(&last, "vp/root", &grown_payload));

        forget_roster_push(&mut last, "vp/root");
        assert!(roster_push_needed(&last, "vp/root", &payload));
    }

    #[test]
    fn term_sessions_picks_every_tui_session_with_root_flag() {
        let lane = lane_with(16, serde_json::json!([s(16, "gui"), s(19, "tui")]));
        assert_eq!(term_sessions_of(&lane), vec![(19, false)]);

        let lane = lane_with(16, serde_json::json!([s(16, "tui"), s(19, "tui")]));
        assert_eq!(term_sessions_of(&lane), vec![(16, true), (19, false)]);

        let lane = lane_with(16, serde_json::json!([s(16, "gui")]));
        assert!(term_sessions_of(&lane).is_empty());
    }

    #[test]
    fn term_sessions_falls_back_to_root_for_legacy_wire() {
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"kind": "root", "repo": "vp"},
        }))
        .expect("LaneInfo deserialize");
        assert_eq!(term_sessions_of(&lane), vec![(1, true)]);
    }

    #[test]
    fn detects_engine_session_id_change() {
        assert!(header_lane_fields_changed(
            &lane_with_engine_session(Some("old")),
            &lane_with_engine_session(Some("new"))
        ));
        assert!(header_lane_fields_changed(
            &lane_with_engine_session(Some("old")),
            &lane_with_engine_session(None)
        ));
        assert!(!header_lane_fields_changed(
            &lane_with_engine_session(Some("same")),
            &lane_with_engine_session(Some("same"))
        ));
        assert!(!header_lane_fields_changed(
            &lane_with_engine_session(None),
            &lane_with_engine_session(None)
        ));
    }

    #[test]
    fn focused_session_agent_picks_expected_fallback_order() {
        let payload = serde_json::json!({
            "focused": 2,
            "sessions": [
                {"key": 1, "agent": "claude", "focused": false},
                {"key": 2, "agent": "codex", "focused": true},
            ]
        });
        assert_eq!(focused_session_agent(&payload).as_deref(), Some("codex"));

        let by_key = serde_json::json!({
            "focused": 3,
            "sessions": [
                {"key": 1, "agent": "claude"},
                {"key": 3, "agent": "grok"},
            ]
        });
        assert_eq!(focused_session_agent(&by_key).as_deref(), Some("grok"));

        let first = serde_json::json!({
            "sessions": [{"key": 1, "agent": "claude"}, {"key": 2, "agent": "codex"}]
        });
        assert_eq!(focused_session_agent(&first).as_deref(), Some("claude"));

        assert_eq!(focused_session_agent(&serde_json::json!({})), None);
        assert_eq!(
            focused_session_agent(&serde_json::json!({"sessions": []})),
            None
        );
    }

    #[test]
    fn should_auto_respawn_lane_skips_spawning_lightweight_and_gui_lanes() {
        let make = |state: &str, pid: Option<u32>, mode: &str| -> LaneInfo {
            serde_json::from_value(serde_json::json!({
                "address": {"kind": "sub", "repo": "creo-ui", "name": "shared-icon-catalog"},
                "state": state,
                "pid": pid,
                "sessions": {"root": 1, "focused": 1, "sessions": [s(1, mode)]},
            }))
            .expect("LaneInfo deserialize")
        };

        assert!(
            !should_auto_respawn_lane(&make("spawning", None, "tui")),
            "未採用の軽量 worktree / 起動途中の sub (spawning) を選択しても勝手に TUI を起こさない"
        );
        assert!(
            !should_auto_respawn_lane(&make("running", None, "tui")),
            "running では auto-respawn しない"
        );
        assert!(
            !should_auto_respawn_lane(&make("exiting", None, "tui")),
            "exiting では auto-respawn しない"
        );
        assert!(
            !should_auto_respawn_lane(&make("dead", Some(1234), "tui")),
            "pid が生きているなら auto-respawn しない"
        );
        assert!(
            !should_auto_respawn_lane(&make("dead", None, "gui")),
            "chat (gui) lane は pid=None が正常形なので auto-respawn しない"
        );
        assert!(
            should_auto_respawn_lane(&make("dead", None, "tui")),
            "実体 PTY が死んだ TUI lane のみ on-demand で復活させる"
        );
    }

    /// active lane を変える経路ごとに合わせず、どの event の処理の後でも揃っている。
    #[test]
    fn only_the_active_lane_is_in_view_after_any_event() {
        let boot = crate::app::boot::WindowRuntime::offline_for_test();
        let mut ui = crate::app::state::UiState::new(
            Default::default(),
            Persist::from_session(Default::default()),
            false,
            None,
        );
        for lane in [LEAD, SUB] {
            let session = spawn_conversation_session(
                &boot.rt_handle,
                boot.proxy.clone(),
                boot.daemon_conn.clone(),
                REPO.into(),
                lane.into(),
            );
            ui.sessions
                .conversation_sessions
                .insert(lane.into(), session);
        }
        let mut in_view = |active: Option<&str>| {
            ui.sidebar_state = state(true, active);
            let unrelated = AppEvent::LaneRespawnFailed {
                address: "vp/lane/other".into(),
            };
            crate::app::dispatch_window_event(unrelated, &mut ui, &boot);
            [LEAD, SUB].map(|lane| ui.sessions.conversation_sessions[lane].in_view())
        };
        assert_eq!(
            in_view(None),
            [false, false],
            "展開しただけでは表示中でない"
        );
        assert_eq!(in_view(Some(LEAD)), [true, false]);
        assert_eq!(
            in_view(Some(SUB)),
            [false, true],
            "切り替えたら前の lane は外れる"
        );
        assert_eq!(in_view(None), [false, false]);
    }
}
