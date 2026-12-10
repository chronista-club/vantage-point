use std::{rc::Rc, time::Duration};

use tao::dpi::LogicalSize;
use tao::event_loop::{EventLoop, EventLoopBuilder, EventLoopWindowTarget};
use tao::window::WindowBuilder;
use wry::{
    Rect, WebView, WebViewBuilder, dpi::LogicalPosition, dpi::LogicalSize as WryLogicalSize,
};

use super::persist::Persist;
use super::state::UiState;
use super::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MAIN_VIEW_ASSETS, MIN_WINDOW_HEIGHT,
    MIN_WINDOW_WIDTH, initial_developer_mode, update_pane_bounds,
};
use crate::daemon::conn::{SharedDaemonConn, spawn_daemon_conn_manager};
use crate::daemon::pollers::{
    ActionsPersistPayload, spawn_actions_persist_writer, spawn_activity_poller,
    spawn_menu_event_pump, spawn_processes_fetch, spawn_session_title_poller,
};
use crate::daemon::subscriptions::{
    spawn_device_subscription, spawn_repos_subscription, spawn_usage_subscription,
};
use crate::events::AppEvent;
use crate::settings::Settings;
use crate::webview::editor_bridge::fleet_feedback_payload;
use crate::webview::ipc_route::is_main_ipc_tag;
use crate::webview::terminal_ipc;

use crate::event_proxy::{EventLoopProxy, RoutedEvent};

pub(super) struct AppResources {
    pub(super) menu_ids: crate::menu::MenuIds,
    pub(super) open_devtools_item: muda::MenuItem,
    pub(super) reload_webview_item: muda::MenuItem,
    _menu: muda::Menu,
    pub(super) tray: Option<crate::tray::Tray>,
    pub(super) usage: std::cell::RefCell<Option<crate::usage::UsageSnapshot>>,
    pub(super) auth_in_flight: std::cell::RefCell<Option<crate::flows::auth::AuthInFlight>>,
    /// window を持たない app 宛ての proxy。押した window の proxy だと、その window を閉じた時点で通知が消え、残った window の待機中が解けなくなる。
    pub(super) app_proxy: EventLoopProxy<AppEvent>,
    usage_refresh_tx: tokio::sync::watch::Sender<u64>,
    pub(super) daemon_conn: SharedDaemonConn,
    pub(super) rt_handle: tokio::runtime::Handle,
    pub(super) proxy: tao::event_loop::EventLoopProxy<RoutedEvent<AppEvent>>,
    pub(super) midi_pins: std::cell::RefCell<crate::midi_pins::MidiPins>,
    _rt: tokio::runtime::Runtime,
    _log: crate::log_init::LogInitResult,
}

impl AppResources {
    pub(super) fn request_usage_refresh(&self) {
        self.usage_refresh_tx
            .send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// Per-window resources. WebView drops before its native parent window.
pub(super) struct Boot {
    pub(super) webview: WebView,
    pub(super) window: tao::window::Window,
    pub(super) proxy: EventLoopProxy<AppEvent>,
    pub(super) fleet_feedback_tx: tokio::sync::watch::Sender<serde_json::Value>,
    pub(super) actions_persist_tx: tokio::sync::watch::Sender<Option<ActionsPersistPayload>>,
    pub(super) settings_rpc_tx:
        tokio::sync::mpsc::UnboundedSender<super::on_sidebar::SettingsRpcJob>,
    pub(super) instance_index: usize,
    app: Rc<AppResources>,
}

impl std::ops::Deref for Boot {
    type Target = AppResources;
    fn deref(&self) -> &Self::Target {
        &self.app
    }
}

impl Drop for Boot {
    fn drop(&mut self) {
        self.proxy.close();
    }
}

pub(super) fn boot() -> anyhow::Result<(EventLoop<RoutedEvent<AppEvent>>, Rc<AppResources>)> {
    let _log = crate::log_init::init_tracing();

    vp_paths::migrate_legacy_paths();

    crate::webview::ink_snapshot::prune_old(Duration::from_secs(7 * 24 * 3600));

    // Windows taskbar の identity。 **window を作る前**に設定する必要がある
    // (既存 window の AUMID は後から変えられない)。 非 Windows は no-op。
    crate::icon::set_app_user_model_id();
    crate::icon::ensure_start_menu_shortcut();

    let event_loop = EventLoopBuilder::<RoutedEvent<AppEvent>>::with_user_event().build();

    // tao の event loop closure には Tokio runtime context が無く、bare tokio::spawn は no reactor running で panic する。
    // 全 async work はこの共有 runtime の Handle::spawn に乗せる（vp-app の clippy.toml で tokio::spawn を禁止）。_rt は run() の戻りまで生かす。
    let _rt = tokio::runtime::Runtime::new()?;
    let rt_handle = _rt.handle().clone();

    let settings = Settings::load();
    let initial_dev_mode = initial_developer_mode(&settings);
    tracing::info!("Settings: developer_mode = {} (initial)", initial_dev_mode);

    let menu_handles = crate::menu::build_menu_bar(initial_dev_mode);
    let _menu = menu_handles.menu.clone();
    // macOS: user-defined MenuItem の accelerator は init_for_nsapp で NSApp に attach しないと発火しない。
    #[cfg(target_os = "macos")]
    {
        menu_handles.menu.init_for_nsapp();
    }
    let open_devtools_item = menu_handles.open_devtools_item;
    let reload_webview_item = menu_handles.reload_webview_item;
    let menu_ids = menu_handles.ids;
    let tray = match crate::tray::build_tray(&menu_ids) {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::warn!("トレイ初期化失敗 (無効化): {}", e);
            None
        }
    };

    spawn_menu_event_pump(EventLoopProxy::new(event_loop.create_proxy(), None));

    let daemon_conn = spawn_daemon_conn_manager(&rt_handle, crate::daemon::default_daemon_port());

    let node_url = std::env::var("VP_DAEMON_URL")
        .unwrap_or_else(|_| format!("http://127.0.0.1:{}", crate::daemon::default_daemon_port()));
    if let Err(e) = crate::daemon::launcher::ensure_daemon_ready(&node_url) {
        tracing::warn!(
            "daemon auto-launch 失敗 (continue with offline state): {}",
            e
        );
    }

    let (usage_refresh_tx, usage_refresh_rx) = tokio::sync::watch::channel(0u64);
    spawn_usage_subscription(
        &rt_handle,
        EventLoopProxy::new(event_loop.create_proxy(), None),
        daemon_conn.clone(),
        usage_refresh_rx,
    );

    let proxy = event_loop.create_proxy();
    let app = Rc::new(AppResources {
        menu_ids,
        open_devtools_item,
        reload_webview_item,
        _menu,
        tray,
        usage: std::cell::RefCell::new(None),
        auth_in_flight: std::cell::RefCell::new(None),
        app_proxy: EventLoopProxy::new(event_loop.create_proxy(), None),
        usage_refresh_tx,
        daemon_conn,
        rt_handle,
        proxy,
        midi_pins: std::cell::RefCell::new(crate::midi_pins::MidiPins::load()),
        _rt,
        _log,
    });
    Ok((event_loop, app))
}

pub(super) fn open_window(
    event_loop: &EventLoopWindowTarget<RoutedEvent<AppEvent>>,
    app: Rc<AppResources>,
    instance_index: usize,
) -> anyhow::Result<(Boot, UiState)> {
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
        "vp-app boot: instance_index={} (= {})",
        instance_index,
        if is_primary { "primary" } else { "secondary" }
    );

    let persist = Persist::boot(instance_index);

    let restored_geometry = persist.session.window_geometry().cloned();

    // macOS state restoration は起動後の async phase で frame を変えるので、build 直後の inner_size() 確認は race する。
    // min 未満の矯正は最初の Resized event で行う。
    let mut builder = WindowBuilder::new()
        .with_title("Vantage Point")
        .with_min_inner_size(LogicalSize::new(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT));
    if let Some((rgba, w, h)) = crate::icon::icon_rgba(256)
        && let Ok(icon) = tao::window::Icon::from_rgba(rgba, w, h)
    {
        builder = builder.with_window_icon(Some(icon));
    }
    if let Some(geom) = &restored_geometry {
        builder = builder
            .with_inner_size(LogicalSize::new(geom.width, geom.height))
            .with_position(LogicalPosition::new(geom.x, geom.y));
    } else {
        builder = builder.with_inner_size(LogicalSize::new(
            DEFAULT_WINDOW_WIDTH,
            DEFAULT_WINDOW_HEIGHT,
        ));
    }
    let window = builder.build(event_loop)?;
    let proxy = EventLoopProxy::new(app.proxy.clone(), Some(window.id()));

    if restored_geometry
        .as_ref()
        .is_some_and(|g| g.display_mode == crate::session_state::DisplayMode::Fullscreen)
    {
        tracing::info!(
            "session restore [instance={}]: 全画面モードを復元",
            instance_index
        );
        window.set_fullscreen(Some(tao::window::Fullscreen::Borderless(None)));
    }

    let sidebar_ipc_proxy = proxy.clone();
    let ipc_proxy = proxy.clone();
    let init_script = crate::webview::editor_bridge::link_init_script(
        crate::daemon::default_daemon_port(),
        instance_index,
    );
    let asset_runtime = rt_handle.clone();
    let webview = WebViewBuilder::new()
        // with_html (about:blank = 不透明オリジン) だと localStorage が SecurityError を throw し sidebar bundle が落ちるので、custom protocol で実オリジンを与える。
        .with_asynchronous_custom_protocol("vp-asset".to_string(), move |id, request, responder| {
            // Gear I/O and SHA-256 must never block the native window event loop.
            let id = id.to_owned();
            asset_runtime.spawn_blocking(move || {
                responder.respond(crate::webview::assets::serve(
                    &id,
                    request,
                    MAIN_VIEW_ASSETS,
                ));
            });
        })
        .with_initialization_script(&init_script)
        .with_url("vp-asset://app/index.html")
        .with_bounds(Rect {
            position: LogicalPosition::new(0.0, 0.0).into(),
            size: WryLogicalSize::new(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT).into(),
        })
        .with_devtools(true)
        .with_ipc_handler(move |req| {
            let body = req.body();
            // Route through the event loop so inactive windows cannot overwrite hardware feedback.
            if let Some(fb) = fleet_feedback_payload(body) {
                let _ = sidebar_ipc_proxy.send_event(AppEvent::FleetFeedback(fb));
                return;
            }
            if is_main_ipc_tag(body) {
                terminal_ipc::handle_ipc_message(body, &ipc_proxy);
            } else {
                let _ = sidebar_ipc_proxy.send_event(AppEvent::SidebarIpc(body.to_string()));
            }
        })
        .with_focused(true)
        .build_as_child(&window)?;

    tracing::info!("メインウィンドウ作成 (sidebar + main を 1 WebView に統合)");

    // macOS は with_inner_size で作った window に初回 Resized を出さないことがあるため、WebView の bounds を実 inner_size に明示同期する。
    update_pane_bounds(&webview, window.inner_size(), window.scale_factor());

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

    let boot = Boot {
        webview,
        window,
        proxy,
        actions_persist_tx,
        settings_rpc_tx,
        fleet_feedback_tx,
        instance_index,
        app,
    };
    Ok((boot, ui))
}
