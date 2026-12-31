pub(crate) mod boot;
pub(crate) mod instance_guard;
pub(crate) mod lane_view;
pub(crate) mod midi_target;
pub(crate) mod on_board;
pub(crate) mod on_conversation;
pub(crate) mod on_lanes;
pub(crate) mod on_local_urls;
pub(crate) mod on_misc;
pub(crate) mod on_sidebar;
pub(crate) mod on_terminal;
pub(crate) mod on_voice;
pub(crate) mod on_window;
pub(crate) mod persist;
pub(crate) mod sidebar_ipc;
pub(crate) mod state;

use creo_ui_gpui::{CreoAppThemeExt, logical_px};
use gpui::{AppContext, Bounds, WindowBounds, WindowOptions, point, size};
use gpui_platform::application;

use crate::event_proxy::{RoutedEvent, WindowId};
use crate::events::AppEvent;
use crate::session_state::DisplayMode;
use crate::settings::Settings;

pub(crate) const DEFAULT_WINDOW_WIDTH: f64 = 1280.0;
pub(crate) const DEFAULT_WINDOW_HEIGHT: f64 = 840.0;

pub(crate) const MIN_WINDOW_WIDTH: f64 = 960.0;
pub(crate) const MIN_WINDOW_HEIGHT: f64 = 640.0;

pub(crate) const GPUI_READY_LOG: &str = "[vp-gpui] ready";

fn initial_developer_mode(settings: &Settings) -> bool {
    if let Some(b) = developer_mode_env() {
        return b;
    }
    if let Some(b) = settings.developer_mode {
        return b;
    }
    cfg!(debug_assertions)
}

pub(crate) fn developer_mode_env() -> Option<bool> {
    let v = std::env::var("VP_DEVELOPER_MODE").ok()?;
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchOutcome {
    Continue,
    Quit,
}

pub fn run() -> anyhow::Result<()> {
    // All legacy instance numbers contend for the same application lock.
    let Some(_instance_guard) = instance_guard::acquire(&vp_paths::vp_state_dir(), 0)? else {
        return Ok(());
    };

    let gear_shutdown_slot = crate::ui::rrail_inspector::new_gear_shutdown_slot();
    let exit_gear_slot = gear_shutdown_slot.clone();

    // macOS の `gpui_platform_macos` は `[GPUIApplication sharedApplication]` がプロセス内で
    // 最初に生成されることを前提とする（先に素の `NSApplication` が作られると `platform ivar
    // is missing` でパニックする）。AppKit に触れる初期化（tray / icon 等）を含む `boot::boot()`
    // と `boot::open_window()` は `application().run(...)` のコールバック内で実行する。
    application().run(move |cx| {
        let (runtime, ui, event_rx) = match boot::boot().and_then(|(app, event_rx)| {
            boot::open_window(app, 0).map(|(runtime, ui)| (runtime, ui, event_rx))
        }) {
            Ok(parts) => parts,
            Err(err) => {
                tracing::error!(%err, "failed to boot GPUI Vantage Point runtime");
                cx.quit();
                return;
            }
        };

        let restored_geom = ui.persist.session.window_geometry().cloned();
        let initial_theme = ui.persist.session.effective_theme_id(&ui.settings);

        cx.init_creo_ui();
        cx.set_creo_theme_id(initial_theme);
        crate::icon::set_app_icon();
        crate::ui::bind_shell_keys(cx);

        cx.on_window_closed(|cx, closed_id| {
            let remaining_active = cx
                .active_window()
                .map(|h| h.window_id())
                .filter(|&id| id != closed_id)
                .or_else(|| {
                    cx.windows()
                        .into_iter()
                        .map(|h| h.window_id())
                        .find(|&id| id != closed_id)
                });
            if cx.has_global::<creo_ui_gpui::CreoThemeGlobal>() {
                let fallback_changed = crate::ui::on_gpui_window_closed_theme_cleanup(
                    cx.global_mut::<creo_ui_gpui::CreoThemeGlobal>(),
                    closed_id,
                    remaining_active,
                );
                if fallback_changed
                    && let Some(rem_id) = remaining_active
                    && let Some(handle) = cx.windows().into_iter().find(|h| h.window_id() == rem_id)
                {
                    let _ = handle.update(cx, |_, win, _| win.refresh());
                }
            }
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let quit_gear_slot = gear_shutdown_slot.clone();
        cx.on_app_quit(move |cx| {
            let slot = quit_gear_slot.clone();
            cx.background_executor().spawn(async move {
                crate::ui::rrail_inspector::shutdown_gear_slot_blocking(&slot);
            })
        })
        .detach();

        let window_bounds = match restored_geom {
            Some(geom) => {
                let bounds = Bounds {
                    origin: point(logical_px(geom.x as f32), logical_px(geom.y as f32)),
                    size: size(
                        logical_px(geom.width.max(MIN_WINDOW_WIDTH) as f32),
                        logical_px(geom.height.max(MIN_WINDOW_HEIGHT) as f32),
                    ),
                };
                match geom.display_mode {
                    DisplayMode::Fullscreen => WindowBounds::Fullscreen(bounds),
                    DisplayMode::Windowed => WindowBounds::Windowed(bounds),
                }
            }
            None => WindowBounds::Windowed(Bounds::centered(
                None,
                size(
                    logical_px(DEFAULT_WINDOW_WIDTH as f32),
                    logical_px(DEFAULT_WINDOW_HEIGHT as f32),
                ),
                cx,
            )),
        };

        let options = WindowOptions {
            window_bounds: Some(window_bounds),
            window_min_size: Some(size(
                logical_px(MIN_WINDOW_WIDTH as f32),
                logical_px(MIN_WINDOW_HEIGHT as f32),
            )),
            titlebar: Some(crate::ui::titlebar::vp_titlebar_options()),
            focus: true,
            show: true,
            ..Default::default()
        };

        let shell_gear_slot = gear_shutdown_slot.clone();
        let open_task = cx.open_window(options, move |window, cx| {
            cx.new(|cx| crate::ui::VpShell::new(runtime, ui, event_rx, shell_gear_slot, window, cx))
        });
        cx.spawn(async move |cx| match open_task.await {
            Ok(_) => {
                tracing::info!("{GPUI_READY_LOG}");
            }
            Err(err) => {
                tracing::error!(%err, "failed to open GPUI Vantage Point window");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });

    // Guarantee synchronous LNX gear lease release before process exit even if `application().run`
    // exits immediately after the last window closes.
    crate::ui::rrail_inspector::shutdown_gear_slot_blocking(&exit_gear_slot);

    Ok(())
}

pub(crate) fn dispatch_routed_event(
    routed: RoutedEvent<AppEvent>,
    ui: &mut state::UiState,
    boot: &boot::WindowRuntime,
    midi_target: &mut midi_target::MidiTarget<WindowId>,
) -> DispatchOutcome {
    let RoutedEvent {
        window_id,
        event,
        scope,
    } = routed;

    if let AppEvent::UsageUpdated(snapshot) = event {
        on_misc::usage_updated(ui, boot, snapshot);
        return DispatchOutcome::Continue;
    }
    if let AppEvent::AuthFlowPhase(phase) = event {
        on_sidebar::auth_flow_phase(ui, boot, phase);
        return DispatchOutcome::Continue;
    }
    if let AppEvent::MenuClicked(ref id) = event {
        if boot
            .app()
            .tray
            .as_ref()
            .is_some_and(|tray| *id == tray.refresh_usage_id)
        {
            boot.request_usage_refresh();
            return DispatchOutcome::Continue;
        }
        if *id == boot.app().menu_ids.quit {
            return DispatchOutcome::Quit;
        }
        return DispatchOutcome::Continue;
    }
    if window_id.is_some() && !boot.proxy.accepts(scope) {
        return DispatchOutcome::Continue;
    }

    if let AppEvent::DeviceEvent { ref payload } = event
        && matches!(
            payload.get("kind").and_then(|v| v.as_str()),
            Some("control_event" | "script_action")
        )
        && !midi_target.accepts(boot.window_id)
    {
        return DispatchOutcome::Continue;
    }
    if matches!(event, AppEvent::FleetFeedback(_)) && !midi_target.accepts(boot.window_id) {
        return DispatchOutcome::Continue;
    }

    dispatch_window_event(event, ui, boot);
    DispatchOutcome::Continue
}

pub(crate) fn dispatch_window_event(
    event: AppEvent,
    ui: &mut state::UiState,
    boot: &boot::WindowRuntime,
) {
    let proxy = boot.proxy.clone();
    let respawn_proxy = proxy.clone();
    let async_action_proxy = proxy.clone();
    let previous_prefs = matches!(
        &event,
        AppEvent::ActivityUpdate { .. }
            | AppEvent::SettingsDaemonFetched { .. }
            | AppEvent::Agents { .. }
    )
    .then(|| ui.sidebar_state.activity.new_pane.clone());
    match event {
        AppEvent::FleetFeedback(feedback) => {
            let _ = boot.fleet_feedback_tx.send(feedback);
        }
        AppEvent::OscNotification { lane, code: _ } => on_conversation::osc_notification(ui, lane),
        AppEvent::ResolveSessionTitles => on_misc::resolve_session_titles(ui),
        AppEvent::ReposLoaded(repos) => {
            on_lanes::repos_loaded(ui, boot, &async_action_proxy, repos)
        }
        AppEvent::LanesLoaded {
            repo_path,
            lanes,
            origin,
        } => on_lanes::lanes_loaded(
            ui,
            boot,
            &respawn_proxy,
            &async_action_proxy,
            repo_path,
            lanes,
            origin,
        ),
        AppEvent::LanesError { repo_path, message } => {
            on_lanes::lanes_error(ui, repo_path, message)
        }
        AppEvent::LaneRespawnFailed { address } => on_lanes::lane_respawn_failed(ui, address),
        AppEvent::VoiceStart { lane, session } => on_voice::start(ui, lane, session),
        AppEvent::VoiceStop { lane, session } => {
            on_voice::stop(ui, boot, &async_action_proxy, lane, session)
        }
        AppEvent::VoiceResult {
            lane,
            session,
            result,
        } => on_voice::result(ui, lane, session, result),
        AppEvent::PaneStow { lane, state } => {
            ui.persist.session.pane_stow.insert(lane, state);
            ui.persist.save();
        }
        AppEvent::ShellLayout {
            sidebar_width,
            sidebar_form,
            right_sidebar_open,
            right_sidebar_pct,
            rrail_drawer_width,
        } => on_window::shell_layout(
            ui,
            sidebar_width,
            sidebar_form,
            right_sidebar_open,
            right_sidebar_pct,
            rrail_drawer_width,
        ),
        AppEvent::DebugLogWatch { source } => on_misc::debug_log_watch(ui, &proxy, source),
        AppEvent::DebugLogUnwatch => on_misc::debug_log_unwatch(ui),
        AppEvent::DebugLogChunk {
            source,
            reset,
            lines,
            generation,
        } => on_misc::debug_log_chunk(ui, source, reset, lines, generation),
        AppEvent::MidiUseCommand { payload } => on_misc::midi_use_command(boot, &proxy, payload),
        AppEvent::MidiUseResult { payload } => on_misc::midi_use_result(ui, payload),
        AppEvent::DeviceEvent { payload } => on_misc::device_event(ui, payload),
        AppEvent::UsageUpdated(snapshot) => on_misc::usage_updated(ui, boot, snapshot),
        AppEvent::EditorCommand {
            op,
            field_id,
            value,
            resp,
        } => on_board::editor_command(op, field_id, value, resp),
        AppEvent::CanvasMessage { repo_path, message } => on_board::canvas_message(
            ui,
            boot,
            &respawn_proxy,
            &async_action_proxy,
            repo_path,
            message,
        ),
        AppEvent::TerminalOutput {
            lane,
            session,
            data,
            live,
        } => on_terminal::terminal_output(ui, lane, session, data, live),
        AppEvent::TerminalWrite {
            lane,
            session,
            data,
        } => {
            // 見ているだけの操作（alt-screen のホイール = 矢印キー、画面クリア）は熱にしない
            let passive = crate::terminal::emulator::decode_pty_base64(&data)
                .map(|bytes| crate::ui::lanes_layers::is_passive_console_bytes(&bytes))
                .unwrap_or(true);
            if !passive {
                on_lanes::note_lane_heat(
                    ui,
                    &lane,
                    crate::ui::lanes_layers::HeatKind::ConsoleInput,
                );
            }
            on_terminal::terminal_write(ui, lane, session, data);
        }
        AppEvent::TerminalResize {
            lane,
            session,
            cols,
            rows,
        } => on_terminal::terminal_resize(ui, lane, session, cols, rows),
        AppEvent::ConversationEvent {
            lane,
            event,
            session,
        } => on_conversation::conversation_event(ui, lane, event, session),
        AppEvent::ConversationCodexInput {
            lane,
            session,
            thread_id,
            request_id,
            action,
        } => on_conversation::conversation_codex_input(
            ui,
            boot,
            &async_action_proxy,
            lane,
            session,
            thread_id,
            request_id,
            action,
        ),
        AppEvent::ConversationSubmit {
            lane,
            prompt,
            session: chat_session,
            images,
            request_id,
        } => {
            on_lanes::note_lane_heat(ui, &lane, crate::ui::lanes_layers::HeatKind::ChatSubmit);
            on_conversation::conversation_submit(
                ui,
                boot,
                &async_action_proxy,
                lane,
                prompt,
                chat_session,
                images,
                request_id,
            );
        }
        AppEvent::ConversationRespond {
            lane,
            request_id,
            answers,
            behavior,
            message,
            session: chat_session,
        } => on_conversation::conversation_respond(
            ui,
            boot,
            &async_action_proxy,
            lane,
            request_id,
            answers,
            behavior,
            message,
            chat_session,
        ),
        AppEvent::ConversationInterrupt {
            lane,
            session: chat_session,
        } => on_conversation::conversation_interrupt(ui, lane, chat_session),
        AppEvent::ConversationSetPermissionMode {
            lane,
            mode,
            session: chat_session,
        } => on_conversation::conversation_set_permission_mode(ui, lane, mode, chat_session),
        AppEvent::SessionSetMode {
            lane,
            session,
            mode,
        } => on_conversation::session_set_mode(ui, boot, &async_action_proxy, lane, session, mode),
        AppEvent::SessionModeApplied {
            lane,
            session,
            mode,
        } => on_conversation::session_mode_applied(
            ui,
            boot,
            &async_action_proxy,
            lane,
            session,
            mode,
        ),
        AppEvent::ConsoleNewSession { lane, engine, mode } => {
            on_conversation::console_new_session(ui, boot, &async_action_proxy, lane, engine, mode)
        }
        AppEvent::ConsoleNewSessionFailed { lane, error } => {
            on_conversation::console_new_session_failed(ui, lane, error)
        }
        AppEvent::ConsoleSwitchRoot {
            lane,
            session,
            prev_root,
        } => on_conversation::console_switch_root(ui, boot, lane, session, prev_root),
        AppEvent::ConsoleSwitchRootFailed {
            lane,
            attempted_session,
            prev_root,
            error,
        } => on_conversation::console_switch_root_failed(
            ui,
            lane,
            attempted_session,
            prev_root,
            error,
        ),
        AppEvent::SessionSetTitle {
            lane,
            session,
            title,
            prev_title,
        } => on_conversation::session_set_title(ui, boot, lane, session, title, prev_title),
        AppEvent::SessionSetTitleFailed {
            lane,
            session,
            attempted,
            prev_title,
            error,
        } => on_conversation::session_set_title_failed(
            ui, lane, session, attempted, prev_title, error,
        ),
        AppEvent::ConversationSetSettings {
            lane,
            session,
            settings,
            request_id,
        } => on_conversation::conversation_set_settings(
            ui,
            boot,
            &async_action_proxy,
            lane,
            session,
            settings,
            request_id,
        ),
        AppEvent::ConversationDemandStart { lane } => {
            on_conversation::conversation_demand_start(ui, boot, lane)
        }
        AppEvent::ConversationSessionFocus { lane, session } => {
            on_conversation::conversation_session_focus(
                ui,
                boot,
                &async_action_proxy,
                lane,
                session,
            )
        }
        AppEvent::ConversationSessionRemove { lane, session } => {
            on_conversation::conversation_session_remove(ui, boot, lane, session)
        }
        AppEvent::ConversationFork {
            lane,
            session,
            message_id,
            to_lane,
        } => on_conversation::conversation_fork(ui, boot, lane, session, message_id, to_lane),
        AppEvent::ConversationForkFinished {
            lane,
            session,
            to_lane,
            result,
        } => on_conversation::conversation_fork_finished(ui, &lane, session, to_lane, result),
        AppEvent::AgentsFetch { lane, req } => {
            on_conversation::agents_fetch(ui, boot, &async_action_proxy, lane, req)
        }
        AppEvent::Agents { lane, payload, req } => on_conversation::agents(ui, lane, payload, req),
        AppEvent::BoardMutate { method, body } => {
            on_board::board_mutate(ui, boot, &async_action_proxy, method, body)
        }
        AppEvent::BoardMutateFailed { .. }
        | AppEvent::BoardMutateDone { .. }
        | AppEvent::BoardBrowserNavigated { .. }
        | AppEvent::MidiPinsChanged(_) => {}
        AppEvent::BoardCreoOpen { memory_id } => {
            on_board::board_creo_open(ui, boot, &async_action_proxy, memory_id)
        }
        AppEvent::BoardRead { repo_path, lane } => {
            on_board::board_read(boot, &async_action_proxy, repo_path, lane)
        }
        AppEvent::BoardReadResult {
            repo_path,
            lane,
            payload,
        } => on_board::board_read_result(ui, repo_path, lane, payload),
        AppEvent::ActionsRefreshResult(result) => {
            ui.last_actions_refresh = Some(result);
        }
        AppEvent::LocalUrlsResult(result) => {
            ui.last_local_urls = Some(result);
        }
        AppEvent::ReposError(msg) => on_lanes::repos_error(ui, msg),
        AppEvent::SubCreateResult {
            repo_path,
            name,
            error,
        } => on_lanes::sub_create_result(ui, repo_path, name, error),
        AppEvent::AgentsResult {
            repo_path,
            agents,
            error,
        } => on_conversation::agents_result(ui, repo_path, agents, error),
        AppEvent::CodeList { lane } => on_misc::code_list(ui, boot, &async_action_proxy, lane),
        AppEvent::CodeRead { lane, rel_path } => {
            on_misc::code_read(ui, boot, &async_action_proxy, lane, rel_path)
        }
        AppEvent::CodeEntriesResult {
            lane,
            entries,
            truncated,
        } => on_misc::code_entries_result(ui, lane, entries, truncated),
        AppEvent::CodeFileResult {
            lane,
            rel_path,
            payload,
        } => on_misc::code_file_result(ui, lane, rel_path, payload),
        AppEvent::LanePrsFetch { lane } => {
            on_misc::lane_prs_fetch(ui, boot, &async_action_proxy, lane)
        }
        AppEvent::LanePrsResult { lane, payload } => on_misc::lane_prs_result(ui, lane, payload),
        AppEvent::WireHistoryResult { address, payload } => {
            on_misc::wire_history_result(ui, address, payload)
        }
        AppEvent::ActivityUpdate { snap, poll_gen } => {
            on_misc::activity_update(ui, boot, *snap, poll_gen)
        }
        AppEvent::UpdateFlowPhase(applying) => on_sidebar::update_flow_phase(ui, applying),
        AppEvent::AuthFlowPhase(phase) => on_sidebar::auth_flow_phase(ui, boot, phase),
        AppEvent::UpdateCheckResult(result) => {
            ui.last_update_check = Some(result);
        }
        AppEvent::SettingsRepoRootPicked(path) => on_sidebar::settings_repo_root_picked(ui, path),
        AppEvent::SettingsDaemonFetched {
            seq,
            client_seq,
            fetched,
        } => on_sidebar::settings_daemon_fetched(ui, seq, client_seq, fetched),
        AppEvent::SidebarIpc(msg) => {
            on_sidebar::sidebar_ipc(ui, boot, &proxy, &respawn_proxy, &async_action_proxy, msg)
        }
        AppEvent::MenuClicked(_) => {}
    }
    // 設定保存・health poll・＋メニュー取得の各経路で、受理済みの設定を使う。
    if let Some(previous) = previous_prefs
        && previous != ui.sidebar_state.activity.new_pane
        && let Some(tray) = boot.app().tray.as_ref()
        && let Some(prefs) = ui.sidebar_state.activity.new_pane.as_ref()
    {
        tray.apply_prefs(prefs, boot.app().usage.borrow().as_ref());
    }
    lane_view::sync_conversation_view(&ui.sidebar_state, &ui.sessions.conversation_sessions);
}
