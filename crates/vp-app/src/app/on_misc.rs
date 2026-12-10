use crate::event_proxy::EventLoopProxy;

use super::boot::WindowRuntime;
use super::lane_view::lookup_lane_cwd_by_address;
use super::state::UiState;
use crate::events::AppEvent;

pub(super) fn resolve_session_titles(ui: &mut UiState) {
    // conversation id を持つ session は jsonl を直接特定する。cwd 推定は最新 mtime の root の会話を拾いやすいので root に限る。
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
                    }
                    (None, Some(_)) => {
                        ui.sidebar_state.session_titles.remove(&map_key);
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
    }
}

pub(super) fn debug_log_watch(ui: &mut UiState, proxy: &EventLoopProxy<AppEvent>, source: String) {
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

pub(super) fn debug_log_unwatch(ui: &mut UiState) {
    use std::sync::atomic::Ordering;
    ui.debuglog_watch_gen.fetch_add(1, Ordering::Relaxed);
}

pub(super) fn debug_log_chunk(
    ui: &mut UiState,
    source: String,
    reset: bool,
    lines: Vec<String>,
    generation: u64,
) {
    use std::sync::atomic::Ordering;
    if generation == ui.debuglog_watch_gen.load(Ordering::Relaxed) {
        let entry = ui.last_debug_log.entry(source).or_default();
        if reset {
            entry.clear();
        }
        entry.extend(lines);
        if entry.len() > 500 {
            let overflow = entry.len() - 500;
            entry.drain(0..overflow);
        }
    }
}

pub(super) fn device_event(ui: &mut UiState, payload: serde_json::Value) {
    tracing::debug!("device event: {}", payload);
    let _ = crate::pane::apply_device_event(&mut ui.sidebar_state.devices, &payload);
    apply_device_runtime_event(
        &mut ui.connected_midi_ports,
        &mut ui.last_device_activity,
        &payload,
    );
}

pub(crate) fn apply_device_runtime_event(
    ports: &mut std::collections::BTreeMap<String, super::state::ConnectedMidiPort>,
    last_activity: &mut Option<super::state::DeviceActivity>,
    payload: &serde_json::Value,
) {
    let Some(kind) = payload.get("kind").and_then(|v| v.as_str()) else {
        return;
    };
    match kind {
        "device_connected" => {
            let Some(port_name) = payload
                .get("port_name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return;
            };
            let has_input = payload
                .get("has_input")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let has_output = payload
                .get("has_output")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let held = payload
                .get("held")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let hold_reason = payload
                .get("hold_reason")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            ports.insert(
                port_name.to_string(),
                super::state::ConnectedMidiPort {
                    port_name: port_name.to_string(),
                    has_input,
                    has_output,
                    held,
                    hold_reason,
                },
            );
        }
        "device_disconnected" => {
            if let Some(port_name) = payload.get("port_name").and_then(|v| v.as_str()) {
                ports.remove(port_name);
            }
        }
        "control_event" => {
            let source = payload
                .get("port_name")
                .and_then(|v| v.as_str())
                .unwrap_or("MIDI")
                .to_string();
            let summary = summarize_control_event(payload.get("event"));
            let seq = last_activity
                .as_ref()
                .map_or(1, |a| a.seq.saturating_add(1));
            *last_activity = Some(super::state::DeviceActivity {
                kind: "control".to_string(),
                source,
                summary,
                seq,
            });
        }
        "script_action" => {
            let source = payload
                .get("gear_id")
                .or_else(|| payload.get("port_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("Luau")
                .to_string();
            let action = payload
                .get("action")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.get("kind").and_then(|k| k.as_str()).map(str::to_string))
                        .or_else(|| Some(v.to_string()))
                })
                .unwrap_or_else(|| "script_action".to_string());
            let seq = last_activity
                .as_ref()
                .map_or(1, |a| a.seq.saturating_add(1));
            *last_activity = Some(super::state::DeviceActivity {
                kind: "script".to_string(),
                source,
                summary: action,
                seq,
            });
        }
        _ => {}
    }
}

fn summarize_control_event(event: Option<&serde_json::Value>) -> String {
    let Some(ev) = event else {
        return "event".to_string();
    };
    let ev_type = ev
        .get("type")
        .or_else(|| ev.get("kind"))
        .and_then(|v| v.as_str())
        .unwrap_or("input");
    let index = ev.get("index").and_then(|v| v.as_u64());
    let value = ev.get("value").and_then(|v| v.as_f64());
    match (index, value) {
        (Some(idx), Some(val)) => format!("{ev_type} #{idx} = {val:.2}"),
        (Some(idx), None) => format!("{ev_type} #{idx}"),
        (None, Some(val)) => format!("{ev_type} = {val:.2}"),
        (None, None) => ev_type.to_string(),
    }
}

pub(super) fn code_list(
    ui: &mut UiState,
    boot: &WindowRuntime,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
) {
    match lookup_lane_cwd_by_address(&ui.sidebar_state, &lane) {
        Some(cwd) => {
            let proxy = async_action_proxy.clone();
            boot.rt_handle.spawn_blocking(move || {
                let (entries, truncated) = crate::file_explorer::list_entries(&cwd);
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

pub(super) fn lane_prs_fetch(
    ui: &mut UiState,
    boot: &WindowRuntime,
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

pub(super) fn lane_prs_result(ui: &mut UiState, lane: String, payload: serde_json::Value) {
    ui.last_prs_by_lane.insert(lane, payload);
}

pub(super) fn code_read(
    ui: &mut UiState,
    boot: &WindowRuntime,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    rel_path: String,
) {
    match lookup_lane_cwd_by_address(&ui.sidebar_state, &lane) {
        Some(cwd) => {
            let proxy = async_action_proxy.clone();
            boot.rt_handle.spawn_blocking(move || {
                let payload = crate::file_explorer::read_file(&cwd, &rel_path);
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
    ui: &mut UiState,
    lane: String,
    entries: Vec<crate::file_explorer::Entry>,
    truncated: bool,
) {
    ui.last_code_entries_by_lane
        .insert(lane, (entries, truncated));
}

pub(super) fn code_file_result(
    ui: &mut UiState,
    lane: String,
    rel_path: String,
    payload: serde_json::Value,
) {
    ui.last_code_file = Some((lane, rel_path, payload));
}

pub(super) fn wire_history_result(ui: &mut UiState, address: String, payload: serde_json::Value) {
    tracing::debug!("wire history 受領 (address={address})");
    if let Some(unread) = payload
        .get("unread_count")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
    {
        ui.wire_unread_counts.insert(address, unread);
    }
}

pub(super) fn usage_updated(
    ui: &mut UiState,
    boot: &WindowRuntime,
    snapshot: crate::usage::UsageSnapshot,
) {
    if let Some(tray) = boot.app().tray.as_ref() {
        tray.apply_usage(&snapshot);
    }
    ui.sidebar_state.engine_usage = Some(snapshot.clone());
    *boot.app().usage.borrow_mut() = Some(snapshot);
}

fn merge_activity_snapshot(
    prev: &crate::pane::ActivitySnapshot,
    mut snap: crate::pane::ActivitySnapshot,
    poll_gen: u64,
    current_gen: u64,
    update_applying: bool,
    auth_in_flight: Option<String>,
) -> crate::pane::ActivitySnapshot {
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
    snap.update_applying = update_applying;
    snap.auth_in_flight = auth_in_flight;
    snap
}

pub(super) fn activity_update(
    ui: &mut UiState,
    boot: &WindowRuntime,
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
}

pub(super) fn midi_use_command(
    boot: &WindowRuntime,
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

pub(super) fn midi_use_result(ui: &mut UiState, payload: serde_json::Value) {
    // Preserve last valid gear snapshot when a transient `set` / RPC error arrives.
    if payload.get("request_error").is_none() {
        ui.last_midi_use_result = Some(payload);
    }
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

    #[test]
    fn apply_device_runtime_event_tracks_ports_and_control_feedback() {
        use super::apply_device_runtime_event;
        let mut ports = std::collections::BTreeMap::new();
        let mut activity = None;

        apply_device_runtime_event(
            &mut ports,
            &mut activity,
            &serde_json::json!({
                "kind": "device_connected",
                "port_name": "ROTO-CONTROL",
                "has_input": true,
                "has_output": true,
                "held": true,
                "hold_reason": "vp"
            }),
        );
        assert_eq!(ports.len(), 1);
        assert!(ports["ROTO-CONTROL"].held);

        apply_device_runtime_event(
            &mut ports,
            &mut activity,
            &serde_json::json!({
                "kind": "control_event",
                "port_name": "ROTO-CONTROL",
                "event": {"type": "knob", "index": 2, "value": 0.5}
            }),
        );
        let act = activity.as_ref().expect("control activity");
        assert_eq!(act.kind, "control");
        assert_eq!(act.source, "ROTO-CONTROL");
        assert!(act.summary.contains("knob #2"));
        assert_eq!(act.seq, 1);

        apply_device_runtime_event(
            &mut ports,
            &mut activity,
            &serde_json::json!({
                "kind": "script_action",
                "gear_id": "roto",
                "action": {"kind": "switch_lane"}
            }),
        );
        let act2 = activity.as_ref().expect("script activity");
        assert_eq!(act2.kind, "script");
        assert_eq!(act2.seq, 2);

        apply_device_runtime_event(
            &mut ports,
            &mut activity,
            &serde_json::json!({
                "kind": "device_disconnected",
                "port_name": "ROTO-CONTROL"
            }),
        );
        assert!(ports.is_empty());
    }

    #[test]
    fn midi_use_result_preserves_last_valid_snapshot_on_request_error() {
        let _env = crate::test_env::state_dir();
        let mut ui = crate::app::state::UiState::new(
            crate::settings::Settings::default(),
            crate::app::persist::Persist::from_session(
                crate::session_state::SessionState::default(),
            ),
            false,
            None,
        );
        let valid = serde_json::json!({
            "connected": true,
            "snapshot": {"sequence": 1, "session_id": "s1", "gears": [{"gear_id": "roto", "name": "ROTO"}]}
        });
        super::midi_use_result(&mut ui, valid.clone());
        assert_eq!(ui.last_midi_use_result, Some(valid.clone()));

        super::midi_use_result(
            &mut ui,
            serde_json::json!({"request_error": "stale revision"}),
        );
        assert_eq!(
            ui.last_midi_use_result,
            Some(valid),
            "request_error must not wipe the cached gear snapshot"
        );
    }
}
