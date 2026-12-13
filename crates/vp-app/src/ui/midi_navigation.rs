//! MIDI Lane navigation (`script_action` & legacy ROTO / LPD8 `control_event`)
//! and uplink `FleetFeedback` synchronization for GPUI `VpShell`.

use std::time::Duration;

use creo_ui_gpui::{CreoAppThemeExt, EditorMode};
use gpui::{App, Context};
use serde_json::{Value, json};

use super::devices_panel::{PIN_SLOT_COUNT, PinLaneTarget, PinSettings, restore_pin_settings};
use super::{NavSection, VpShell};
use crate::pane::SidebarState;

/// Hold threshold (ms) for overwriting an already-assigned LPD8 pad with the current active lane.
pub const PIN_HOLD_MS: u64 = 600;
/// Hold threshold duration matching legacy `pinPadHandler` (`PIN_HOLD_MS = 600`).
pub const PIN_HOLD_DURATION: Duration = Duration::from_millis(PIN_HOLD_MS);
/// Lightweight poll interval for detecting external `creo-inspector` window close while running.
const INSPECTOR_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// UI-level command produced by interpreting a MIDI device event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MidiUiCommand {
    /// Select the target lane (expanding its parent repo first if collapsed).
    SelectLane(PinLaneTarget),
    /// Assign the current active lane to an LPD8 pad slot (`0..8`).
    AssignPin { slot: usize, target: PinLaneTarget },
    /// Schedule a `PIN_HOLD_DURATION` (600ms) long-press overwrite timer for an assigned LPD8 pad.
    StartLpd8PadHold { slot: usize, hold_gen: u64 },
    /// Inspector の起動/停止（ステータスバーの Inspector ボタンと同じ判定。Error なら再試行）
    ToggleEditor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Lpd8PadHold {
    /// `true` while releasing the pad should jump to the previously assigned pin.
    open: bool,
    /// Monotonic generation token to invalidate stale 600ms timers on release/clear/disconnect.
    hold_gen: u64,
}

/// Per-window MIDI navigation state: legacy press edge tracking & feedback dedup.
#[derive(Debug, Default)]
pub struct MidiNavigationState {
    roto_held: [bool; PIN_SLOT_COUNT],
    lpd8_pad_held: [Option<Lpd8PadHold>; PIN_SLOT_COUNT],
    next_lpd8_hold_gen: u64,
    last_lpd8_knob_addr: Option<String>,
    last_fleet_feedback: Option<Value>,
}

impl MidiNavigationState {
    /// Clear transient held/edge states (e.g., when window loses active focus or target ownership).
    pub fn clear_held(&mut self) {
        self.roto_held = [false; PIN_SLOT_COUNT];
        self.lpd8_pad_held = [None; PIN_SLOT_COUNT];
        self.last_lpd8_knob_addr = None;
    }

    /// Clear device-specific held states when a MIDI port disconnects.
    pub fn on_device_disconnected(&mut self, port_name: &str) {
        if port_name.to_ascii_lowercase().contains("roto") {
            self.roto_held = [false; PIN_SLOT_COUNT];
        }
        if port_name.contains("LPD8") {
            self.lpd8_pad_held = [None; PIN_SLOT_COUNT];
            self.last_lpd8_knob_addr = None;
        }
    }

    /// Force the next `next_feedback_to_send` call to emit even if unchanged (e.g., on focus regain).
    pub fn invalidate_feedback(&mut self) {
        self.last_fleet_feedback = None;
    }

    /// Compute and return the next `FleetFeedback` payload only when target-owned, ready, and changed.
    pub fn next_feedback_to_send(
        &mut self,
        state: &SidebarState,
        active_section: NavSection,
        pins: &PinSettings,
        editor_open: bool,
        accepts_target: bool,
    ) -> Option<Value> {
        if !accepts_target || !is_feedback_ready(state) {
            return None;
        }
        let feedback = build_fleet_feedback(state, active_section, pins, editor_open);
        if self.last_fleet_feedback.as_ref() == Some(&feedback) {
            return None;
        }
        self.last_fleet_feedback = Some(feedback.clone());
        Some(feedback)
    }

    /// Interpret a `daemon-device` event (`script_action` or legacy `control_event`).
    pub fn handle_device_event(
        &mut self,
        payload: &Value,
        state: &SidebarState,
        pins: &PinSettings,
    ) -> Option<MidiUiCommand> {
        let kind = payload.get("kind").and_then(Value::as_str)?;
        match kind {
            "script_action" => handle_script_action(payload.get("action")?, state, pins),
            "control_event" => self.handle_control_event(payload, state, pins),
            _ => None,
        }
    }

    fn handle_control_event(
        &mut self,
        payload: &Value,
        state: &SidebarState,
        pins: &PinSettings,
    ) -> Option<MidiUiCommand> {
        let port_name = payload.get("port_name").and_then(Value::as_str)?;
        let event = payload.get("event")?;
        let event_type = event.get("type").and_then(Value::as_str)?;

        if port_name.to_ascii_lowercase().contains("roto") {
            return self.handle_roto_event(event_type, event, state, pins);
        }
        if port_name.contains("LPD8") {
            return self.handle_lpd8_event(event_type, event, state, pins);
        }
        None
    }

    fn handle_roto_event(
        &mut self,
        event_type: &str,
        event: &Value,
        state: &SidebarState,
        pins: &PinSettings,
    ) -> Option<MidiUiCommand> {
        if event_type != "button" {
            return None;
        }
        let idx = event
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&i| i < PIN_SLOT_COUNT)?;
        let pressed = event.get("pressed").and_then(Value::as_bool)?;

        let was_held = self.roto_held[idx];
        self.roto_held[idx] = pressed;
        if !was_held && pressed {
            resolve_select_pin(state, pins, idx + 1).map(MidiUiCommand::SelectLane)
        } else {
            None
        }
    }

    fn handle_lpd8_event(
        &mut self,
        event_type: &str,
        event: &Value,
        state: &SidebarState,
        pins: &PinSettings,
    ) -> Option<MidiUiCommand> {
        match event_type {
            "knob" => {
                if event.get("index").and_then(Value::as_u64) != Some(0) {
                    return None;
                }
                let value = event
                    .get("value")
                    .and_then(Value::as_f64)
                    .unwrap_or(f64::NAN);
                let lanes = current_lanes(state);
                let Some(idx) = lane_index(value, lanes.len()) else {
                    self.last_lpd8_knob_addr = None;
                    return None;
                };
                let dest = lanes.into_iter().nth(idx)?;
                if self.last_lpd8_knob_addr.as_deref() == Some(dest.address.as_str()) {
                    return None;
                }
                self.last_lpd8_knob_addr = Some(dest.address.clone());
                Some(MidiUiCommand::SelectLane(dest))
            }
            "pad" => {
                let idx = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|&i| i < PIN_SLOT_COUNT)?;
                let velocity = event.get("velocity").and_then(Value::as_f64).unwrap_or(0.0);
                if !velocity.is_finite() || velocity <= 0.0 {
                    if let Some(hold) = self.lpd8_pad_held[idx].take()
                        && hold.open
                    {
                        return resolve_select_pin(state, pins, idx + 1)
                            .map(MidiUiCommand::SelectLane);
                    }
                    return None;
                }
                if self.lpd8_pad_held[idx].is_some() {
                    return None;
                }
                self.next_lpd8_hold_gen = self.next_lpd8_hold_gen.wrapping_add(1);
                let hold_gen = self.next_lpd8_hold_gen;
                let was_assigned = pins.slots.get(idx).and_then(Option::as_ref).is_some();
                self.lpd8_pad_held[idx] = Some(Lpd8PadHold {
                    open: was_assigned,
                    hold_gen,
                });
                if !was_assigned {
                    let active = active_lane_target(state)?;
                    return Some(MidiUiCommand::AssignPin {
                        slot: idx,
                        target: active,
                    });
                }
                Some(MidiUiCommand::StartLpd8PadHold {
                    slot: idx,
                    hold_gen,
                })
            }
            _ => None,
        }
    }

    /// Complete a 600ms LPD8 long-press overwrite if the same hold is still active.
    pub fn complete_lpd8_pad_hold(
        &mut self,
        slot: usize,
        hold_gen: u64,
        state: &SidebarState,
        pins: &PinSettings,
    ) -> Option<MidiUiCommand> {
        let hold = self.lpd8_pad_held.get_mut(slot)?.as_mut()?;
        if hold.hold_gen != hold_gen || !hold.open {
            return None;
        }
        hold.open = false;
        let active = active_lane_target(state)?;
        if pins
            .slots
            .get(slot)
            .and_then(Option::as_ref)
            .is_some_and(|cur| cur.address == active.address)
        {
            return None;
        }
        Some(MidiUiCommand::AssignPin {
            slot,
            target: active,
        })
    }
}

fn handle_script_action(
    action: &Value,
    state: &SidebarState,
    pins: &PinSettings,
) -> Option<MidiUiCommand> {
    let action_type = action.get("type").and_then(Value::as_str)?;
    match action_type {
        "select_pin" => {
            let slot = action
                .get("slot")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())?;
            resolve_select_pin(state, pins, slot).map(MidiUiCommand::SelectLane)
        }
        "step_lane" => {
            let delta = action.get("delta").and_then(Value::as_i64)?;
            resolve_step_lane(state, delta).map(MidiUiCommand::SelectLane)
        }
        "select_lane" => {
            let address = action
                .get("address")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            resolve_select_lane(state, address).map(MidiUiCommand::SelectLane)
        }
        "toggle_editor" => Some(MidiUiCommand::ToggleEditor),
        _ => None,
    }
}

/// Enumerate running lanes in CURRENTs order: root lane first, then sub-lanes per running repo.
#[must_use]
pub fn current_lanes(state: &SidebarState) -> Vec<PinLaneTarget> {
    let mut out = Vec::new();
    for repo in super::lanes_panel::ordered_repos(state) {
        if repo.state.as_deref() != Some("running") {
            continue;
        }
        let Some(lanes) = state.lanes_by_repo.get(&repo.path) else {
            continue;
        };
        if let Some(root) = lanes.iter().find(|l| !super::lanes_panel::is_sub_lane(l)) {
            out.push(PinLaneTarget {
                path: repo.path.clone(),
                address: root.address.key(),
            });
        }
        for sub in lanes.iter().filter(|l| super::lanes_panel::is_sub_lane(l)) {
            out.push(PinLaneTarget {
                path: repo.path.clone(),
                address: sub.address.key(),
            });
        }
    }
    out
}

/// Map a normalized `[0.0, 1.0]` knob value back through 7-bit MIDI into `0..count`.
#[must_use]
pub fn lane_index(value: f64, count: usize) -> Option<usize> {
    if !value.is_finite() || count == 0 {
        return None;
    }
    let midi = (value.clamp(0.0, 1.0) * 127.0).round() as usize;
    if midi == 127 {
        Some(count - 1)
    } else {
        Some((midi * count / 128).min(count - 1))
    }
}

/// Locate a pinned lane if it exists at `(target.path, target.address)` and its owning repo
/// is either a running entry in `state.processes` or the configured `world_path`.
/// Shared SSOT across pin deck, Devices panel, keyboard shortcuts, and hardware MIDI feedback.
#[must_use]
pub(crate) fn find_available_pin_lane<'a>(
    state: &'a SidebarState,
    target: &PinLaneTarget,
) -> Option<&'a crate::daemon_wire::LaneInfo> {
    let repo_running = state
        .processes
        .iter()
        .any(|p| p.path == target.path && p.state.as_deref() == Some("running"));
    let is_world_repo = state
        .activity
        .world_path
        .as_deref()
        .is_some_and(|wp| wp == target.path);
    if !repo_running && !is_world_repo {
        return None;
    }
    state
        .lanes_by_repo
        .get(&target.path)
        .and_then(|lanes| lanes.iter().find(|l| l.address.key() == target.address))
}

#[must_use]
pub(crate) fn is_pin_available(state: &SidebarState, target: &PinLaneTarget) -> bool {
    find_available_pin_lane(state, target).is_some()
}

fn active_lane_target(state: &SidebarState) -> Option<PinLaneTarget> {
    if state.devices_active {
        return None;
    }
    let addr = state.active_lane_address.as_deref()?;
    for repo in super::lanes_panel::ordered_repos(state) {
        if state
            .lanes_by_repo
            .get(&repo.path)
            .is_some_and(|lanes| lanes.iter().any(|l| l.address.key() == addr))
        {
            return Some(PinLaneTarget {
                path: repo.path.clone(),
                address: addr.to_string(),
            });
        }
    }
    let mut keys: Vec<&String> = state.lanes_by_repo.keys().collect();
    keys.sort();
    for path in keys {
        if state
            .lanes_by_repo
            .get(path)
            .is_some_and(|lanes| lanes.iter().any(|l| l.address.key() == addr))
        {
            return Some(PinLaneTarget {
                path: path.clone(),
                address: addr.to_string(),
            });
        }
    }
    None
}

/// Resolve a 1-based pin slot (`1..=8`) to an available lane target.
#[must_use]
pub fn resolve_select_pin(
    state: &SidebarState,
    pins: &PinSettings,
    slot_1_based: usize,
) -> Option<PinLaneTarget> {
    if !(1..=PIN_SLOT_COUNT).contains(&slot_1_based) {
        return None;
    }
    let target = pins.slots.get(slot_1_based - 1)?.as_ref()?;
    is_pin_available(state, target).then(|| target.clone())
}

/// Step relative to the active lane in CURRENTs order without wrapping past the ends.
#[must_use]
pub fn resolve_step_lane(state: &SidebarState, delta: i64) -> Option<PinLaneTarget> {
    if delta == 0 {
        return None;
    }
    let lanes = current_lanes(state);
    if lanes.is_empty() {
        return None;
    }
    let active_idx = state
        .active_lane_address
        .as_deref()
        .and_then(|addr| lanes.iter().position(|l| l.address == addr));
    let dest_idx = match active_idx {
        None => {
            if delta > 0 {
                0
            } else {
                lanes.len() - 1
            }
        }
        Some(idx) => {
            let next = idx as i128 + i128::from(delta);
            if next < 0 || next >= lanes.len() as i128 {
                return None;
            }
            next as usize
        }
    };
    lanes.into_iter().nth(dest_idx)
}

/// Resolve a running lane by canonical address.
#[must_use]
pub fn resolve_select_lane(state: &SidebarState, address: &str) -> Option<PinLaneTarget> {
    if address.is_empty() {
        return None;
    }
    current_lanes(state)
        .into_iter()
        .find(|l| l.address == address)
}

/// Whether the repo owning `repo_path` is currently collapsed and must be expanded before selection.
#[must_use]
pub fn needs_repo_expand(state: &SidebarState, repo_path: &str) -> bool {
    state
        .processes
        .iter()
        .find(|p| p.path == repo_path)
        .is_some_and(|p| !p.expanded)
}

/// Build the `process:toggle` IPC message that expands a collapsed repo.
#[must_use]
pub fn build_repo_expand_ipc(repo_path: &str) -> String {
    json!({
        "t": "process:toggle",
        "path": repo_path,
        "expanded": true,
    })
    .to_string()
}

/// Parse `#RRGGBB` into `[r, g, b]`, returning `[0, 0, 0]` on malformed input.
#[must_use]
pub fn parse_hex_rgb(hex: &str) -> [u8; 3] {
    let bytes = hex.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' || !bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        return [0, 0, 0];
    }
    let parse_pair =
        |start: usize| -> Option<u8> { u8::from_str_radix(&hex[start..start + 2], 16).ok() };
    match (parse_pair(1), parse_pair(3), parse_pair(5)) {
        (Some(r), Some(g), Some(b)) => [r, g, b],
        _ => [0, 0, 0],
    }
}

/// Convert `#RRGGBB` and an alpha in `[0.0, 1.0]` into `gpui::Rgba`.
#[must_use]
pub fn parse_hex_rgba(hex: &str, alpha: f32) -> gpui::Rgba {
    let [r, g, b] = parse_hex_rgb(hex);
    let a = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        0.0
    };
    gpui::Rgba {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a,
    }
}

fn scale_rgb(rgb: [u8; 3], gain: f64) -> [u8; 3] {
    let g = if gain.is_finite() {
        gain.clamp(0.0, 1.0)
    } else {
        0.0
    };
    [
        (f64::from(rgb[0]) * g).round().clamp(0.0, 255.0) as u8,
        (f64::from(rgb[1]) * g).round().clamp(0.0, 255.0) as u8,
        (f64::from(rgb[2]) * g).round().clamp(0.0, 255.0) as u8,
    ]
}

/// Guard against sending empty feedback before daemon repo/lane state has arrived.
/// When running repos exist, wait until at least one running repo's lanes have loaded so
/// `ReposLoaded` arriving before `LanesLoaded` does not flash hardware LEDs off.
#[must_use]
pub fn is_feedback_ready(state: &SidebarState) -> bool {
    let mut has_running_repo = false;
    let mut any_running_repo_loaded = false;
    for proc in &state.processes {
        if proc.state.as_deref() == Some("running") {
            has_running_repo = true;
            if state.lanes_by_repo.contains_key(&proc.path) {
                any_running_repo_loaded = true;
            }
        }
    }
    if has_running_repo {
        return any_running_repo_loaded;
    }
    if !state.processes.is_empty() || !state.lanes_by_repo.is_empty() {
        return true;
    }
    state.activity.node_online && state.activity.repo_count == 0
}

/// Build the daemon `FleetFeedback` JSON payload (`design 92` / `daemon/protocol.rs`).
#[must_use]
pub fn build_fleet_feedback(
    state: &SidebarState,
    active_section: NavSection,
    pins: &PinSettings,
    editor_open: bool,
) -> Value {
    let currents = current_lanes(state);
    let active_lane = if state.devices_active || active_section == NavSection::Devices {
        None
    } else {
        state.active_lane_address.as_deref()
    };

    let pads: Vec<Value> = (0..PIN_SLOT_COUNT)
        .map(|slot| {
            let pin = pins.slots.get(slot).and_then(Option::as_ref);
            let present = pin.is_some_and(|p| is_pin_available(state, p));
            let is_active = present && pin.is_some_and(|p| active_lane == Some(p.address.as_str()));
            let gain = if !present {
                0.0
            } else if is_active {
                1.0
            } else {
                pins.dim_gain
            };
            let rgb = pins
                .colors
                .get(slot)
                .map_or([0, 0, 0], |hex| parse_hex_rgb(hex));
            let color = scale_rgb(rgb, gain);
            json!({
                "index": slot,
                "filled": present,
                "color": color,
            })
        })
        .collect();

    let currents_json: Vec<Value> = currents
        .iter()
        .map(|l| {
            json!({
                "path": l.path,
                "address": l.address,
            })
        })
        .collect();

    json!({
        "fader": null,
        "pads": pads,
        "active_lane": active_lane,
        "currents": currents_json,
        "editor": {
            "open": editor_open,
            "section": null,
            "bank_index": 0,
            "bank_count": 0,
            "has_prev_bank": false,
            "has_next_bank": false,
        }
    })
}

impl VpShell {
    pub(crate) fn select_midi_target_lane(
        &mut self,
        target: PinLaneTarget,
        cx: &mut Context<Self>,
    ) {
        if needs_repo_expand(&self.ui.sidebar_state, &target.path) {
            let expand_msg = build_repo_expand_ipc(&target.path);
            self.send_sidebar_ipc(&expand_msg);
        }
        self.select_lane(target.path, target.address, cx);
    }

    pub(crate) fn select_pin_by_number(&mut self, slot_1_based: usize, cx: &mut Context<Self>) {
        let theme = cx.creo_theme();
        let pins = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
        if let Some(target) = resolve_select_pin(&self.ui.sidebar_state, &pins, slot_1_based) {
            self.select_midi_target_lane(target, cx);
        }
    }

    pub(crate) fn assign_active_lane_to_pin(
        &mut self,
        slot_1_based: usize,
        cx: &mut Context<Self>,
    ) {
        if !(1..=PIN_SLOT_COUNT).contains(&slot_1_based) {
            return;
        }
        if let Some(target) = super::devices_panel::resolve_assignable_lane(self) {
            self.set_midi_pin(slot_1_based - 1, Some(target), cx);
        }
    }

    pub(crate) fn pin_lane_to_first_free_slot(
        &mut self,
        target: PinLaneTarget,
        cx: &mut Context<Self>,
    ) {
        let theme = cx.creo_theme();
        let pins = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
        if let Some(free_slot) = super::devices_panel::first_free_pin_slot(&pins) {
            self.set_midi_pin(free_slot, Some(target), cx);
        }
    }

    /// MIDI の toggle_editor の入口。ステータスバーのボタンと同じ判定で起動/停止を選ぶので、
    /// 起動失敗（Error）の後に押しても停止ではなく起動の再試行になる。
    pub(crate) fn toggle_editor_mode(&mut self, cx: &mut Context<Self>) {
        match super::status_strip::current_inspector_ui_state(self, cx).action() {
            super::status_strip::InspectorAction::Start => self.start_inspector(cx),
            super::status_strip::InspectorAction::Stop => self.stop_inspector(cx),
        }
    }

    /// Editor Mode On + creo-inspector を起こす。今の mode に関わらず On に倒す（反転しない）。
    /// 起動に失敗したら mode を Off に戻す — On のまま残すと、MIDI の LED や daemon の
    /// 「今 Editor ON の面」の判定に居座るうえ、Error の操作は「起動」だけなので Off に戻す手段が無い。
    /// 失敗は `last_error` に残るので、表示は Error（操作は起動 = 再試行）になる。
    pub(crate) fn start_inspector(&mut self, cx: &mut Context<Self>) {
        self.editor_host.update(cx, |host, cx| {
            host.set_mode(EditorMode::On, cx);
        });
        let port = crate::daemon::default_daemon_port();
        match self.inspector_proc.ensure_running(port) {
            Ok(()) => {
                if super::status_strip::has_inspector_launch_error(self.ui.last_error.as_deref()) {
                    self.ui.last_error = None;
                }
                self.start_inspector_exit_watcher(cx);
            }
            Err(msg) => {
                tracing::warn!(port, error = %msg, "failed to launch creo-inspector");
                self.ui.last_error = Some(msg);
                self.editor_host.update(cx, |host, cx| {
                    host.set_mode(EditorMode::Off, cx);
                });
            }
        }
        self.sync_midi_feedback(cx);
        cx.notify();
    }

    /// Editor Mode Off + creo-inspector を止める
    pub(crate) fn stop_inspector(&mut self, cx: &mut Context<Self>) {
        self.editor_host.update(cx, |host, cx| {
            host.set_mode(EditorMode::Off, cx);
        });
        self.stop_inspector_process();
        self.sync_midi_feedback(cx);
        cx.notify();
    }

    fn start_inspector_exit_watcher(&mut self, cx: &mut Context<Self>) {
        if !self.inspector_proc.has_managed_child() {
            return;
        }
        self.inspector_watch_gen = self.inspector_watch_gen.wrapping_add(1);
        let watch_gen = self.inspector_watch_gen;
        self.inspector_watch_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(INSPECTOR_EXIT_POLL_INTERVAL)
                    .await;
                let keep_watching = this
                    .update(cx, |shell, cx| {
                        shell.poll_inspector_unexpected_exit(watch_gen, cx)
                    })
                    .unwrap_or(false);
                if !keep_watching {
                    break;
                }
            }
        }));
    }

    fn poll_inspector_unexpected_exit(&mut self, watch_gen: u64, cx: &mut Context<Self>) -> bool {
        if self.inspector_watch_gen != watch_gen {
            return false;
        }
        if self.inspector_proc.poll_unexpected_exit() {
            if self.editor_host.read(cx).mode() == EditorMode::On {
                self.editor_host.update(cx, |host, cx| {
                    host.set_mode(EditorMode::Off, cx);
                });
            }
            self.sync_midi_feedback(cx);
            cx.notify();
            return false;
        }
        self.inspector_proc.has_managed_child()
    }

    pub(crate) fn stop_inspector_process(&mut self) {
        self.inspector_watch_gen = self.inspector_watch_gen.wrapping_add(1);
        self.inspector_watch_task = None;
        self.inspector_proc.stop();
    }

    pub(crate) fn handle_midi_device_event(&mut self, payload: &Value, cx: &mut Context<Self>) {
        let Some(kind) = payload.get("kind").and_then(Value::as_str) else {
            return;
        };
        if kind == "device_disconnected" {
            if let Some(port_name) = payload.get("port_name").and_then(Value::as_str) {
                self.midi_nav.on_device_disconnected(port_name);
            }
            return;
        }
        if !matches!(kind, "script_action" | "control_event") {
            return;
        }
        if !self.midi_target.accepts(self.runtime.window_id) {
            self.midi_nav.clear_held();
            return;
        }
        let theme = cx.creo_theme();
        let pins = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
        let Some(cmd) = self
            .midi_nav
            .handle_device_event(payload, &self.ui.sidebar_state, &pins)
        else {
            return;
        };
        match cmd {
            MidiUiCommand::SelectLane(target) => {
                self.select_midi_target_lane(target, cx);
            }
            MidiUiCommand::AssignPin { slot, target } => {
                self.set_midi_pin(slot, Some(target), cx);
            }
            MidiUiCommand::StartLpd8PadHold { slot, hold_gen } => {
                self.schedule_lpd8_pad_hold(slot, hold_gen, cx);
            }
            MidiUiCommand::ToggleEditor => {
                self.toggle_editor_mode(cx);
            }
        }
    }

    fn schedule_lpd8_pad_hold(&mut self, slot: usize, hold_gen: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PIN_HOLD_DURATION).await;
            let _ = this.update(cx, |shell, cx| {
                shell.finish_lpd8_pad_hold(slot, hold_gen, cx);
            });
        })
        .detach();
    }

    fn finish_lpd8_pad_hold(&mut self, slot: usize, hold_gen: u64, cx: &mut Context<Self>) {
        if !self.midi_target.accepts(self.runtime.window_id) {
            self.midi_nav.clear_held();
            return;
        }
        let theme = cx.creo_theme();
        let pins = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
        if let Some(MidiUiCommand::AssignPin { slot, target }) = self
            .midi_nav
            .complete_lpd8_pad_hold(slot, hold_gen, &self.ui.sidebar_state, &pins)
        {
            self.set_midi_pin(slot, Some(target), cx);
        }
    }

    pub(crate) fn sync_midi_feedback(&mut self, cx: &App) {
        let accepts = self.midi_target.accepts(self.runtime.window_id);
        let theme = cx.creo_theme();
        let pins = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
        let editor_open = self.editor_host.read(cx).mode() == EditorMode::On;
        if let Some(feedback) = self.midi_nav.next_feedback_to_send(
            &self.ui.sidebar_state,
            self.active_section,
            &pins,
            editor_open,
            accepts,
        ) {
            let _ = self.runtime.fleet_feedback_tx.send(feedback);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::sidebar_ipc::handle_sidebar_ipc;
    use crate::daemon_wire::LaneInfo;
    use crate::pane::RepoPaneState;
    use crate::session_state::SessionState;
    use creo_ui_gpui::CreoTheme;

    fn make_repo(path: &str, name: &str, status: Option<&str>, expanded: bool) -> RepoPaneState {
        RepoPaneState {
            path: path.to_string(),
            name: name.to_string(),
            expanded,
            state: status.map(str::to_string),
        }
    }

    fn make_lane(repo: &str, name: &str) -> LaneInfo {
        serde_json::from_value(json!({
            "address": {
                "repo": repo,
                "name": name,
                "key": format!("{repo}/lane/{name}"),
            }
        }))
        .expect("LaneInfo deserialize")
    }

    fn sample_sidebar() -> SidebarState {
        let mut state = SidebarState::default();
        state.activity.node_online = true;
        state.processes = vec![
            make_repo("/repos/beta", "beta", Some("running"), false),
            make_repo("/repos/alpha", "alpha", Some("running"), true),
            make_repo("/repos/stopped", "stopped", Some("stopped"), true),
        ];
        state.currents_order = Some(vec![
            "/repos/alpha".into(),
            "/repos/stopped".into(),
            "/repos/beta".into(),
        ]);
        // Intentionally put sub before root in alpha to verify root-first ordering.
        state.lanes_by_repo.insert(
            "/repos/alpha".into(),
            vec![
                make_lane("alpha", "feat-1"),
                make_lane("alpha", "lead"),
                make_lane("alpha", "feat-2"),
            ],
        );
        state.lanes_by_repo.insert(
            "/repos/beta".into(),
            vec![make_lane("beta", "lead"), make_lane("beta", "fix-a")],
        );
        state
            .lanes_by_repo
            .insert("/repos/stopped".into(), vec![make_lane("stopped", "lead")]);
        state
    }

    fn sample_pins() -> PinSettings {
        PinSettings {
            slots: vec![
                Some(PinLaneTarget {
                    path: "/repos/alpha".into(),
                    address: "alpha/lane/lead".into(),
                }),
                Some(PinLaneTarget {
                    path: "/repos/beta".into(),
                    address: "beta/lane/fix-a".into(),
                }),
                Some(PinLaneTarget {
                    path: "/repos/ghost".into(),
                    address: "ghost/lane/lead".into(),
                }),
                None,
                None,
                None,
                None,
                None,
            ],
            colors: vec![
                "#44c2b5".into(),
                "#639af5".into(),
                "#b78aee".into(),
                "#f0b45a".into(),
                "#c4d655".into(),
                "#ef7b72".into(),
                "#6fcf7e".into(),
                "#e47ac9".into(),
            ],
            dim_gain: 0.25,
        }
    }

    #[test]
    fn current_lanes_orders_running_repos_with_root_first() {
        let state = sample_sidebar();
        let lanes = current_lanes(&state);
        let addrs: Vec<&str> = lanes.iter().map(|l| l.address.as_str()).collect();
        assert_eq!(
            addrs,
            vec![
                "alpha/lane/lead",
                "alpha/lane/feat-1",
                "alpha/lane/feat-2",
                "beta/lane/lead",
                "beta/lane/fix-a",
            ]
        );
    }

    #[test]
    fn select_pin_resolves_available_slots_and_ignores_unassigned_or_offline() {
        let mut state = sample_sidebar();
        let pins = sample_pins();
        let mut nav = MidiNavigationState::default();

        // Slot 1 -> alpha/lane/lead (already expanded)
        let cmd1 = nav.handle_device_event(
            &json!({"kind": "script_action", "action": {"type": "select_pin", "slot": 1}}),
            &state,
            &pins,
        );
        assert_eq!(
            cmd1,
            Some(MidiUiCommand::SelectLane(PinLaneTarget {
                path: "/repos/alpha".into(),
                address: "alpha/lane/lead".into(),
            }))
        );
        assert!(!needs_repo_expand(&state, "/repos/alpha"));

        // Slot 2 -> beta/lane/fix-a (repo is collapsed -> needs auto-expand + lane:select)
        let cmd2 = nav.handle_device_event(
            &json!({"kind": "script_action", "action": {"type": "select_pin", "slot": 2}}),
            &state,
            &pins,
        );
        let target2 = PinLaneTarget {
            path: "/repos/beta".into(),
            address: "beta/lane/fix-a".into(),
        };
        assert_eq!(cmd2, Some(MidiUiCommand::SelectLane(target2.clone())));
        assert!(needs_repo_expand(&state, &target2.path));

        // Verify process:toggle expand + lane:select roundtrip through handle_sidebar_ipc
        let mut session = SessionState::default();
        let expand_out = handle_sidebar_ipc(
            &build_repo_expand_ipc(&target2.path),
            &mut state,
            &mut session,
        );
        assert!(expand_out.changed);
        assert!(!needs_repo_expand(&state, &target2.path));
        let select_out = handle_sidebar_ipc(
            &json!({"t": "lane:select", "path": target2.path, "address": target2.address})
                .to_string(),
            &mut state,
            &mut session,
        );
        assert_eq!(select_out.activate_lane.as_deref(), Some("beta/lane/fix-a"));

        // Slot 3 -> offline lane ignored
        assert_eq!(
            nav.handle_device_event(
                &json!({"kind": "script_action", "action": {"type": "select_pin", "slot": 3}}),
                &state,
                &pins,
            ),
            None
        );

        // Slot 4 -> unassigned ignored; out-of-range 0 and 9 ignored
        for slot in [0, 4, 9] {
            assert_eq!(
                nav.handle_device_event(
                    &json!({"kind": "script_action", "action": {"type": "select_pin", "slot": slot}}),
                    &state,
                    &pins,
                ),
                None,
                "slot {slot} should be ignored"
            );
        }
    }

    #[test]
    fn step_lane_moves_clamps_handles_unselected_and_expands_collapsed_repo() {
        let mut state = sample_sidebar();
        let pins = sample_pins();
        let mut nav = MidiNavigationState::default();

        // Unselected +1 -> first lane
        assert_eq!(
            nav.handle_device_event(
                &json!({"kind": "script_action", "action": {"type": "step_lane", "delta": 1}}),
                &state,
                &pins,
            ),
            Some(MidiUiCommand::SelectLane(PinLaneTarget {
                path: "/repos/alpha".into(),
                address: "alpha/lane/lead".into(),
            }))
        );

        // Unselected -1 -> last lane (collapsed beta repo)
        let last = nav.handle_device_event(
            &json!({"kind": "script_action", "action": {"type": "step_lane", "delta": -1}}),
            &state,
            &pins,
        );
        assert_eq!(
            last,
            Some(MidiUiCommand::SelectLane(PinLaneTarget {
                path: "/repos/beta".into(),
                address: "beta/lane/fix-a".into(),
            }))
        );
        assert!(needs_repo_expand(&state, "/repos/beta"));

        // At first lane: -1 clamps (no wrap), +1 advances to feat-1
        state.active_lane_address = Some("alpha/lane/lead".into());
        assert_eq!(resolve_step_lane(&state, -1), None);
        assert_eq!(resolve_step_lane(&state, 0), None);
        assert_eq!(
            resolve_step_lane(&state, 1).map(|t| t.address),
            Some("alpha/lane/feat-1".into())
        );

        // At last lane: +1 clamps (no wrap), -1 steps back to beta/lane/lead
        state.active_lane_address = Some("beta/lane/fix-a".into());
        assert_eq!(resolve_step_lane(&state, 1), None);
        assert_eq!(
            resolve_step_lane(&state, -1).map(|t| t.address),
            Some("beta/lane/lead".into())
        );

        // Empty lanes -> no-op
        assert_eq!(resolve_step_lane(&SidebarState::default(), 1), None);
    }

    #[test]
    fn select_lane_action_matches_existing_and_ignores_unknown() {
        let state = sample_sidebar();
        let pins = sample_pins();
        let mut nav = MidiNavigationState::default();

        assert_eq!(
            nav.handle_device_event(
                &json!({"kind": "script_action", "action": {"type": "select_lane", "address": "beta/lane/lead"}}),
                &state,
                &pins,
            ),
            Some(MidiUiCommand::SelectLane(PinLaneTarget {
                path: "/repos/beta".into(),
                address: "beta/lane/lead".into(),
            }))
        );
        assert!(needs_repo_expand(&state, "/repos/beta"));

        // Unknown / stopped / empty address ignored
        for addr in ["", "unknown/lane/lead", "stopped/lane/lead"] {
            assert_eq!(
                nav.handle_device_event(
                    &json!({"kind": "script_action", "action": {"type": "select_lane", "address": addr}}),
                    &state,
                    &pins,
                ),
                None,
                "address {addr:?} should be ignored"
            );
        }
    }

    #[test]
    fn toggle_editor_action_emits_toggle() {
        let state = sample_sidebar();
        let pins = sample_pins();
        let mut nav = MidiNavigationState::default();

        assert_eq!(
            nav.handle_device_event(
                &json!({"kind": "script_action", "action": {"type": "toggle_editor"}}),
                &state,
                &pins,
            ),
            Some(MidiUiCommand::ToggleEditor)
        );
    }

    #[test]
    fn legacy_roto_button_fires_only_on_rising_edge_and_clears_on_focus_loss() {
        let state = sample_sidebar();
        let pins = sample_pins();
        let mut nav = MidiNavigationState::default();

        let press = json!({
            "kind": "control_event",
            "port_name": "ROTO-CONTROL",
            "event": { "type": "button", "index": 0, "pressed": true }
        });
        let release = json!({
            "kind": "control_event",
            "port_name": "ROTO-CONTROL",
            "event": { "type": "button", "index": 0, "pressed": false }
        });

        // First press triggers select_pin(1)
        assert_eq!(
            nav.handle_device_event(&press, &state, &pins),
            Some(MidiUiCommand::SelectLane(PinLaneTarget {
                path: "/repos/alpha".into(),
                address: "alpha/lane/lead".into(),
            }))
        );
        // Repeated pressed=true while held is suppressed
        assert_eq!(nav.handle_device_event(&press, &state, &pins), None);
        // Release does not trigger
        assert_eq!(nav.handle_device_event(&release, &state, &pins), None);
        // Next press triggers again
        assert!(nav.handle_device_event(&press, &state, &pins).is_some());
        // Clearing held state (e.g., losing target/focus) lets next press fire cleanly
        nav.clear_held();
        assert!(nav.handle_device_event(&press, &state, &pins).is_some());
        // Disconnecting ROTO port also clears held state
        nav.on_device_disconnected("ROTO-CONTROL");
        assert!(nav.handle_device_event(&press, &state, &pins).is_some());
    }

    #[test]
    fn legacy_lpd8_knob_dedups_and_pad_assigns_or_jumps_on_release() {
        let mut state = sample_sidebar();
        state.active_lane_address = Some("alpha/lane/feat-1".into());
        let mut pins = sample_pins();
        let mut nav = MidiNavigationState::default();

        // Knob 0: value 0.0 -> index 0 (alpha/lane/lead); repeat same lane is suppressed
        let knob0_start = json!({
            "kind": "control_event",
            "port_name": "LPD8 mk2",
            "event": { "type": "knob", "index": 0, "value": 0.0 }
        });
        assert_eq!(
            nav.handle_device_event(&knob0_start, &state, &pins),
            Some(MidiUiCommand::SelectLane(PinLaneTarget {
                path: "/repos/alpha".into(),
                address: "alpha/lane/lead".into(),
            }))
        );
        assert_eq!(nav.handle_device_event(&knob0_start, &state, &pins), None);

        // Knob 0: value 1.0 -> last lane (beta/lane/fix-a)
        let knob0_end = json!({
            "kind": "control_event",
            "port_name": "LPD8 mk2",
            "event": { "type": "knob", "index": 0, "value": 1.0 }
        });
        assert_eq!(
            nav.handle_device_event(&knob0_end, &state, &pins),
            Some(MidiUiCommand::SelectLane(PinLaneTarget {
                path: "/repos/beta".into(),
                address: "beta/lane/fix-a".into(),
            }))
        );

        // Pad 3 (unassigned): press assigns active lane immediately; subsequent release does NOT jump
        let pad3_press = json!({
            "kind": "control_event",
            "port_name": "LPD8 mk2",
            "event": { "type": "pad", "index": 3, "velocity": 100 }
        });
        let pad3_release = json!({
            "kind": "control_event",
            "port_name": "LPD8 mk2",
            "event": { "type": "pad", "index": 3, "velocity": 0 }
        });
        assert_eq!(
            nav.handle_device_event(&pad3_press, &state, &pins),
            Some(MidiUiCommand::AssignPin {
                slot: 3,
                target: PinLaneTarget {
                    path: "/repos/alpha".into(),
                    address: "alpha/lane/feat-1".into(),
                },
            })
        );
        // Simulate pin saved before release
        pins.slots[3] = Some(PinLaneTarget {
            path: "/repos/alpha".into(),
            address: "alpha/lane/feat-1".into(),
        });
        assert_eq!(nav.handle_device_event(&pad3_release, &state, &pins), None);

        // Pad 1 (already assigned -> beta/lane/fix-a): short press schedules 600ms hold timer,
        // and releasing before 600ms jumps to the assigned pin (invalidating the pending timer).
        let pad1_press = json!({
            "kind": "control_event",
            "port_name": "LPD8 mk2",
            "event": { "type": "pad", "index": 1, "velocity": 90 }
        });
        let pad1_release = json!({
            "kind": "control_event",
            "port_name": "LPD8 mk2",
            "event": { "type": "pad", "index": 1, "velocity": 0 }
        });
        let hold_gen_short = match nav.handle_device_event(&pad1_press, &state, &pins) {
            Some(MidiUiCommand::StartLpd8PadHold { slot: 1, hold_gen }) => hold_gen,
            other => panic!("expected StartLpd8PadHold for assigned pad, got {other:?}"),
        };
        assert_eq!(
            nav.handle_device_event(&pad1_release, &state, &pins),
            Some(MidiUiCommand::SelectLane(PinLaneTarget {
                path: "/repos/beta".into(),
                address: "beta/lane/fix-a".into(),
            }))
        );
        // Stale timer firing after short-press release must be ignored
        assert_eq!(
            nav.complete_lpd8_pad_hold(1, hold_gen_short, &state, &pins),
            None
        );

        // Pad 1 long press (>= 600ms): overwrites pin #2 with active lane and suppresses release jump
        let hold_gen_long = match nav.handle_device_event(&pad1_press, &state, &pins) {
            Some(MidiUiCommand::StartLpd8PadHold { slot: 1, hold_gen }) => hold_gen,
            other => panic!("expected StartLpd8PadHold on second press, got {other:?}"),
        };
        assert_ne!(hold_gen_long, hold_gen_short);
        assert_eq!(
            nav.complete_lpd8_pad_hold(1, hold_gen_long, &state, &pins),
            Some(MidiUiCommand::AssignPin {
                slot: 1,
                target: PinLaneTarget {
                    path: "/repos/alpha".into(),
                    address: "alpha/lane/feat-1".into(),
                },
            })
        );
        // Release after 600ms overwrite must NOT jump to old pin
        assert_eq!(nav.handle_device_event(&pad1_release, &state, &pins), None);

        // Long press on a slot already assigned to the active lane is a no-op and suppresses release jump
        state.active_lane_address = Some("alpha/lane/lead".into());
        let pad0_press = json!({
            "kind": "control_event",
            "port_name": "LPD8 mk2",
            "event": { "type": "pad", "index": 0, "velocity": 100 }
        });
        let pad0_release = json!({
            "kind": "control_event",
            "port_name": "LPD8 mk2",
            "event": { "type": "pad", "index": 0, "velocity": 0 }
        });
        let hold_gen_same = match nav.handle_device_event(&pad0_press, &state, &pins) {
            Some(MidiUiCommand::StartLpd8PadHold { slot: 0, hold_gen }) => hold_gen,
            other => panic!("expected StartLpd8PadHold for slot 0, got {other:?}"),
        };
        assert_eq!(
            nav.complete_lpd8_pad_hold(0, hold_gen_same, &state, &pins),
            None
        );
        assert_eq!(nav.handle_device_event(&pad0_release, &state, &pins), None);

        // clear_held() / device disconnect invalidates pending hold timers even if pad is re-pressed
        state.active_lane_address = Some("alpha/lane/feat-1".into());
        let hold_gen_before_clear = match nav.handle_device_event(&pad1_press, &state, &pins) {
            Some(MidiUiCommand::StartLpd8PadHold { slot: 1, hold_gen }) => hold_gen,
            other => panic!("expected StartLpd8PadHold before clear, got {other:?}"),
        };
        nav.clear_held();
        let hold_gen_after_clear = match nav.handle_device_event(&pad1_press, &state, &pins) {
            Some(MidiUiCommand::StartLpd8PadHold { slot: 1, hold_gen }) => hold_gen,
            other => panic!("expected StartLpd8PadHold after clear, got {other:?}"),
        };
        assert_eq!(
            nav.complete_lpd8_pad_hold(1, hold_gen_before_clear, &state, &pins),
            None,
            "stale timer from pre-clear press must be rejected"
        );
        nav.on_device_disconnected("LPD8 mk2");
        assert_eq!(
            nav.complete_lpd8_pad_hold(1, hold_gen_after_clear, &state, &pins),
            None,
            "pending hold timer must be invalidated on LPD8 disconnect"
        );
    }

    #[test]
    fn fleet_feedback_reflects_active_lane_devices_mode_pads_dim_gain_and_dedup() {
        let mut state = sample_sidebar();
        state.active_lane_address = Some("alpha/lane/lead".into());
        let pins = sample_pins();

        // Initial guard: offline & empty sidebar must NOT emit feedback
        let empty = SidebarState::default();
        assert!(!is_feedback_ready(&empty));
        let mut nav = MidiNavigationState::default();
        assert_eq!(
            nav.next_feedback_to_send(&empty, NavSection::Lanes, &pins, false, true),
            None
        );

        // Background window (accepts_target == false) must NOT emit feedback
        assert_eq!(
            nav.next_feedback_to_send(&state, NavSection::Lanes, &pins, false, false),
            None
        );

        // Foreground window emits full feedback
        let fb = nav
            .next_feedback_to_send(&state, NavSection::Lanes, &pins, true, true)
            .expect("initial feedback");
        assert_eq!(fb["fader"], Value::Null);
        assert_eq!(fb["active_lane"], json!("alpha/lane/lead"));
        assert_eq!(fb["currents"].as_array().map(Vec::len), Some(5));
        assert_eq!(
            fb["editor"],
            json!({
                "open": true,
                "section": null,
                "bank_index": 0,
                "bank_count": 0,
                "has_prev_bank": false,
                "has_next_bank": false
            })
        );

        let pads = fb["pads"].as_array().expect("pads array");
        assert_eq!(pads.len(), 8);
        // Slot 0: active lane -> gain 1.0 (#44c2b5 = 68, 194, 181)
        assert_eq!(
            pads[0],
            json!({"index": 0, "filled": true, "color": [68, 194, 181]})
        );
        // Slot 1: available non-active -> dim_gain 0.25 (#639af5 = 99, 154, 245 -> 25, 39, 61)
        assert_eq!(
            pads[1],
            json!({"index": 1, "filled": true, "color": [25, 39, 61]})
        );
        // Slot 2: offline lane -> filled=false, color=[0,0,0]
        assert_eq!(
            pads[2],
            json!({"index": 2, "filled": false, "color": [0, 0, 0]})
        );
        // Slot 3: unassigned -> filled=false, color=[0,0,0]
        assert_eq!(
            pads[3],
            json!({"index": 3, "filled": false, "color": [0, 0, 0]})
        );

        // Idempotent dedup: calling again with same state returns None
        assert_eq!(
            nav.next_feedback_to_send(&state, NavSection::Lanes, &pins, true, true),
            None
        );

        // Devices section sets active_lane to null and dims active pad
        let fb_devices = nav
            .next_feedback_to_send(&state, NavSection::Devices, &pins, true, true)
            .expect("devices feedback");
        assert_eq!(fb_devices["active_lane"], Value::Null);
        // Slot 0 now dimmed (#44c2b5 * 0.25 = 17, 49, 45)
        assert_eq!(
            fb_devices["pads"][0],
            json!({"index": 0, "filled": true, "color": [17, 49, 45]})
        );

        // Invalidating feedback forces resend on focus regain even when unchanged
        nav.invalidate_feedback();
        assert!(
            nav.next_feedback_to_send(&state, NavSection::Devices, &pins, true, true)
                .is_some()
        );

        // Also check default pin settings restored from Null
        let _default_pins = restore_pin_settings(&Value::Null, &CreoTheme::MINT_DARK);
    }

    #[test]
    fn edge_cases_feedback_guard_devices_flag_lane_index_and_extreme_deltas() {
        // node_online with repo_count > 0 but processes still empty stays guarded
        let mut booting = SidebarState::default();
        booting.activity.node_online = true;
        booting.activity.repo_count = 2;
        assert!(!is_feedback_ready(&booting));

        // node_online with repo_count == 0 is ready
        booting.activity.repo_count = 0;
        assert!(is_feedback_ready(&booting));

        // ReposLoaded with running repo(s) BEFORE LanesLoaded must NOT emit empty feedback
        // (even if daemon_active_lane already set active_lane_address or a non-running/world lane exists)
        let mut repos_only = SidebarState::default();
        repos_only.activity.node_online = true;
        repos_only.activity.repo_count = 1;
        repos_only.active_lane_address = Some("alpha/lane/lead".into());
        repos_only.processes = vec![make_repo("/repos/alpha", "alpha", Some("running"), true)];
        assert!(!is_feedback_ready(&repos_only));
        repos_only
            .lanes_by_repo
            .insert("/repos/world".into(), vec![make_lane("world", "lead")]);
        assert!(!is_feedback_ready(&repos_only));

        // Once the running repo's LanesLoaded arrives, feedback becomes ready
        repos_only
            .lanes_by_repo
            .insert("/repos/alpha".into(), vec![make_lane("alpha", "lead")]);
        assert!(is_feedback_ready(&repos_only));

        // All repos stopped (0 running repos) is ready even with empty lanes_by_repo
        let mut all_stopped = SidebarState::default();
        all_stopped.activity.node_online = true;
        all_stopped.processes = vec![make_repo("/repos/alpha", "alpha", Some("stopped"), false)];
        assert!(is_feedback_ready(&all_stopped));

        // sidebar_state.devices_active == true masks active_lane even on Lanes section
        let mut state = sample_sidebar();
        state.active_lane_address = Some("alpha/lane/lead".into());
        state.devices_active = true;
        let pins = sample_pins();
        let fb = build_fleet_feedback(&state, NavSection::Lanes, &pins, false);
        assert_eq!(fb["active_lane"], Value::Null);
        assert_eq!(fb["editor"]["open"], json!(false));

        // LPD8 pad press on unassigned slot while devices_active does not assign
        let mut nav = MidiNavigationState::default();
        assert_eq!(
            nav.handle_device_event(
                &json!({
                    "kind": "control_event",
                    "port_name": "LPD8",
                    "event": { "type": "pad", "index": 4, "velocity": 127 }
                }),
                &state,
                &pins,
            ),
            None
        );

        // lane_index boundary values
        assert_eq!(lane_index(f64::NAN, 4), None);
        assert_eq!(lane_index(f64::INFINITY, 4), None);
        assert_eq!(lane_index(0.5, 0), None);
        assert_eq!(lane_index(-1.0, 4), Some(0));
        assert_eq!(lane_index(2.0, 4), Some(3));
        assert_eq!(lane_index(0.5, 1), Some(0));

        // Extreme step_lane deltas never overflow
        state.devices_active = false;
        assert_eq!(resolve_step_lane(&state, i64::MAX), None);
        assert_eq!(resolve_step_lane(&state, i64::MIN), None);
        // Active lane not in running currents -> +1 selects first, -1 selects last
        state.active_lane_address = Some("stopped/lane/lead".into());
        assert_eq!(
            resolve_step_lane(&state, 1).map(|t| t.address),
            Some("alpha/lane/lead".into())
        );
        assert_eq!(
            resolve_step_lane(&state, -1).map(|t| t.address),
            Some("beta/lane/fix-a".into())
        );
    }

    #[test]
    fn parse_hex_rgba_converts_hex_and_clamps_alpha() {
        let c = parse_hex_rgba("#ff8000", 0.5);
        assert!((c.r - 1.0).abs() < 1e-6);
        assert!((c.g - (128.0 / 255.0)).abs() < 1e-6);
        assert!((c.b - 0.0).abs() < 1e-6);
        assert!((c.a - 0.5).abs() < 1e-6);

        let clamped_hi = parse_hex_rgba("#00ff00", 2.0);
        assert_eq!(clamped_hi.a, 1.0);
        let clamped_lo = parse_hex_rgba("#00ff00", -0.5);
        assert_eq!(clamped_lo.a, 0.0);
        let nan_alpha = parse_hex_rgba("#00ff00", f32::NAN);
        assert_eq!(nan_alpha.a, 0.0);

        let invalid = parse_hex_rgba("not-hex", 1.0);
        assert_eq!(invalid.r, 0.0);
        assert_eq!(invalid.g, 0.0);
        assert_eq!(invalid.b, 0.0);
        assert_eq!(invalid.a, 1.0);
    }

    #[test]
    fn pin_availability_rejects_stopped_removed_and_stale_paths_and_allows_world() {
        let mut state = sample_sidebar();
        state
            .lanes_by_repo
            .insert("/repos/removed".into(), vec![make_lane("removed", "lead")]);
        state.activity.world_path = Some("/repos/world".into());
        state
            .lanes_by_repo
            .insert("/repos/world".into(), vec![make_lane("world", "lead")]);

        let stopped_target = PinLaneTarget {
            path: "/repos/stopped".into(),
            address: "stopped/lane/lead".into(),
        };
        let removed_target = PinLaneTarget {
            path: "/repos/removed".into(),
            address: "removed/lane/lead".into(),
        };
        let stale_path_target = PinLaneTarget {
            path: "/repos/old-alpha".into(),
            address: "alpha/lane/lead".into(),
        };
        let world_target = PinLaneTarget {
            path: "/repos/world".into(),
            address: "world/lane/lead".into(),
        };
        let running_target = PinLaneTarget {
            path: "/repos/alpha".into(),
            address: "alpha/lane/lead".into(),
        };

        assert!(!is_pin_available(&state, &stopped_target));
        assert!(!is_pin_available(&state, &removed_target));
        assert!(!is_pin_available(&state, &stale_path_target));
        assert!(is_pin_available(&state, &world_target));
        assert!(is_pin_available(&state, &running_target));

        let mut pins = sample_pins();
        pins.slots[3] = Some(stopped_target);
        pins.slots[4] = Some(stale_path_target);
        pins.slots[5] = Some(removed_target);
        pins.slots[6] = Some(world_target.clone());
        assert_eq!(resolve_select_pin(&state, &pins, 4), None);
        assert_eq!(resolve_select_pin(&state, &pins, 5), None);
        assert_eq!(resolve_select_pin(&state, &pins, 6), None);
        assert_eq!(resolve_select_pin(&state, &pins, 7), Some(world_target));

        let fb = build_fleet_feedback(&state, NavSection::Lanes, &pins, false);
        assert_eq!(fb["pads"][0]["filled"], json!(true));
        assert_eq!(fb["pads"][3]["filled"], json!(false));
        assert_eq!(fb["pads"][4]["filled"], json!(false));
        assert_eq!(fb["pads"][5]["filled"], json!(false));
        assert_eq!(fb["pads"][6]["filled"], json!(true));
    }
}
