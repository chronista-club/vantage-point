use crate::event_proxy::EventLoopProxy;
use wry::WebView;

use super::persist::Persist;
use crate::daemon::conn::{SharedDaemonConn, daemon_repo_request};
use crate::events::AppEvent;
use crate::lane::conversation::{LaneConversation, spawn_conversation_session};
use crate::pane::SidebarState;
use crate::webview::main_area::{self, ActivePaneInfo};
use crate::webview::push_main;
use crate::webview::push_sidebar::push_sidebar_state;

#[cfg(test)]
mod session_derivation_tests {
    use super::{
        forget_roster_push, remember_roster_push, roster_push_needed, session_list_payload,
        term_sessions_of,
    };
    use crate::daemon_wire::LaneInfo;

    #[test]
    fn session_list_payload_matches_webview_contract() {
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
        assert_eq!(payload["focused"], 16, "focused は top-level にも出す");
        let entries = payload["sessions"].as_array().expect("sessions array");
        assert_eq!(entries.len(), 3);

        assert_eq!(entries[0]["key"], 16);
        assert_eq!(entries[0]["root"], true);
        assert_eq!(entries[0]["focused"], true);
        assert_eq!(entries[0]["mode"], "gui");
        assert_eq!(
            entries[0]["engine_session_id"], "conv-abc",
            "会話 id は engine_session_id という名で運ぶ（webview 契約）"
        );
        assert_eq!(
            entries[0]["chat_capable"], true,
            "能力表は server が SSOT — client に engine 名の分岐を作らない"
        );
        assert_eq!(
            entries[0]["image_capable"], true,
            "画像投入の能力表明も webview へ運ぶ（落とすと貼り付け UI が出ない）"
        );
        assert_eq!(
            entries[0]["effort_choices"][1]["value"], "high",
            "effort picker の catalog を運ぶ（落とすと picker が出ない）"
        );
        assert_eq!(
            entries[0]["settings"]["claude"]["effort"], "high",
            "settings は engine 所有の形のまま透過する（落とすと picker の現在値と carry-over が壊れる）"
        );

        assert_eq!(entries[1]["key"], 24);
        assert_eq!(entries[1]["root"], false);
        assert_eq!(entries[1]["focused"], false);
        assert_eq!(entries[1]["mode"], "tui");
        assert!(
            entries[1]["engine_session_id"].is_null(),
            "会話 id 未発番（Draft / shell）は null"
        );
        assert_eq!(entries[1]["chat_capable"], false);
        assert!(
            entries[1]["acp_config"].is_null(),
            "設定面を持たない session は null"
        );

        assert_eq!(
            entries[2]["acp_config"]["options"][0]["current_value"], "low",
            "ACP の設定面を webview へ運ぶ"
        );
        assert_eq!(
            entries[2]["acp_config"]["error"], "mode を plan にできません",
            "切替の失敗の文も運ぶ（panel に出す）"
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

        assert!(
            roster_push_needed(&last, "vp/root", &payload),
            "初回は push（指紋が無い）"
        );
        remember_roster_push(&mut last, "vp/root", &payload);
        assert!(
            !roster_push_needed(&last, "vp/root", &payload),
            "変化が無ければ push しない"
        );

        let grown = lane_with(
            16,
            serde_json::json!([
                {"key": 16, "agent": "claude", "mode": "gui"},
                {"key": 24, "agent": "shell", "mode": "tui"},
            ]),
        );
        let grown_payload =
            session_list_payload("vp/root", grown.sessions.as_ref().expect("roster"));
        assert!(
            roster_push_needed(&last, "vp/root", &grown_payload),
            "roster が変われば push する"
        );

        forget_roster_push(&mut last, "vp/root");
        assert!(
            roster_push_needed(&last, "vp/root", &payload),
            "lane 削除後は初回扱いに戻る"
        );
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

    #[test]
    fn term_sessions_picks_every_tui_session_with_root_flag() {
        let lane = lane_with(16, serde_json::json!([s(16, "gui"), s(19, "tui")]));
        assert_eq!(
            term_sessions_of(&lane),
            vec![(19, false)],
            "root が chat でも非 root の term は拾う（lane ごと skip しない）"
        );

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
}

pub(super) fn term_sessions_of(lane: &crate::daemon_wire::LaneInfo) -> Vec<(u32, bool)> {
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

/// ⚠️ replay 経路 (WebviewReady) はこの gate を通さない。bundle ロード前の evaluate_script は無言 no-op なのに指紋だけ残り、取り戻せなくなる。
pub(super) fn roster_push_needed(
    last: &std::collections::HashMap<String, String>,
    addr: &str,
    payload: &serde_json::Value,
) -> bool {
    last.get(addr) != Some(&payload.to_string())
}

pub(super) fn remember_roster_push(
    last: &mut std::collections::HashMap<String, String>,
    addr: &str,
    payload: &serde_json::Value,
) {
    last.insert(addr.to_string(), payload.to_string());
}

/// 消えた lane の指紋を落とす（同名再作成で「変化なし」と誤判定しないため）。
pub(super) fn forget_roster_push(last: &mut std::collections::HashMap<String, String>, addr: &str) {
    last.remove(addr);
}

pub(super) fn push_session_list(webview: &wry::WebView, lane: &str, payload: &serde_json::Value) {
    push_main::console_session_list(webview, lane, payload.clone());
}

/// ⚠️ entry は手書きの写像。LaneSessionEntryWire に field を足してもここに書かない限り webview へ届かない（rustc は何も言わない）。
pub(super) fn session_list_payload(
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
                "settings": s.settings,
                "permission_choices": s.permission_choices,
                "acp_config": s.acp_config,
            })
        })
        .collect();
    serde_json::json!({ "lane": lane, "focused": sessions.focused, "sessions": entries })
}

pub(super) fn root_session_of(sidebar_state: &crate::pane::SidebarState, lane: &str) -> u32 {
    sidebar_state
        .lanes_by_repo
        .values()
        .flatten()
        .find(|l| l.address.key() == lane)
        .and_then(|l| l.sessions.as_ref().map(|r| r.root))
        .unwrap_or(1)
}

pub(super) fn root_mode_of(lane: &crate::daemon_wire::LaneInfo) -> &str {
    lane.sessions
        .as_ref()
        .and_then(|reg| reg.sessions.iter().find(|s| s.key == reg.root))
        .map(|s| s.mode.as_str())
        .unwrap_or("tui")
}

/// chat lane は pid=None が正常形なので pid では判定できない。sessions 由来の root mode で判定する。
pub(super) fn lane_is_chat(state: &SidebarState, address: &str) -> bool {
    state
        .lanes_by_repo
        .values()
        .flatten()
        .find(|l| l.address.key() == address)
        .map(|l| root_mode_of(l) == "gui")
        .unwrap_or(false)
}

pub(super) fn focused_session_agent(payload: &serde_json::Value) -> Option<String> {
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

#[cfg(test)]
mod header_lane_fields_changed_tests {
    use super::header_lane_fields_changed;
    use crate::daemon_wire::LaneInfo;

    fn lane(engine_session_id: Option<&str>) -> LaneInfo {
        serde_json::from_value(serde_json::json!({
            "address": {"kind": "root", "repo": "vp"},
            "engine_session_id": engine_session_id,
        }))
        .expect("LaneInfo deserialize")
    }

    #[test]
    fn detects_engine_session_id_change() {
        assert!(header_lane_fields_changed(
            &lane(Some("old")),
            &lane(Some("new"))
        ));
        assert!(header_lane_fields_changed(&lane(Some("old")), &lane(None)));
    }

    #[test]
    fn unchanged_is_false() {
        assert!(!header_lane_fields_changed(
            &lane(Some("same")),
            &lane(Some("same"))
        ));
        assert!(!header_lane_fields_changed(&lane(None), &lane(None)));
    }
}

#[cfg(test)]
mod focused_session_stand_tests {
    use super::focused_session_agent;

    #[test]
    fn picks_stand_of_focused_flagged_session() {
        let payload = serde_json::json!({
            "focused": 2,
            "sessions": [
                {"key": 1, "agent": "claude", "focused": false},
                {"key": 2, "agent": "codex", "focused": true},
            ]
        });
        assert_eq!(focused_session_agent(&payload).as_deref(), Some("codex"));
    }

    #[test]
    fn falls_back_to_focused_key() {
        let payload = serde_json::json!({
            "focused": 3,
            "sessions": [
                {"key": 1, "agent": "claude"},
                {"key": 3, "agent": "grok"},
            ]
        });
        assert_eq!(focused_session_agent(&payload).as_deref(), Some("grok"));
    }

    #[test]
    fn falls_back_to_first_session() {
        let payload = serde_json::json!({
            "sessions": [{"key": 1, "agent": "claude"}, {"key": 2, "agent": "codex"}]
        });
        assert_eq!(focused_session_agent(&payload).as_deref(), Some("claude"));
    }

    #[test]
    fn returns_none_when_no_sessions() {
        assert_eq!(focused_session_agent(&serde_json::json!({})), None);
        assert_eq!(
            focused_session_agent(&serde_json::json!({"sessions": []})),
            None
        );
    }
}

/// 購読 0→1 が daemon の demand hook を撃ち transcript replay が返る（conversation topic は非 retained）。
/// now-line は TUI lane からも流れるので全 lane に張る。chat 専用の副作用は repo 側の session-mode gate が守る。
pub(super) fn ensure_conversation_attach(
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
    // 畳んだ repo の lane は購読を外す（1→0 で暇な engine が寝る）。detach は now-line も止める。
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

pub(super) fn push_active_view(main_view: &WebView, state: &SidebarState) {
    let info = if state.devices_active {
        ActivePaneInfo {
            kind: Some("devices"),
            pane_id: None,
            chat: false,
            cwd: None,
            branch: None,
            lane_name: None,
            session_id: None,
            agent: None,
        }
    } else if let Some(addr) = state.active_lane_address.as_deref() {
        let lane = state
            .lanes_by_repo
            .values()
            .flatten()
            .find(|l| l.address.key() == addr);
        ActivePaneInfo {
            kind: Some("lane"),
            pane_id: Some(addr),
            // chat lane は xterm を持たないことを JS に伝える。伝えないと showLane が内容無しと誤判定し placeholder が ChatView を覆う。
            chat: lane_is_chat(state, addr),
            cwd: lane.map(|l| l.cwd.as_str()).filter(|c| !c.is_empty()),
            branch: lane.and_then(lane_branch),
            lane_name: lane.map(|l| l.address.name.as_str()),
            session_id: lane.and_then(|l| l.engine_session_id.as_deref()),
            agent: lane
                .map(|l| l.agent_name.as_deref().unwrap_or(l.agent.as_str()))
                .filter(|st| !st.is_empty()),
        }
    } else {
        ActivePaneInfo {
            kind: None,
            pane_id: None,
            chat: false,
            cwd: None,
            branch: None,
            lane_name: None,
            session_id: None,
            agent: None,
        }
    };
    let script = main_area::build_set_active_pane_script(&info);
    if let Err(e) = main_view.evaluate_script(&script) {
        tracing::warn!("main setActivePane 失敗: {}", e);
    }
}

pub(super) fn header_lane_fields_changed(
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

fn lane_branch(l: &crate::daemon_wire::LaneInfo) -> Option<&str> {
    l.branch
        .as_deref()
        .or_else(|| l.sub_status.as_ref().and_then(|p| p.branch.as_deref()))
}

pub(super) fn resolve_repo_path_for_lane(state: &SidebarState, address: &str) -> Option<String> {
    state
        .lanes_by_repo
        .iter()
        .find(|(_path, lanes)| lanes.iter().any(|l| l.address.key() == address))
        .map(|(path, _)| path.clone())
}

/// 未知の repo は開いている扱い（fail-open）。snapshot 未着の窓で購読を落として engine を寝かせないため。
pub(super) fn repo_is_expanded(state: &SidebarState, repo_path: &str) -> bool {
    state
        .processes
        .iter()
        .find(|p| p.path == repo_path)
        .is_none_or(|p| p.expanded)
}

/// 畳んだ repo でも active lane の購読は外さない。外すと idle sweep が表示中の engine を寝かせ、Chat に event が届かなくなる。
pub(super) fn keeps_conversation_subscription(
    state: &SidebarState,
    repo_path: &str,
    address: &str,
) -> bool {
    repo_is_expanded(state, repo_path) || state.active_lane_address.as_deref() == Some(address)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn activate_lane(
    address: &str,
    sidebar_state: &mut SidebarState,
    persist: &mut Persist,
    webview: &wry::WebView,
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

    // view_changed に依らず毎回 push + respawn する。address 一致でも main area 未表示 / pump 未成立の desync があり、gate すると再 click が no-op になる。
    push_sidebar_state(webview, sidebar_state);
    push_active_view(webview, sidebar_state);
    maybe_respawn_dead_lane(
        address,
        sidebar_state,
        lane_respawn_triggered,
        rt_handle,
        respawn_proxy,
        conn,
    );
}

/// repo の lifecycle monitor は Dead lane を auto-respawn しないので、開いた時点で復活させる。
/// triggered set で連打を防ぎ、Running 復帰時と LaneRespawnFailed で解除する（失敗が永続 suppression にならないように）。
pub(super) fn maybe_respawn_dead_lane(
    addr: &str,
    state: &SidebarState,
    triggered: &mut std::collections::HashSet<String>,
    rt_handle: &tokio::runtime::Handle,
    proxy: &EventLoopProxy<AppEvent>,
    conn: &SharedDaemonConn,
) {
    let entry = state.lanes_by_repo.iter().find_map(|(path, lanes)| {
        lanes
            .iter()
            .find(|l| l.address.key() == addr)
            .map(|l| (path.clone(), l.pid, root_mode_of(l).to_string()))
    });
    let Some((repo_path, pid, root_mode)) = entry else {
        return;
    };
    if pid.is_some() {
        return;
    }
    // chat lane は pid=None が正常形。respawn 対象は root mode=tui かつ pid=None のみ。
    if root_mode == "gui" {
        return;
    }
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
pub(super) fn mark_lane_awaiting_input(
    lane: &str,
    source: &str,
    sidebar_state: &mut SidebarState,
    webview: &WebView,
) {
    if sidebar_state.active_lane_address.as_deref() == Some(lane) {
        tracing::debug!("{source} skip (active lane): lane={lane}");
        return;
    }
    sidebar_state.awaiting_input.insert(lane.to_string(), true);
    tracing::info!("{source} lane={lane} awaiting_input");
    push_sidebar_state(webview, sidebar_state);
}

pub(super) fn mark_lane_canvas_unread(
    lane: &str,
    sidebar_state: &mut SidebarState,
    webview: &WebView,
) {
    if sidebar_state.active_lane_address.as_deref() == Some(lane) {
        return;
    }
    let count = sidebar_state
        .canvas_unread
        .entry(lane.to_string())
        .or_insert(0);
    *count += 1;
    tracing::info!("canvas:show lane={lane} canvas_unread={}", *count);
    push_sidebar_state(webview, sidebar_state);
}

pub(super) fn lookup_lane_cwd_by_address(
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
}
