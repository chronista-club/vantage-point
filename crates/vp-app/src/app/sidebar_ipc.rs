use crate::daemon::pollers::ActionsPersistPayload;
use crate::pane::SidebarState;
use crate::session_state::SessionState;

#[derive(Debug, Default)]
pub(crate) struct SidebarIpcOutcome {
    pub(crate) actions_refresh_request: Option<String>,
    pub(crate) local_urls_request: Option<crate::generated::sidebar_ipc::LocalUrlsRequest>,
    pub(crate) changed: bool,
    pub(crate) active_changed: bool,
    pub(crate) activate_lane: Option<String>,
    pub(crate) repo_spawn_request: Option<(String, String)>,
    pub(crate) add_sub_request: Option<(String, String, Option<String>, Option<String>)>,
    pub(crate) list_stands_request: Option<String>,
    pub(crate) delete_lane_request: Option<(String, String)>,
    pub(crate) restart_lane_request: Option<(String, String, bool)>,
    pub(crate) new_root_request: Option<(String, String)>,
    pub(crate) set_origin_request: Option<(String, String)>,
    pub(crate) reorder_lanes_request: Option<(String, Vec<String>)>,
    pub(crate) restart_process_request: Option<(String, String)>,
    pub(crate) stop_process_request: Option<(String, String)>,
    pub(crate) delete_repo_request: Option<(String, String)>,
    /// `(repo_path, atlas)`。atlas の意味は [`crate::pane::RepoPaneState::atlas`]。
    pub(crate) set_atlas_request: Option<(String, Option<String>)>,
    pub(crate) reorder_request: Option<Vec<String>>,
    pub(crate) repo_spawn_release: Option<String>,
    pub(crate) conversation_reattach: bool,
    pub(crate) set_active_lane_request: Option<(String, String)>,
    pub(crate) wire_fetch_request: Option<String>,
    pub(crate) wire_ack_request: Option<(String, String)>,
    pub(crate) update_apply_request: Option<String>,
    pub(crate) update_check_request: bool,
    pub(crate) usage_refresh_request: bool,
    /// ⚠️ identity は 1 つでも token は宛先ごと（Auth0 の aud claim）なので、bool ではなく宛先を運ぶ。
    pub(crate) auth_login_request: Option<String>,
    /// ⚠️ この arm は changed を立てない。DOM は user 入力で最新なので、撃ち返すと編集中の行に古い値が入って caret が揺れる。
    pub(crate) actions_persist_request: Option<ActionsPersistPayload>,
    pub(crate) auth_logout_request: Option<String>,
    pub(crate) auth_cancel_request: bool,
    pub(crate) settings_fetch_request: bool,
    pub(crate) settings_save_request: Option<crate::generated::sidebar_ipc::SettingsSave>,
    pub(crate) settings_pick_repo_root_request: bool,
    pub(crate) session_save: bool,
    pub(crate) midi_settings_save: Option<serde_json::Value>,
    pub(crate) daemon_restart_request: bool,
}

pub(crate) fn handle_sidebar_ipc(
    msg: &str,
    state: &mut SidebarState,
    session: &mut SessionState,
) -> SidebarIpcOutcome {
    use crate::generated::sidebar_ipc::IpcEnvelope;

    let mut out = SidebarIpcOutcome::default();
    let envelope: IpcEnvelope = match serde_json::from_str(msg) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("sidebar IPC のデシリアライズ失敗: {} (msg={})", e, msg);
            return out;
        }
    };

    match envelope {
        IpcEnvelope::MidiNavigation(m) => {
            if m.settings.len() <= 16_384
                && let Ok(settings) = serde_json::from_str::<serde_json::Value>(&m.settings)
                && settings.is_object()
            {
                out.midi_settings_save = Some(settings);
            }
        }
        IpcEnvelope::ProcessToggle(m) => {
            // controlled accordion なので次の状態を push し返す。
            // 条件の stopped は RepoStatus の文字列と一致させること（ずれると auto-spawn が発火しない）。
            if let Some(p) = state.processes.iter_mut().find(|p| p.path == m.path) {
                let new_state = m.expanded;
                if p.expanded != new_state {
                    p.expanded = new_state;
                    out.changed = true;
                    tracing::debug!("process:toggle {} → expanded={}", m.path, p.expanded);
                    session.set_repo_expanded(m.path.clone(), new_state);
                    out.session_save = true;
                    out.conversation_reattach = true;
                }
                if new_state && p.state.as_deref() == Some("stopped") {
                    out.repo_spawn_request = Some((p.name.clone(), p.path.clone()));
                }
                // 閉じた = retry の意思。spawn 失敗の repo は running にならず dedup から外れないので、ここで外す。
                if !new_state {
                    out.repo_spawn_release = Some(p.path.clone());
                }
            }
        }
        IpcEnvelope::LaneDelete(m) => {
            if !m.path.is_empty() && !m.address.is_empty() {
                if state.active_lane_address.as_deref() == Some(m.address.as_str()) {
                    state.active_lane_address = None;
                    out.changed = true;
                    out.active_changed = true;
                }
                out.delete_lane_request = Some((m.path, m.address));
            }
        }
        IpcEnvelope::LaneRestart(m) => {
            if !m.path.is_empty() && !m.address.is_empty() {
                out.restart_lane_request = Some((m.path, m.address, m.fresh.unwrap_or(false)));
            }
        }
        IpcEnvelope::LaneNewRoot(m) => {
            if !m.path.is_empty() && !m.address.is_empty() {
                out.new_root_request = Some((m.path, m.address));
            }
        }
        IpcEnvelope::LaneSetOrigin(m) => {
            if !m.path.is_empty() && !m.address.is_empty() {
                out.set_origin_request = Some((m.path, m.address));
            }
        }
        IpcEnvelope::LaneReorder(m) => {
            if !m.path.is_empty() && !m.order.is_empty() {
                out.reorder_lanes_request = Some((m.path, m.order));
            }
        }
        IpcEnvelope::LaneAddSub(m) => {
            let branch = m.branch.filter(|s| !s.is_empty());
            let agent = m.agent.filter(|s| !s.is_empty());
            if !m.path.is_empty() && !m.name.is_empty() {
                out.add_sub_request = Some((m.path, m.name, branch, agent));
            }
        }
        IpcEnvelope::AgentsFetch(m) => {
            if !m.path.is_empty() {
                out.list_stands_request = Some(m.path);
            }
        }
        IpcEnvelope::DevicesSelect => {
            if state.devices_active {
                return out;
            }
            tracing::info!("devices:select");
            state.devices_active = true;
            state.active_lane_address = None;
            out.changed = true;
            out.active_changed = true;
        }
        IpcEnvelope::DevicesClose => {
            if !state.devices_active {
                return out;
            }
            tracing::info!("devices:close");
            state.devices_active = false;
            out.changed = true;
            out.active_changed = true;
        }
        IpcEnvelope::LaneSelect(m) => {
            if m.address.is_empty() {
                tracing::warn!("lane:select with empty address: {}", msg);
                return out;
            }
            let lanes_exist = state
                .lanes_by_repo
                .get(m.path.as_str())
                .map(|lanes| lanes.iter().any(|l| l.address.key() == m.address))
                .unwrap_or(false);
            if !lanes_exist {
                tracing::warn!(
                    "lane:select 対象 lane が見つからない: path={} address={}",
                    m.path,
                    m.address
                );
                return out;
            }
            tracing::info!("lane:select {} address={}", m.path, m.address);
            out.activate_lane = Some(m.address.clone());
            out.set_active_lane_request = Some((m.path.clone(), m.address.clone()));
        }
        IpcEnvelope::ProcessReorder(m) => {
            tracing::info!("process:reorder: {} entries", m.order.len());
            // changed は立てない（DOM 順は user 操作で既に変わっている。re-push で flash する）。
            session.currents_order = Some(m.order.clone());
            out.session_save = true;
            state.currents_order = Some(m.order.clone());
            out.reorder_request = Some(m.order);
        }
        IpcEnvelope::ProcessRestart(m) => {
            if m.path.is_empty() {
                tracing::warn!("process:restart with empty path: {}", msg);
                return out;
            }
            let repo_name = std::path::Path::new(&m.path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(m.path.as_str())
                .to_string();
            tracing::info!("process:restart {} (repo_name={})", m.path, repo_name);
            out.restart_process_request = Some((repo_name, m.path.clone()));
        }
        IpcEnvelope::ProcessStop(m) => {
            if m.path.is_empty() {
                tracing::warn!("process:stop with empty path: {}", msg);
                return out;
            }
            let repo_name = std::path::Path::new(&m.path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(m.path.as_str())
                .to_string();
            tracing::info!("process:stop {} (repo_name={})", m.path, repo_name);
            out.stop_process_request = Some((repo_name, m.path.clone()));
        }
        IpcEnvelope::RepoDelete(m) => {
            if m.path.is_empty() {
                tracing::warn!("repo:delete with empty path: {}", msg);
                return out;
            }
            let repo_name = std::path::Path::new(&m.path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(m.path.as_str())
                .to_string();
            tracing::info!("repo:delete {} (repo_name={})", m.path, repo_name);
            out.delete_repo_request = Some((repo_name, m.path));
        }
        IpcEnvelope::RepoSetAtlas(m) => {
            if m.path.is_empty() {
                tracing::warn!("repo:set_atlas with empty path: {}", msg);
                return out;
            }
            // daemon の確定（ReposLoaded）を待たずに手元の写しを先に変える（ATLASES ⇄ PROCs の移動を即時に）
            if let Some(p) = state.processes.iter_mut().find(|p| p.path == m.path) {
                p.atlas = m.atlas.clone();
                out.changed = true;
            }
            out.set_atlas_request = Some((m.path, m.atlas));
        }
        IpcEnvelope::RepoAdd => {
            tracing::debug!("sidebar IPC: picker 経路の message が handle_sidebar_ipc に到達");
        }
        IpcEnvelope::WireFetch(m) => {
            if !m.address.is_empty() {
                out.wire_fetch_request = Some(m.address);
            }
        }
        IpcEnvelope::WireAck(m) => {
            if !m.address.is_empty() && !m.message_id.is_empty() {
                out.wire_ack_request = Some((m.address, m.message_id));
            }
        }
        IpcEnvelope::UpdateCheck => {
            out.update_check_request = true;
        }
        IpcEnvelope::UsageRefresh => {
            out.usage_refresh_request = true;
        }
        IpcEnvelope::UpdateApply(m) => {
            if !m.version.is_empty() {
                out.update_apply_request = Some(m.version);
            }
        }
        IpcEnvelope::AuthLogin(m) => {
            out.auth_login_request = Some(m.target.unwrap_or_else(|| "hub".to_string()));
        }
        IpcEnvelope::AuthLogout(m) => {
            out.auth_logout_request = Some(m.target.unwrap_or_default());
        }
        IpcEnvelope::AuthCancel => {
            out.auth_cancel_request = true;
        }
        IpcEnvelope::SettingsFetch => {
            out.settings_fetch_request = true;
        }
        IpcEnvelope::SettingsSave(m) => {
            out.settings_save_request = Some(m);
        }
        IpcEnvelope::SettingsPickRepoRoot => {
            out.settings_pick_repo_root_request = true;
        }
        IpcEnvelope::DaemonRestart => {
            out.daemon_restart_request = true;
        }
        IpcEnvelope::LocalUrlsRequest(m) => {
            out.local_urls_request = Some(m);
        }
        IpcEnvelope::ActionsRefresh(m) => {
            out.actions_refresh_request = Some(m.req);
        }
        IpcEnvelope::ActionsPersist(m) => {
            out.actions_persist_request = Some(ActionsPersistPayload {
                scope: m.scope,
                import_legacy: m.import_legacy,
                items: m.items,
                removed: m.removed,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;
    use crate::pane::RepoPaneState;

    #[test]
    fn refresh_routes_one_request_without_changing_selection_or_writes() {
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = handle_sidebar_ipc(
            r#"{"t":"actions:refresh","req":"refresh-1"}"#,
            &mut state,
            &mut session,
        );
        assert_eq!(out.actions_refresh_request.as_deref(), Some("refresh-1"));
        assert!(out.actions_persist_request.is_none());
        assert!(!out.changed && !out.active_changed && !out.session_save);
    }

    #[test]
    fn local_urls_request_preserves_target_and_correlation_without_mutating_selection() {
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = super::handle_sidebar_ipc(
            r#"{"t":"local_urls:request","req":"url-1","path":"/repo","address":"vp/lane/demo","payload":{"action":"load"}}"#,
            &mut state,
            &mut session,
        );
        let request = out
            .local_urls_request
            .expect("local URL request must be routed");
        assert_eq!(request.path, "/repo");
        assert_eq!(request.address, "vp/lane/demo");
        assert_eq!(request.req, "url-1");
        assert!(!out.changed && !out.active_changed && !out.session_save);
    }

    fn apply(msg: &str, state: &mut SidebarState, session: &mut SessionState) -> SidebarIpcOutcome {
        let out = handle_sidebar_ipc(msg, state, session);
        if out.session_save {
            session.save();
        }
        out
    }

    fn repo(path: &str, expanded: bool, status: Option<&str>) -> RepoPaneState {
        let mut p = RepoPaneState::new(path, path.rsplit('/').next().unwrap_or(path));
        p.expanded = expanded;
        p.state = status.map(str::to_string);
        p
    }

    fn lane(repo: &str, name: &str) -> LaneInfo {
        serde_json::from_value(serde_json::json!({"address": {"repo": repo, "name": name}}))
            .expect("LaneInfo deserialize")
    }

    fn saved_session() -> Option<SessionState> {
        let p = SessionState::path(0).expect("state dir");
        let s = std::fs::read_to_string(p).ok()?;
        Some(serde_json::from_str(&s).expect("session json"))
    }

    const REPO: &str = "/w/vp";

    #[test]
    fn malformed_json_is_ignored() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = apply("{not json", &mut state, &mut session);
        assert!(!out.changed && !out.active_changed && out.activate_lane.is_none());
        assert!(state.processes.is_empty() && session.repos.is_empty());
    }

    #[test]
    fn process_toggle_expand_syncs_state_saves_session_and_reattaches() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        state.processes.push(repo(REPO, false, Some("running")));
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"process:toggle","path":"{REPO}","expanded":true}}"#),
            &mut state,
            &mut session,
        );
        assert!(state.processes[0].expanded);
        assert_eq!(session.repo_expanded(REPO), Some(true));
        assert_eq!(
            saved_session().expect("saved").repo_expanded(REPO),
            Some(true)
        );
        assert!(out.changed && !out.active_changed);
        assert!(out.conversation_reattach);
        assert_eq!(out.repo_spawn_request, None);
        assert_eq!(out.repo_spawn_release, None);
    }

    #[test]
    fn process_toggle_expand_of_stopped_repo_requests_spawn() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        state.processes.push(repo(REPO, false, Some("stopped")));
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"process:toggle","path":"{REPO}","expanded":true}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.repo_spawn_request,
            Some(("vp".to_string(), REPO.to_string()))
        );
        assert!(out.conversation_reattach);
    }

    #[test]
    fn process_toggle_without_change_does_not_save_but_still_requests_spawn() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        state.processes.push(repo(REPO, true, Some("stopped")));
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"process:toggle","path":"{REPO}","expanded":true}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(session.repo_expanded(REPO), None);
        assert!(saved_session().is_none(), "変化が無いのに save された");
        assert!(!out.conversation_reattach);
        assert_eq!(
            out.repo_spawn_request,
            Some(("vp".to_string(), REPO.to_string()))
        );
    }

    #[test]
    fn process_toggle_collapse_saves_and_releases_spawn_dedup() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        state.processes.push(repo(REPO, true, Some("stopped")));
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"process:toggle","path":"{REPO}","expanded":false}}"#),
            &mut state,
            &mut session,
        );
        assert!(!state.processes[0].expanded);
        assert_eq!(
            saved_session().expect("saved").repo_expanded(REPO),
            Some(false)
        );
        assert!(out.conversation_reattach);
        assert_eq!(out.repo_spawn_request, None);
        assert_eq!(out.repo_spawn_release, Some(REPO.to_string()));
    }

    #[test]
    fn process_toggle_collapse_without_change_still_releases_spawn_dedup() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        state.processes.push(repo(REPO, false, Some("stopped")));
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"process:toggle","path":"{REPO}","expanded":false}}"#),
            &mut state,
            &mut session,
        );
        assert!(saved_session().is_none());
        assert!(!out.conversation_reattach);
        assert_eq!(out.repo_spawn_release, Some(REPO.to_string()));
        assert_eq!(out.repo_spawn_request, None);
    }

    #[test]
    fn process_toggle_unknown_path_is_noop() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        state.processes.push(repo(REPO, false, None));
        let mut session = SessionState::default();
        let out = apply(
            r#"{"t":"process:toggle","path":"/w/other","expanded":true}"#,
            &mut state,
            &mut session,
        );
        assert!(!state.processes[0].expanded);
        assert!(saved_session().is_none());
        assert!(!out.conversation_reattach && out.repo_spawn_request.is_none());
    }

    #[test]
    fn process_reorder_saves_session_updates_state_and_requests_daemon_persist() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = apply(
            r#"{"t":"process:reorder","order":["/w/b","/w/a"]}"#,
            &mut state,
            &mut session,
        );
        let order = vec!["/w/b".to_string(), "/w/a".to_string()];
        assert_eq!(session.currents_order, Some(order.clone()));
        assert_eq!(state.currents_order, Some(order.clone()));
        assert_eq!(
            saved_session().expect("saved").currents_order,
            Some(order.clone())
        );
        assert_eq!(out.reorder_request, Some(order));
        assert!(!out.changed);
    }

    #[test]
    fn lane_select_existing_lane_requests_activation_and_canonical_persist() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        state.lanes_by_repo.insert(
            REPO.to_string(),
            vec![lane("vp", "root"), lane("vp", "sub-a")],
        );
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"lane:select","path":"{REPO}","address":"vp/sub-a"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(out.activate_lane.as_deref(), Some("vp/sub-a"));
        assert_eq!(
            out.set_active_lane_request,
            Some((REPO.to_string(), "vp/sub-a".to_string()))
        );
        assert_eq!(state.active_lane_address, None);
        assert!(!out.changed && !out.active_changed);
    }

    #[test]
    fn lane_select_unknown_or_empty_address_is_noop() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        state
            .lanes_by_repo
            .insert(REPO.to_string(), vec![lane("vp", "root")]);
        let mut session = SessionState::default();
        for msg in [
            format!(r#"{{"t":"lane:select","path":"{REPO}","address":"vp/ghost"}}"#),
            r#"{"t":"lane:select","path":"/w/none","address":"vp/root"}"#.to_string(),
            format!(r#"{{"t":"lane:select","path":"{REPO}","address":""}}"#),
        ] {
            let out = apply(&msg, &mut state, &mut session);
            assert!(out.activate_lane.is_none(), "{msg}");
            assert!(out.set_active_lane_request.is_none(), "{msg}");
        }
    }

    #[test]
    fn lane_delete_of_active_lane_clears_active_and_requests_delete() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState {
            active_lane_address: Some("vp/sub-a".to_string()),
            ..Default::default()
        };
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"lane:delete","path":"{REPO}","address":"vp/sub-a"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(state.active_lane_address, None);
        assert!(out.changed && out.active_changed);
        assert_eq!(
            out.delete_lane_request,
            Some((REPO.to_string(), "vp/sub-a".to_string()))
        );
    }

    #[test]
    fn lane_delete_of_inactive_lane_only_requests() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState {
            active_lane_address: Some("vp/root".to_string()),
            ..Default::default()
        };
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"lane:delete","path":"{REPO}","address":"vp/sub-a"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(state.active_lane_address.as_deref(), Some("vp/root"));
        assert!(!out.changed && !out.active_changed);
        assert!(out.delete_lane_request.is_some());
        let out = apply(
            r#"{"t":"lane:delete","path":"","address":"vp/sub-a"}"#,
            &mut state,
            &mut session,
        );
        assert!(out.delete_lane_request.is_none());
    }

    #[test]
    fn devices_select_activates_devices_and_clears_lane_exclusively() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState {
            active_lane_address: Some("vp/root".to_string()),
            ..Default::default()
        };
        let mut session = SessionState::default();
        let out = apply(r#"{"t":"devices:select"}"#, &mut state, &mut session);
        assert!(state.devices_active);
        assert_eq!(state.active_lane_address, None);
        assert!(out.changed && out.active_changed);
        let out = apply(r#"{"t":"devices:select"}"#, &mut state, &mut session);
        assert!(!out.changed && !out.active_changed);
    }

    /// Lrail の Lanes / ✕ で Devices を抜ける時、戻る lane が無い（lane 0 件・消えた lane）場合の口。
    /// lane は選ばない — 選べる lane があれば webview は lane:select を送る（activate_lane が Devices を解く）。
    #[test]
    fn devices_close_releases_devices_without_picking_a_lane() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState {
            devices_active: true,
            ..Default::default()
        };
        let mut session = SessionState::default();
        let out = apply(r#"{"t":"devices:close"}"#, &mut state, &mut session);
        assert!(!state.devices_active);
        assert_eq!(state.active_lane_address, None);
        assert!(out.changed && out.active_changed);
        let out = apply(r#"{"t":"devices:close"}"#, &mut state, &mut session);
        assert!(!out.changed && !out.active_changed);
    }

    #[test]
    fn retired_stand_select_is_ignored() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = apply(
            r#"{"t":"stand:select","path":"","kind":"devices"}"#,
            &mut state,
            &mut session,
        );
        assert!(!out.changed);
        assert!(!state.devices_active);
    }

    #[test]
    fn lane_requests_do_not_touch_state() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"lane:restart","path":"{REPO}","address":"vp/root"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.restart_lane_request,
            Some((REPO.to_string(), "vp/root".to_string(), false))
        );
        let out = apply(
            &format!(r#"{{"t":"lane:restart","path":"{REPO}","address":"vp/root","fresh":true}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(out.restart_lane_request.map(|r| r.2), Some(true));

        let out = apply(
            &format!(r#"{{"t":"lane:new_root","path":"{REPO}","address":"vp/root"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.new_root_request,
            Some((REPO.to_string(), "vp/root".to_string()))
        );

        let out = apply(
            &format!(r#"{{"t":"lane:set_origin","path":"{REPO}","address":"vp/sub-a"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.set_origin_request,
            Some((REPO.to_string(), "vp/sub-a".to_string()))
        );
        assert!(state.origin_by_repo.is_empty());
        let out = apply(
            &format!(r#"{{"t":"lane:reorder","path":"{REPO}","order":["vp/sub-a","vp/root"]}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.reorder_lanes_request,
            Some((
                REPO.to_string(),
                vec!["vp/sub-a".to_string(), "vp/root".to_string()]
            ))
        );
        let out = apply(
            &format!(r#"{{"t":"lane:reorder","path":"{REPO}","order":[]}}"#),
            &mut state,
            &mut session,
        );
        assert!(out.reorder_lanes_request.is_none());

        assert!(!out.changed && state.active_lane_address.is_none() && session.repos.is_empty());
    }

    #[test]
    fn lane_add_sub_folds_empty_branch_and_agent_to_none() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = apply(
            &format!(
                r#"{{"t":"lane:add_sub","path":"{REPO}","name":"feat","branch":"","agent":""}}"#
            ),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.add_sub_request,
            Some((REPO.to_string(), "feat".to_string(), None, None))
        );
        let out = apply(
            &format!(
                r#"{{"t":"lane:add_sub","path":"{REPO}","name":"feat","branch":"b","agent":"codex"}}"#
            ),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.add_sub_request,
            Some((
                REPO.to_string(),
                "feat".to_string(),
                Some("b".to_string()),
                Some("codex".to_string())
            ))
        );
        let out = apply(
            &format!(r#"{{"t":"lane:add_sub","path":"{REPO}","name":""}}"#),
            &mut state,
            &mut session,
        );
        assert!(out.add_sub_request.is_none());
        let out = apply(
            &format!(r#"{{"t":"agents:fetch","path":"{REPO}"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(out.list_stands_request.as_deref(), Some(REPO));
    }

    #[test]
    fn repo_set_atlas_updates_local_copy_and_requests_daemon_write() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        state.processes.push(repo(REPO, false, Some("running")));

        let out = apply(
            &format!(r#"{{"t":"repo:set_atlas","path":"{REPO}","atlas":"vantage-point"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(state.processes[0].atlas.as_deref(), Some("vantage-point"));
        assert!(out.changed);
        assert_eq!(
            out.set_atlas_request,
            Some((REPO.to_string(), Some("vantage-point".to_string())))
        );

        // 解除（""）と、`.vp.kdl` へ戻す（省略）は別物として運ぶ
        let out = apply(
            &format!(r#"{{"t":"repo:set_atlas","path":"{REPO}","atlas":""}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(state.processes[0].atlas.as_deref(), Some(""));
        assert_eq!(
            out.set_atlas_request,
            Some((REPO.to_string(), Some(String::new())))
        );
        let out = apply(
            &format!(r#"{{"t":"repo:set_atlas","path":"{REPO}"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(state.processes[0].atlas, None);
        assert_eq!(out.set_atlas_request, Some((REPO.to_string(), None)));

        let out = apply(
            r#"{"t":"repo:set_atlas","path":""}"#,
            &mut state,
            &mut session,
        );
        assert!(out.set_atlas_request.is_none(), "空 path は捨てる");
    }

    #[test]
    fn process_and_repo_requests_use_leaf_name() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"process:restart","path":"{REPO}"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.restart_process_request,
            Some(("vp".to_string(), REPO.to_string()))
        );
        let out = apply(
            &format!(r#"{{"t":"process:stop","path":"{REPO}"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.stop_process_request,
            Some(("vp".to_string(), REPO.to_string()))
        );
        let out = apply(
            &format!(r#"{{"t":"repo:delete","path":"{REPO}"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.delete_repo_request,
            Some(("vp".to_string(), REPO.to_string()))
        );
        for t in ["process:restart", "process:stop", "repo:delete"] {
            let out = apply(
                &format!(r#"{{"t":"{t}","path":""}}"#),
                &mut state,
                &mut session,
            );
            assert!(
                out.restart_process_request.is_none()
                    && out.stop_process_request.is_none()
                    && out.delete_repo_request.is_none(),
                "{t} with empty path"
            );
        }
        let out = apply(r#"{"t":"repo:add"}"#, &mut state, &mut session);
        assert!(!out.changed && out.repo_spawn_request.is_none());
    }

    #[test]
    fn manual_update_check_never_requests_apply_or_restart() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = apply(r#"{"t":"update:check"}"#, &mut state, &mut session);
        assert!(out.update_check_request);
        assert!(out.update_apply_request.is_none());
        assert!(!out.daemon_restart_request);
    }

    #[test]
    fn usage_refresh_requests_only_a_refresh() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = apply(r#"{"t":"usage:refresh"}"#, &mut state, &mut session);
        assert!(out.usage_refresh_request);
        assert!(
            !out.changed,
            "sidebar state は変えない（結果は daemon の push で届く）"
        );
        assert!(!out.update_check_request && !out.daemon_restart_request);
    }

    #[test]
    fn effect_only_arms_map_to_outcome_fields() {
        let _env = crate::test_env::state_dir();
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = apply(
            &format!(r#"{{"t":"wire:fetch","path":"{REPO}","address":"vp/root"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(out.wire_fetch_request.as_deref(), Some("vp/root"));
        let out = apply(
            &format!(r#"{{"t":"wire:ack","path":"{REPO}","address":"vp/root","message_id":"m1"}}"#),
            &mut state,
            &mut session,
        );
        assert_eq!(
            out.wire_ack_request,
            Some(("vp/root".to_string(), "m1".to_string()))
        );
        let out = apply(
            &format!(r#"{{"t":"wire:ack","path":"{REPO}","address":"vp/root","message_id":""}}"#),
            &mut state,
            &mut session,
        );
        assert!(out.wire_ack_request.is_none());

        let out = apply(
            r#"{"t":"update:apply","version":"0.68.0"}"#,
            &mut state,
            &mut session,
        );
        assert_eq!(out.update_apply_request.as_deref(), Some("0.68.0"));
        let out = apply(
            r#"{"t":"update:apply","version":""}"#,
            &mut state,
            &mut session,
        );
        assert!(out.update_apply_request.is_none());

        let out = apply(r#"{"t":"auth:login"}"#, &mut state, &mut session);
        assert_eq!(out.auth_login_request.as_deref(), Some("hub"));
        let out = apply(
            r#"{"t":"auth:login","target":"creo"}"#,
            &mut state,
            &mut session,
        );
        assert_eq!(out.auth_login_request.as_deref(), Some("creo"));
        let out = apply(r#"{"t":"auth:logout"}"#, &mut state, &mut session);
        assert_eq!(out.auth_logout_request.as_deref(), Some(""));
        let out = apply(r#"{"t":"auth:cancel"}"#, &mut state, &mut session);
        assert!(out.auth_cancel_request);
        assert!(out.auth_login_request.is_none() && out.auth_logout_request.is_none());

        let out = apply(r#"{"t":"settings:fetch"}"#, &mut state, &mut session);
        assert!(out.settings_fetch_request);
        let out = apply(
            r#"{"t":"settings:save","developer_mode":true}"#,
            &mut state,
            &mut session,
        );
        let save = out.settings_save_request.expect("settings_save");
        assert_eq!(save.developer_mode, Some(true));
        assert_eq!(
            save.log_level, None,
            "None の field は不変（変えた分だけ送る契約）"
        );
        let out = apply(
            r#"{"t":"settings:save","new_pane_hidden":[{"engine":"codex","mode":"gui"}],"quick_pane":"none"}"#,
            &mut state,
            &mut session,
        );
        let save = out.settings_save_request.expect("settings_save new_pane");
        assert_eq!(
            save.new_pane_hidden,
            Some(serde_json::json!([{ "engine": "codex", "mode": "gui" }]))
        );
        assert_eq!(save.quick_pane, Some(serde_json::json!("none")));
        let out = apply(
            r#"{"t":"settings:pick_repo_root"}"#,
            &mut state,
            &mut session,
        );
        assert!(out.settings_pick_repo_root_request);
        let out = apply(r#"{"t":"daemon:restart"}"#, &mut state, &mut session);
        assert!(out.daemon_restart_request);

        let out = apply(
            r#"{"t":"actions:persist","items":[{"id":"a"}],"removed":["b"]}"#,
            &mut state,
            &mut session,
        );
        let payload = out.actions_persist_request.expect("actions_persist");
        assert_eq!(payload.items.len(), 1);
        assert_eq!(payload.removed, vec!["b".to_string()]);
        assert!(!out.changed);

        assert!(state.active_lane_address.is_none() && session.repos.is_empty());
    }
}

#[cfg(test)]
mod midi_persistence_tests {
    use super::*;
    #[test]
    fn saves_pins_without_activating_a_lane() {
        let settings = serde_json::json!({"slots":[null,null,null,null],"colors":["#112233","#112233","#112233","#112233"]});
        let msg = serde_json::json!({"t":"midi:navigation","settings":settings.to_string()});
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = handle_sidebar_ipc(&msg.to_string(), &mut state, &mut session);
        assert!(!out.changed && !out.active_changed && out.activate_lane.is_none());
        assert_eq!(out.midi_settings_save, Some(settings));
        assert!(!out.session_save);
        assert!(
            serde_json::to_value(&session)
                .unwrap()
                .get("midi_navigation")
                .is_none()
        );
    }

    #[test]
    fn rejected_settings_are_neither_saved_nor_pushed() {
        let msg = serde_json::json!({"t":"midi:navigation","settings":"[1,2]"});
        let mut state = SidebarState::default();
        let mut session = SessionState::default();
        let out = handle_sidebar_ipc(&msg.to_string(), &mut state, &mut session);
        assert!(!out.session_save && out.midi_settings_save.is_none());
    }
}
