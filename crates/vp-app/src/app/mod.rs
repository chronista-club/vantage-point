mod boot;
mod catch_up;
mod instance_guard;
mod lane_view;
mod midi_target;
mod on_board;
mod on_conversation;
mod on_lanes;
mod on_local_urls;
mod on_misc;
mod on_sidebar;
mod on_terminal;
mod on_voice;
mod on_window;
mod persist;
mod sidebar_ipc;
mod state;

use tao::event::{Event, WindowEvent};
use tao::event_loop::ControlFlow;
use wry::{Rect, WebView, dpi::LogicalPosition, dpi::LogicalSize as WryLogicalSize};

use crate::events::AppEvent;
use crate::settings::Settings;
use crate::webview::main_area::{self, MAIN_AREA_HTML};

const DEFAULT_WINDOW_WIDTH: f64 = 1200.0;
const DEFAULT_WINDOW_HEIGHT: f64 = 800.0;

const MIN_WINDOW_WIDTH: f64 = 1100.0;
const MIN_WINDOW_HEIGHT: f64 = 700.0;

fn initial_developer_mode(settings: &Settings) -> bool {
    if let Some(b) = developer_mode_env() {
        return b;
    }
    if let Some(b) = settings.developer_mode {
        return b;
    }
    cfg!(debug_assertions)
}

pub(super) fn developer_mode_env() -> Option<bool> {
    let v = std::env::var("VP_DEVELOPER_MODE").ok()?;
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub const CREO_TOKENS_CSS: &str = include_str!("../../assets/creo-tokens.css");

const MAIN_VIEW_ASSETS: &[(&str, &[u8], &str)] = &[
    (
        "app/index.html",
        MAIN_AREA_HTML.as_bytes(),
        "text/html; charset=utf-8",
    ),
    (
        "app/editor-host.bundle.js",
        main_area::EDITOR_HOST_BUNDLE_JS.as_bytes(),
        "application/javascript; charset=utf-8",
    ),
    (
        "app/sidebar.bundle.js",
        main_area::SIDEBAR_BUNDLE_JS.as_bytes(),
        "application/javascript; charset=utf-8",
    ),
];

fn update_pane_bounds(webview: &WebView, window_size: tao::dpi::PhysicalSize<u32>, scale: f64) {
    let logical = window_size.to_logical::<f64>(scale);
    let _ = webview.set_bounds(Rect {
        position: LogicalPosition::new(0.0, 0.0).into(),
        size: WryLogicalSize::new(logical.width, logical.height).into(),
    });
}

fn midi_settings_script(settings: &serde_json::Value) -> String {
    format!(
        "window.__vpMidiSettings={settings};window.dispatchEvent(new CustomEvent('vp:midi-settings',{{detail:window.__vpMidiSettings}}));"
    )
}

pub(super) fn push_midi_settings(webview: &WebView, settings: &serde_json::Value) {
    if let Err(e) = webview.evaluate_script(&midi_settings_script(settings)) {
        tracing::warn!("vp:midi-settings の配信に失敗: {e}");
    }
}

pub fn run() -> anyhow::Result<()> {
    // All legacy instance numbers contend for the same application lock.
    let Some(_instance_guard) = instance_guard::acquire(&vp_paths::vp_state_dir(), 0)? else {
        return Ok(());
    };
    let (event_loop, app) = boot::boot()?;
    let mut windows = std::collections::HashMap::new();
    let mut focused = None;
    let mut midi_target = midi_target::MidiTarget::new();
    let mut indices = crate::session_state::SessionState::open_secondary_indices();
    if crate::session_state::SessionState::load(0).open || indices.is_empty() {
        indices.insert(0, 0);
    }
    for index in indices {
        match boot::open_window(&event_loop, app.clone(), index) {
            Ok((boot, ui)) => {
                focused = Some(boot.window.id());
                windows.insert(boot.window.id(), (ui, boot));
            }
            Err(error) => tracing::error!(index, %error, "window restore failed"),
        }
    }
    if windows.is_empty() {
        anyhow::bail!("No Vantage Point window could be opened");
    }
    let launch_at = std::time::Instant::now();
    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        if launch_at.elapsed() < std::time::Duration::from_millis(1500) {
            crate::icon::set_app_icon();
            *control_flow = ControlFlow::WaitUntil(
                std::time::Instant::now() + std::time::Duration::from_millis(150),
            );
        }
        match event {
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                midi_target.close(window_id);
                if let Some((mut ui, boot)) = windows.remove(&window_id) {
                    on_window::close_requested(&mut ui, &boot);
                }
                if focused == Some(window_id) {
                    focused = None;
                }
                if !cfg!(target_os = "macos") && windows.is_empty() {
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::WindowEvent {
                window_id, event, ..
            } => {
                // A focus gain supersedes all other windows, regardless of OS loss-event order.
                if matches!(event, WindowEvent::Focused(true)) {
                    midi_target.focus(window_id);
                    for (id, (ui, boot)) in &mut windows {
                        if *id != window_id {
                            let _ = boot.fleet_feedback_tx.send(serde_json::Value::Null);
                        }
                        ui.win.is_focused = *id == window_id;
                        let _ = boot
                            .webview
                            .evaluate_script(&midi_target::indicator_js(*id == window_id));
                    }
                }
                if let Some((ui, boot)) = windows.get_mut(&window_id) {
                    match event {
                        WindowEvent::Resized(size) => on_window::resized(ui, boot, size),
                        WindowEvent::Moved(_) => on_window::moved(ui, boot),
                        WindowEvent::Focused(value) => {
                            if value {
                                focused = Some(window_id);
                                boot.open_devtools_item.set_enabled(ui.dev_mode);
                                boot.reload_webview_item.set_enabled(ui.dev_mode);
                            }
                            on_window::focused(ui, boot, value);
                        }
                        _ => {}
                    }
                }
            }
            Event::UserEvent(crate::event_proxy::RoutedEvent {
                window_id,
                event,
                scope,
            }) => {
                if let AppEvent::UsageUpdated(snapshot) = event {
                    on_misc::usage_updated(&app, &mut windows, snapshot);
                    return;
                }
                if let AppEvent::AuthFlowPhase(phase) = event {
                    on_sidebar::auth_flow_phase_all(&app, &mut windows, phase);
                    return;
                }
                if window_id.is_none()
                    && let AppEvent::ActivityUpdate { snap, poll_gen } = event
                {
                    for (ui, boot) in windows.values_mut() {
                        on_misc::activity_update(ui, boot, (*snap).clone(), poll_gen);
                    }
                    return;
                }
                if let AppEvent::MenuClicked(ref id) = event {
                    if app
                        .tray
                        .as_ref()
                        .is_some_and(|tray| *id == tray.refresh_usage_id)
                    {
                        app.request_usage_refresh();
                        return;
                    }
                    if *id == app.menu_ids.quit {
                        for (ui, boot) in windows.values_mut() {
                            ui.persist.save_on_quit(&boot.window);
                        }
                        *control_flow = ControlFlow::Exit;
                        return;
                    }
                    if *id == app.menu_ids.new_window {
                        let index = if windows.is_empty() {
                            0
                        } else {
                            crate::session_state::SessionState::next_free_secondary_index()
                        };
                        match boot::open_window(target, app.clone(), index) {
                            Ok((boot, ui)) => {
                                focused = Some(boot.window.id());
                                windows.insert(boot.window.id(), (ui, boot));
                            }
                            Err(error) => {
                                let mut session = crate::session_state::SessionState::load(index);
                                session.set_open(false);
                                session.save();
                                tracing::error!(%error, "new window failed");
                            }
                        }
                        return;
                    }
                }
                if let Some(id) = window_id.or(focused)
                    && let Some((ui, boot)) = windows.get_mut(&id)
                    && (window_id.is_none() || boot.proxy.accepts(scope))
                {
                    if matches!(event, AppEvent::WebviewReady) {
                        let _ = boot
                            .webview
                            .evaluate_script(&midi_target::indicator_js(midi_target.accepts(id)));
                    }
                    // Each window has its own device subscription. Consume only the target's
                    // copy; forwarding other copies would execute one physical gesture twice.
                    if let AppEvent::DeviceEvent { ref payload } = event
                        && matches!(
                            payload.get("kind").and_then(|v| v.as_str()),
                            Some("control_event" | "script_action")
                        )
                        && !midi_target.accepts(id)
                    {
                        return;
                    }
                    if matches!(event, AppEvent::FleetFeedback(_)) && !midi_target.accepts(id) {
                        return;
                    }
                    dispatch_window_event(event, ui, boot);
                }
                if let Some(settings) = app.midi_pins.borrow_mut().take_broadcast() {
                    for (_, boot) in windows.values() {
                        push_midi_settings(&boot.webview, settings);
                    }
                }
            }
            #[cfg(target_os = "macos")]
            Event::Reopen { .. } => {
                if let Some((_, boot)) = focused
                    .and_then(|id| windows.get(&id))
                    .or_else(|| windows.values().next())
                {
                    boot.window.set_minimized(false);
                    boot.window.set_focus();
                } else if let Ok((boot, ui)) = boot::open_window(target, app.clone(), 0) {
                    focused = Some(boot.window.id());
                    windows.insert(boot.window.id(), (ui, boot));
                }
            }
            Event::LoopDestroyed => {
                // OS shutdown / terminate also preserves every still-open window.
                for (ui, boot) in windows.values_mut() {
                    ui.persist.save_on_quit(&boot.window);
                }
                windows.clear();
            }
            _ => {}
        }
    });
}

fn dispatch_window_event(event: AppEvent, ui: &mut state::UiState, boot: &boot::Boot) {
    let proxy = boot.proxy.clone();
    let respawn_proxy = proxy.clone();
    let async_action_proxy = proxy.clone();
    match event {
        AppEvent::FleetFeedback(feedback) => {
            let _ = boot.fleet_feedback_tx.send(feedback);
        }
        AppEvent::PasteText(text) => on_terminal::paste_text(ui, boot, text),
        AppEvent::OscNotification { lane, code: _ } => {
            on_conversation::osc_notification(ui, boot, lane)
        }
        AppEvent::ResolveSessionTitles => on_misc::resolve_session_titles(ui, boot),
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
        AppEvent::WebviewReady => {
            on_sidebar::reset_client_settings_seq(ui);
            push_midi_settings(&boot.webview, boot.midi_pins.borrow().value());
            catch_up::webview_ready(ui, boot);
        }
        AppEvent::LanesError { repo_path, message } => {
            on_lanes::lanes_error(ui, boot, repo_path, message)
        }
        AppEvent::LaneRespawnFailed { address } => on_lanes::lane_respawn_failed(ui, boot, address),
        AppEvent::InkSnapshot { rect } => on_misc::ink_snapshot(ui, boot, &proxy, rect),
        AppEvent::InkSnapshotReady { path, error } => {
            on_misc::ink_snapshot_ready(ui, boot, path, error)
        }
        AppEvent::VoiceStart { lane, session } => on_voice::start(ui, boot, lane, session),
        AppEvent::VoiceStop { lane, session } => {
            on_voice::stop(ui, boot, &async_action_proxy, lane, session)
        }
        AppEvent::VoiceResult {
            lane,
            session,
            result,
        } => on_voice::result(boot, lane, session, result),
        AppEvent::PaneStow { lane, state } => {
            ui.persist.session.pane_stow.insert(lane, state);
            ui.persist.save();
        }
        AppEvent::ShellLayout {
            sidebar_width,
            sidebar_form,
            right_sidebar_open,
            right_sidebar_pct,
        } => on_window::shell_layout(
            ui,
            boot,
            sidebar_width,
            sidebar_form,
            right_sidebar_open,
            right_sidebar_pct,
        ),
        AppEvent::DebugLogWatch { source } => on_misc::debug_log_watch(ui, boot, &proxy, source),
        AppEvent::DebugLogUnwatch => on_misc::debug_log_unwatch(ui, boot),
        AppEvent::DebugLogChunk {
            source,
            reset,
            lines,
            generation,
        } => on_misc::debug_log_chunk(ui, boot, source, reset, lines, generation),
        AppEvent::MidiUseCommand { payload } => on_misc::midi_use_command(boot, &proxy, payload),
        AppEvent::MidiUseResult { payload } => on_misc::midi_use_result(boot, payload),
        AppEvent::DeviceEvent { payload } => on_misc::device_event(ui, boot, payload),
        // 振り分け前に usage_updated が全 window + tray へ配るので、ここには来ない。
        AppEvent::UsageUpdated(snapshot) => on_misc::usage_window(ui, boot, snapshot),
        AppEvent::EditorCommand {
            op,
            field_id,
            value,
            resp,
        } => on_board::editor_command(ui, boot, op, field_id, value, resp),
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
        } => on_terminal::terminal_output(ui, boot, lane, session, data, live),
        AppEvent::TerminalWrite {
            lane,
            session,
            data,
        } => on_terminal::terminal_write(ui, boot, lane, session, data),
        AppEvent::TerminalResize {
            lane,
            session,
            cols,
            rows,
        } => on_terminal::terminal_resize(ui, boot, lane, session, cols, rows),
        AppEvent::ConversationEvent {
            lane,
            event,
            session,
        } => on_conversation::conversation_event(ui, boot, lane, event, session),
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
        } => on_conversation::conversation_submit(
            ui,
            boot,
            &async_action_proxy,
            lane,
            prompt,
            chat_session,
            images,
            request_id,
        ),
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
        } => on_conversation::conversation_interrupt(ui, boot, lane, chat_session),
        AppEvent::ConversationSetPermissionMode {
            lane,
            mode,
            session: chat_session,
        } => on_conversation::conversation_set_permission_mode(ui, boot, lane, mode, chat_session),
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
            on_conversation::console_new_session(ui, boot, lane, engine, mode)
        }
        AppEvent::ConsoleSwitchRoot { lane, session } => {
            on_conversation::console_switch_root(ui, boot, lane, session)
        }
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
            on_conversation::conversation_session_focus(ui, boot, lane, session)
        }
        AppEvent::ConversationSessionRemove { lane, session } => {
            on_conversation::conversation_session_remove(ui, boot, lane, session)
        }
        AppEvent::AgentsFetch { lane, req } => {
            on_conversation::agents_fetch(ui, boot, &async_action_proxy, lane, req)
        }
        AppEvent::Agents { lane, payload, req } => {
            on_conversation::agents(ui, boot, lane, payload, req)
        }
        AppEvent::BoardMutate { method, body } => on_board::board_mutate(ui, boot, method, body),
        AppEvent::ActionsRefreshResult(result) => {
            crate::webview::push_sidebar::actions_refresh_result(&boot.webview, result)
        }
        AppEvent::LocalUrlsResult(result) => {
            crate::webview::push_sidebar::local_urls_result(&boot.webview, result)
        }
        AppEvent::ReposError(msg) => on_lanes::repos_error(ui, boot, msg),
        AppEvent::SubCreateResult {
            repo_path,
            name,
            error,
        } => on_lanes::sub_create_result(ui, boot, repo_path, name, error),
        AppEvent::AgentsResult {
            repo_path,
            agents,
            error,
        } => on_conversation::agents_result(ui, boot, repo_path, agents, error),
        AppEvent::CodeList { lane } => on_misc::code_list(ui, boot, &async_action_proxy, lane),
        AppEvent::CodeRead { lane, rel_path } => {
            on_misc::code_read(ui, boot, &async_action_proxy, lane, rel_path)
        }
        AppEvent::CodeEntriesResult {
            lane,
            entries,
            truncated,
        } => on_misc::code_entries_result(ui, boot, lane, entries, truncated),
        AppEvent::CodeFileResult {
            lane,
            rel_path,
            payload,
        } => on_misc::code_file_result(ui, boot, lane, rel_path, payload),
        AppEvent::LanePrsFetch { lane } => {
            on_misc::lane_prs_fetch(ui, boot, &async_action_proxy, lane)
        }
        AppEvent::LanePrsResult { lane, payload } => on_misc::lane_prs_result(boot, lane, payload),
        AppEvent::WireHistoryResult { address, payload } => {
            on_misc::wire_history_result(ui, boot, address, payload)
        }
        AppEvent::ActivityUpdate { snap, poll_gen } => {
            on_misc::activity_update(ui, boot, *snap, poll_gen)
        }
        AppEvent::UpdateFlowPhase(applying) => on_sidebar::update_flow_phase(ui, boot, applying),
        // 振り分け前に auth_flow_phase_all が全 window へ配るので、ここには来ない。
        AppEvent::AuthFlowPhase(_) => {}
        AppEvent::UpdateCheckResult(result) => {
            crate::webview::push_sidebar::update_check_result(&boot.webview, result)
        }
        AppEvent::SettingsRepoRootPicked(path) => {
            on_sidebar::settings_repo_root_picked(ui, boot, path)
        }
        AppEvent::SettingsDaemonFetched {
            seq,
            client_seq,
            fetched,
        } => on_sidebar::settings_daemon_fetched(ui, boot, seq, client_seq, fetched),
        AppEvent::SidebarIpc(msg) => {
            on_sidebar::sidebar_ipc(ui, boot, &proxy, &respawn_proxy, &async_action_proxy, msg)
        }
        AppEvent::MenuClicked(id) => on_window::menu_clicked(ui, boot, id),
    }
}

#[cfg(test)]
mod main_view_asset_tests {
    use super::*;

    #[test]
    fn main_view_html_servable_via_vp_asset() {
        let html =
            crate::webview::assets::lookup_asset("vp-asset://app/index.html", MAIN_VIEW_ASSETS);
        assert!(html.is_some(), "index.html not lookupable");
        let (bytes, ct) = html.unwrap();
        assert_eq!(ct, "text/html; charset=utf-8");
        assert_eq!(bytes, MAIN_AREA_HTML.as_bytes());
    }

    #[test]
    fn main_area_html_references_external_bundles() {
        assert!(
            MAIN_AREA_HTML.contains(r#"id="sidebar-root""#),
            "統合 HTML に #sidebar-root mount point がない"
        );
        assert!(
            MAIN_AREA_HTML.contains(r#"<script src="editor-host.bundle.js"></script>"#),
            "統合 HTML が editor-host bundle を外部 script 参照していない"
        );
        assert!(
            MAIN_AREA_HTML.contains(r#"<script src="sidebar.bundle.js"></script>"#),
            "統合 HTML が sidebar bundle を外部 script 参照していない"
        );
    }

    #[test]
    fn bundles_servable_via_vp_asset() {
        for (path, marker) in [
            ("vp-asset://app/sidebar.bundle.js", "[vp-sidebar] booting"),
            ("vp-asset://app/editor-host.bundle.js", "EditorHost"),
        ] {
            let asset = crate::webview::assets::lookup_asset(path, MAIN_VIEW_ASSETS);
            assert!(asset.is_some(), "{path} not lookupable");
            let (bytes, ct) = asset.unwrap();
            assert_eq!(ct, "application/javascript; charset=utf-8");
            assert!(
                String::from_utf8_lossy(bytes).contains(marker),
                "{path} の中身に marker `{marker}` が無い (bundle 生成物が想定と違う)"
            );
        }
    }
}

#[cfg(test)]
mod midi_settings_push_tests {
    use super::midi_settings_script;

    #[test]
    fn script_sets_the_snapshot_and_notifies_both_bundles() {
        let settings = serde_json::json!({"slots":[null],"colors":["#112233"],"dimGain":0.4});
        let script = midi_settings_script(&settings);
        assert!(script.starts_with(&format!("window.__vpMidiSettings={settings};")));
        assert!(
            script.contains("new CustomEvent('vp:midi-settings',{detail:window.__vpMidiSettings})")
        );
        assert!(
            midi_settings_script(&serde_json::Value::Null)
                .starts_with("window.__vpMidiSettings=null;")
        );
    }
}
