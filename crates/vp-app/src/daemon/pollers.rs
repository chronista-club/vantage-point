use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static SETTINGS_SAVE_GEN: AtomicU64 = AtomicU64::new(0);

pub(crate) fn current_settings_save_gen() -> u64 {
    SETTINGS_SAVE_GEN.load(Ordering::Acquire)
}

pub(crate) fn bump_settings_save_gen() -> u64 {
    SETTINGS_SAVE_GEN.fetch_add(1, Ordering::AcqRel) + 1
}

use crate::event_proxy::EventLoopProxy;

use crate::daemon::HealthProbe;
use crate::daemon::conn::{BOOT_CONTROL_WAIT, SharedDaemonConn};
use crate::daemon::control::DaemonControl;
use crate::daemon_wire::RepoInfo;
use crate::events::AppEvent;
use crate::pane::ActivitySnapshot;

/// spawn_blocking で global receiver を無期限 recv すると、Runtime::drop がその task を待って
/// ウィンドウ終了後も操作不能なプロセスが残るため callback を使う。
pub(crate) fn spawn_menu_event_pump(proxy: EventLoopProxy<AppEvent>) {
    muda::MenuEvent::set_event_handler(Some(move |ev: muda::MenuEvent| {
        if proxy.send_event(AppEvent::MenuClicked(ev.id)).is_err() {
            tracing::debug!("EventLoop 終了、menu event を破棄");
        }
    }));
}

pub(crate) fn resolve_active_repo_path(state: &crate::pane::SidebarState) -> Option<String> {
    let active = state.active_lane_address.as_deref()?;
    for proc in &state.processes {
        if let Some(lanes) = state.lanes_by_repo.get(&proc.path)
            && lanes.iter().any(|l| l.address.key() == active)
        {
            return Some(proc.path.clone());
        }
    }
    None
}

pub(crate) async fn fetch_repos(control: &DaemonControl) -> anyhow::Result<Vec<RepoInfo>> {
    control.list_repos().await
}

pub(crate) fn spawn_processes_fetch(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
    conn: SharedDaemonConn,
) {
    rt_handle.spawn(async move {
        let result = match conn.control_within(BOOT_CONTROL_WAIT).await {
            Ok(control) => fetch_repos(&control).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(processes) => {
                let _ = proxy.send_event(AppEvent::ReposLoaded(processes));
            }
            Err(e) => {
                tracing::warn!("daemon fetch 失敗 (daemon 未起動?): {}", e);
                let _ = proxy.send_event(AppEvent::ReposError(e.to_string()));
            }
        }
    });
}

pub(crate) fn spawn_sp_start(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
    repo_name: String,
    repo_path: String,
    conn: SharedDaemonConn,
) {
    rt_handle.spawn(async move {
        let started = match conn.control().await {
            Ok(control) => control.start_process(&repo_name).await,
            Err(e) => Err(e),
        };
        match started {
            Ok(()) => {
                tracing::info!(
                    "repo auto-spawn 要求成功: repo={} path={}",
                    repo_name,
                    repo_path
                );
                let _ = proxy;
            }
            Err(e) => {
                tracing::warn!(
                    "repo auto-spawn 失敗: repo={} path={}: {}",
                    repo_name,
                    repo_path,
                    e
                );
            }
        }
    });
}

/// daemon が後から online になった遷移で repo 一覧を取り直す（さもないと sidebar が空のまま残る）。
pub(crate) fn spawn_activity_poller(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
    conn: SharedDaemonConn,
) {
    rt_handle.spawn(async move {
        let health = HealthProbe::default();
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        let mut prev_online: Option<bool> = None;
        let mut prev_running: Option<usize> = None;
        let mut prev_registered: Option<usize> = None;
        loop {
            tick.tick().await;
            let poll_gen = current_settings_save_gen();
            let control = conn.control().await.ok();
            let snap = collect_activity(&health, control.as_ref()).await;
            let became_online = matches!(prev_online, Some(false)) && snap.node_online;
            let running_changed = prev_running.is_some_and(|p| p != snap.running_repo_count);
            let registered_changed = prev_registered.is_some_and(|p| p != snap.repo_count);
            prev_online = Some(snap.node_online);
            prev_running = Some(snap.running_repo_count);
            prev_registered = Some(snap.repo_count);
            if proxy
                .send_event(AppEvent::ActivityUpdate {
                    snap: Box::new(snap.clone()),
                    poll_gen,
                })
                .is_err()
            {
                tracing::debug!("EventLoop 終了、activity poller も終了");
                break;
            }
            if (became_online || running_changed || registered_changed)
                && snap.node_online
                && let Some(control) = control.as_ref()
                && let Ok(repos) = fetch_repos(control).await
                && proxy.send_event(AppEvent::ReposLoaded(repos)).is_err()
            {
                break;
            }
        }
    });
}

pub(crate) async fn push_activity_now(proxy: &EventLoopProxy<AppEvent>, conn: &SharedDaemonConn) {
    let poll_gen = current_settings_save_gen();
    let control = conn.control().await.ok();
    let snap = collect_activity(&HealthProbe::default(), control.as_ref()).await;
    let _ = proxy.send_event(AppEvent::ActivityUpdate {
        snap: Box::new(snap),
        poll_gen,
    });
}

#[derive(Debug, Clone)]
pub struct ActionsPersistPayload {
    pub scope: Option<String>,
    pub import_legacy: Option<bool>,
    pub items: Vec<serde_json::Value>,
    pub removed: Vec<String>,
}

/// 打鍵ごとの書きを 400ms coalesce して daemon に流す。watch は途中の値を捨てるので、
/// `removed` は webview 側（`pendingRemovals`）が snapshot 到着まで毎回まるごと載せる。
pub(crate) fn spawn_actions_persist_writer(
    rt_handle: &tokio::runtime::Handle,
    mut rx: tokio::sync::watch::Receiver<Option<ActionsPersistPayload>>,
    conn: SharedDaemonConn,
) {
    rt_handle.spawn(async move {
        loop {
            if rx.changed().await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            let Some(payload) = rx.borrow_and_update().clone() else {
                continue;
            };
            match conn.control().await {
                Ok(control) => {
                    if let Err(e) = control
                        .save_actions(
                            payload.items,
                            payload.removed,
                            payload.scope,
                            payload.import_legacy,
                        )
                        .await
                    {
                        tracing::warn!("ACTIONS の永続化に失敗: {}", e);
                    }
                }
                Err(e) => tracing::warn!("ACTIONS の永続化: daemon 接続に失敗: {}", e),
            }
        }
    });
}

pub(crate) fn spawn_session_title_poller(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
) {
    rt_handle.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.tick().await;
        loop {
            tick.tick().await;
            if proxy.send_event(AppEvent::ResolveSessionTitles).is_err() {
                tracing::debug!("EventLoop 終了、session title poller も終了");
                break;
            }
        }
    });
}

async fn collect_activity(
    health: &HealthProbe,
    control: Option<&DaemonControl>,
) -> ActivitySnapshot {
    let mut snap = ActivitySnapshot::default();
    if let Ok(h) = health.daemon_health().await {
        snap.node_online = !h.status.is_empty();
        if !h.version.is_empty() {
            snap.daemon_version = Some(h.version);
        }
        if !h.started_at.is_empty() {
            snap.daemon_started_at = Some(h.started_at);
        }
        snap.hub = h.hub;
        snap.hub_nodes = h.hub_nodes;
        snap.world_path = h.world_path;
        snap.hub_auth = h.hub_auth;
        snap.auth_targets = h.auth_targets;
        snap.update_available = h.update_available;
        snap.latest_version = h.latest_version;
        snap.idle_timeout_minutes = h.idle_timeout_minutes;
        snap.new_pane = h.new_pane;
        snap.actions = h.actions;
        snap.actions_rev = h.actions_rev;
        snap.actions_atlases = h.actions_atlases;
        snap.actions_scope = h.actions_scope;
        snap.actions_sidebar_settings = h.actions_sidebar_settings;
        snap.actions_sidebar_error = h.actions_sidebar_error;
        snap.actions_error = h.actions_error;
        snap.actions_imported = h.actions_imported;
        snap.presence = h
            .processes
            .into_iter()
            .map(|p| (p.path, p.presence))
            .collect();
    }
    if let Some(control) = control {
        if let Ok(repos) = control.list_repos().await {
            snap.repo_count = repos.len();
        }
        if let Ok(procs) = control.list_processes().await {
            snap.running_repo_count = procs.len();
        }
    }
    snap
}
