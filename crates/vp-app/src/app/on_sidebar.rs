use crate::event_proxy::EventLoopProxy;

use super::boot::Boot;
use super::developer_mode_env;
use super::lane_view::{activate_lane, ensure_conversation_attach, push_active_view};
use super::sidebar_ipc::handle_sidebar_ipc;
use super::state::UiState;
use crate::daemon::conn::daemon_repo_request;
use crate::daemon::pollers::{fetch_repos, spawn_sp_start};
use crate::daemon::wire::wire_fetch_payload;
use crate::events::AppEvent;
use crate::flows::repo_dialog::{
    resolve_default_repo_root, spawn_add_repo_picker, spawn_clone_repo, spawn_repo_root_picker,
};
use crate::pane::SidebarState;
use crate::settings::Settings;
use crate::webview::push_main;
use crate::webview::push_sidebar::{self, push_sidebar_state};

#[derive(Debug, Clone, Default)]
pub(super) struct DaemonSettings {
    log_level: Option<String>,
    idle_timeout_minutes: Option<i64>,
    default_agent: Option<String>,
    default_model: Option<String>,
    default_agent_takes_model: bool,
    new_pane: Option<serde_json::Value>,
    /// このスナップショットを取得した時点で daemon に反映済みだった WebView 側の操作番号。
    confirmed_seq: i64,
}

pub(super) fn reset_client_settings_seq(ui: &mut UiState) {
    ui.last_client_settings_seq = 0;
    if let Some(d) = ui.last_daemon_settings.as_mut() {
        d.confirmed_seq = 0;
    }
}

fn confirmed_daemon_seq(daemon: Option<&DaemonSettings>) -> i64 {
    daemon.map_or(0, |d| d.confirmed_seq)
}

#[derive(Debug)]
pub(super) struct SettingsRpcJob {
    pub(super) seq: u64,
    pub(super) client_seq: i64,
    pub(super) payload: Option<serde_json::Value>,
}

pub(super) async fn run_settings_rpc_worker<F, Fut>(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<SettingsRpcJob>,
    mut exec: F,
) where
    F: FnMut(SettingsRpcJob) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    while let Some(job) = rx.recv().await {
        exec(job).await;
    }
}

pub(super) fn spawn_settings_rpc_worker(
    rt_handle: &tokio::runtime::Handle,
    ev_proxy: EventLoopProxy<AppEvent>,
    conn: crate::daemon::conn::SharedDaemonConn,
) -> tokio::sync::mpsc::UnboundedSender<SettingsRpcJob> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<SettingsRpcJob>();
    rt_handle.spawn(run_settings_rpc_worker(rx, move |job| {
        let conn = conn.clone();
        let ev_proxy = ev_proxy.clone();
        async move {
            let fetched = match conn.control().await {
                Ok(control) => {
                    if let Some(p) = job.payload {
                        if let Err(e) = control.settings_set(p).await {
                            tracing::warn!("settings/set 失敗: {e}");
                        }
                        crate::daemon::pollers::bump_settings_save_gen();
                    }
                    control.settings_get().await.ok()
                }
                Err(e) => {
                    tracing::debug!("settings: daemon に接続できない: {e}");
                    None
                }
            };
            let _ = ev_proxy.send_event(AppEvent::SettingsDaemonFetched {
                seq: job.seq,
                client_seq: job.client_seq,
                fetched,
            });
        }
    }));
    tx
}

pub(super) fn settings_snapshot(
    settings: &Settings,
    sidebar_state: &SidebarState,
    dev_mode: bool,
    daemon: Option<&DaemonSettings>,
    seq: Option<i64>,
) -> crate::generated::sidebar_ipc::SettingsResult {
    crate::generated::sidebar_ipc::SettingsResult {
        developer_mode: dev_mode,
        developer_mode_locked: developer_mode_env().is_some(),
        default_repo_root: settings.default_repo_root.clone(),
        resolved_repo_root: resolve_default_repo_root(settings, sidebar_state)
            .map(|p| p.display().to_string()),
        daemon_reachable: daemon.is_some(),
        log_level: daemon.and_then(|d| d.log_level.clone()),
        idle_timeout_minutes: daemon.and_then(|d| d.idle_timeout_minutes),
        default_agent: daemon.and_then(|d| d.default_agent.clone()),
        default_model: daemon.and_then(|d| d.default_model.clone()),
        default_agent_takes_model: daemon.is_some_and(|d| d.default_agent_takes_model),
        new_pane: daemon.and_then(|d| d.new_pane.clone()),
        seq,
    }
}

pub(super) fn update_flow_phase(ui: &mut UiState, boot: &Boot, applying: bool) {
    ui.update_applying = applying;
    ui.sidebar_state.activity.update_applying = applying;
    push_sidebar_state(&boot.webview, &ui.sidebar_state);
}

pub(super) fn auth_flow_phase_all<K>(
    app: &super::boot::AppResources,
    windows: &mut std::collections::HashMap<K, (UiState, Boot)>,
    phase: crate::flows::auth::AuthPhase,
) {
    let current = app.auth_in_flight.borrow_mut().take();
    let next = crate::flows::auth::apply_auth_phase(current, phase);
    let target = next.as_ref().map(|f| f.target.clone());
    *app.auth_in_flight.borrow_mut() = next;
    for (ui, boot) in windows.values_mut() {
        if ui.auth_in_flight == target {
            continue;
        }
        ui.auth_in_flight = target.clone();
        ui.sidebar_state.activity.auth_in_flight = target.clone();
        push_sidebar_state(&boot.webview, &ui.sidebar_state);
    }
}

pub(super) fn settings_repo_root_picked(ui: &mut UiState, boot: &Boot, path: Option<String>) {
    if let Some(p) = path {
        ui.settings.default_repo_root = Some(p);
        if let Err(e) = ui.settings.save() {
            tracing::warn!("Settings 保存失敗: {e}");
        }
    }
    push_sidebar::settings_result(
        &boot.webview,
        settings_snapshot(
            &ui.settings,
            &ui.sidebar_state,
            ui.dev_mode,
            ui.last_daemon_settings.as_ref(),
            Some(confirmed_daemon_seq(ui.last_daemon_settings.as_ref())),
        ),
    );
}

fn should_apply_fetched_settings(seq: u64, latest_seq: u64) -> bool {
    seq >= latest_seq
}

pub(super) fn settings_daemon_fetched(
    ui: &mut UiState,
    boot: &Boot,
    seq: u64,
    client_seq: i64,
    fetched: Option<serde_json::Value>,
) {
    if !should_apply_fetched_settings(seq, ui.settings_seq) {
        return;
    }
    ui.last_daemon_settings = fetched.map(|v| {
        let text = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
        DaemonSettings {
            log_level: text("log_level"),
            idle_timeout_minutes: v.get("idle_timeout_minutes").and_then(|x| x.as_i64()),
            default_agent: text("default_agent"),
            default_model: text("default_model"),
            default_agent_takes_model: v
                .get("default_agent_takes_model")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            new_pane: v.get("new_pane").filter(|x| x.is_object()).cloned(),
            confirmed_seq: client_seq,
        }
    });
    // 保存した window の ⌘D・アイドル閾値を次の health poll（最大 5 秒）を待たずに切り替える。
    let mut activity_changed = false;
    if let Some(minutes) = ui
        .last_daemon_settings
        .as_ref()
        .and_then(|d| d.idle_timeout_minutes)
        .and_then(|m| u64::try_from(m).ok())
        .filter(|m| *m > 0)
        && ui.sidebar_state.activity.idle_timeout_minutes != minutes
    {
        ui.sidebar_state.activity.idle_timeout_minutes = minutes;
        activity_changed = true;
    }
    if let Some(prefs) = ui
        .last_daemon_settings
        .as_ref()
        .and_then(|d| d.new_pane.clone())
        .and_then(|v| serde_json::from_value::<crate::pane::NewPanePrefs>(v).ok())
        && ui.sidebar_state.activity.new_pane.as_ref() != Some(&prefs)
    {
        ui.sidebar_state.activity.new_pane = Some(prefs);
        activity_changed = true;
    }
    if activity_changed {
        push_sidebar_state(&boot.webview, &ui.sidebar_state);
    }
    push_sidebar::settings_result(
        &boot.webview,
        settings_snapshot(
            &ui.settings,
            &ui.sidebar_state,
            ui.dev_mode,
            ui.last_daemon_settings.as_ref(),
            Some(client_seq),
        ),
    );
}

pub(super) fn sidebar_ipc(
    ui: &mut UiState,
    boot: &Boot,
    proxy: &EventLoopProxy<AppEvent>,
    respawn_proxy: &EventLoopProxy<AppEvent>,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    msg: String,
) {
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&msg) {
        match parsed.get("t").and_then(|v| v.as_str()) {
            Some("repo:add") => {
                let initial_dir = resolve_default_repo_root(&ui.settings, &ui.sidebar_state);
                spawn_add_repo_picker(
                    async_action_proxy.clone(),
                    initial_dir,
                    boot.rt_handle.clone(),
                    boot.daemon_conn.clone(),
                );
                return;
            }
            Some("process:clone") => {
                let url = parsed
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if url.is_empty() {
                    tracing::warn!("process:clone with empty url");
                    return;
                }
                let target_override = parsed
                    .get("target_dir")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(std::path::PathBuf::from);
                let default_root = resolve_default_repo_root(&ui.settings, &ui.sidebar_state);
                spawn_clone_repo(
                    async_action_proxy.clone(),
                    url,
                    default_root,
                    target_override,
                    boot.rt_handle.clone(),
                    boot.daemon_conn.clone(),
                );
                return;
            }
            _ => {}
        }
    }
    let outcome = handle_sidebar_ipc(&msg, &mut ui.sidebar_state, &mut ui.persist.session);
    if let Some(request) = outcome.local_urls_request {
        super::on_local_urls::request(ui, boot, request);
    }
    if outcome.session_save {
        ui.persist.save();
    }
    if let Some(settings) = outcome.midi_settings_save {
        tracing::info!(
            window = ?boot.window.id(),
            slots = %settings.get("slots").unwrap_or(&serde_json::Value::Null),
            "midi:navigation save (slots in pin #1..#8 order)"
        );
        boot.midi_pins.borrow_mut().set(settings);
    }
    if let Some(addr) = outcome.activate_lane {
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
        ensure_conversation_attach(
            &addr,
            &ui.sidebar_state,
            &mut ui.sessions.conversation_sessions,
            &boot.rt_handle,
            async_action_proxy,
            &boot.daemon_conn,
        );
    } else {
        if outcome.changed {
            push_sidebar_state(&boot.webview, &ui.sidebar_state);
        }
        if outcome.active_changed {
            push_active_view(&boot.webview, &ui.sidebar_state);
        }
    }
    if let Some((name, path)) = outcome.repo_spawn_request {
        if ui.guards.repo_spawn_triggered.insert(path.clone()) {
            tracing::info!(
                "repo auto-spawn 要求 (accordion expand trigger): name={} path={}",
                name,
                path
            );
            spawn_sp_start(
                &boot.rt_handle,
                async_action_proxy.clone(),
                name,
                path,
                boot.daemon_conn.clone(),
            );
        } else {
            tracing::debug!("repo auto-spawn skip (既 trigger): {}", path);
        }
    }
    if let Some(path) = outcome.repo_spawn_release
        && ui.guards.repo_spawn_triggered.remove(&path)
    {
        tracing::info!(
            "repo auto-spawn dedup released (accordion collapse): {}",
            path
        );
    }
    if outcome.conversation_reattach {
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
    }
    if let Some((repo_name, repo_path)) = outcome.restart_process_request {
        let proxy = async_action_proxy.clone();
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let control = match conn.control().await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("restart_process: {}", e);
                    return;
                }
            };
            if let Err(e) = control.set_repo_enabled(&repo_path, true).await {
                tracing::warn!("set_repo_enabled(true) failed for {}: {}", repo_path, e);
            }
            match control.restart_process(&repo_name).await {
                Ok(()) => {
                    tracing::info!("restart_process OK: {}", repo_name);
                    if let Ok(repos) = fetch_repos(&control).await {
                        let _ = proxy.send_event(AppEvent::ReposLoaded(repos));
                    }
                }
                Err(e) => {
                    tracing::warn!("restart_process failed for {}: {}", repo_name, e);
                }
            }
        });
    }
    if let Some((repo_name, repo_path)) = outcome.stop_process_request {
        let proxy = async_action_proxy.clone();
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let control = match conn.control().await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("stop_process: {}", e);
                    return;
                }
            };
            // stop が成功してから enabled=false を永続する。stop は登録名、set_enabled は path で引くので、改名 repo で stop が落ちた時に disable だけ残さない。
            match control.stop_process(&repo_name).await {
                Ok(()) => {
                    tracing::info!("stop_process OK: {}", repo_name);
                    if let Err(e) = control.set_repo_enabled(&repo_path, false).await {
                        tracing::warn!("set_repo_enabled(false) failed for {}: {}", repo_path, e);
                    }
                    if let Ok(repos) = fetch_repos(&control).await {
                        let _ = proxy.send_event(AppEvent::ReposLoaded(repos));
                    }
                }
                Err(e) => {
                    tracing::warn!("stop_process failed for {}: {}", repo_name, e);
                }
            }
        });
    }
    // daemon の remove_repo は稼働中 repo があるとエラーになるため、stop → grace → remove と chain する。
    if let Some((repo_name, repo_path)) = outcome.delete_repo_request {
        let proxy = async_action_proxy.clone();
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let control = match conn.control().await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("delete_repo: {}", e);
                    return;
                }
            };
            match control.stop_process(&repo_name).await {
                Ok(()) => {
                    tracing::info!("delete: stop_process OK: {}", repo_name);
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                Err(e) => {
                    tracing::info!(
                        "delete: stop_process skipped for {} (continuing): {}",
                        repo_name,
                        e
                    );
                }
            }
            match control.remove_repo(&repo_path).await {
                Ok(()) => {
                    tracing::info!("remove_repo OK: {}", repo_path);
                    if let Ok(repos) = fetch_repos(&control).await {
                        let _ = proxy.send_event(AppEvent::ReposLoaded(repos));
                    }
                }
                Err(e) => {
                    tracing::warn!("remove_repo failed for {}: {}", repo_path, e);
                }
            }
        });
    }
    if let Some(order) = outcome.reorder_request {
        let proxy = async_action_proxy.clone();
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let control = match conn.control().await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("reorder_repos: {}", e);
                    return;
                }
            };
            match control.reorder_repos(order).await {
                Ok(()) => {
                    tracing::info!("reorder_repos OK");
                    if let Ok(repos) = fetch_repos(&control).await {
                        let _ = proxy.send_event(AppEvent::ReposLoaded(repos));
                    }
                }
                Err(e) => {
                    tracing::warn!("reorder_repos failed: {}", e);
                }
            }
        });
    }
    if let Some((repo_path, address)) = outcome.set_active_lane_request {
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let result = match conn.control().await {
                Ok(control) => control.set_active_lane(repo_path, address).await,
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                tracing::warn!("set_active_lane failed: {}", e);
            }
        });
    }
    if let Some((repo_path, address)) = outcome.delete_lane_request {
        push_main::remove_lane(&boot.webview, &address);
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let payload = serde_json::json!({ "address": &address });
            match daemon_repo_request(&conn, &repo_path, "lane_delete", payload).await {
                Ok(_) => {
                    tracing::info!("Lane deleted: repo={} address={}", repo_path, address);
                }
                Err(e) => {
                    tracing::warn!(
                        "lane_delete failed: repo={} address={}: {}",
                        repo_path,
                        address,
                        e
                    );
                }
            }
        });
    }
    if let Some((repo_path, address, fresh)) = outcome.restart_lane_request {
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let payload = serde_json::json!({ "address": &address, "fresh": fresh });
            match daemon_repo_request(&conn, &repo_path, "lane_restart", payload).await {
                Ok(_) => {
                    tracing::info!("Lane restarted: repo={} address={}", repo_path, address);
                }
                Err(e) => {
                    tracing::warn!(
                        "lane_restart failed: repo={} address={}: {}",
                        repo_path,
                        address,
                        e
                    );
                }
            }
        });
    }
    if let Some((repo_path, address)) = outcome.new_root_request {
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            match daemon_repo_request(
                &conn,
                &repo_path,
                "conversation_session_new_root",
                serde_json::json!({ "lane": &address }),
            )
            .await
            {
                Ok(res) => {
                    let session = res.get("session").and_then(serde_json::Value::as_u64);
                    tracing::info!(
                        "new root conversation: repo={repo_path} lane={address} session={session:?}"
                    );
                }
                Err(e) => tracing::warn!(
                    "conversation_session_new_root failed: repo={repo_path} lane={address}: {e}"
                ),
            }
        });
    }
    if let Some((repo_path, address)) = outcome.set_origin_request {
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let lane_name = address.rsplit('/').next().unwrap_or("").to_string();
            if lane_name.is_empty() {
                tracing::warn!("lane_origin_set: address から lane 名を取れない: {address}");
                return;
            }
            let payload = serde_json::json!({ "lane": lane_name });
            match daemon_repo_request(&conn, &repo_path, "lane_origin_set", payload).await {
                Ok(_) => tracing::info!("開発起点を変更: repo={} lane={}", repo_path, lane_name),
                Err(e) => tracing::warn!(
                    "lane_origin_set failed: repo={} lane={}: {}",
                    repo_path,
                    lane_name,
                    e
                ),
            }
        });
    }
    if let Some((repo_path, order)) = outcome.reorder_lanes_request {
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let names: Vec<String> = order
                .iter()
                .filter_map(|a| a.rsplit('/').next())
                .filter(|n| !n.is_empty())
                .map(|n| n.to_string())
                .collect();
            if names.is_empty() {
                tracing::warn!("lane_order_set: address 列から lane 名を取れない");
                return;
            }
            let payload = serde_json::json!({ "order": names });
            match daemon_repo_request(&conn, &repo_path, "lane_order_set", payload).await {
                Ok(_) => tracing::info!(
                    "lane の並び順を保存: repo={} count={}",
                    repo_path,
                    names.len()
                ),
                Err(e) => tracing::warn!("lane_order_set failed: repo={}: {}", repo_path, e),
            }
        });
    }
    if let Some((repo_path, name, branch, agent)) = outcome.add_sub_request {
        let proxy = async_action_proxy.clone();
        let name_clone = name.clone();
        let branch_clone = branch.clone();
        let stand_clone = agent.clone();
        let path_clone = repo_path.clone();
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let control = match conn.control().await {
                Ok(c) => c,
                Err(e) => {
                    let msg = e.to_string();
                    tracing::warn!("create_sub_lane: {}", msg);
                    let _ = proxy.send_event(AppEvent::SubCreateResult {
                        repo_path: path_clone,
                        name: name_clone,
                        error: Some(msg),
                    });
                    return;
                }
            };
            match control
                .create_sub_lane(
                    &path_clone,
                    &name_clone,
                    branch_clone.as_deref(),
                    stand_clone.as_deref(),
                )
                .await
            {
                Ok(()) => {
                    tracing::info!(
                        "Sub Lane created (daemon): repo={} name={} branch={:?}",
                        path_clone,
                        name_clone,
                        branch_clone
                    );
                    let _ = proxy.send_event(AppEvent::SubCreateResult {
                        repo_path: path_clone,
                        name: name_clone,
                        error: None,
                    });
                }
                Err(e) => {
                    let msg = format!("{}", e);
                    tracing::warn!(
                        "create_sub_lane failed: repo={} name={}: {}",
                        path_clone,
                        name_clone,
                        msg
                    );
                    let _ = proxy.send_event(AppEvent::SubCreateResult {
                        repo_path: path_clone,
                        name: name_clone,
                        error: Some(msg),
                    });
                }
            }
        });
    }

    if let Some(repo_path) = outcome.list_stands_request {
        let proxy = async_action_proxy.clone();
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let (agents, error) =
                match daemon_repo_request(&conn, &repo_path, "agents_list", serde_json::json!({}))
                    .await
                {
                    Ok(v) => {
                        let agents = v
                            .get("agents")
                            .and_then(|s| {
                                serde_json::from_value::<Vec<crate::daemon_wire::AgentInfo>>(
                                    s.clone(),
                                )
                                .ok()
                            })
                            .unwrap_or_default();
                        tracing::debug!("agents listed: repo={} count={}", repo_path, agents.len());
                        (agents, None)
                    }
                    Err(e) => {
                        tracing::warn!("agents_list failed: repo={}: {}", repo_path, e);
                        (Vec::new(), Some(e))
                    }
                };
            let _ = proxy.send_event(AppEvent::AgentsResult {
                repo_path,
                agents,
                error,
            });
        });
    }

    let wire_req = outcome
        .wire_ack_request
        .map(|(addr, id)| (addr, Some(id)))
        .or_else(|| outcome.wire_fetch_request.map(|a| (a, None)));
    if let Some((address, ack_id)) = wire_req {
        let proxy = async_action_proxy.clone();
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let payload = wire_fetch_payload(conn, address.clone(), ack_id).await;
            let _ = proxy.send_event(AppEvent::WireHistoryResult { address, payload });
        });
    }

    if outcome.usage_refresh_request {
        boot.request_usage_refresh();
    }
    if outcome.update_check_request {
        let proxy = proxy.clone();
        boot.rt_handle.spawn(async move {
            let result = crate::flows::update_check::check_now().await;
            let _ = proxy.send_event(AppEvent::UpdateCheckResult(result));
        });
    }
    if let Some(version) = outcome.update_apply_request {
        let phase_proxy = proxy.clone();
        crate::flows::update::spawn_update_flow(version, move |applying| {
            let _ = phase_proxy.send_event(AppEvent::UpdateFlowPhase(applying));
        });
    }

    let settings_saved = outcome.settings_save_request.is_some();
    let mut client_seq_override = None;
    let mut daemon_payload = serde_json::Map::new();
    if let Some(save) = outcome.settings_save_request {
        client_seq_override = save.seq;
        if let Some(dev) = save.developer_mode {
            ui.dev_mode = dev;
            boot.open_devtools_item.set_enabled(dev);
            boot.reload_webview_item.set_enabled(dev);
            ui.settings.developer_mode = Some(dev);
        }
        if let Some(root) = save.default_repo_root {
            let trimmed = root.trim();
            ui.settings.default_repo_root = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Err(e) = ui.settings.save() {
            tracing::warn!("Settings 保存失敗: {e}");
        }
        if let Some(level) = save.log_level {
            daemon_payload.insert("log_level".into(), serde_json::json!(level));
        }
        if let Some(minutes) = save.idle_timeout_minutes {
            daemon_payload.insert("idle_timeout_minutes".into(), serde_json::json!(minutes));
        }
        if let Some(agent) = save.default_agent {
            daemon_payload.insert("default_agent".into(), serde_json::json!(agent));
        }
        if let Some(model) = save.default_model {
            daemon_payload.insert("default_model".into(), serde_json::json!(model));
        }
        if let Some(order) = save.new_pane_order {
            daemon_payload.insert("new_pane_order".into(), order);
        }
        if let Some(hidden) = save.new_pane_hidden {
            daemon_payload.insert("new_pane_hidden".into(), hidden);
        }
        if let Some(quick) = save.quick_pane {
            daemon_payload.insert("quick_pane".into(), quick);
        }
    }
    if outcome.settings_pick_repo_root_request {
        let initial = resolve_default_repo_root(&ui.settings, &ui.sidebar_state);
        spawn_repo_root_picker(async_action_proxy.clone(), initial);
    }
    if outcome.settings_fetch_request || settings_saved {
        // 単一 mpsc worker へ受信順に投入し、daemon への settings/set と settings/get の実行順をクリック順に厳密固定する。
        ui.settings_seq += 1;
        let seq = ui.settings_seq;
        if let Some(cseq) = client_seq_override {
            ui.last_client_settings_seq = cseq;
        }
        let client_seq = ui.last_client_settings_seq;
        let payload =
            (!daemon_payload.is_empty()).then_some(serde_json::Value::Object(daemon_payload));
        if payload.is_some() {
            crate::daemon::pollers::bump_settings_save_gen();
        }
        let _ = boot.settings_rpc_tx.send(SettingsRpcJob {
            seq,
            client_seq,
            payload,
        });
    }
    if outcome.daemon_restart_request {
        crate::daemon::restart::spawn_daemon_restart();
    }
    if let Some(req) = outcome.actions_refresh_request {
        let conn = boot.daemon_conn.clone();
        let proxy = boot.proxy.clone();
        boot.rt_handle.spawn(async move {
            let result = async { conn.control().await?.refresh_actions().await }.await;
            let _ = proxy.send_event(AppEvent::ActionsRefreshResult(
                crate::generated::sidebar_ipc::ActionsRefreshResult {
                    req,
                    error: result.err().map(|e| e.to_string()),
                },
            ));
        });
    }
    if let Some(payload) = outcome.actions_persist_request {
        let _ = boot.actions_persist_tx.send(Some(payload));
    }
    // blocking pool 内で実行順が入れ替わっても最後に受けた意図だけ通るよう、event loop で受けた順の番号札を振る。
    if outcome.auth_cancel_request {
        let ticket = crate::flows::auth::next_ticket();
        let phase_proxy = boot.app_proxy.clone();
        boot.rt_handle.spawn_blocking(move || {
            crate::flows::auth::cancel_login_blocking(ticket, |phase| {
                let _ = phase_proxy.send_event(AppEvent::AuthFlowPhase(phase));
            });
        });
    }
    if outcome.auth_login_request.is_some() || outcome.auth_logout_request.is_some() {
        let ticket = crate::flows::auth::next_ticket();
        let login_target = outcome.auth_login_request.clone();
        let logout_target = outcome.auth_logout_request.clone();
        let conn = boot.daemon_conn.clone();
        let rt = boot.rt_handle.clone();
        // app 宛ての proxy で送る（押した window を閉じても、残った window の表示が解ける）。
        let phase_proxy = boot.app_proxy.clone();
        let after_proxy = boot.app_proxy.clone();
        boot.rt_handle.spawn(async move {
            let flow = rt.spawn_blocking(move || {
                let on_phase = |phase| {
                    let _ = phase_proxy.send_event(AppEvent::AuthFlowPhase(phase));
                };
                match login_target {
                    Some(t) => match crate::flows::auth::run_login_blocking(&t, ticket, on_phase) {
                        Some(generation) => (true, Some(generation)),
                        None => (false, None),
                    },
                    None => (
                        crate::flows::auth::run_logout_blocking(
                            logout_target.as_deref().unwrap_or(""),
                            ticket,
                            on_phase,
                        ),
                        None,
                    ),
                }
            });
            let (changed, generation) = match flow.await {
                Ok(result) => result,
                Err(e) => {
                    tracing::warn!("auth flow: blocking task が異常終了: {}", e);
                    (false, None)
                }
            };
            if changed {
                match conn.control().await {
                    Ok(control) => {
                        if let Err(e) = control.hub_reconnect().await {
                            tracing::warn!(
                                "auth flow: hub/reconnect 要求に失敗（次の自然な再接続で反映される）: {}",
                                e
                            );
                        }
                    }
                    Err(e) => tracing::warn!(
                        "auth flow: daemon 接続に失敗（hub/reconnect 未送信）: {}",
                        e
                    ),
                }
                crate::daemon::pollers::push_activity_now(&after_proxy, &conn).await;
            }
            // 待機中の解除は、引き直した activity を push した後に流す（行がキャンセルから直接ログアウトへ変わるように）。
            if let Some(generation) = generation {
                let _ = after_proxy.send_event(AppEvent::AuthFlowPhase(
                    crate::flows::auth::AuthPhase::ended(generation),
                ));
            }
        });
    }
}

#[cfg(test)]
mod settings_seq_tests {
    use super::{
        DaemonSettings, SettingsRpcJob, confirmed_daemon_seq, run_settings_rpc_worker,
        settings_snapshot, should_apply_fetched_settings,
    };
    use crate::pane::SidebarState;
    use crate::settings::Settings;

    #[test]
    fn older_settings_fetch_seq_is_rejected_when_newer_save_is_queued() {
        assert!(!should_apply_fetched_settings(2, 3));
        assert!(should_apply_fetched_settings(3, 3));
    }

    #[test]
    fn repo_root_picked_echoes_confirmed_daemon_seq_not_pending_enqueued_seq() {
        let settings = Settings {
            default_repo_root: Some("/picked/repos".into()),
            ..Default::default()
        };
        let sidebar = SidebarState::default();
        // 保存前の古いキャッシュ（confirmed_seq=0）に未完了の save seq=1 を付けて返さないこと。
        let cached = DaemonSettings {
            new_pane: Some(serde_json::json!({ "hidden": [] })),
            confirmed_seq: 0,
            ..Default::default()
        };
        let snap = settings_snapshot(
            &settings,
            &sidebar,
            false,
            Some(&cached),
            Some(confirmed_daemon_seq(Some(&cached))),
        );
        assert_eq!(snap.default_repo_root.as_deref(), Some("/picked/repos"));
        assert_eq!(snap.seq, Some(0));
    }

    #[tokio::test]
    async fn settings_rpc_worker_executes_jobs_in_strict_fifo_order() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for seq in 1..=16 {
            tx.send(SettingsRpcJob {
                seq,
                client_seq: seq as i64,
                payload: None,
            })
            .unwrap();
        }
        drop(tx);
        let executed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let executed_clone = executed.clone();
        run_settings_rpc_worker(rx, move |job| {
            let executed_clone = executed_clone.clone();
            async move {
                if job.seq % 2 == 1 {
                    tokio::task::yield_now().await;
                }
                executed_clone.lock().unwrap().push(job.seq);
            }
        })
        .await;
        assert_eq!(
            *executed.lock().unwrap(),
            (1..=16).collect::<Vec<u64>>(),
            "先頭ジョブが yield しても後続ジョブが追い越さず受信順（FIFO）で実行される"
        );
    }
}
