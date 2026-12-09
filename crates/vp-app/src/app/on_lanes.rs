use crate::event_proxy::EventLoopProxy;

use super::boot::Boot;
use super::lane_view::{
    activate_lane, ensure_conversation_attach, forget_roster_push, header_lane_fields_changed,
    push_active_view, push_session_list, remember_roster_push, roster_push_needed,
    session_list_payload, term_sessions_of,
};
use super::state::UiState;
use crate::daemon::subscriptions::{spawn_canvas_subscription, spawn_lanes_subscription};
use crate::events::AppEvent;
use crate::lane::terminal::spawn_terminal_session;
use crate::pane::RepoPaneState;
use crate::webview::push_main;
use crate::webview::push_sidebar::{self, push_sidebar_state};

pub(super) fn repos_loaded(
    ui: &mut UiState,
    boot: &Boot,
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
            pane_state
        })
        .collect();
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
    push_sidebar_state(&boot.webview, &ui.sidebar_state);
}

/// World は repo 名簿へ入れず、health が知らせた runtime の購読だけを張る。
/// health と repos の到着順に依存せず、guard で一度だけ開始する。
pub(super) fn subscribe_world(ui: &mut UiState, boot: &Boot) {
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
    boot: &Boot,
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
    let first_active = lanes.iter().find(|l| l.pid.is_some());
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
    let removed_addrs: Vec<String> = ui
        .sidebar_state
        .lanes_by_repo
        .get(&path_key)
        .map(|prev| {
            let new_set: std::collections::HashSet<String> =
                lanes.iter().map(|l| l.address.key()).collect();
            prev.iter()
                .map(|l| l.address.key())
                .filter(|addr| !new_set.contains(addr))
                .collect()
        })
        .unwrap_or_default();
    for addr in &removed_addrs {
        tracing::info!("Lane removed (LanesLoaded diff): {}", addr);
        push_main::remove_lane(&boot.webview, addr);
        ui.sessions.terminal_sessions.remove(addr);
        // conversation session も対で停止する。remove しないと削除済 lane の購読 task が demand を立てたまま残る。
        ui.sessions.conversation_sessions.remove(addr);
    }
    // header field の変化は snapshot を差し替える前に判定しておく。
    let active_header_refresh = ui
        .sidebar_state
        .active_lane_address
        .as_deref()
        .and_then(|addr| {
            let prev = ui
                .sidebar_state
                .lanes_by_repo
                .get(&path_key)?
                .iter()
                .find(|l| l.address.key() == addr)?;
            let next = lanes.iter().find(|l| l.address.key() == addr)?;
            Some(header_lane_fields_changed(prev, next))
        })
        .unwrap_or(false);
    ui.sidebar_state.lanes_by_repo.insert(repo_path, lanes);
    ui.sidebar_state
        .lane_sub_state
        .insert(path_key.clone(), "ready".to_string());
    if let Some(lanes_for_proj) = ui.sidebar_state.lanes_by_repo.get(&path_key) {
        for lane in lanes_for_proj {
            // gate は lane の pid / root mode ではなく term session の有無。root が chat でも非 root の term が居うるので、lane ごと skip すると真っ黒になる。
            let terms = term_sessions_of(lane);
            if terms.is_empty() {
                continue;
            }
            let addr_str = lane.address.key();
            ui.guards.lane_respawn_triggered.remove(&addr_str);
            for (session, is_root) in terms {
                push_main::ensure_lane(&boot.webview, &addr_str, session, is_root);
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
            &boot.webview,
            &mut ui.guards.lane_respawn_triggered,
            &boot.rt_handle,
            respawn_proxy,
            &boot.daemon_conn,
        );
    } else {
        push_sidebar_state(&boot.webview, &ui.sidebar_state);
    }
    if active_header_refresh {
        push_active_view(&boot.webview, &ui.sidebar_state);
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
            if !roster_push_needed(&ui.guards.last_roster_push, &addr, &payload) {
                continue;
            }
            remember_roster_push(&mut ui.guards.last_roster_push, &addr, &payload);
            push_session_list(&boot.webview, &addr, &payload);
        }
    }
    for addr in &removed_addrs {
        forget_roster_push(&mut ui.guards.last_roster_push, addr);
    }
}

/// 何も選ばれていない時だけ、動いている先頭の lane を選ぶ。
/// ⚠️ Devices 中は選ばない — devices:select は active lane を消すので、「lane 未選択」だけで判定すると
/// Devices を開いている間に届いた lanes snapshot が lane を選び、Devices から勝手に追い出す。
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

pub(super) fn lanes_error(ui: &mut UiState, boot: &Boot, repo_path: String, message: String) {
    tracing::warn!(
        "AppEvent::LanesError: repo={} message={}",
        repo_path,
        message
    );
    ui.sidebar_state
        .lane_sub_state
        .insert(repo_path, "stalled".to_string());
    push_sidebar_state(&boot.webview, &ui.sidebar_state);
}

pub(super) fn lane_respawn_failed(ui: &mut UiState, _boot: &Boot, address: String) {
    if ui.guards.lane_respawn_triggered.remove(&address) {
        tracing::info!("auto-respawn guard 解除 (restart 失敗): {}", address);
    }
}

pub(super) fn repos_error(_ui: &mut UiState, boot: &Boot, msg: String) {
    push_sidebar::error(&boot.webview, &msg);
}

pub(super) fn sub_create_result(
    _ui: &mut UiState,
    boot: &Boot,
    repo_path: String,
    name: String,
    error: Option<String>,
) {
    push_sidebar::sub_create_result(&boot.webview, repo_path, name, error);
}

#[cfg(test)]
mod tests {
    use super::wants_auto_select;
    use crate::pane::SidebarState;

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

    /// devices:select は active lane を消すので、「lane 未選択」だけで判定すると Devices 中に届いた
    /// lanes snapshot（lane の変化ごとに来る）が先頭の lane を選び、Devices から勝手に追い出す。
    #[test]
    fn auto_select_does_not_pull_the_user_out_of_devices() {
        let state = SidebarState {
            devices_active: true,
            ..Default::default()
        };
        assert!(!wants_auto_select(&state, "/repo", false, false, true));
    }
}
