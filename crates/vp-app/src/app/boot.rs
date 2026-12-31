use std::rc::Rc;

use super::initial_developer_mode;
use super::persist::Persist;
use super::state::UiState;
use crate::daemon::conn::{SharedDaemonConn, spawn_daemon_conn_manager};
use crate::daemon::pollers::{
    ActionsPersistPayload, spawn_actions_persist_writer, spawn_activity_poller,
    spawn_menu_event_pump, spawn_processes_fetch, spawn_session_title_poller,
};
use crate::daemon::subscriptions::{
    spawn_device_subscription, spawn_repos_subscription, spawn_usage_subscription,
};
use crate::event_proxy::{EventLoopProxy, RoutedEvent, WindowId};
use crate::events::AppEvent;
use crate::settings::Settings;

/// Dedicated OS thread owning the multi-thread Tokio runtime so GPUI's main thread never blocks
/// and never executes bare `tokio::spawn`.
pub(crate) struct TokioThread {
    pub(crate) handle: tokio::runtime::Handle,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl TokioThread {
    pub(crate) fn spawn() -> anyhow::Result<Self> {
        let (handle_tx, handle_rx) =
            std::sync::mpsc::sync_channel::<anyhow::Result<tokio::runtime::Handle>>(1);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let join = std::thread::Builder::new()
            .name("vp-tokio-rt".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => {
                        let _ = handle_tx.send(Ok(rt.handle().clone()));
                        rt.block_on(async move {
                            let _ = shutdown_rx.await;
                        });
                        rt.shutdown_timeout(std::time::Duration::from_millis(250));
                    }
                    Err(e) => {
                        let _ = handle_tx
                            .send(Err(anyhow::anyhow!("Tokio runtime creation failed: {e}")));
                    }
                }
            })?;

        let handle = handle_rx
            .recv()
            .map_err(|e| anyhow::anyhow!("Tokio runtime thread exited early: {e}"))??;

        Ok(Self {
            handle,
            shutdown_tx: Some(shutdown_tx),
            join: Some(join),
        })
    }
}

impl Drop for TokioThread {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

pub(crate) struct AppRuntime {
    pub(crate) menu_ids: crate::menu::MenuIds,
    pub(crate) tray: Option<crate::tray::Tray>,
    pub(crate) usage: std::cell::RefCell<Option<crate::usage::UsageSnapshot>>,
    pub(crate) auth_in_flight: std::cell::RefCell<Option<crate::flows::auth::AuthInFlight>>,
    /// window を持たない app 宛ての proxy。
    pub(crate) app_proxy: EventLoopProxy<AppEvent>,
    pub(crate) event_tx: async_channel::Sender<RoutedEvent<AppEvent>>,
    usage_refresh_tx: tokio::sync::watch::Sender<u64>,
    pub(crate) daemon_conn: SharedDaemonConn,
    pub(crate) rt_handle: tokio::runtime::Handle,
    pub(crate) midi_pins: std::cell::RefCell<crate::midi_pins::MidiPins>,
    _tokio: TokioThread,
    _log: crate::log_init::LogInitResult,
}

impl AppRuntime {
    pub(crate) fn request_usage_refresh(&self) {
        self.usage_refresh_tx
            .send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// Per-window runtime resources owned by `VpShell` on the GPUI main thread.
pub(crate) struct WindowRuntime {
    pub(crate) window_id: WindowId,
    pub(crate) proxy: EventLoopProxy<AppEvent>,
    pub(crate) fleet_feedback_tx: tokio::sync::watch::Sender<serde_json::Value>,
    pub(crate) actions_persist_tx: tokio::sync::watch::Sender<Option<ActionsPersistPayload>>,
    pub(crate) settings_rpc_tx:
        tokio::sync::mpsc::UnboundedSender<super::on_sidebar::SettingsRpcJob>,
    pub(crate) instance_index: usize,
    app: Rc<AppRuntime>,
}

impl WindowRuntime {
    pub(crate) fn app(&self) -> &AppRuntime {
        &self.app
    }

    /// daemon にも tray にもつながない window。
    #[cfg(test)]
    pub(crate) fn offline_for_test() -> Self {
        let (event_tx, _) = async_channel::unbounded();
        let tokio = TokioThread::spawn().expect("tokio thread");
        let nowhere = std::path::Path::new("/nonexistent");
        let window_id = WindowId(1);
        Self {
            window_id,
            proxy: EventLoopProxy::from_sender(event_tx.clone(), Some(window_id)),
            fleet_feedback_tx: tokio::sync::watch::channel(serde_json::Value::Null).0,
            actions_persist_tx: tokio::sync::watch::channel(None).0,
            settings_rpc_tx: tokio::sync::mpsc::unbounded_channel().0,
            instance_index: 0,
            app: Rc::new(AppRuntime {
                menu_ids: crate::menu::MenuIds::new(),
                tray: None,
                usage: Default::default(),
                auth_in_flight: Default::default(),
                app_proxy: EventLoopProxy::from_sender(event_tx.clone(), None),
                event_tx,
                usage_refresh_tx: tokio::sync::watch::channel(0).0,
                daemon_conn: SharedDaemonConn::disconnected_for_test(),
                rt_handle: tokio.handle.clone(),
                midi_pins: crate::midi_pins::MidiPins::load_in(nowhere).into(),
                _tokio: tokio,
                _log: crate::log_init::LogInitResult {
                    log_dir: nowhere.into(),
                },
            }),
        }
    }
}

impl std::ops::Deref for WindowRuntime {
    type Target = AppRuntime;
    fn deref(&self) -> &Self::Target {
        &self.app
    }
}

impl Drop for WindowRuntime {
    fn drop(&mut self) {
        self.proxy.close();
    }
}

pub(crate) fn boot() -> anyhow::Result<(
    Rc<AppRuntime>,
    async_channel::Receiver<RoutedEvent<AppEvent>>,
)> {
    let _log = crate::log_init::init_tracing();

    vp_paths::migrate_legacy_paths();

    // Windows taskbar の identity。 **window を作る前**に設定する必要がある
    // (既存 window の AUMID は後から変えられない)。 非 Windows は no-op。
    crate::icon::set_app_user_model_id();
    crate::icon::ensure_start_menu_shortcut();

    let (event_tx, event_rx) = async_channel::unbounded::<RoutedEvent<AppEvent>>();
    let tokio = TokioThread::spawn()?;
    let rt_handle = tokio.handle.clone();

    let settings = Settings::load();
    let initial_dev_mode = initial_developer_mode(&settings);
    tracing::info!("Settings: developer_mode = {} (initial)", initial_dev_mode);

    let menu_ids = crate::menu::MenuIds::new();
    let tray = match crate::tray::build_tray(&menu_ids) {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::warn!("トレイ初期化失敗 (無効化): {}", e);
            None
        }
    };

    let app_proxy = EventLoopProxy::from_sender(event_tx.clone(), None);
    spawn_menu_event_pump(app_proxy.clone());

    let daemon_conn = spawn_daemon_conn_manager(&rt_handle, crate::daemon::default_daemon_port());

    let node_url = std::env::var("VP_DAEMON_URL")
        .unwrap_or_else(|_| format!("http://127.0.0.1:{}", crate::daemon::default_daemon_port()));
    rt_handle.spawn_blocking(move || {
        if let Err(e) = crate::daemon::launcher::ensure_daemon_ready(&node_url) {
            tracing::warn!(
                "daemon auto-launch 失敗 (continue with offline state): {}",
                e
            );
        }
    });

    let (usage_refresh_tx, usage_refresh_rx) = tokio::sync::watch::channel(0u64);
    spawn_usage_subscription(
        &rt_handle,
        EventLoopProxy::from_sender(event_tx.clone(), None),
        daemon_conn.clone(),
        usage_refresh_rx,
    );

    let midi_pins = crate::midi_pins::MidiPins::load();
    crate::midi_pins::spawn_watcher(&rt_handle, app_proxy.clone());

    let app = Rc::new(AppRuntime {
        menu_ids,
        tray,
        usage: std::cell::RefCell::new(None),
        auth_in_flight: std::cell::RefCell::new(None),
        app_proxy,
        event_tx,
        usage_refresh_tx,
        daemon_conn,
        rt_handle,
        midi_pins: std::cell::RefCell::new(midi_pins),
        _tokio: tokio,
        _log,
    });
    Ok((app, event_rx))
}

pub(crate) fn open_window(
    app: Rc<AppRuntime>,
    instance_index: usize,
) -> anyhow::Result<(WindowRuntime, UiState)> {
    let settings = Settings::load();
    let initial_dev_mode = initial_developer_mode(&settings);
    let rt_handle = app.rt_handle.clone();
    let daemon_conn = app.daemon_conn.clone();
    let (fleet_feedback_tx, fleet_feedback_rx) =
        tokio::sync::watch::channel(serde_json::Value::Null);

    let (actions_persist_tx, actions_persist_rx) =
        tokio::sync::watch::channel::<Option<ActionsPersistPayload>>(None);
    spawn_actions_persist_writer(&rt_handle, actions_persist_rx, daemon_conn.clone());

    let is_primary = instance_index == 0;
    tracing::info!(
        "vp-app GPUI boot: instance_index={} (= {})",
        instance_index,
        if is_primary { "primary" } else { "secondary" }
    );

    let persist = Persist::boot(instance_index);
    let restored_geometry = persist.session.window_geometry().cloned();

    let window_id = WindowId(instance_index as u64 + 1);
    let proxy = EventLoopProxy::from_sender(app.event_tx.clone(), Some(window_id));

    spawn_device_subscription(
        &rt_handle,
        proxy.clone(),
        daemon_conn.clone(),
        fleet_feedback_rx,
    );
    spawn_repos_subscription(&rt_handle, proxy.clone(), daemon_conn.clone());
    spawn_processes_fetch(&rt_handle, proxy.clone(), daemon_conn.clone());
    spawn_activity_poller(&rt_handle, proxy.clone(), daemon_conn.clone());
    spawn_session_title_poller(&rt_handle, proxy.clone());
    let settings_rpc_tx = super::on_sidebar::spawn_settings_rpc_worker(
        &rt_handle,
        proxy.clone(),
        daemon_conn.clone(),
    );

    let mut ui = UiState::new(
        settings,
        persist,
        initial_dev_mode,
        restored_geometry.as_ref().map(|g| (g.width, g.height)),
    );
    ui.sidebar_state.engine_usage = app.usage.borrow().clone();
    ui.auth_in_flight = app
        .auth_in_flight
        .borrow()
        .as_ref()
        .map(|f| f.target.clone());
    ui.sidebar_state.activity.auth_in_flight = ui.auth_in_flight.clone();

    let runtime = WindowRuntime {
        window_id,
        proxy,
        actions_persist_tx,
        settings_rpc_tx,
        fleet_feedback_tx,
        instance_index,
        app,
    };
    Ok((runtime, ui))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokio_thread_runs_async_work_and_shuts_down_cleanly() {
        let rt = TokioThread::spawn().expect("spawn tokio thread");
        let value = rt.handle.block_on(async { 40 + 2 });
        assert_eq!(value, 42);
        drop(rt);
    }
}
