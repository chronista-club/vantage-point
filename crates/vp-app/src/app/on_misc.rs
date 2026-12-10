use crate::event_proxy::EventLoopProxy;

use super::boot::Boot;
use super::lane_view::lookup_lane_cwd_by_address;
use super::state::UiState;
use crate::events::AppEvent;
use crate::webview::editor_bridge::fleet_dispatch_js;
use crate::webview::push_main;
use crate::webview::push_sidebar::{self, push_sidebar_state};

pub(super) fn resolve_session_titles(ui: &mut UiState, boot: &Boot) {
    // conversation id を持つ session は jsonl を直接特定する。cwd 推定は最新 mtime の root の会話を拾いやすいので root に限る。
    let mut changed = false;
    let mut current_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for lanes in ui.sidebar_state.lanes_by_repo.values() {
        for lane in lanes {
            let address = lane.address.key();
            let cwd = std::path::Path::new(&lane.cwd);
            let entries: Vec<(u32, Option<String>, bool)> = match &lane.sessions {
                Some(reg) if !reg.sessions.is_empty() => reg
                    .sessions
                    .iter()
                    .map(|e| (e.key, e.conversation.clone(), e.key == reg.root))
                    .collect(),
                _ => vec![(1, None, true)],
            };
            for (key, conversation, is_root) in entries {
                let map_key = format!("{address}#{key}");
                current_keys.insert(map_key.clone());
                let resolved = match conversation.as_deref() {
                    Some(conv) => crate::lane::title::resolve_title_for_conversation(cwd, conv),
                    None if is_root => crate::lane::title::resolve_title_for_cwd(cwd),
                    None => None,
                };
                let prev = ui.sidebar_state.session_titles.get(&map_key).cloned();
                match (resolved, prev) {
                    (Some(new_title), Some(old)) if old == new_title => {}
                    (None, None) => {}
                    (Some(new_title), _) => {
                        ui.sidebar_state.session_titles.insert(map_key, new_title);
                        changed = true;
                    }
                    (None, Some(_)) => {
                        ui.sidebar_state.session_titles.remove(&map_key);
                        changed = true;
                    }
                }
            }
        }
    }
    let stale: Vec<String> = ui
        .sidebar_state
        .session_titles
        .keys()
        .filter(|k| !current_keys.contains(k.as_str()))
        .cloned()
        .collect();
    for k in stale {
        ui.sidebar_state.session_titles.remove(&k);
        changed = true;
    }
    if changed {
        push_sidebar_state(&boot.webview, &ui.sidebar_state);
    }
}

pub(super) fn ink_snapshot(
    ui: &mut UiState,
    boot: &Boot,
    proxy: &EventLoopProxy<AppEvent>,
    rect: crate::webview::ink_snapshot::InkRect,
) {
    let lane_key = ui
        .sidebar_state
        .active_lane_address
        .as_deref()
        .map(crate::webview::ink_snapshot::lane_key_from_address)
        .unwrap_or_else(|| vp_paths::ROOT_LANE_NAME.to_string());
    match crate::webview::ink_snapshot::snapshot_path(&lane_key) {
        Ok(out_path) => {
            let ready_proxy = proxy.clone();
            crate::webview::ink_snapshot::take_snapshot(
                &boot.webview,
                rect,
                out_path,
                move |path, error| {
                    let _ = ready_proxy.send_event(AppEvent::InkSnapshotReady { path, error });
                },
            );
        }
        Err(e) => {
            let _ = proxy.send_event(AppEvent::InkSnapshotReady {
                path: None,
                error: Some(format!("snapshot 保存先の作成に失敗: {e}")),
            });
        }
    }
}

pub(super) fn ink_snapshot_ready(
    _ui: &mut UiState,
    boot: &Boot,
    path: Option<String>,
    error: Option<String>,
) {
    match path {
        Some(p) => push_main::ink_snapshot(&boot.webview, p),
        None => push_main::ink_snapshot_error(&boot.webview, error.unwrap_or_default()),
    }
}

pub(super) fn debug_log_watch(
    ui: &mut UiState,
    _boot: &Boot,
    proxy: &EventLoopProxy<AppEvent>,
    source: String,
) {
    use std::sync::atomic::Ordering;
    let generation = ui.debuglog_watch_gen.fetch_add(1, Ordering::Relaxed) + 1;
    match crate::debug_log::log_path(&source) {
        Some(path) => {
            crate::debug_log::spawn_tail(
                source,
                path,
                generation,
                ui.debuglog_watch_gen.clone(),
                proxy.clone(),
            );
        }
        None => tracing::warn!("debuglog:watch の未知 source: {source}"),
    }
}

pub(super) fn debug_log_unwatch(ui: &mut UiState, _boot: &Boot) {
    use std::sync::atomic::Ordering;
    ui.debuglog_watch_gen.fetch_add(1, Ordering::Relaxed);
}

pub(super) fn debug_log_chunk(
    ui: &mut UiState,
    boot: &Boot,
    source: String,
    reset: bool,
    lines: Vec<String>,
    generation: u64,
) {
    // 退場直前の旧世代 thread が送った残 chunk は棄てる（新 backlog の後に旧行が混ざる race を防ぐ）。
    use std::sync::atomic::Ordering;
    if generation == ui.debuglog_watch_gen.load(Ordering::Relaxed) {
        push_main::debuglog_lines(&boot.webview, &source, reset, lines);
    }
}

pub(super) fn device_event(ui: &mut UiState, boot: &Boot, payload: serde_json::Value) {
    tracing::debug!("🧲 device event: {}", payload);
    if crate::pane::apply_device_event(&mut ui.sidebar_state.devices, &payload) {
        push_sidebar_state(&boot.webview, &ui.sidebar_state);
        push_main::render_devices(&boot.webview, &ui.sidebar_state.devices);
    }
    if let Some(js) = fleet_dispatch_js(&payload)
        && let Err(e) = boot.webview.evaluate_script(&js)
    {
        tracing::warn!("fleet dispatch: evaluate_script 失敗: {}", e);
    }
}

pub(super) fn code_list(
    ui: &mut UiState,
    boot: &Boot,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
) {
    match lookup_lane_cwd_by_address(&ui.sidebar_state, &lane) {
        Some(cwd) => {
            let proxy = async_action_proxy.clone();
            boot.rt_handle.spawn_blocking(move || {
                let (entries, truncated) = crate::webview::file_explorer::list_entries(&cwd);
                let _ = proxy.send_event(AppEvent::CodeEntriesResult {
                    lane,
                    entries,
                    truncated,
                });
            });
        }
        None => {
            tracing::warn!("code:list: lane cwd unknown for address={lane} (skip)");
        }
    }
}

/// ⚠️ 失敗も応答として返す。黙って捨てると GUI は読み込み中のまま止まる。
pub(super) fn lane_prs_fetch(
    ui: &mut UiState,
    boot: &Boot,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
) {
    let Some(cwd) = lookup_lane_cwd_by_address(&ui.sidebar_state, &lane) else {
        tracing::warn!("lane:prs_fetch: lane cwd unknown for address={lane} (skip)");
        return;
    };
    let connection = boot.daemon_conn.clone();
    let proxy = async_action_proxy.clone();
    boot.rt_handle.spawn(async move {
        let result: anyhow::Result<serde_json::Value> = async {
            let control = connection.control().await?;
            control.lane_prs(&cwd.to_string_lossy()).await
        }
        .await;
        let payload = result.unwrap_or_else(|e| {
            serde_json::json!({"available": true, "branch": null, "prs": [], "error": e.to_string()})
        });
        let _ = proxy.send_event(AppEvent::LanePrsResult { lane, payload });
    });
}

pub(super) fn lane_prs_result(boot: &Boot, lane: String, payload: serde_json::Value) {
    push_main::lane_prs(&boot.webview, &lane, payload);
}

pub(super) fn code_read(
    ui: &mut UiState,
    boot: &Boot,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    rel_path: String,
) {
    match lookup_lane_cwd_by_address(&ui.sidebar_state, &lane) {
        Some(cwd) => {
            let proxy = async_action_proxy.clone();
            boot.rt_handle.spawn_blocking(move || {
                let payload = crate::webview::file_explorer::read_file(&cwd, &rel_path);
                let _ = proxy.send_event(AppEvent::CodeFileResult {
                    lane,
                    rel_path,
                    payload,
                });
            });
        }
        None => {
            tracing::warn!("code:read: lane cwd unknown for address={lane} (skip)");
        }
    }
}

pub(super) fn code_entries_result(
    _ui: &mut UiState,
    boot: &Boot,
    lane: String,
    entries: Vec<crate::webview::file_explorer::Entry>,
    truncated: bool,
) {
    push_main::code_entries(&boot.webview, &lane, &entries, truncated);
}

pub(super) fn code_file_result(
    _ui: &mut UiState,
    boot: &Boot,
    lane: String,
    rel_path: String,
    payload: serde_json::Value,
) {
    push_main::code_file(&boot.webview, &lane, &rel_path, &payload);
}

pub(super) fn wire_history_result(
    _ui: &mut UiState,
    boot: &Boot,
    address: String,
    payload: serde_json::Value,
) {
    tracing::debug!("wire history 受領 (address={address})");
    push_sidebar::wire_result(&boot.webview, payload);
}

pub(super) fn usage_updated<K>(
    app: &super::boot::AppResources,
    windows: &mut std::collections::HashMap<K, (UiState, Boot)>,
    snapshot: crate::usage::UsageSnapshot,
) {
    if let Some(tray) = app.tray.as_ref() {
        tray.apply_usage(&snapshot);
    }
    for (ui, boot) in windows.values_mut() {
        usage_window(ui, boot, snapshot.clone());
    }
    *app.usage.borrow_mut() = Some(snapshot);
}

pub(super) fn usage_window(ui: &mut UiState, boot: &Boot, snapshot: crate::usage::UsageSnapshot) {
    ui.sidebar_state.engine_usage = Some(snapshot);
    push_sidebar_state(&boot.webview, &ui.sidebar_state);
}

fn merge_activity_snapshot(
    prev: &crate::pane::ActivitySnapshot,
    mut snap: crate::pane::ActivitySnapshot,
    poll_gen: u64,
    current_gen: u64,
    update_applying: bool,
    auth_in_flight: Option<String>,
) -> crate::pane::ActivitySnapshot {
    // health 取得後（list_repos / list_processes 待ち中）に設定保存が走った場合や、
    // 一時的な health 取得失敗（new_pane 未搭載の空 snapshot）では確定済み設定を巻き戻さない。
    if poll_gen != current_gen || snap.new_pane.is_none() {
        if prev.new_pane.is_some() {
            snap.new_pane = prev.new_pane.clone();
        }
        if prev.idle_timeout_minutes > 0
            && (poll_gen != current_gen || snap.idle_timeout_minutes == 0)
        {
            snap.idle_timeout_minutes = prev.idle_timeout_minutes;
        }
    }
    // 適用中フラグは GUI local（health 由来ではない）ので poll 上書きから守る。
    snap.update_applying = update_applying;
    snap.auth_in_flight = auth_in_flight;
    snap
}

pub(super) fn activity_update(
    ui: &mut UiState,
    boot: &Boot,
    snap: crate::pane::ActivitySnapshot,
    poll_gen: u64,
) {
    let current_gen = crate::daemon::pollers::current_settings_save_gen();
    ui.sidebar_state.activity = merge_activity_snapshot(
        &ui.sidebar_state.activity,
        snap,
        poll_gen,
        current_gen,
        ui.update_applying,
        ui.auth_in_flight.clone(),
    );
    super::on_lanes::subscribe_world(ui, boot);
    push_sidebar_state(&boot.webview, &ui.sidebar_state);
}

pub(super) fn midi_use_command(
    boot: &Boot,
    proxy: &EventLoopProxy<AppEvent>,
    payload: serde_json::Value,
) {
    let connection = boot.daemon_conn.clone();
    let proxy = proxy.clone();
    boot.rt_handle.spawn(async move {
        let result: anyhow::Result<serde_json::Value> = async {
            let control = connection.control().await?;
            control.midi_use(payload).await
        }
        .await;
        let payload =
            result.unwrap_or_else(|error| serde_json::json!({"request_error": error.to_string()}));
        let _ = proxy.send_event(AppEvent::MidiUseResult { payload });
    });
}
pub(super) fn midi_use_result(boot: &Boot, payload: serde_json::Value) {
    let _ = boot
        .webview
        .evaluate_script(&format!("window.vpDevices?.renderMidiUse({payload})"));
}

#[cfg(test)]
mod activity_merge_tests {
    use super::merge_activity_snapshot;
    use crate::pane::{ActivitySnapshot, NewPanePrefs, PaneSlot};

    #[test]
    fn stale_poll_started_before_settings_save_does_not_revert_new_pane() {
        let saved = NewPanePrefs {
            order: vec!["agy".into(), "shell".into()],
            hidden: vec![PaneSlot {
                engine: "codex".into(),
                mode: "gui".into(),
            }],
            quick: None,
        };
        let prev = ActivitySnapshot {
            new_pane: Some(saved.clone()),
            idle_timeout_minutes: 15,
            ..Default::default()
        };
        let stale_poll = ActivitySnapshot {
            new_pane: Some(NewPanePrefs {
                order: vec!["claude".into(), "shell".into()],
                hidden: vec![],
                quick: Some(PaneSlot {
                    engine: "shell".into(),
                    mode: "tui".into(),
                }),
            }),
            idle_timeout_minutes: 5,
            ..Default::default()
        };
        let merged = merge_activity_snapshot(&prev, stale_poll.clone(), 1, 2, false, None);
        assert_eq!(
            merged.new_pane,
            Some(saved),
            "保存前の古い poll で巻き戻さない"
        );
        assert_eq!(merged.idle_timeout_minutes, 15);

        let fresh = merge_activity_snapshot(&prev, stale_poll.clone(), 2, 2, false, None);
        assert_eq!(
            fresh.new_pane, stale_poll.new_pane,
            "同世代の新しい poll は反映する"
        );

        let offline =
            merge_activity_snapshot(&prev, ActivitySnapshot::default(), 2, 2, false, None);
        assert_eq!(
            offline.new_pane, prev.new_pane,
            "一時的な health 取得失敗の空 snapshot でも quick=None を含む既知設定を失わない"
        );
    }
}
