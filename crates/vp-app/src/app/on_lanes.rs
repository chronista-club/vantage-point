use crate::event_proxy::EventLoopProxy;

use super::boot::WindowRuntime;
use super::lane_view::{
    activate_lane, ensure_conversation_attach, forget_roster_push, remember_roster_push,
    roster_push_needed, session_list_payload, term_sessions_of,
};
use super::state::UiState;
use crate::daemon::subscriptions::{spawn_canvas_subscription, spawn_lanes_subscription};
use crate::events::AppEvent;
use crate::lane::terminal::spawn_terminal_session;
use crate::pane::RepoPaneState;

/// lane address から、その lane を持つ repo path を引く（calculation）。
fn repo_path_of_lane<'a>(state: &'a crate::pane::SidebarState, lane_addr: &str) -> Option<&'a str> {
    state
        .lanes_by_repo
        .iter()
        .find(|(_, lanes)| lanes.iter().any(|l| l.address.key() == lane_addr))
        .map(|(path, _)| path.as_str())
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// needs_you の lane address の集合（calculation）。Lanes パネルの needs_you の帯・`you` と同じ
/// 定義（[`crate::ui::lanes_panel::is_lane_needs_you`]: awaiting_input / flow_state の
/// awaiting_user・blocked / wire 未読）。
pub(crate) fn needs_you_lanes(
    state: &crate::pane::SidebarState,
    wire_unread_counts: &std::collections::HashMap<String, usize>,
) -> std::collections::HashSet<String> {
    state
        .lanes_by_repo
        .values()
        .flatten()
        .filter(|lane| crate::ui::lanes_panel::is_lane_needs_you(state, wire_unread_counts, lane))
        .map(|lane| lane.address.key())
        .collect()
}

/// needs_you の「発生」した lane（calculation）。batch の前から知っていた lane だけを数える
/// （起動直後や lane の初回到着で、溜まっていた needs_you を一斉に発生と見なさない）。
pub(crate) fn needs_you_onsets(
    before: &std::collections::HashSet<String>,
    after: &std::collections::HashSet<String>,
    known_before: &std::collections::HashSet<String>,
) -> Vec<String> {
    let mut out: Vec<String> = after
        .difference(before)
        .filter(|addr| known_before.contains(*addr))
        .cloned()
        .collect();
    out.sort();
    out
}

/// いま知っている lane address の集合（calculation）。
pub(crate) fn known_lane_addrs(
    state: &crate::pane::SidebarState,
) -> std::collections::HashSet<String> {
    state
        .lanes_by_repo
        .values()
        .flatten()
        .map(|lane| lane.address.key())
        .collect()
}

/// `repo_path` の一覧が `next` に変わると消える lane の address。
pub(crate) fn removed_lane_addrs(
    state: &crate::pane::SidebarState,
    repo_path: &str,
    next: &[crate::daemon_wire::LaneInfo],
) -> Vec<String> {
    let live: std::collections::HashSet<String> = next.iter().map(|l| l.address.key()).collect();
    state
        .lanes_by_repo
        .get(repo_path)
        .into_iter()
        .flatten()
        .map(|lane| lane.address.key())
        .filter(|addr| !live.contains(addr))
        .collect()
}

/// lane への熱イベント（チャット送信・コンソール入力・needs_you の発生）を、その lane の
/// Repo の熱量へ足して保存する。select_lane（チラ見）からは呼ばない。
pub(crate) fn note_lane_heat(
    ui: &mut UiState,
    lane_addr: &str,
    kind: crate::ui::lanes_layers::HeatKind,
) {
    let Some(path) = repo_path_of_lane(&ui.sidebar_state, lane_addr).map(str::to_string) else {
        return;
    };
    note_repo_heat(ui, &path, kind);
}

/// repo path へ直接熱を足して保存する（`PAUSED` からの起床など）。
pub(crate) fn note_repo_heat(
    ui: &mut UiState,
    repo_path: &str,
    kind: crate::ui::lanes_layers::HeatKind,
) {
    if ui
        .persist
        .session
        .note_repo_heat(repo_path, kind, now_epoch_ms())
    {
        ui.persist.save();
    }
}

pub(super) fn repos_loaded(
    ui: &mut UiState,
    boot: &WindowRuntime,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    repos: Vec<crate::daemon_wire::RepoInfo>,
) {
    let prev: std::collections::HashMap<String, RepoPaneState> = ui
        .sidebar_state
        .processes
        .drain(..)
        .map(|p| (p.path.clone(), p))
        .collect();
    let is_initial_load = prev.is_empty();
    let repo_paths: Vec<String> = repos.iter().map(|p| p.path.clone()).collect();
    let daemon_active_lane: Option<String> = repos.iter().find_map(|p| p.active_lane.clone());
    ui.sidebar_state.processes = repos
        .into_iter()
        .map(|p| {
            let state_str = p.state.as_str().to_string();
            let mut pane_state = if let Some(existing) = prev.get(&p.path) {
                existing.clone()
            } else {
                let mut s = RepoPaneState::new(p.path.clone(), p.name.clone());
                s.expanded = match ui.persist.session.repo_expanded(&p.path) {
                    Some(saved) => saved,
                    None => {
                        let auto = !is_initial_load;
                        if auto {
                            ui.persist.note_repo_expanded(&p.path, true);
                        }
                        auto
                    }
                };
                s
            };
            pane_state.state = Some(state_str);
            pane_state.atlas = p.atlas;
            pane_state
        })
        .collect();
    // 並びの正本は daemon（design 24: `vp repos reorder` が sidebar / ⌘K / MIDI に揃って効く）。
    // PROCESSINGS はこれを同点時の順に使い、ピン → needs_you → 熱対流で並べ替える。
    let canonical_order: Vec<String> = repo_paths.clone();
    ui.sidebar_state.currents_order = Some(canonical_order.clone());
    ui.persist.note_repo_order(canonical_order);
    if is_initial_load && let Some(addr) = daemon_active_lane {
        ui.sidebar_state.active_lane_address = Some(addr.clone());
        ui.persist.observe_daemon_active_lane(addr);
    }
    for path in &repo_paths {
        if ui.guards.lanes_sub_active.insert(path.clone()) {
            spawn_lanes_subscription(
                &boot.rt_handle,
                async_action_proxy.clone(),
                path.clone(),
                boot.daemon_conn.clone(),
            );
        }
        if ui.guards.canvas_sub_active.insert(path.clone()) {
            spawn_canvas_subscription(
                &boot.rt_handle,
                async_action_proxy.clone(),
                path.clone(),
                boot.daemon_conn.clone(),
            );
        }
    }
    subscribe_world(ui, boot);
    // repo が running になった時点で spawn dedup から外す。spawning 中は外さない（重複 spawn を防ぐ）。
    for proc in &ui.sidebar_state.processes {
        if proc.state.as_deref() == Some("running")
            && ui.guards.repo_spawn_triggered.remove(&proc.path)
        {
            tracing::debug!("sp_spawn_triggered cleared (running): {}", proc.path);
        }
    }
}

/// World は repo 名簿へ入れず、health が知らせた runtime の購読だけを張る。
/// health と repos の到着順に依存せず、guard で一度だけ開始する。
pub(super) fn subscribe_world(ui: &mut UiState, boot: &WindowRuntime) {
    let Some(path) = ui
        .sidebar_state
        .activity
        .world_path
        .as_ref()
        .filter(|p| !p.is_empty())
    else {
        return;
    };
    if ui.guards.lanes_sub_active.insert(path.clone()) {
        spawn_lanes_subscription(
            &boot.rt_handle,
            boot.proxy.clone(),
            path.clone(),
            boot.daemon_conn.clone(),
        );
    }
    if ui.guards.canvas_sub_active.insert(path.clone()) {
        spawn_canvas_subscription(
            &boot.rt_handle,
            boot.proxy.clone(),
            path.clone(),
            boot.daemon_conn.clone(),
        );
    }
}

pub(super) fn lanes_loaded(
    ui: &mut UiState,
    boot: &WindowRuntime,
    respawn_proxy: &EventLoopProxy<AppEvent>,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    repo_path: String,
    lanes: Vec<crate::daemon_wire::LaneInfo>,
    origin: Option<String>,
) {
    // None は上書きしない。snapshot に起点が載っていなかっただけなので、既定値に落とすと ⭐ が明滅する。
    if let Some(origin) = origin {
        ui.sidebar_state
            .origin_by_repo
            .insert(repo_path.clone(), origin);
    }
    let is_secondary = boot.instance_index != 0;
    let session_match: Option<String> = ui.persist.restore_active_lane(&lanes);
    let first_active = lanes
        .iter()
        .find(|l| l.pid.is_some())
        .or_else(|| lanes.first());
    let auto_select = wants_auto_select(
        &ui.sidebar_state,
        &repo_path,
        is_secondary,
        session_match.is_some(),
        first_active.is_some(),
    );
    let first_addr = if let Some(saved) = session_match {
        Some(saved)
    } else if auto_select {
        first_active.map(|l| l.address.key())
    } else {
        None
    };
    let path_key = repo_path.clone();
    let removed_addrs = removed_lane_addrs(&ui.sidebar_state, &path_key, &lanes);
    for addr in &removed_addrs {
        tracing::info!("Lane removed (LanesLoaded diff): {}", addr);
        ui.sessions.terminal_sessions.remove(addr);
        ui.pending_new_tui_lanes.remove(addr);
        ui.last_terminal_bytes.remove(addr);
        ui.remove_terminal_emulators_for_lane(addr);
        // conversation session も対で停止する。remove しないと削除済 lane の購読 task が demand を立てたまま残る。
        ui.sessions.conversation_sessions.remove(addr);
        ui.chat_models.remove(addr);
    }
    prune_terminal_emulators_for_lanes(ui, &path_key, &lanes);
    ui.sidebar_state.lanes_by_repo.insert(repo_path, lanes);
    // 消えた lane の「`+` で作成中」カウンタを捨てる
    super::on_conversation::retain_pending_new_sessions_for_live_lanes(ui);
    ui.sidebar_state
        .lane_sub_state
        .insert(path_key.clone(), "ready".to_string());
    if let Some(lanes_for_proj) = ui.sidebar_state.lanes_by_repo.get(&path_key) {
        for lane in lanes_for_proj {
            let addr_str = lane.address.key();
            let terms = term_sessions_of(lane);
            if terms.is_empty() {
                if !ui.pending_new_tui_lanes.contains(&addr_str) {
                    ui.sessions.terminal_sessions.remove(&addr_str);
                }
                continue;
            }
            ui.pending_new_tui_lanes.remove(&addr_str);
            if lane.pid.is_some() || lane.state == "running" {
                ui.guards.lane_respawn_triggered.remove(&addr_str);
            }
            ui.sessions
                .terminal_sessions
                .entry(addr_str.clone())
                .or_insert_with(|| {
                    spawn_terminal_session(
                        &boot.rt_handle,
                        async_action_proxy.clone(),
                        boot.daemon_conn.clone(),
                        path_key.clone(),
                        addr_str.clone(),
                    )
                });
        }
    }
    if let Some(addr) = first_addr {
        tracing::info!("auto-select first lane: {}", addr);
        activate_lane(
            &addr,
            &mut ui.sidebar_state,
            &mut ui.persist,
            &mut ui.guards.lane_respawn_triggered,
            &boot.rt_handle,
            respawn_proxy,
            &boot.daemon_conn,
        );
    }
    let all_addrs: Vec<String> = ui
        .sidebar_state
        .lanes_by_repo
        .values()
        .flatten()
        .map(|l| l.address.key().to_string())
        .collect();
    for addr in all_addrs {
        ensure_conversation_attach(
            &addr,
            &ui.sidebar_state,
            &mut ui.sessions.conversation_sessions,
            &boot.rt_handle,
            async_action_proxy,
            &boot.daemon_conn,
        );
    }
    if let Some(lanes_for_proj) = ui.sidebar_state.lanes_by_repo.get(&path_key) {
        for lane in lanes_for_proj {
            let Some(sessions) = lane.sessions.as_ref() else {
                continue;
            };
            let addr = lane.address.key();
            let payload = session_list_payload(&addr, sessions);
            if roster_push_needed(&ui.guards.last_roster_push, &addr, &payload) {
                remember_roster_push(&mut ui.guards.last_roster_push, &addr, &payload);
            }
        }
    }
    for addr in &removed_addrs {
        forget_roster_push(&mut ui.guards.last_roster_push, addr);
    }
}

/// 何も選ばれていない時だけ、動いている先頭の lane を選ぶ。
fn wants_auto_select(
    state: &crate::pane::SidebarState,
    repo_path: &str,
    is_secondary: bool,
    restoring: bool,
    has_running_lane: bool,
) -> bool {
    state.activity.world_path.as_deref() != Some(repo_path)
        && !is_secondary
        && !state.devices_active
        && state.active_lane_address.is_none()
        && !restoring
        && has_running_lane
}

pub(super) fn lanes_error(ui: &mut UiState, repo_path: String, message: String) {
    tracing::warn!(
        "AppEvent::LanesError: repo={} message={}",
        repo_path,
        message
    );
    ui.sidebar_state
        .lane_sub_state
        .insert(repo_path, "stalled".to_string());
    ui.last_error = Some(message);
}

pub(super) fn lane_respawn_failed(ui: &mut UiState, address: String) {
    if ui.guards.lane_respawn_triggered.remove(&address) {
        tracing::info!("auto-respawn guard 解除 (restart 失敗): {}", address);
    }
}

pub(super) fn repos_error(ui: &mut UiState, msg: String) {
    tracing::warn!("AppEvent::ReposError: {msg}");
    ui.last_error = Some(msg);
}

pub(super) fn sub_create_result(
    ui: &mut UiState,
    repo_path: String,
    name: String,
    error: Option<String>,
) {
    if let Some(err) = error {
        tracing::warn!("SubCreateResult error (repo={repo_path} name={name}): {err}");
        ui.last_error = Some(format!("{name}: {err}"));
    } else {
        tracing::info!("SubCreateResult ok (repo={repo_path} name={name})");
    }
}

/// Prune terminal emulators for sessions that disappeared from the previous roster or switched to
/// `gui` mode, while preserving emulators for brand-new unseen session keys racing ahead of
/// `LanesLoaded`.
pub(crate) fn prune_terminal_emulators_for_lanes(
    ui: &mut UiState,
    repo_path: &str,
    lanes: &[crate::daemon_wire::LaneInfo],
) {
    let prev_sessions_by_lane: std::collections::HashMap<String, Vec<u32>> = ui
        .sidebar_state
        .lanes_by_repo
        .get(repo_path)
        .map(|prev_lanes| {
            prev_lanes
                .iter()
                .filter_map(|l| {
                    let keys: Vec<u32> = l
                        .sessions
                        .as_ref()?
                        .sessions
                        .iter()
                        .map(|s| s.key)
                        .collect();
                    Some((l.address.key(), keys))
                })
                .collect()
        })
        .unwrap_or_default();

    for lane in lanes {
        let Some(reg) = lane.sessions.as_ref() else {
            continue;
        };
        let addr = lane.address.key();
        let prev_keys = prev_sessions_by_lane.get(&addr);
        ui.terminal_emulators.retain(|(l, s), _| {
            if l != &addr {
                return true;
            }
            match reg.sessions.iter().find(|entry| entry.key == *s) {
                Some(entry) => entry.mode != "gui",
                // Drop if it existed in the previous roster and disappeared; preserve unseen
                // brand-new session keys whose initial output raced ahead of `LanesLoaded`.
                None => !prev_keys.is_some_and(|keys| keys.contains(s)),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{prune_terminal_emulators_for_lanes, removed_lane_addrs, wants_auto_select};
    use crate::app::persist::Persist;
    use crate::app::state::UiState;
    use crate::pane::SidebarState;
    use crate::session_state::SessionState;
    use crate::settings::Settings;

    #[test]
    fn removed_lane_addrs_lists_only_lanes_missing_from_the_same_repo() {
        let lane = |repo: &str, name: &str| -> crate::daemon_wire::LaneInfo {
            serde_json::from_value(serde_json::json!({
                "address": {"repo": repo, "name": name, "key": format!("{repo}/lane/{name}")}
            }))
            .unwrap()
        };
        let mut state = SidebarState::default();
        state.lanes_by_repo.insert(
            "/repos/vp".into(),
            vec![lane("vp", "lead"), lane("vp", "foo")],
        );
        state
            .lanes_by_repo
            .insert("/repos/creo".into(), vec![lane("creo", "lead")]);
        let next = [lane("vp", "lead"), lane("vp", "new")];
        assert_eq!(
            removed_lane_addrs(&state, "/repos/vp", &next),
            ["vp/lane/foo"]
        );
        assert!(removed_lane_addrs(&state, "/repos/unknown", &next).is_empty());
    }

    #[test]
    fn prune_terminal_emulators_drops_removed_and_gui_switched_but_preserves_brand_new_slot() {
        let mut ui = UiState::new(
            Settings::default(),
            Persist::from_session(SessionState::default()),
            false,
            None,
        );
        let prev_lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "cwd": "/repos/vp",
            "sessions": {
                "root": 1,
                "focused": 1,
                "sessions": [
                    {"key": 1, "agent": "claude", "mode": "tui", "chat_capable": true},
                    {"key": 2, "agent": "shell", "mode": "tui", "chat_capable": false},
                    {"key": 3, "agent": "shell", "mode": "tui", "chat_capable": false}
                ]
            }
        }))
        .unwrap();
        ui.sidebar_state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![prev_lane]);

        ui.ensure_terminal_emulator("vp/lane/lead", 1);
        ui.ensure_terminal_emulator("vp/lane/lead", 2);
        ui.ensure_terminal_emulator("vp/lane/lead", 3);
        // Session 4 arrived early from daemon pump (UI or CLI slot-new) before LanesLoaded.
        ui.ensure_terminal_emulator("vp/lane/lead", 4);

        let next_lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "cwd": "/repos/vp",
            "sessions": {
                "root": 1,
                "focused": 2,
                "sessions": [
                    {"key": 1, "agent": "claude", "mode": "gui", "chat_capable": true},
                    {"key": 2, "agent": "shell", "mode": "tui", "chat_capable": false}
                ]
            }
        }))
        .unwrap();

        prune_terminal_emulators_for_lanes(&mut ui, "/repos/vp", &[next_lane]);
        assert!(
            !ui.terminal_emulators
                .contains_key(&("vp/lane/lead".to_string(), 1)),
            "session switched to gui must drop its terminal emulator"
        );
        assert!(
            ui.terminal_emulators
                .contains_key(&("vp/lane/lead".to_string(), 2)),
            "active tui session must keep its terminal emulator"
        );
        assert!(
            !ui.terminal_emulators
                .contains_key(&("vp/lane/lead".to_string(), 3)),
            "session removed from previous roster must drop its terminal emulator"
        );
        assert!(
            ui.terminal_emulators
                .contains_key(&("vp/lane/lead".to_string(), 4)),
            "brand-new unseen session racing ahead of LanesLoaded must NOT be pruned"
        );
    }

    #[test]
    fn world_snapshot_does_not_steal_initial_repo_selection() {
        let mut state = SidebarState::default();
        state.activity.world_path = Some("/world-config".into());
        assert!(!wants_auto_select(
            &state,
            "/world-config",
            false,
            false,
            true
        ));
        assert!(wants_auto_select(&state, "/repo", false, false, true));
    }

    #[test]
    fn auto_select_fills_an_empty_selection_with_a_running_lane() {
        let state = SidebarState::default();
        assert!(wants_auto_select(&state, "/repo", false, false, true));
        assert!(
            !wants_auto_select(&state, "/repo", true, false, true),
            "副 window は選ばない"
        );
        assert!(
            !wants_auto_select(&state, "/repo", false, true, true),
            "session 復元が優先"
        );
        assert!(
            !wants_auto_select(&state, "/repo", false, false, false),
            "動いている lane が無い"
        );
        let selected = SidebarState {
            active_lane_address: Some("vp/lane/lead".into()),
            ..Default::default()
        };
        assert!(!wants_auto_select(&selected, "/repo", false, false, true));
    }

    #[test]
    fn auto_select_does_not_pull_the_user_out_of_devices() {
        let state = SidebarState {
            devices_active: true,
            ..Default::default()
        };
        assert!(!wants_auto_select(&state, "/repo", false, false, true));
    }
}

#[cfg(test)]
mod warmth_tests {
    use super::*;
    use std::collections::HashSet;

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn needs_you_onsets_count_only_new_needs_you_on_already_known_lanes() {
        let before = set(&["a"]);
        let after = set(&["a", "b", "c"]);
        // c は batch で初めて届いた lane（起動直後など）→ 発生と数えない
        let known = set(&["a", "b"]);
        assert_eq!(needs_you_onsets(&before, &after, &known), vec!["b"]);
        // 続いているだけなら発生ではない
        assert!(needs_you_onsets(&after, &after, &known).is_empty());
    }

    #[test]
    fn needs_you_lanes_include_flow_state_awaiting_user_and_wire_unread() {
        let mut state = crate::pane::SidebarState::default();
        let lane = |name: &str, flow: Option<&str>| -> crate::daemon_wire::LaneInfo {
            serde_json::from_value(serde_json::json!({
                "address": {"repo": "r", "name": name, "key": format!("r/lane/{name}")},
                "state": "running",
                "flow_state": flow,
            }))
            .expect("lane")
        };
        state.lanes_by_repo.insert(
            "/r".into(),
            vec![
                lane("lead", None),
                lane("asks", Some("awaiting_user")),
                lane("wired", None),
                lane("quiet", None),
            ],
        );
        state.awaiting_input.insert("r/lane/lead".into(), true);
        let wire: std::collections::HashMap<String, usize> =
            [("r/lane/wired".to_string(), 2)].into_iter().collect();
        let got = needs_you_lanes(&state, &wire);
        assert_eq!(got, set(&["r/lane/lead", "r/lane/asks", "r/lane/wired"]));
    }
}
