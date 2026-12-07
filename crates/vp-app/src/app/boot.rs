//! Application resources are shared; Boot owns exactly one native window and WebView.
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
    spawn_lane_inbox_poller, spawn_menu_event_pump, spawn_processes_fetch,
    spawn_session_title_poller,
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

/// Created once per GUI process, including when no windows are open (macOS).
pub(super) struct AppResources {
    pub(super) menu_ids: crate::menu::MenuIds,
    pub(super) open_devtools_item: muda::MenuItem,
    pub(super) reload_webview_item: muda::MenuItem,
    _menu: muda::Menu,
    /// 常駐トレイ（engine usage meter の表示先でもある — app に 1 つ）。
    pub(super) tray: Option<crate::tray::Tray>,
    /// engine usage meter: daemon から届いた最新の snapshot（新しく開く window の初期値に使う）。
    pub(super) usage: std::cell::RefCell<Option<crate::usage::UsageSnapshot>>,
    /// ログイン待ちの宛先と世代（app に 1 つ — 待てる席がプロセスに 1 つなのと対。
    /// `flows::auth::LOGIN`）。全 window の sidebar はこの写しを出す（新しく開く window の初期値にも使う）。
    pub(super) auth_in_flight: std::cell::RefCell<Option<crate::flows::auth::AuthInFlight>>,
    /// window を持たない（app 全体宛ての）proxy。ログイン待ちの phase と、成功後の activity
    /// 引き直しはこれで送る — 押した window の proxy だと、その window を閉じた時点で
    /// `Boot::drop` が close して通知が消え、残った window の「待機中」が解けなくなる。
    /// event loop が window へ振り分ける前に拾って全 window に配る（`app/mod.rs`）。
    pub(super) app_proxy: EventLoopProxy<AppEvent>,
    /// engine usage meter: 手動 Refresh の要求（値を進めると購読 session が daemon に `refresh` を上げる）。
    usage_refresh_tx: tokio::sync::watch::Sender<u64>,
    pub(super) daemon_conn: SharedDaemonConn,
    pub(super) rt_handle: tokio::runtime::Handle,
    pub(super) proxy: tao::event_loop::EventLoopProxy<RoutedEvent<AppEvent>>,
    /// LPD8 ピン（app 全体で 1 組、doc 81）。window ごとの `SessionState` には持たない。
    pub(super) midi_pins: std::cell::RefCell<crate::midi_pins::MidiPins>,
    _rt: tokio::runtime::Runtime,
    _log: crate::log_init::LogInitResult,
}

impl AppResources {
    /// engine usage meter の手動 Refresh（MachineStrip の「更新」/ tray の Refresh Usage）。
    /// daemon に繋がっていなければ黙って落ちる（繋ぎ直した daemon は自分で集め直す）。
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

    // VP-192: 旧 config/data パスからの冪等なデータ移行 (Settings/SessionState 読み込み前)
    vp_paths::migrate_legacy_paths();

    // ink（対話面, doc 52 §3）: 送信済み snapshot は ephemeral だが disk に残るので、起動時に
    // 7 日超を掃除する（「消し手のないファイルを作らない」— terminal replay disk leak の轍）。
    crate::webview::ink_snapshot::prune_old(Duration::from_secs(7 * 24 * 3600));

    // Windows taskbar の identity。 **window を作る前**に設定する必要がある
    // (既存 window の AUMID は後から変えられない)。 非 Windows は no-op。
    crate::icon::set_app_user_model_id();
    // Start Menu shortcut を用意・追従（Windows のみ、別 thread で非同期）。同じ AUMID を焼くので
    // shortcut から起動した window とピン留めが同一アプリとして結びつく。
    crate::icon::ensure_start_menu_shortcut();

    let event_loop = EventLoopBuilder::<RoutedEvent<AppEvent>>::with_user_event().build();

    // 根治: vp-app 共有 Tokio runtime (multi-thread)。
    //
    // tao の event_loop は macOS main thread を専有し、 closure 内には Tokio
    // runtime context が無いため、 bare `tokio::spawn` を呼ぶと
    // 「no reactor running」 panic で即死する (= 過去事故、 board 永続化 #456241e 等)。
    //
    // 全 async work はここで作る共有 runtime の `Handle::spawn` に乗せる。
    // closure / helper 関数には `rt_handle.clone()` を move-capture で配る。
    // `tokio::spawn` 直書きは `crates/vp-app/.clippy.toml` の
    // `disallowed-methods` で compile-time block。
    //
    // `_rt` は `run()` の戻りまで生存させる (= drop すると runtime が止まる)。
    let _rt = tokio::runtime::Runtime::new()?;
    let rt_handle = _rt.handle().clone();

    // VP-100 follow-up: 永続設定 + 1Password 風 開発者モード切替
    let settings = Settings::load();
    let initial_dev_mode = initial_developer_mode(&settings);
    tracing::info!("Settings: developer_mode = {} (initial)", initial_dev_mode);

    // メニューバー (View → Developer Mode / Open Developer Tools を含む) + トレイ
    let menu_handles = crate::menu::build_menu_bar(initial_dev_mode);
    let _menu = menu_handles.menu.clone();
    // macOS: NSApp に menu を attach、 accelerator (Cmd+N 等) を NSApplication menu hotkey 化。
    // これを呼ばないと MenuItem::new() の accelerator が NSResponder chain で発火しない。
    // 既存の PredefinedMenuItem (close_window/undo/copy 等) は muda 内部で auto-attach されるが、
    // user-defined MenuItem は明示の init_for_nsapp が要る。
    #[cfg(target_os = "macos")]
    {
        // muda 0.17: Menu::init_for_nsapp() でメニューバーに attach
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

    // muda の MenuEvent を main loop に橋渡しする pump を起動
    spawn_menu_event_pump(EventLoopProxy::new(event_loop.create_proxy(), None));

    // F1b (doc 27 §3.4.4): vp-app → Daemon :32000 の全 persistent session を 1 QUIC connection に
    // 集約する共有ハンドル。 manager task が connect/reconnect を一手に所有し、 各 session
    // (device/lanes/canvas/terminal) は `wait_client` で得た共有 client に open_channel する。
    // event loop closure が move capture するので、 closure 内の spawn は `daemon_conn.clone()` を渡す。
    let daemon_conn = spawn_daemon_conn_manager(&rt_handle, crate::daemon::default_daemon_port());

    // Terminal backend: daemon を auto-launch (down なら `vp` binary を spawn)。
    let node_url = std::env::var("VP_DAEMON_URL")
        .unwrap_or_else(|_| format!("http://127.0.0.1:{}", crate::daemon::default_daemon_port()));
    if let Err(e) = crate::daemon::launcher::ensure_daemon_ready(&node_url) {
        tracing::warn!(
            "daemon auto-launch 失敗 (continue with offline state): {}",
            e
        );
    }

    // engine usage meter: "daemon-usage" の購読は app に 1 本（tray が app に 1 つ）。window を持たない
    // proxy で送り、event loop が tray と全 window に振り分ける（`AppEvent::UsageUpdated`）。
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
    // フィードバック方向 (doc 49 LE-19): webview の場の状態 → daemon-device 上り event。
    // watch = latest-wins (webview が throttle 済みでも Rust 側で自然に coalesce)。
    // 送り手 = ipc_handler の "fleet:feedback" 分岐 / 受け手 = device session の sender task。
    let (fleet_feedback_tx, fleet_feedback_rx) =
        tokio::sync::watch::channel(serde_json::Value::Null);

    // ACTIONS の永続化 (doc 57 Phase 4)。同じく watch = latest-wins。
    // 送り手 = `handle_sidebar_ipc` の `actions:persist` 分岐 / 受け手 = 下の debounce task。
    let (actions_persist_tx, actions_persist_rx) =
        tokio::sync::watch::channel::<Option<ActionsPersistPayload>>(None);
    spawn_actions_persist_writer(&rt_handle, actions_persist_rx, daemon_conn.clone());

    // Stable session slot; no process is spawned for secondary windows.
    let is_primary = instance_index == 0;
    tracing::info!(
        "vp-app boot: instance_index={} (= {})",
        instance_index,
        if is_primary { "primary" } else { "secondary" }
    );

    // session file を WindowBuilder より前に load して、 window geometry (= 前回終了時の
    // position + size + monitor) を起動時に復元できるようにする。 per-instance 分離後は
    // **自分の instance file** (`session.json` / `session.<N>.json`) を読む。 `mut` で keep し、
    // 後段で active_lane_address / repos / currents_order 等の mutate + save にも使う。
    // 「開いている」印の即 save（次回 app 起動時の window 復元 signal）も `Persist::boot` が担う。
    let persist = Persist::boot(instance_index);

    // PR #458: invalid geometry (= MIN 未満 / NaN / Inf) は None に fallback。
    // per-instance 分離後は自分の file の geometry を使う。
    let restored_geometry = persist.session.window_geometry().cloned();

    // 最低サイズ + 起動時 size 強制矯正 — sidebar (固定 280px) 圧縮 bug の構造的防御。
    //
    // 1. `with_min_inner_size`: sidebar 幅 (280) + 余裕ある main 領域を構造的に確保する OS
    //    レベル下限 (NSWindow.setMinSize)。 手動 drag による narrow 化を防ぐ。
    // 2. 起動時 clamp: macOS state restoration は `applicationDidFinishLaunching` 後の
    //    async phase で `restorableState` を frame に反映するため、 build 直後の同期
    //    `inner_size()` チェックは race する (#428 Moody Blues Issue #1 で発覚)。
    //    EventLoop が走り始めた**最初の Resized event** (= restoration 適用後) で
    //    min 未満を検出して `set_inner_size(DEFAULT)` で force-resize する経路に移行。
    //    詳細は event loop の Resized handler 側コメント。
    // 3. window geometry 復元: `persist.session.window_geometry` Some なら前回の size +
    //    position を apply (= 個別位置)。 None なら default。 monitor 復元は EventLoop
    //    走り始め後に `available_monitors()` で確認、 disconnect されてれば primary 内に clamp。
    let mut builder = WindowBuilder::new()
        .with_title("Vantage Point")
        .with_min_inner_size(LogicalSize::new(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT));
    // window icon (Windows: titlebar + taskbar / Linux: WM)。 Windows は exe に焼いた icon
    // resource が主役だが、 window 単位の icon を明示しておくと起動経路によらず確実に出る。
    // mac は dock icon (icon::set_app_icon) が担当で window icon の概念が無いため素通り。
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

    // 表示モード復元 (doc 30 §6.1): windowed 座標で build した後、 保存が Fullscreen なら全画面化する。
    // windowed frame を base に残すことで全画面解除時に元の窓サイズへ戻せる。 monitor 精密指定は
    // EventLoop 走行後の `available_monitors()` race を避け、 current monitor (= 復元位置の display) で
    // 全画面化する (`Borderless(None)`)。 monitor 相対の厳密復元は doc 30 §6.2 の将来課題。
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

    // WebView 統合 (step 3a): sidebar + main を 1 WebView (1 DOM, CSS flex) に統合。
    // sidebar.bundle.js は vp-asset://app/sidebar.bundle.js の外部 script として load される
    // (doc 48 Phase 1 で inline → 外部化。#sidebar-root に mount)。
    // 旧 2 WebView (cross-WebView IPC bridge で keyboard を 2 往復させていた) を廃し、
    // sidebar↔main の event / state が同一 DOM 内で直接流れる。
    let sidebar_ipc_proxy = proxy.clone();
    let ipc_proxy = proxy.clone();
    // DevTools は compile 時 always 有効。menu の「Open Developer Tools」から
    // `webview.open_devtools()` を呼ぶかで runtime 制御 (本番ビルドでも切替可)。
    // echo probe trigger (Unison 北極星 step 2/3): VP_UNISON_ECHO_CERT が set なら
    // webview load 前に cert を global へ注入する。 entry.tsx が load 時に検出して
    // window.vpUnisonEcho を auto-run し、 結果は console bridge 経由で app.kdl.log に出る
    // (= agent が DevTools なしで round-trip を観測する経路)。 未 set なら空 script で no-op。
    let echo_init = std::env::var("VP_UNISON_ECHO_CERT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|cert| {
            format!(
                "window.__VP_ECHO_CERT__ = {};",
                serde_json::to_string(&cert).unwrap_or_else(|_| "\"\"".into())
            )
        })
        .unwrap_or_default();
    // Editor Link (doc 86): webview の editor-host が daemon の `/link` に面として繋ぐための URL
    // （自分が使う daemon の port — brew 32000 / dev 32100）と面の id (`vp-app#<instance>`) を、
    // bundle の読み込み前に `window.__VP_LINK__` へ置く。読み手は webview `editor/link-config.ts`。
    let init_script = format!(
        "{echo_init}{}",
        crate::webview::editor_bridge::link_init_script(
            crate::daemon::default_daemon_port(),
            instance_index,
        )
    );
    let asset_runtime = rt_handle.clone();
    let webview = WebViewBuilder::new()
        // 統合 origin fix: with_html (about:blank = 不透明オリジン) だと localStorage が
        // SecurityError を throw し sidebar bundle が boot 中に落ちる。custom protocol で
        // 実オリジン (vp-asset://app) を与え、MAIN_AREA_HTML を app/index.html として配信する。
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
            // 統合 ipc dispatch: t 値で明示分岐 (sidebar tag と main tag は disjoint)。
            // main tag (terminal / pane 系) → terminal、 それ以外 (sidebar IpcEnvelope:
            // repo: / lane: 系) → SidebarIpc。 terminal の fall-through に頼らない。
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

    // 起動直後の bounds 明示同期 — 「下部が空く」 bug の構造的 fix。
    // WebView の初期 `with_bounds` は DEFAULT_WINDOW_HEIGHT (800) 固定なので、 復元 geometry が
    // DEFAULT より大きい (= 前回 window を縦に広げていた) 場合、 起動後に `WindowEvent::Resized`
    // が発火しない限り content が 800px のまま下部が黒く空く。 macOS は `with_inner_size` で
    // born した window に初回 Resized を出さないことがあるため、 ここで実 inner_size に
    // 明示同期して初回 paint から content view を全面に張る (Resized handler と idempotent)。
    update_pane_bounds(&webview, window.inner_size(), window.scale_factor());

    // Each window receives device events and sends its own fleet feedback over the shared connection.
    spawn_device_subscription(
        &rt_handle,
        proxy.clone(),
        daemon_conn.clone(),
        fleet_feedback_rx,
    );

    // b-7: 登録 repo 一覧の変化（並び順 / rename / enabled）を daemon-repo channel の push で受け、
    // 他 window の操作や CLI `vp repos reorder` を即時に反映する（doc 60 §8、doc 61 §5）。
    spawn_repos_subscription(&rt_handle, proxy.clone(), daemon_conn.clone());

    // daemon から repo list を非同期 fetch (起動初回)
    spawn_processes_fetch(&rt_handle, proxy.clone(), daemon_conn.clone());
    // VP-95: Activity widget の定期更新 (5s 間隔)
    spawn_activity_poller(&rt_handle, proxy.clone(), daemon_conn.clone());
    // VP-143: cc session display name (custom-title) の 5s 周期 resolve
    spawn_session_title_poller(&rt_handle, proxy.clone());
    // VP-147 PR-P2-3: per-Lane mailbox inbox 状況の 5s 周期 resolve (sidebar message icon 用 signal)
    spawn_lane_inbox_poller(&rt_handle, proxy.clone());

    let mut ui = UiState::new(
        settings,
        persist,
        initial_dev_mode,
        restored_geometry.as_ref().map(|g| (g.width, g.height)),
    );
    // engine usage meter: 後から開いた window も、届き済みの snapshot から始める（次の push を待たない）。
    ui.sidebar_state.engine_usage = app.usage.borrow().clone();
    // ログイン待ちも同じ: 待機中に開いた window でも「キャンセル」から始める。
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
        fleet_feedback_tx,
        instance_index,
        app,
    };
    Ok((boot, ui))
}
