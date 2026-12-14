//! Embedded R-Peek Inspector (`RrailInspectorView`) driving `creo_ui_inspector`
//! pure logic, hybrid `/link` controller hub, and opt-in LNX/ROTO/nK2 `GearBridge`.
//!
//! ## Design Invariants
//! - Never instantiates standalone `creo_ui_inspector::ui::InspectorView` (which bundles
//!   `CreoTitlebar` and `set_window_always_on_top`).
//! - **0 Idle CPU**: `spawn_hybrid_hub` is lazy-started only when Inspector opens or
//!   `vp-app#0` enters `EditorMode::On`. State & hardware subscriptions are purely
//!   event-driven (`watch::Receiver::changed().await` / `poll_fn` on `mpsc`), with no
//!   32ms polling timer.
//! - **Manual Hardware Lease**: `GearBridge` defaults to `OFF` (`false`) so VP never
//!   contends with `vp midi use` or external apps at startup. Turning hardware `ON`
//!   spawns `spawn_gear_bridge_with_cleanup(None)`; turning `OFF` or quitting releases
//!   leases via `shutdown_blocking(800ms)`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoColorSwatch, CreoIcon,
    CreoIconName, CreoIconSize, CreoInput, CreoKnobBadge, CreoListGap, CreoPill, CreoPillSize,
    CreoPillVariant, CreoScrollList, CreoSegmented, CreoSegmentedSize, CreoSelect, CreoSlider,
    CreoSwitch, CreoSwitchSize, EditorMode as VpEditorMode, PresenceDot, PresenceState, logical_px,
    readable_brand_text, to_rgba, tokens,
};
use creo_ui_inspector::{
    bank::{
        InspectorTab, ROTO_SEAT_COUNT, SurfaceTabDescriptor, SurfaceTabStore, SurfaceTabVisualTier,
        build_ground_key_map, build_roto_seat_specs, build_roto_target_norms,
        build_surface_tab_descriptors, can_submit_review, collect_review_changes,
        field_is_modified, field_number_value, parse_hex_rgb, slider_spec_for,
    },
    gear_bridge::{
        GearBridgeHandle, GearBridgeSnapshot, GearHardwareEvent, GearShutdownHandle, GearUiCommand,
        spawn_gear_bridge_with_cleanup,
    },
    hub::{HubConnectionMode, HubHandle, HubStateSnapshot, spawn_hybrid_hub},
    luau::{ScriptAction, ScriptEditorState},
    protocol::{
        ControllerInbound, EditorMode as LinkEditorMode, LinkField, LinkTreeNode, SurfaceInbound,
        SurfaceSnapshot, format_review_markdown,
    },
};
use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, Focusable, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, Rgba, Role, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Task, Window, div,
};
use serde_json::{Value, json};

use super::editor_host::VP_EDITOR_SURFACE_ID;
use super::rrail::RrailTab;

pub(crate) const GEAR_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(800);
/// Slightly longer than `creo_ui_inspector::bank::LOCAL_BANNER_TTL` (5s) so sub-ms OS
/// timer undershoot never leaves an expired banner stuck on screen.
const BANNER_EXPIRE_TIMER_DURATION: Duration = Duration::from_millis(5_100);

/// Shared handle allowing `VpShell` and `cx.on_app_quit` to synchronously release
/// any active LNX gear leases before process exit.
pub(crate) type SharedGearShutdownSlot = Arc<Mutex<Option<GearShutdownHandle>>>;

#[must_use]
pub(crate) fn new_gear_shutdown_slot() -> SharedGearShutdownSlot {
    Arc::new(Mutex::new(None))
}

/// Idempotently take any active [`GearShutdownHandle`] from `slot` and block up to
/// [`GEAR_SHUTDOWN_TIMEOUT`] (800ms) for QUIC `set_enabled(false)` + `client.close()`.
pub(crate) fn shutdown_gear_slot_blocking(slot: &SharedGearShutdownSlot) {
    let handle = slot.lock().ok().and_then(|mut guard| guard.take());
    if let Some(h) = handle {
        h.shutdown_blocking(GEAR_SHUTDOWN_TIMEOUT);
    }
}

/// Convert a VP lane address key (`"<repo>/lane/<name>"` or legacy `"<repo>/root"`,
/// `"<repo>/sub/<name>"`), wire address (`"agent@..."`), or bare repo name into the
/// canonical wire agent address expected by daemon `/link`.
/// Delegates slash-containing lane keys to [`crate::lane_address::lane_key_to_wire_agent`]
/// so spawning `<unnamed>` placeholders and all address generations stay SSOT-aligned.
#[must_use]
pub fn lane_key_to_wire_address(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('@') {
        return Some(trimmed.to_string());
    }
    if trimmed.contains('/') {
        return crate::lane_address::lane_key_to_wire_agent(trimmed);
    }
    Some(format!("agent@{trimmed}"))
}

/// Whether the lazy `/link` controller hub should be spawned.
#[must_use]
pub const fn should_start_hub(
    rrail_open: bool,
    active_tab: RrailTab,
    vp_editor_mode: VpEditorMode,
) -> bool {
    (rrail_open && matches!(active_tab, RrailTab::Inspector))
        || matches!(vp_editor_mode, VpEditorMode::On)
}

/// Derive `(badge_count, lit)` for the 36px slim bar Inspector icon button.
/// Lights up in brand color when `vp-app#0` is `EditorMode::On` or any connected
/// surface holds unsent changes (`total_changes > 0`).
#[must_use]
pub const fn slim_bar_inspector_indicator(
    vp_editor_mode: VpEditorMode,
    total_changes: usize,
) -> (Option<usize>, bool) {
    let badge = if total_changes > 0 {
        Some(total_changes)
    } else {
        None
    };
    let lit = matches!(vp_editor_mode, VpEditorMode::On) || total_changes > 0;
    (badge, lit)
}

/// Choose the initial `全体 | 部品` tab for a newly connected surface:
/// if the surface declares no `semantic == "global"` fields (such as `vp-app#0`),
/// open directly on `Component` so its tree and knobs are visible on first open.
#[must_use]
pub fn preferred_initial_tab_for_surface(surface: &SurfaceSnapshot) -> InspectorTab {
    let has_global = surface.fields.iter().any(|f| f.semantic == "global");
    if has_global || (surface.fields.is_empty() && surface.tree.is_empty()) {
        InspectorTab::Global
    } else {
        InspectorTab::Component
    }
}

/// Pure state machine governing lazy hub startup, first-open `EditorMode::On` policy,
/// manual physical hardware (`ROTO / LNX`) ON/OFF lifecycle, and `VpShell` active lane
/// synchronization for the Bottom Send Dock.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InspectorLifecycleState {
    pub hub_started: bool,
    /// Manual physical hardware toggle (`ROTO / LNX / nanoKONTROL2`). Always starts `false` (OFF).
    pub hardware_enabled: bool,
    pub auto_enabled_once: bool,
    pub user_disabled_vp_editor: bool,
    /// Current `VpShell` active lane normalized to wire agent address (`agent@<repo>[/<lane>]`).
    pub shell_active_lane_wire: Option<String>,
}

impl InspectorLifecycleState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluate whether opening the Inspector tab should start the hub lazily.
    /// Returns `true` on the transition from unstarted to started.
    pub fn mark_hub_started_if_needed(
        &mut self,
        rrail_open: bool,
        active_tab: RrailTab,
        vp_editor_mode: VpEditorMode,
    ) -> bool {
        if !self.hub_started && should_start_hub(rrail_open, active_tab, vp_editor_mode) {
            self.hub_started = true;
            return true;
        }
        false
    }

    /// Called when the user opens `RrailTab::Inspector` from the slim bar or drawer tab strip.
    /// Returns `true` if `vp-app#0` should automatically switch from `Off` to `On`
    /// (first open only, respecting any explicit `Off` toggle made by the user).
    pub fn on_open_inspector_tab(&mut self, vp_editor_mode: VpEditorMode) -> bool {
        if self.auto_enabled_once || self.user_disabled_vp_editor {
            return false;
        }
        self.auto_enabled_once = true;
        vp_editor_mode == VpEditorMode::Off
    }

    /// Record an explicit user toggle of `vp-app#0`'s `EditorMode` (Inspector switch,
    /// Status Strip action, MIDI toggle, or ROTO `EDITOR` button).
    pub fn note_vp_editor_mode_explicit(&mut self, mode: VpEditorMode) {
        self.auto_enabled_once = true;
        self.user_disabled_vp_editor = mode == VpEditorMode::Off;
    }

    /// Toggle manual physical hardware (`GearBridge`). Returns `true` if the state changed.
    pub fn set_hardware_enabled(&mut self, enabled: bool) -> bool {
        if self.hardware_enabled == enabled {
            return false;
        }
        self.hardware_enabled = enabled;
        true
    }

    /// Sync the active lane address from `VpShell`. Returns `true` if the resolved wire
    /// address changed.
    pub fn set_shell_active_lane(&mut self, lane_key: Option<&str>) -> bool {
        let next = lane_key.and_then(lane_key_to_wire_address);
        if self.shell_active_lane_wire == next {
            return false;
        }
        self.shell_active_lane_wire = next;
        true
    }

    /// Resolve the default target wire lane for `ControllerInbound::Review`:
    /// 1. Explicit manual override selected in the dock (if still present in `hub_lanes`)
    /// 2. `VpShell`'s active lane (`shell_active_lane_wire`) if present in `hub_lanes`
    ///    (or directly when `hub_lanes` is empty)
    /// 3. Daemon hub's `active_lane` (if present in `hub_lanes`)
    /// 4. First available lane in `hub_lanes`
    #[must_use]
    pub fn resolve_target_lane(
        &self,
        manual_selected: Option<&str>,
        hub_lanes: &[String],
        hub_active_lane: Option<&str>,
    ) -> Option<String> {
        if let Some(manual) = manual_selected
            && hub_lanes.iter().any(|l| l == manual)
        {
            return Some(manual.to_owned());
        }
        if let Some(shell_lane) = self.shell_active_lane_wire.as_deref()
            && (hub_lanes.is_empty() || hub_lanes.iter().any(|l| l == shell_lane))
        {
            return Some(shell_lane.to_owned());
        }
        hub_active_lane
            .filter(|l| hub_lanes.iter().any(|h| h == l))
            .map(str::to_owned)
            .or_else(|| hub_lanes.first().cloned())
    }
}

/// Per-surface GPUI entity handles (independent scroll, review note input, search input).
struct SurfaceUiHandles {
    scroll: ScrollHandle,
    review_note_input: Entity<CreoInput>,
    search_input: Entity<CreoInput>,
    tree_expanded_override: bool,
}

/// Embedded R-Peek Inspector GPUI view.
pub struct RrailInspectorView {
    lifecycle: InspectorLifecycleState,
    hub: Option<HubHandle>,
    hub_snap: HubStateSnapshot,
    hub_task: Option<Task<()>>,
    gear: Option<GearBridgeHandle>,
    gear_snap: GearBridgeSnapshot,
    gear_state_task: Option<Task<()>>,
    gear_event_task: Option<Task<()>>,
    gear_shutdown_slot: SharedGearShutdownSlot,
    #[cfg(target_os = "macos")]
    coremidi_main_anchor: Option<midir::MidiInput>,
    show_unplugged_gears: bool,
    tabs_core: SurfaceTabStore,
    initialized_surface_tabs: HashSet<String>,
    tabs_ui: HashMap<String, SurfaceUiHandles>,
    field_inputs: HashMap<String, Entity<CreoInput>>,
    consumed_hub_review_status: Option<String>,
    last_review_surface_id: Option<String>,
    banner_expire_task: Option<Task<()>>,
    banner_timer_gen: u64,
}

impl RrailInspectorView {
    pub(crate) fn new(
        gear_shutdown_slot: SharedGearShutdownSlot,
        initial_active_lane: Option<&str>,
    ) -> Self {
        let mut lifecycle = InspectorLifecycleState::new();
        lifecycle.set_shell_active_lane(initial_active_lane);
        Self {
            lifecycle,
            hub: None,
            hub_snap: HubStateSnapshot::default(),
            hub_task: None,
            gear: None,
            gear_snap: GearBridgeSnapshot::default(),
            gear_state_task: None,
            gear_event_task: None,
            gear_shutdown_slot,
            #[cfg(target_os = "macos")]
            coremidi_main_anchor: None,
            show_unplugged_gears: false,
            tabs_core: SurfaceTabStore::default(),
            initialized_surface_tabs: HashSet::new(),
            tabs_ui: HashMap::new(),
            field_inputs: HashMap::new(),
            consumed_hub_review_status: None,
            last_review_surface_id: None,
            banner_expire_task: None,
            banner_timer_gen: 0,
        }
    }

    /// Lazily spawn the `/link` hybrid hub if Inspector is open or `EditorMode::On`.
    pub(crate) fn sync_lazy_hub(
        &mut self,
        rrail_open: bool,
        active_tab: RrailTab,
        vp_editor_mode: VpEditorMode,
        cx: &mut Context<Self>,
    ) {
        if self
            .lifecycle
            .mark_hub_started_if_needed(rrail_open, active_tab, vp_editor_mode)
        {
            self.start_hub(cx);
        }
    }

    /// Record opening the Inspector tab; returns `true` when `vp-app#0` should auto-enable `EditorMode::On`.
    pub(crate) fn on_open_inspector_tab(
        &mut self,
        vp_editor_mode: VpEditorMode,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_lazy_hub(true, RrailTab::Inspector, vp_editor_mode, cx);
        self.lifecycle.on_open_inspector_tab(vp_editor_mode)
    }

    pub(crate) fn note_vp_editor_mode_explicit(&mut self, mode: VpEditorMode) {
        self.lifecycle.note_vp_editor_mode_explicit(mode);
    }

    pub(crate) fn sync_shell_active_lane(
        &mut self,
        lane_key: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if self.lifecycle.set_shell_active_lane(lane_key) {
            cx.notify();
        }
    }

    #[must_use]
    pub(crate) fn total_change_count(&self) -> usize {
        self.hub_snap
            .surfaces
            .iter()
            .map(|s| collect_review_changes(s).len())
            .sum()
    }

    /// Synchronously stop `GearBridge` and release all LNX leases (`shutdown_blocking(800ms)`).
    pub(crate) fn shutdown_hardware_blocking(&mut self) {
        self.lifecycle.set_hardware_enabled(false);
        self.gear_state_task = None;
        self.gear_event_task = None;
        self.gear = None;
        self.gear_snap = GearBridgeSnapshot::default();
        self.show_unplugged_gears = false;
        shutdown_gear_slot_blocking(&self.gear_shutdown_slot);
    }

    fn start_hub(&mut self, cx: &mut Context<Self>) {
        if self.hub.is_some() {
            return;
        }
        let port = crate::daemon::default_daemon_port();
        let hub = spawn_hybrid_hub(port);
        let mut state_rx = hub.state_rx.clone();
        self.hub_snap = state_rx.borrow_and_update().clone();
        self.consumed_hub_review_status = self.hub_snap.last_review_status.clone();
        self.tabs_core.request_focus_surface(VP_EDITOR_SURFACE_ID);
        let _ = hub.cmd_tx.send(ControllerInbound::Focus {
            surface: VP_EDITOR_SURFACE_ID.into(),
        });

        self.hub_task = Some(cx.spawn(async move |this, cx| {
            while state_rx.changed().await.is_ok() {
                let snap = state_rx.borrow_and_update().clone();
                let keep = this
                    .update(cx, |view, cx| {
                        view.on_hub_snapshot(snap, cx);
                    })
                    .is_ok();
                if !keep {
                    break;
                }
            }
        }));
        self.hub = Some(hub);
        cx.notify();
    }

    fn on_hub_snapshot(&mut self, snap: HubStateSnapshot, cx: &mut Context<Self>) {
        self.hub_snap = snap;
        let live_surfaces: HashSet<&str> = self
            .hub_snap
            .surfaces
            .iter()
            .map(|s| s.surface.as_str())
            .collect();
        self.tabs_ui
            .retain(|k, _| live_surfaces.contains(k.as_str()));
        self.initialized_surface_tabs
            .retain(|k| live_surfaces.contains(k.as_str()));
        self.field_inputs.retain(|k, _| {
            k.split_once("::")
                .is_some_and(|(surf, _)| live_surfaces.contains(surf))
        });
        for s in &self.hub_snap.surfaces {
            if (!s.fields.is_empty() || !s.tree.is_empty())
                && self.initialized_surface_tabs.insert(s.surface.clone())
            {
                let pref = preferred_initial_tab_for_surface(s);
                self.tabs_core.state_mut(&s.surface).bank.set_tab(pref);
            }
        }
        if self.hub_snap.last_review_status != self.consumed_hub_review_status {
            self.consumed_hub_review_status = self.hub_snap.last_review_status.clone();
            if let Some(ack_msg) = self.consumed_hub_review_status.clone()
                && let Some(target_surf) = self
                    .last_review_surface_id
                    .clone()
                    .or_else(|| self.active_surface_id())
            {
                self.set_banner_with_expiry(&target_surf, ack_msg, cx);
            }
        }
        if self.gear.is_some() {
            self.push_hardware_projection();
        }
        cx.notify();
    }

    fn set_hardware_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if !self.lifecycle.set_hardware_enabled(enabled) {
            return;
        }
        if !enabled {
            self.shutdown_hardware_blocking();
            cx.notify();
            return;
        }

        // Anchor the process-first CoreMIDI `MIDIClientCreate` onto the macOS main thread
        // (`CFRunLoopGetMain`, pumped continuously by GPUI / `NSApplication::run`) BEFORE spawning
        // `GearBridge`'s background worker thread so dynamically created `Lnx/creo-inspector/...`
        // virtual MIDI ports remain visible to `midir` across SetEnabled / OFF->ON / USB hotplug.
        #[cfg(target_os = "macos")]
        if self.coremidi_main_anchor.is_none() {
            self.coremidi_main_anchor = midir::MidiInput::new("vp-app-inspector-coremidi").ok();
        }

        // Manual ON only: passing `None` skips the standalone `SingletonGuard` socket-cleanup hook
        // (`creo-ui-inspector` only runs this worker while the user has explicitly toggled LNX ON).
        let gear = spawn_gear_bridge_with_cleanup(None);
        if let Ok(mut guard) = self.gear_shutdown_slot.lock() {
            *guard = Some(gear.shutdown_handle());
        }

        let mut gear_state_rx = gear.state_rx.clone();
        self.gear_snap = gear_state_rx.borrow_and_update().clone();
        let gear_event_rx = Arc::clone(&gear.event_rx);

        self.gear_state_task = Some(cx.spawn(async move |this, cx| {
            while gear_state_rx.changed().await.is_ok() {
                let snap = gear_state_rx.borrow_and_update().clone();
                let keep = this
                    .update(cx, |view, cx| {
                        view.gear_snap = snap;
                        view.push_hardware_projection();
                        cx.notify();
                    })
                    .is_ok();
                if !keep {
                    break;
                }
            }
        }));

        // Pure event-driven hardware MIDI receiver (`poll_fn` releases Mutex before yielding).
        self.gear_event_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let next_ev = std::future::poll_fn(|wcx| {
                    let Ok(mut rx) = gear_event_rx.lock() else {
                        return Poll::Ready(None);
                    };
                    rx.poll_recv(wcx)
                })
                .await;
                let Some(first) = next_ev else {
                    break;
                };
                let mut batch = vec![first];
                if let Ok(mut rx) = gear_event_rx.lock() {
                    while let Ok(more) = rx.try_recv() {
                        batch.push(more);
                    }
                }
                let keep = this
                    .update(cx, |view, cx| {
                        for ev in batch {
                            view.handle_hardware_event(ev, cx);
                        }
                        view.push_hardware_projection();
                        cx.notify();
                    })
                    .is_ok();
                if !keep {
                    break;
                }
            }
        }));

        self.gear = Some(gear);
        self.push_hardware_projection();
        cx.notify();
    }

    fn set_banner_with_expiry(
        &mut self,
        surface_id: &str,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.tabs_core
            .state_mut(surface_id)
            .set_banner(message, Instant::now());
        self.schedule_banner_expiry(cx);
    }

    fn schedule_banner_expiry(&mut self, cx: &mut Context<Self>) {
        self.banner_timer_gen = self.banner_timer_gen.wrapping_add(1);
        let timer_gen = self.banner_timer_gen;
        self.banner_expire_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(BANNER_EXPIRE_TIMER_DURATION)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.banner_timer_gen != timer_gen {
                    return;
                }
                if view.tabs_core.expire_banners(Instant::now()) {
                    cx.notify();
                }
            });
        }));
    }

    fn active_surface_id(&mut self) -> Option<String> {
        self.tabs_core.resolve_active_surface_id(
            &self.hub_snap.surfaces,
            self.hub_snap.active_surface.as_deref(),
        )
    }

    fn current_surface(&mut self) -> Option<SurfaceSnapshot> {
        let active_id = self.active_surface_id()?;
        self.hub_snap
            .surfaces
            .iter()
            .find(|s| s.surface == active_id)
            .cloned()
    }

    fn send_controller_cmd(&self, cmd: ControllerInbound) {
        if let Some(hub) = &self.hub {
            let _ = hub.cmd_tx.send(cmd);
        }
    }

    fn send_surface_cmd(&self, surface_id: &str, cmd: SurfaceInbound) {
        self.send_controller_cmd(ControllerInbound::SurfaceCmd {
            surface: surface_id.to_string(),
            cmd,
        });
    }

    fn switch_to_surface(&mut self, surface_id: String, cx: &mut Context<Self>) {
        self.tabs_core.select_surface(surface_id.clone());
        self.send_controller_cmd(ControllerInbound::Focus {
            surface: surface_id,
        });
        if let Some(gear) = &self.gear {
            let _ = gear.cmd_tx.send(GearUiCommand::ReclaimAutoGears);
            self.push_hardware_projection();
        }
        cx.notify();
    }

    fn ensure_surface_ui(&mut self, surface_id: &str, cx: &mut Context<Self>) {
        if self.tabs_ui.contains_key(surface_id) {
            return;
        }
        let surf_for_note = surface_id.to_owned();
        let weak_for_note = cx.weak_entity();
        let review_note_input = cx.new(|cx| {
            CreoInput::new("メモを添えて送信（Enter で送信）…", cx).on_submit(
                move |_text, window, cx| {
                    let target = surf_for_note.clone();
                    let weak = weak_for_note.clone();
                    // `CreoInput::submit` holds an exclusive borrow on `review_note_input`;
                    // defer reading & clearing until after release.
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.submit_review_for(&target, window, cx);
                        });
                    });
                },
            )
        });

        let surf_for_search = surface_id.to_owned();
        let search_input = cx.new(|cx| CreoInput::new("項目名・CSS変数で絞り込み…", cx));
        cx.observe(&search_input, move |this, input, cx| {
            let q = input.read(cx).text().to_owned();
            let state = this.tabs_core.state_mut(&surf_for_search);
            if state.search_query != q {
                state.search_query = q;
                cx.notify();
            }
        })
        .detach();

        self.tabs_ui.insert(
            surface_id.to_owned(),
            SurfaceUiHandles {
                scroll: ScrollHandle::new(),
                review_note_input,
                search_input,
                tree_expanded_override: false,
            },
        );
    }

    fn roto_is_held(&self) -> bool {
        self.lifecycle.hardware_enabled
            && self
                .gear_snap
                .gears
                .iter()
                .any(|g| g.held_by_us && g.is_roto_native)
    }

    fn any_gear_held(&self) -> bool {
        self.lifecycle.hardware_enabled && self.gear_snap.gears.iter().any(|g| g.held_by_us)
    }

    fn held_gear_short_summary(&self) -> Option<String> {
        if !self.lifecycle.hardware_enabled {
            return None;
        }
        let names: Vec<&str> = self
            .gear_snap
            .gears
            .iter()
            .filter(|g| g.held_by_us)
            .map(|g| {
                if g.is_roto_native {
                    "ROTO"
                } else if g.gear_id.contains("nanokontrol") || g.name.contains("nanoKONTROL") {
                    "nK2"
                } else {
                    g.name.as_str()
                }
            })
            .collect();
        if names.is_empty() {
            None
        } else {
            Some(names.join("+"))
        }
    }

    fn any_luau_error(&self) -> Option<String> {
        if !self.lifecycle.hardware_enabled {
            return None;
        }
        self.gear_snap
            .gears
            .iter()
            .find_map(|g| g.luau_error.as_ref().map(|e| format!("{}: {e}", g.name)))
    }

    fn handle_hardware_event(&mut self, ev: GearHardwareEvent, cx: &mut Context<Self>) {
        match ev {
            GearHardwareEvent::Script(act) => match act {
                ScriptAction::ToggleEditor => {
                    if let Some(s) = self.current_surface() {
                        let next = if s.mode == LinkEditorMode::On {
                            LinkEditorMode::Off
                        } else {
                            LinkEditorMode::On
                        };
                        if s.surface == VP_EDITOR_SURFACE_ID {
                            self.lifecycle.note_vp_editor_mode_explicit(match next {
                                LinkEditorMode::On => VpEditorMode::On,
                                LinkEditorMode::Off => VpEditorMode::Off,
                            });
                        }
                        self.send_surface_cmd(&s.surface, SurfaceInbound::Mode { mode: next });
                    }
                }
                ScriptAction::TogglePick => {
                    if let Some(s) = self.current_surface() {
                        self.send_surface_cmd(
                            &s.surface,
                            SurfaceInbound::Pick { active: !s.picking },
                        );
                    }
                }
                ScriptAction::StepEditorTab(delta) => {
                    if let Some(id) = self.active_surface_id() {
                        self.tabs_core.state_mut(&id).bank.step_tab(delta);
                    }
                }
                ScriptAction::StepEditorBank(delta) => {
                    let roto_held = self.roto_is_held();
                    if let Some(s) = self.current_surface() {
                        let state = self.tabs_core.state_mut(&s.surface);
                        let len = state.bank.knob_fields(&s, roto_held).len();
                        state.bank.step_bank(delta, len);
                    }
                }
                ScriptAction::SetEditorKnob { slot, value } => {
                    let idx = (slot.saturating_sub(1)) as usize;
                    if let Some(surf) = self.current_surface() {
                        let next_cmd = {
                            let state = self.tabs_core.state_mut(&surf.surface);
                            let kf = state.bank.knob_fields(&surf, false);
                            let slice = state.bank.active_bank_slice(&kf);
                            slice.get(idx).and_then(|field| {
                                let cur = surf.values.get(&field.id);
                                state
                                    .bank
                                    .apply_pickup_knob(idx, value, field, cur)
                                    .map(|v| (field.id.clone(), v))
                            })
                        };
                        if let Some((fid, next_val)) = next_cmd {
                            self.send_surface_cmd(
                                &surf.surface,
                                SurfaceInbound::Set {
                                    id: fid,
                                    value: next_val,
                                },
                            );
                        }
                    }
                }
                ScriptAction::SetRotoKnob { seat, value } => {
                    let seat_idx = (seat.saturating_sub(1)) as usize;
                    if let Some(surf) = self.current_surface() {
                        let next_cmd = {
                            let state = self.tabs_core.state_mut(&surf.surface);
                            let kf = state.bank.knob_fields(&surf, true);
                            state.bank.apply_roto_seat(seat_idx, value, &kf)
                        };
                        if let Some((fid, next_val)) = next_cmd {
                            self.send_surface_cmd(
                                &surf.surface,
                                SurfaceInbound::Set {
                                    id: fid,
                                    value: next_val,
                                },
                            );
                        }
                    }
                }
                ScriptAction::SendEditorReview => {
                    if let Some(id) = self.active_surface_id() {
                        let _ = self.dispatch_review_headless(&id, cx);
                    }
                }
                ScriptAction::ResetAll => {
                    if let Some(s) = self.current_surface() {
                        self.reset_surface_all(&s.surface);
                    }
                }
                ScriptAction::StepSurface(delta) => {
                    let next_opt = self.tabs_core.step_surface(
                        &self.hub_snap.surfaces,
                        self.hub_snap.active_surface.as_deref(),
                        delta,
                    );
                    if let Some(next_id) = next_opt {
                        self.send_controller_cmd(ControllerInbound::Focus { surface: next_id });
                    }
                }
                _ => {}
            },
        }
    }

    fn reset_surface_all(&mut self, surface_id: &str) {
        let prefix = format!("{surface_id}::");
        self.field_inputs.retain(|k, _| !k.starts_with(&prefix));
        self.tabs_core.state_mut(surface_id).modified_only = false;
        self.send_surface_cmd(surface_id, SurfaceInbound::Reset { id: None });
        if self.gear.is_some() {
            self.push_hardware_projection();
        }
    }

    fn push_hardware_projection(&mut self) {
        let Some(gear_cmd_tx) = self.gear.as_ref().map(|g| g.cmd_tx.clone()) else {
            return;
        };
        let roto_held = self.roto_is_held();
        let surface_opt = self.current_surface();
        let (editor_state, roto_seats, roto_targets) = if let Some(surf) = &surface_opt {
            let tab_state = self.tabs_core.state_mut(&surf.surface);
            let kf = tab_state.bank.knob_fields(surf, roto_held);
            let slice = tab_state.bank.active_bank_slice(&kf);
            tab_state.bank.sync_bank_slots(&slice, surf);
            let count = tab_state.bank.bank_count(kf.len());
            let idx = tab_state.bank.clamped_bank_index(kf.len());
            let changes = collect_review_changes(surf);
            let mut armed_slots = [false; 8];
            for (i, slot) in tab_state.bank.pickup.iter().enumerate() {
                armed_slots[i] = roto_held || slot.armed;
            }
            let roto_kf = tab_state.bank.knob_fields(surf, true);
            let seats = build_roto_seat_specs(&roto_kf);
            let targets = build_roto_target_norms(&roto_kf, surf);
            (
                ScriptEditorState {
                    open: surf.mode == LinkEditorMode::On,
                    picking: surf.picking,
                    section: Some(tab_state.bank.tab.label().into()),
                    bank_index: if count == 0 { 0 } else { idx + 1 },
                    bank_count: count,
                    has_prev_bank: idx > 0,
                    has_next_bank: count > 0 && idx + 1 < count,
                    change_count: changes.len(),
                    armed_slots,
                },
                seats,
                Box::new(targets),
            )
        } else {
            (
                ScriptEditorState::default(),
                Vec::new(),
                Box::new([None; ROTO_SEAT_COUNT]),
            )
        };

        let _ = gear_cmd_tx.send(GearUiCommand::SyncEditorState {
            editor: editor_state,
            roto_seats,
            roto_targets,
        });
    }

    fn resolve_target_lane(&self, surface_id: &str) -> Option<String> {
        let manual = self
            .tabs_core
            .state(surface_id)
            .and_then(|s| s.selected_lane.as_deref());
        self.lifecycle.resolve_target_lane(
            manual,
            &self.hub_snap.lanes,
            self.hub_snap.active_lane.as_deref(),
        )
    }

    fn dispatch_review_headless(&mut self, surface_id: &str, cx: &mut Context<Self>) -> bool {
        let Some(surf) = self
            .hub_snap
            .surfaces
            .iter()
            .find(|s| s.surface == surface_id)
            .cloned()
        else {
            return false;
        };
        let note = self
            .tabs_ui
            .get(surface_id)
            .map(|ui| ui.review_note_input.read(cx).text().to_string())
            .unwrap_or_default();
        let changes = collect_review_changes(&surf);
        if !can_submit_review(&changes, &note) {
            self.set_banner_with_expiry(
                surface_id,
                "変更またはメモを入力してから送信してください",
                cx,
            );
            return false;
        }
        let target_lane = self.resolve_target_lane(surface_id);
        let md = format_review_markdown(
            &surf.app,
            &surf.surface,
            &note,
            surf.selection.as_ref(),
            &changes,
        );
        cx.write_to_clipboard(ClipboardItem::new_string(md));
        self.last_review_surface_id = Some(surface_id.to_owned());

        if matches!(
            self.hub_snap.mode,
            HubConnectionMode::VpControllerPeer { .. }
        ) {
            self.send_controller_cmd(ControllerInbound::Review {
                surface: surf.surface,
                app: surf.app,
                target_lane,
                note,
                selection: surf.selection,
                changes,
            });
            self.set_banner_with_expiry(
                surface_id,
                "VP wire へ送信しました（クリップボード控え済）",
                cx,
            );
        } else {
            self.set_banner_with_expiry(
                surface_id,
                "✓ Review Markdown をクリップボードへコピーしました",
                cx,
            );
        }
        true
    }

    fn submit_review_for(&mut self, surface_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.dispatch_review_headless(surface_id, cx)
            && let Some(ui) = self.tabs_ui.get(surface_id)
        {
            let input = ui.review_note_input.clone();
            input.update(cx, |inp, cx| {
                inp.set_text("", window, cx);
            });
        }
        cx.notify();
    }

    fn ensure_text_input(
        &mut self,
        surface_id: &str,
        field: &LinkField,
        current_str: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Entity<CreoInput> {
        let key = format!("{surface_id}::{}", field.id);
        if let Some(existing) = self.field_inputs.get(&key).cloned() {
            let needs_sync = !existing.focus_handle(cx).is_focused(window)
                && !existing.read(cx).is_composing()
                && existing.read(cx).text() != current_str;
            if needs_sync {
                let next_text = current_str.to_string();
                existing.update(cx, |input, cx| {
                    input.set_text(next_text, window, cx);
                });
            }
            return existing;
        }
        let initial_text = current_str.to_string();
        let surf = surface_id.to_string();
        let fid = field.id.clone();
        let weak = cx.weak_entity();
        let entity = cx.new(|cx| {
            CreoInput::new(format!("{} (Enter で適用)", field.label), cx)
                .with_text(initial_text)
                .on_submit(move |txt, _win, cx| {
                    let s = surf.clone();
                    let id = fid.clone();
                    let val = txt.to_string();
                    let _ = weak.update(cx, |this, _cx| {
                        this.send_surface_cmd(
                            &s,
                            SurfaceInbound::Set {
                                id,
                                value: json!(val),
                            },
                        );
                    });
                })
        });
        self.field_inputs.insert(key, entity.clone());
        entity
    }

    fn render_surface_pill(
        &self,
        desc: &SurfaceTabDescriptor,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.creo_theme();
        let surf_id = desc.surface_id.clone();

        let (bg, hover_bg, fg, border, weight) = match desc.tier {
            SurfaceTabVisualTier::ActiveFigure => (
                to_rgba(theme.surface_surface),
                to_rgba(theme.surface_surface),
                to_rgba(theme.text_primary),
                to_rgba(theme.brand_primary).alpha(0.55),
                FontWeight::SEMIBOLD,
            ),
            SurfaceTabVisualTier::WarmPeer => (
                to_rgba(theme.surface_bg_subtle).alpha(0.0),
                to_rgba(theme.surface_bg_emphasis),
                to_rgba(theme.text_secondary),
                to_rgba(theme.surface_border_subtle),
                FontWeight::MEDIUM,
            ),
            SurfaceTabVisualTier::LatentGround => (
                to_rgba(theme.surface_bg_subtle).alpha(0.0),
                to_rgba(theme.surface_bg_emphasis).alpha(0.6),
                to_rgba(theme.text_tertiary),
                to_rgba(theme.surface_border_subtle).alpha(0.0),
                FontWeight::NORMAL,
            ),
        };

        let dot_color = if desc.is_mode_on {
            to_rgba(theme.brand_primary)
        } else {
            to_rgba(theme.text_tertiary).alpha(0.45)
        };

        let mut pill = div()
            .id(SharedString::from(format!("rrail-insp-surf-{surf_id}")))
            .role(Role::Button)
            .aria_label(SharedString::from(desc.display_title.clone()))
            .cursor_pointer()
            .h(logical_px(24.0))
            .px(logical_px(8.0))
            .rounded(logical_px(6.0))
            .bg(bg)
            .border_1()
            .border_color(border)
            .hover(move |s| s.bg(hover_bg))
            .flex()
            .items_center()
            .gap(logical_px(5.0))
            .child(
                div()
                    .w(logical_px(6.0))
                    .h(logical_px(6.0))
                    .rounded(logical_px(tokens::RADIUS_FULL))
                    .bg(dot_color),
            )
            .child(
                div()
                    .text_size(logical_px(11.0))
                    .font_weight(weight)
                    .text_color(fg)
                    .max_w(logical_px(130.0))
                    .truncate()
                    .child(SharedString::from(desc.display_title.clone())),
            );

        if desc.change_count > 0 {
            let count_fg = readable_brand_text(&theme, theme.brand_primary_subtle);
            pill = pill.child(
                div()
                    .px(logical_px(5.0))
                    .h(logical_px(15.0))
                    .rounded(logical_px(tokens::RADIUS_FULL))
                    .bg(to_rgba(theme.brand_primary_subtle))
                    .font(cx.resolve_creo_mono_font())
                    .text_size(logical_px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(count_fg)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(SharedString::from(desc.change_count.to_string())),
            );
        }

        pill.on_click(cx.listener(move |this, _ev, _win, cx| {
            this.switch_to_surface(surf_id.clone(), cx);
        }))
        .into_any_element()
    }

    fn render_hardware_strip(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.creo_theme();
        let present_gears: Vec<_> = self
            .gear_snap
            .gears
            .iter()
            .filter(|g| g.present || g.held_by_us || g.assigned_to_us)
            .collect();
        let unplugged_gears: Vec<_> = self
            .gear_snap
            .gears
            .iter()
            .filter(|g| !g.present && !g.held_by_us && !g.assigned_to_us)
            .collect();

        let mut header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(5.0))
                    .child(
                        PresenceDot::new(
                            "rrail-insp-lnx-dot",
                            if self.gear_snap.lnx_connected {
                                PresenceState::Online
                            } else {
                                PresenceState::Offline
                            },
                        )
                        .diameter(6.0),
                    )
                    .child(
                        div()
                            .text_size(logical_px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(to_rgba(theme.text_secondary))
                            .child(SharedString::from(self.gear_snap.lnx_status.clone())),
                    ),
            );

        if !unplugged_gears.is_empty() {
            let show = self.show_unplugged_gears;
            let toggle_label = if show {
                "未接続を隠す".to_owned()
            } else {
                format!("未接続 ({})", unplugged_gears.len())
            };
            let hover_fg = to_rgba(theme.text_primary);
            header = header.child(
                div()
                    .id("rrail-insp-toggle-unplugged")
                    .role(Role::Button)
                    .cursor_pointer()
                    .text_size(logical_px(10.5))
                    .text_color(to_rgba(theme.text_tertiary))
                    .hover(move |s| s.text_color(hover_fg))
                    .on_click(cx.listener(|this, _ev, _win, cx| {
                        this.show_unplugged_gears = !this.show_unplugged_gears;
                        cx.notify();
                    }))
                    .child(SharedString::from(toggle_label)),
            );
        }

        let mut chips = div().flex().flex_wrap().items_center().gap(logical_px(5.0));

        let visible_gears = present_gears.iter().copied().chain(
            unplugged_gears
                .iter()
                .copied()
                .filter(|_| self.show_unplugged_gears),
        );

        let mut count_rendered = 0usize;
        for g in visible_gears {
            count_rendered += 1;
            let gid = g.gear_id.clone();
            let next_enable = !g.held_by_us && !g.assigned_to_us;
            let btn_label = format!("{} · {}", g.name, g.phase_label);
            let gear_cmd_tx = self.gear.as_ref().map(|h| h.cmd_tx.clone());
            chips = chips.child(
                CreoButton::new(
                    SharedString::from(format!("rrail-insp-gear-{gid}")),
                    SharedString::from(btn_label),
                )
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .selected(g.held_by_us)
                .disabled(!g.present)
                .on_click(move |_ev, _win, _cx| {
                    if let Some(tx) = &gear_cmd_tx {
                        let _ = tx.send(GearUiCommand::SetGearEnabled {
                            gear_id: gid.clone(),
                            enabled: next_enable,
                        });
                    }
                }),
            );
            if let Some(err) = &g.luau_error {
                chips = chips.child(
                    CreoPill::new(SharedString::from(format!("Luau: {err}")))
                        .variant(CreoPillVariant::Error)
                        .size(CreoPillSize::S),
                );
            }
        }

        if count_rendered == 0 {
            chips = chips.child(
                div()
                    .text_size(logical_px(10.5))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("接続中の物理機材はありません（USB / MIDI 接続で認識）"),
            );
        }

        div()
            .w_full()
            .px(logical_px(10.0))
            .py(logical_px(6.0))
            .bg(to_rgba(theme.surface_bg_subtle))
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .flex_col()
            .gap(logical_px(5.0))
            .child(header)
            .child(chips)
            .into_any_element()
    }

    fn render_tree_nodes(
        &self,
        surface_id: &str,
        selected_target_id: Option<&str>,
        nodes: &[LinkTreeNode],
        depth: usize,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.creo_theme();
        let mut out = Vec::new();
        for node in nodes {
            let nid = node.id.clone();
            let surf = surface_id.to_string();
            let is_selected = selected_target_id == Some(node.id.as_str());
            let indent_px = 12.0 + (depth as f32) * 12.0;
            let hover_bg = to_rgba(theme.surface_bg_subtle);
            let row_bg = if is_selected {
                to_rgba(theme.brand_primary_subtle)
            } else {
                to_rgba(theme.surface_bg_base).alpha(0.0)
            };
            let label_fg = if is_selected {
                readable_brand_text(&theme, theme.brand_primary_subtle)
            } else {
                to_rgba(theme.text_primary)
            };

            let meta_text = if node.count > 1 {
                format!("×{} · {}", node.count, node.knob_count)
            } else {
                format!("{}", node.knob_count)
            };

            out.push(
                div()
                    .id(SharedString::from(format!("rrail-insp-tree-{surf}-{nid}")))
                    .role(Role::Button)
                    .cursor_pointer()
                    .w_full()
                    .pl(logical_px(indent_px))
                    .pr(logical_px(12.0))
                    .py(logical_px(5.0))
                    .bg(row_bg)
                    .border_b_1()
                    .border_color(to_rgba(theme.surface_border_subtle).alpha(0.5))
                    .hover(move |s| s.bg(hover_bg))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_S))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(6.0))
                            .min_w_0()
                            .child(
                                CreoIcon::new(if node.children.is_empty() {
                                    CreoIconName::Code
                                } else {
                                    CreoIconName::TreeStructure
                                })
                                .size(CreoIconSize::Xs)
                                .color(to_rgba(theme.text_tertiary)),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                    .font_weight(if is_selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(label_fg)
                                    .truncate()
                                    .child(SharedString::from(node.label.clone())),
                            ),
                    )
                    .child(
                        div()
                            .font(cx.resolve_creo_mono_font())
                            .text_size(logical_px(10.5))
                            .text_color(to_rgba(theme.text_tertiary))
                            .flex_shrink_0()
                            .child(SharedString::from(meta_text)),
                    )
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.send_surface_cmd(
                            &surf,
                            SurfaceInbound::SelectNode { id: nid.clone() },
                        );
                        if let Some(ui) = this.tabs_ui.get_mut(&surf) {
                            ui.tree_expanded_override = false;
                        }
                        cx.notify();
                    }))
                    .into_any_element(),
            );
            if !node.children.is_empty() {
                out.extend(self.render_tree_nodes(
                    surface_id,
                    selected_target_id,
                    &node.children,
                    depth + 1,
                    cx,
                ));
            }
        }
        out
    }

    fn render_field_strip(
        &mut self,
        surface: &SurfaceSnapshot,
        field: &LinkField,
        badge: Option<CreoKnobBadge>,
        ground_key: Option<&str>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.creo_theme();
        let surf_id = surface.surface.clone();
        let fid = field.id.clone();
        let current_val = surface.values.get(&fid);
        let modified = field_is_modified(field, current_val);
        let ground_key_str = SharedString::from(ground_key.unwrap_or("").to_owned());
        let ground_accent: Option<Rgba> = field
            .accent
            .as_deref()
            .and_then(parse_hex_rgb)
            .map(|(r, g, b)| to_rgba(tokens::Rgb { r, g, b, a: 255 }));

        let control_el: AnyElement = match field.field_type.as_str() {
            "number" => {
                let spec = slider_spec_for(field);
                let num = field_number_value(field, current_val);
                let init_num = field.initial.as_f64();
                let surf_set = surf_id.clone();
                let fid_set = fid.clone();
                let surf_rst = surf_id.clone();
                let fid_rst = fid.clone();
                let weak_set = cx.weak_entity();
                let weak_rst = cx.weak_entity();
                CreoSlider::new(
                    SharedString::from(format!("rrail-sl-{surf_id}-{fid}")),
                    SharedString::from(field.label.clone()),
                    num,
                    spec,
                )
                .initial_value(init_num)
                .compact_strip(true)
                .knob_badge(badge)
                .ground_key(ground_key_str)
                .ground_accent(ground_accent)
                .modified(modified)
                .on_change(move |next, _win, cx| {
                    let s = surf_set.clone();
                    let id = fid_set.clone();
                    let val = *next;
                    let _ = weak_set.update(cx, |this, _cx| {
                        this.send_surface_cmd(
                            &s,
                            SurfaceInbound::Set {
                                id,
                                value: json!(val),
                            },
                        );
                    });
                })
                .on_reset(move |_win, cx| {
                    let s = surf_rst.clone();
                    let id = fid_rst.clone();
                    let _ = weak_rst.update(cx, |this, _cx| {
                        this.send_surface_cmd(&s, SurfaceInbound::Reset { id: Some(id) });
                    });
                })
                .into_any_element()
            }
            "boolean" => {
                let checked = current_val
                    .and_then(Value::as_bool)
                    .or_else(|| field.initial.as_bool())
                    .unwrap_or(false);
                let surf_sw = surf_id.clone();
                let fid_sw = fid.clone();
                let weak_sw = cx.weak_entity();
                CreoSwitch::new(
                    SharedString::from(format!("rrail-sw-{surf_id}-{fid}")),
                    checked,
                )
                .label(SharedString::from(field.label.clone()))
                .knob_badge(badge)
                .ground_key(ground_key_str)
                .ground_accent(ground_accent)
                .size(CreoSwitchSize::S)
                .on_change(move |next, _win, cx| {
                    let s = surf_sw.clone();
                    let id = fid_sw.clone();
                    let val = *next;
                    let _ = weak_sw.update(cx, |this, _cx| {
                        this.send_surface_cmd(
                            &s,
                            SurfaceInbound::Set {
                                id,
                                value: json!(val),
                            },
                        );
                    });
                })
                .into_any_element()
            }
            "select" => {
                let opts = field
                    .constraints
                    .as_ref()
                    .and_then(|c| c.options.clone())
                    .unwrap_or_default();
                let cur_str = current_val
                    .and_then(Value::as_str)
                    .or_else(|| field.initial.as_str())
                    .unwrap_or("");
                let sel_idx = opts.iter().position(|o| o == cur_str).unwrap_or(0);
                let opts_for_cb = opts.clone();
                let surf_sel = surf_id.clone();
                let fid_sel = fid.clone();
                let surf_rst = surf_id.clone();
                let fid_rst = fid.clone();
                let weak_sel = cx.weak_entity();
                let weak_rst = cx.weak_entity();
                CreoSelect::new(
                    SharedString::from(format!("rrail-sel-{surf_id}-{fid}")),
                    opts,
                    sel_idx,
                )
                .label(SharedString::from(field.label.clone()))
                .knob_badge(badge)
                .ground_key(ground_key_str)
                .ground_accent(ground_accent)
                .modified(modified)
                .on_select(move |idx, _win, cx| {
                    if let Some(chosen) = opts_for_cb.get(*idx).cloned() {
                        let s = surf_sel.clone();
                        let id = fid_sel.clone();
                        let _ = weak_sel.update(cx, |this, _cx| {
                            this.send_surface_cmd(
                                &s,
                                SurfaceInbound::Set {
                                    id,
                                    value: json!(chosen),
                                },
                            );
                        });
                    }
                })
                .on_reset(move |_win, cx| {
                    let s = surf_rst.clone();
                    let id = fid_rst.clone();
                    let _ = weak_rst.update(cx, |this, _cx| {
                        this.send_surface_cmd(&s, SurfaceInbound::Reset { id: Some(id) });
                    });
                })
                .into_any_element()
            }
            "color" => {
                let cur_str = current_val
                    .and_then(Value::as_str)
                    .or_else(|| field.initial.as_str())
                    .unwrap_or("");
                let input = self.ensure_text_input(&surf_id, field, cur_str, window, cx);
                let mut head = div().flex().items_center().gap(logical_px(6.0));
                head = head.child(
                    CreoColorSwatch::new(
                        SharedString::from(format!("rrail-col-{surf_id}-{fid}")),
                        SharedString::from(cur_str.to_string()),
                    )
                    .label(SharedString::from(field.label.clone())),
                );
                if !ground_key_str.is_empty() {
                    head = head.child(
                        div()
                            .font(cx.resolve_creo_mono_font())
                            .text_size(logical_px(10.0))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(ground_key_str),
                    );
                }
                div()
                    .flex()
                    .flex_col()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(head)
                    .child(input)
                    .into_any_element()
            }
            _ => {
                let cur_str = current_val
                    .and_then(Value::as_str)
                    .or_else(|| field.initial.as_str())
                    .unwrap_or("");
                if field.field_type == "readonly-text" {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(logical_px(tokens::SPACING_S))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(SharedString::from(field.label.clone())),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .font(cx.resolve_creo_mono_font())
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .truncate()
                                .child(SharedString::from(cur_str.to_string())),
                        )
                        .into_any_element()
                } else {
                    let input = self.ensure_text_input(&surf_id, field, cur_str, window, cx);
                    let mut head = div().flex().items_center().gap(logical_px(6.0));
                    head = head.child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(if modified {
                                to_rgba(theme.text_primary)
                            } else {
                                to_rgba(theme.text_secondary)
                            })
                            .child(SharedString::from(field.label.clone())),
                    );
                    if !ground_key_str.is_empty() {
                        head = head.child(
                            div()
                                .font(cx.resolve_creo_mono_font())
                                .text_size(logical_px(10.0))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(ground_key_str),
                        );
                    }
                    div()
                        .flex()
                        .flex_col()
                        .gap(logical_px(4.0))
                        .child(head)
                        .child(input)
                        .into_any_element()
                }
            }
        };

        let hover_bg = to_rgba(theme.surface_bg_subtle).alpha(0.6);
        let row_bg = if modified {
            to_rgba(theme.brand_primary_subtle).alpha(0.22)
        } else {
            to_rgba(theme.surface_bg_base).alpha(0.0)
        };
        let accent_bar = if modified {
            to_rgba(theme.brand_primary)
        } else {
            to_rgba(theme.surface_bg_base).alpha(0.0)
        };

        div()
            .w_full()
            .relative()
            .pl(logical_px(12.0))
            .pr(logical_px(12.0))
            .py(logical_px(6.0))
            .bg(row_bg)
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle).alpha(0.45))
            .hover(move |s| s.bg(hover_bg))
            .child(
                div()
                    .absolute()
                    .left(logical_px(0.0))
                    .top(logical_px(4.0))
                    .bottom(logical_px(4.0))
                    .w(logical_px(2.0))
                    .rounded(logical_px(2.0))
                    .bg(accent_bar),
            )
            .child(control_el)
            .into_any_element()
    }
    fn render_hardware_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.creo_theme();
        let hw_enabled = self.lifecycle.hardware_enabled;
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        let hw_label = if !hw_enabled {
            "LNX".to_string()
        } else if let Some(held) = self.held_gear_short_summary() {
            held
        } else {
            "LNX".to_string()
        };
        let (hw_bg, hw_border, hw_fg) = if hw_enabled {
            (
                to_rgba(theme.brand_primary_subtle),
                to_rgba(theme.brand_primary).alpha(0.45),
                readable_brand_text(&theme, theme.brand_primary_subtle),
            )
        } else {
            (
                to_rgba(theme.surface_bg_subtle),
                to_rgba(theme.surface_border_subtle),
                to_rgba(theme.text_tertiary),
            )
        };
        div()
            .id("rrail-insp-hw-toggle")
            .role(Role::Button)
            .aria_label(if hw_enabled {
                "物理コントローラ (ROTO / LNX) を OFF にして lease を解放"
            } else {
                "物理コントローラ (ROTO / LNX) を ON にする"
            })
            .cursor_pointer()
            .h(logical_px(22.0))
            .px(logical_px(6.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(hw_bg)
            .border_1()
            .border_color(hw_border)
            .hover(move |s| s.bg(hover_bg))
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .child(
                CreoIcon::new(CreoIconName::Faders)
                    .size(CreoIconSize::Xs)
                    .color(hw_fg),
            )
            .child(
                div()
                    .max_w(logical_px(80.0))
                    .truncate()
                    .font(cx.resolve_creo_mono_font())
                    .text_size(logical_px(10.0))
                    .font_weight(if hw_enabled {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(hw_fg)
                    .child(SharedString::from(hw_label)),
            )
            .on_click(cx.listener(move |this, _ev, _win, cx| {
                this.set_hardware_enabled(!hw_enabled, cx);
            }))
            .into_any_element()
    }
}

impl Drop for RrailInspectorView {
    fn drop(&mut self) {
        self.shutdown_hardware_blocking();
    }
}

impl Render for RrailInspectorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.creo_theme();
        let roto_held = self.roto_is_held();
        let any_gear_held = self.any_gear_held();
        let hw_enabled = self.lifecycle.hardware_enabled;
        let active_id = self.active_surface_id();
        let active_surface = self.current_surface();

        // 1. Surface switcher bar (`vp-app#0` + external `/link` apps)
        let tab_descriptors =
            build_surface_tab_descriptors(&self.hub_snap.surfaces, active_id.as_deref());

        let mut surface_bar = div()
            .w_full()
            .px(logical_px(10.0))
            .py(logical_px(6.0))
            .bg(to_rgba(theme.surface_bg_subtle))
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(logical_px(4.0));

        if tab_descriptors.is_empty() {
            let conn_state = match &self.hub_snap.mode {
                HubConnectionMode::VpControllerPeer { .. }
                | HubConnectionMode::StandaloneServer { .. } => PresenceState::Online,
                HubConnectionMode::Connecting => PresenceState::Reconnecting,
                HubConnectionMode::Disconnected { .. } => PresenceState::Offline,
            };
            let conn_label = match &self.hub_snap.mode {
                HubConnectionMode::VpControllerPeer { port } => format!("VP Hub :{port}"),
                HubConnectionMode::StandaloneServer { port } => format!("単体 Hub :{port}"),
                HubConnectionMode::Connecting => "Hub 接続中…".into(),
                HubConnectionMode::Disconnected { reason } => reason.clone(),
            };
            surface_bar = surface_bar
                .child(PresenceDot::new("rrail-insp-hub-dot", conn_state).diameter(6.0))
                .child(
                    div()
                        .text_size(logical_px(11.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(conn_label)),
                );
        } else {
            for desc in &tab_descriptors {
                surface_bar = surface_bar.child(self.render_surface_pill(desc, cx));
            }
        }

        if let HubConnectionMode::Disconnected { reason } = &self.hub_snap.mode
            && !tab_descriptors.is_empty()
        {
            surface_bar = surface_bar.child(
                CreoPill::new(SharedString::from(reason.clone()))
                    .variant(CreoPillVariant::Warning)
                    .size(CreoPillSize::S),
            );
        } else if let Some(luau_err) = self.any_luau_error() {
            surface_bar = surface_bar.child(
                CreoPill::new(SharedString::from(format!("Luau: {luau_err}")))
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S),
            );
        }

        // Empty waiting state when 0 surfaces are connected (still keep LNX toggle + hardware strip
        // accessible so the user can always turn hardware OFF and release active leases).
        let Some(surf) = active_surface else {
            let empty_header = div()
                .w_full()
                .px(logical_px(10.0))
                .py(logical_px(6.0))
                .bg(to_rgba(theme.surface_bg_subtle))
                .border_b_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(logical_px(4.0))
                        .child(surface_bar.border_b_0().p_0()),
                )
                .child(div().flex_shrink_0().child(self.render_hardware_toggle(cx)));

            let mut empty_root = div()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(to_rgba(theme.surface_bg_base))
                .flex()
                .flex_col()
                .child(empty_header);
            if hw_enabled {
                empty_root = empty_root.child(self.render_hardware_strip(cx));
            }
            return empty_root
                .child(
                    div()
                        .flex_1()
                        .px(logical_px(tokens::SPACING_M))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(logical_px(tokens::SPACING_S))
                        .child(
                            CreoIcon::new(CreoIconName::PlugsConnected)
                                .size(CreoIconSize::L)
                                .color(to_rgba(theme.text_tertiary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(to_rgba(theme.text_secondary))
                                .child("接続中の対象アプリを待機しています"),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(
                                    "VP 本体または /link 対応アプリが接続すると上に表示されます",
                                ),
                        ),
                )
                .into_any_element();
        };

        let surf_id = surf.surface.clone();
        self.ensure_surface_ui(&surf_id, cx);
        let (scroll_handle, search_input, review_note_input, tree_expanded_override) = {
            let ui = self.tabs_ui.get(&surf_id).expect("surface ui");
            (
                ui.scroll.clone(),
                ui.search_input.clone(),
                ui.review_note_input.clone(),
                ui.tree_expanded_override,
            )
        };

        let change_count = collect_review_changes(&surf).len();
        if change_count == 0 {
            self.tabs_core.state_mut(&surf_id).modified_only = false;
        }

        let (
            current_scope,
            modified_only,
            search_open,
            bank_count,
            bank_idx,
            badge_by_id,
            ground_key_by_id,
            visible_fields,
            collapsed_groups,
            local_banner,
        ) = {
            let tab_state = self.tabs_core.state_mut(&surf_id);
            let kf = tab_state.bank.knob_fields(&surf, roto_held);
            let slice = tab_state.bank.active_bank_slice(&kf);
            tab_state.bank.sync_bank_slots(&slice, &surf);
            let b_count = tab_state.bank.bank_count(kf.len());
            let b_idx = tab_state.bank.clamped_bank_index(kf.len());

            let roto_kf = tab_state.bank.knob_fields(&surf, true);
            let ground_keys = build_ground_key_map(&roto_kf, &surf.fields);

            let mut badges: HashMap<String, CreoKnobBadge> = HashMap::new();
            if any_gear_held {
                for (slot_i, f) in slice.iter().enumerate() {
                    let armed = roto_held || tab_state.bank.pickup[slot_i].armed;
                    if let Some(b) = CreoKnobBadge::new((slot_i + 1) as u8, armed) {
                        badges.insert(f.id.clone(), b);
                    }
                }
            }

            let filtered: Vec<LinkField> = tab_state
                .filtered_fields(&surf)
                .into_iter()
                .cloned()
                .collect();

            (
                tab_state.bank.tab,
                tab_state.modified_only,
                tab_state.search_open,
                b_count,
                b_idx,
                badges,
                ground_keys,
                filtered,
                tab_state.collapsed_groups.clone(),
                tab_state.local_banner.clone(),
            )
        };

        // 2. 1-row Context Bar (`全体 | 部品`, Pick, Editor Mode ON/OFF, Search, All Reset, manual ROTO/LNX toggle)
        let scope_labels = [SharedString::from("全体"), SharedString::from("部品")];
        let surf_for_scope = surf_id.clone();
        let scope_seg =
            CreoSegmented::new("rrail-insp-scope-seg", scope_labels, current_scope.index())
                .size(CreoSegmentedSize::S)
                .on_select(cx.listener(move |this, idx: &usize, _win, cx| {
                    let next_tab = InspectorTab::from_index(*idx);
                    let prev_idx = this.tabs_core.state_mut(&surf_for_scope).bank.tab.index();
                    if prev_idx != next_tab.index() {
                        this.tabs_core
                            .state_mut(&surf_for_scope)
                            .bank
                            .set_tab(next_tab);
                        this.push_hardware_projection();
                        cx.notify();
                    }
                }));

        let is_on = surf.mode == LinkEditorMode::On;
        let is_picking = surf.picking;
        let surf_for_pick = surf_id.clone();
        let surf_for_mode = surf_id.clone();
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        let transparent = to_rgba(theme.surface_bg_base).alpha(0.0);

        let icon_toggle = |id: &'static str,
                           icon: CreoIconName,
                           aria: &'static str,
                           active: bool,
                           disabled: bool| {
            let (bg, fg) = if active {
                (
                    to_rgba(theme.brand_primary_subtle),
                    readable_brand_text(&theme, theme.brand_primary_subtle),
                )
            } else if disabled {
                (transparent, to_rgba(theme.text_tertiary).alpha(0.4))
            } else {
                (transparent, to_rgba(theme.text_secondary))
            };
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(aria)
                .w(logical_px(24.0))
                .h(logical_px(24.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(bg)
                .when(!disabled, |d| {
                    d.cursor_pointer().hover(move |s| s.bg(hover_bg))
                })
                .flex()
                .items_center()
                .justify_center()
                .child(CreoIcon::new(icon).size(CreoIconSize::Xs).color(fg))
        };

        let left_ctx = div()
            .flex()
            .items_center()
            .gap(logical_px(5.0))
            .child(scope_seg)
            .child(
                icon_toggle(
                    "rrail-insp-pick",
                    CreoIconName::Crosshair,
                    "画面から部品を選択 (Pick)",
                    is_picking,
                    false,
                )
                .on_click(cx.listener(move |this, _ev, _win, cx| {
                    this.send_surface_cmd(
                        &surf_for_pick,
                        SurfaceInbound::Pick {
                            active: !is_picking,
                        },
                    );
                    if !is_picking {
                        this.tabs_core
                            .state_mut(&surf_for_pick)
                            .bank
                            .set_tab(InspectorTab::Component);
                        this.push_hardware_projection();
                    }
                    cx.notify();
                })),
            )
            .child(
                CreoSwitch::new("rrail-insp-mode-switch", is_on)
                    .size(CreoSwitchSize::S)
                    .on_change(cx.listener(move |this, next: &bool, _win, cx| {
                        let next_mode = if *next {
                            LinkEditorMode::On
                        } else {
                            LinkEditorMode::Off
                        };
                        if surf_for_mode == VP_EDITOR_SURFACE_ID {
                            this.lifecycle.note_vp_editor_mode_explicit(if *next {
                                VpEditorMode::On
                            } else {
                                VpEditorMode::Off
                            });
                        }
                        this.send_surface_cmd(
                            &surf_for_mode,
                            SurfaceInbound::Mode { mode: next_mode },
                        );
                        cx.notify();
                    })),
            );

        // Manual ROTO / LNX toggle pill (initial OFF)
        let hw_toggle = self.render_hardware_toggle(cx);

        let surf_for_search_btn = surf_id.clone();
        let search_input_for_clear = search_input.clone();
        let mut right_ctx = div()
            .flex()
            .items_center()
            .gap(logical_px(3.0))
            .child(hw_toggle)
            .child(
                icon_toggle(
                    "rrail-insp-search-toggle",
                    CreoIconName::Search,
                    "絞り込み検索",
                    search_open,
                    false,
                )
                .on_click(cx.listener(move |this, _ev, win, cx| {
                    let next_open = {
                        let st = this.tabs_core.state_mut(&surf_for_search_btn);
                        st.search_open = !st.search_open;
                        if !st.search_open {
                            st.search_query.clear();
                        }
                        st.search_open
                    };
                    if !next_open {
                        search_input_for_clear.update(cx, |inp, cx| {
                            inp.set_text("", win, cx);
                        });
                    }
                    cx.notify();
                })),
            );

        if change_count > 0 {
            let surf_for_reset = surf_id.clone();
            right_ctx = right_ctx.child(
                icon_toggle(
                    "rrail-insp-reset-all",
                    CreoIconName::Refresh,
                    "すべての変更を初期値に戻す",
                    false,
                    false,
                )
                .on_click(cx.listener(move |this, _ev, _win, cx| {
                    this.reset_surface_all(&surf_for_reset);
                    cx.notify();
                })),
            );
        }

        let context_bar = div()
            .w_full()
            .px(logical_px(10.0))
            .py(logical_px(5.0))
            .bg(to_rgba(theme.surface_bg_base))
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(4.0))
            .child(left_ctx)
            .child(right_ctx);

        let mut top_stack = div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(surface_bar)
            .child(context_bar);

        // Hardware strip (only when manually turned ON)
        if hw_enabled {
            top_stack = top_stack.child(self.render_hardware_strip(cx));
        }

        // Bank switcher bar (only when >1 bank or hardware gear is held)
        if bank_count > 1 || any_gear_held {
            let surf_prev = surf_id.clone();
            let surf_next = surf_id.clone();
            let bank_prev_disabled = bank_idx == 0;
            let bank_next_disabled = bank_idx + 1 >= bank_count;
            let bank_bar = div()
                .w_full()
                .px(logical_px(10.0))
                .py(logical_px(4.0))
                .bg(to_rgba(theme.surface_bg_subtle).alpha(0.6))
                .border_b_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .font(cx.resolve_creo_mono_font())
                        .text_size(logical_px(10.5))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(format!(
                            "Bank {}/{}",
                            if bank_count == 0 { 0 } else { bank_idx + 1 },
                            bank_count
                        ))),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(2.0))
                        .child(
                            icon_toggle(
                                "rrail-insp-bank-prev",
                                CreoIconName::ChevronLeft,
                                "前のバンク",
                                false,
                                bank_prev_disabled,
                            )
                            .when(!bank_prev_disabled, |d| {
                                d.on_click(cx.listener(move |this, _ev, _win, cx| {
                                    if let Some(s) = this.current_surface() {
                                        let rh = this.roto_is_held();
                                        let st = this.tabs_core.state_mut(&surf_prev);
                                        let len = st.bank.knob_fields(&s, rh).len();
                                        st.bank.step_bank(-1, len);
                                        this.push_hardware_projection();
                                        cx.notify();
                                    }
                                }))
                            }),
                        )
                        .child(
                            icon_toggle(
                                "rrail-insp-bank-next",
                                CreoIconName::ChevronRight,
                                "次のバンク",
                                false,
                                bank_next_disabled,
                            )
                            .when(!bank_next_disabled, |d| {
                                d.on_click(cx.listener(move |this, _ev, _win, cx| {
                                    if let Some(s) = this.current_surface() {
                                        let rh = this.roto_is_held();
                                        let st = this.tabs_core.state_mut(&surf_next);
                                        let len = st.bank.knob_fields(&s, rh).len();
                                        st.bank.step_bank(1, len);
                                        this.push_hardware_projection();
                                        cx.notify();
                                    }
                                }))
                            }),
                        ),
                );
            top_stack = top_stack.child(bank_bar);
        }

        if search_open {
            top_stack = top_stack.child(
                div()
                    .w_full()
                    .px(logical_px(10.0))
                    .py(logical_px(5.0))
                    .bg(to_rgba(theme.surface_bg_subtle))
                    .border_b_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .child(search_input),
            );
        }

        // 3. Component tree & Figure/Ground parameter list
        let mut list_items: Vec<AnyElement> = Vec::new();
        if current_scope == InspectorTab::Component {
            if let Some(sel) = &surf.selection {
                let surf_re_pick = surf_id.clone();
                let surf_tree_toggle = surf_id.clone();
                let has_tree = !surf.tree.is_empty();
                let fg_sel = readable_brand_text(&theme, theme.brand_primary_subtle);
                let mut actions = div().flex().items_center().gap(logical_px(4.0));
                if has_tree {
                    actions = actions.child(
                        CreoButton::new(
                            "rrail-insp-toggle-tree",
                            if tree_expanded_override {
                                "ツリー隠す"
                            } else {
                                "ツリー"
                            },
                        )
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(
                            move |this, _ev, _win, cx| {
                                if let Some(ui) = this.tabs_ui.get_mut(&surf_tree_toggle) {
                                    ui.tree_expanded_override = !ui.tree_expanded_override;
                                }
                                cx.notify();
                            },
                        )),
                    );
                }
                actions = actions.child(
                    CreoButton::new("rrail-insp-pick-another", "選び直す")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |this, _ev, _win, _cx| {
                            this.send_surface_cmd(
                                &surf_re_pick,
                                SurfaceInbound::Pick { active: true },
                            );
                        })),
                );

                list_items.push(
                    div()
                        .w_full()
                        .px(logical_px(12.0))
                        .py(logical_px(6.0))
                        .bg(to_rgba(theme.brand_primary_subtle).alpha(0.45))
                        .border_b_1()
                        .border_color(to_rgba(theme.brand_primary).alpha(0.35))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(logical_px(tokens::SPACING_S))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(logical_px(6.0))
                                .min_w_0()
                                .child(
                                    CreoIcon::new(CreoIconName::Crosshair)
                                        .size(CreoIconSize::S)
                                        .color(fg_sel),
                                )
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(fg_sel)
                                        .truncate()
                                        .child(SharedString::from(sel.target_id.clone())),
                                ),
                        )
                        .child(actions)
                        .into_any_element(),
                );
                if tree_expanded_override && has_tree {
                    list_items.extend(self.render_tree_nodes(
                        &surf_id,
                        Some(sel.target_id.as_str()),
                        &surf.tree,
                        0,
                        cx,
                    ));
                }
            } else if !surf.tree.is_empty() {
                list_items.push(
                    div()
                        .w_full()
                        .px(logical_px(12.0))
                        .py(logical_px(5.0))
                        .bg(to_rgba(theme.surface_bg_subtle).alpha(0.5))
                        .border_b_1()
                        .border_color(to_rgba(theme.surface_border_subtle))
                        .text_size(logical_px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(to_rgba(theme.text_tertiary))
                        .child("コンポーネント階層（クリックで選択）")
                        .into_any_element(),
                );
                list_items.extend(self.render_tree_nodes(&surf_id, None, &surf.tree, 0, cx));
            }
        }

        let distinct_groups: usize = {
            let mut seen = std::collections::HashSet::new();
            for f in &visible_fields {
                if let Some(g) = f.group.as_deref().filter(|s| !s.is_empty()) {
                    seen.insert(g);
                }
            }
            seen.len()
        };

        let mut last_group: Option<String> = None;
        for (field_idx, field) in visible_fields.iter().enumerate() {
            let grp = field.group.clone().filter(|g| !g.is_empty());
            if distinct_groups > 1
                && let Some(ref g_name) = grp
                && last_group.as_deref() != Some(g_name.as_str())
            {
                last_group = Some(g_name.clone());
                let is_collapsed = collapsed_groups.contains(g_name);
                let g_for_cb = g_name.clone();
                let surf_for_grp = surf_id.clone();
                let grp_hover = to_rgba(theme.surface_bg_subtle);
                list_items.push(
                    div()
                        .id(SharedString::from(format!(
                            "rrail-grp-{surf_id}-{field_idx}-{g_name}"
                        )))
                        .role(Role::Button)
                        .cursor_pointer()
                        .w_full()
                        .px(logical_px(12.0))
                        .py(logical_px(5.0))
                        .bg(to_rgba(theme.surface_bg_subtle).alpha(0.45))
                        .border_b_1()
                        .border_color(to_rgba(theme.surface_border_subtle).alpha(0.5))
                        .hover(move |s| s.bg(grp_hover))
                        .flex()
                        .items_center()
                        .gap(logical_px(5.0))
                        .child(
                            CreoIcon::new(if is_collapsed {
                                CreoIconName::ChevronRight
                            } else {
                                CreoIconName::ChevronDown
                            })
                            .size(CreoIconSize::Xs)
                            .color(to_rgba(theme.text_tertiary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(SharedString::from(g_name.clone())),
                        )
                        .on_click(cx.listener(move |this, _ev, _win, cx| {
                            this.tabs_core
                                .state_mut(&surf_for_grp)
                                .toggle_group_collapsed(&g_for_cb);
                            cx.notify();
                        }))
                        .into_any_element(),
                );
            }

            if distinct_groups > 1
                && let Some(ref g_name) = grp
                && collapsed_groups.contains(g_name)
            {
                continue;
            }

            let badge = badge_by_id.get(&field.id).copied();
            let gkey = ground_key_by_id.get(&field.id).map(String::as_str);
            let strip = self.render_field_strip(&surf, field, badge, gkey, window, cx);
            list_items.push(strip);
        }

        let scroll_list = CreoScrollList::new("rrail-inspector-fields-scroll")
            .track_scroll(&scroll_handle)
            .gap(CreoListGap::None)
            .empty_text(if modified_only {
                "変更済みの項目はありません"
            } else {
                "表示する調整項目がありません（部品を選ぶか Editor Mode を ON にしてください）"
            })
            .children(list_items);

        // 4. Bottom Send Dock (only when change_count >= 1 or status banner exists)
        let mut root = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(to_rgba(theme.surface_bg_base))
            .flex()
            .flex_col()
            .child(top_stack)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(scroll_list),
            );

        if change_count > 0 || local_banner.is_some() {
            let is_vp_hub = matches!(
                self.hub_snap.mode,
                HubConnectionMode::VpControllerPeer { .. }
            );
            let brand_fg = readable_brand_text(&theme, theme.surface_bg_subtle);
            let surf_for_filter = surf_id.clone();
            let surf_for_send = surf_id.clone();
            let surf_for_copy = surf_id.clone();
            let surf_for_dismiss = surf_id.clone();

            let mut dock = div()
                .w_full()
                .flex_shrink_0()
                .px(logical_px(10.0))
                .py(logical_px(if change_count > 0 { 8.0 } else { 6.0 }))
                .bg(to_rgba(theme.surface_bg_subtle))
                .border_t_1()
                .border_color(to_rgba(theme.brand_primary).alpha(0.38))
                .flex()
                .flex_col()
                .gap(logical_px(6.0));

            if change_count > 0 {
                let filter_bg = if modified_only {
                    to_rgba(theme.brand_primary_subtle)
                } else {
                    to_rgba(theme.surface_surface)
                };
                let filter_border = if modified_only {
                    to_rgba(theme.brand_primary)
                } else {
                    to_rgba(theme.surface_border)
                };
                let filter_fg = if modified_only {
                    readable_brand_text(&theme, theme.brand_primary_subtle)
                } else {
                    to_rgba(theme.text_secondary)
                };

                let meta_left = div()
                    .flex()
                    .items_center()
                    .gap(logical_px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(4.0))
                            .child(
                                div()
                                    .w(logical_px(6.0))
                                    .h(logical_px(6.0))
                                    .rounded(logical_px(tokens::RADIUS_FULL))
                                    .bg(to_rgba(theme.brand_primary)),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(brand_fg)
                                    .child(SharedString::from(format!("{change_count} 件の変更"))),
                            ),
                    )
                    .child(
                        div()
                            .id("rrail-dock-filter-modified")
                            .role(Role::Button)
                            .cursor_pointer()
                            .px(logical_px(6.0))
                            .py(logical_px(2.0))
                            .rounded(logical_px(tokens::RADIUS_FULL))
                            .bg(filter_bg)
                            .border_1()
                            .border_color(filter_border)
                            .text_size(logical_px(10.5))
                            .text_color(filter_fg)
                            .on_click(cx.listener(move |this, _ev, _win, cx| {
                                let st = this.tabs_core.state_mut(&surf_for_filter);
                                st.modified_only = !st.modified_only;
                                cx.notify();
                            }))
                            .child(if modified_only {
                                "変更のみ表示中"
                            } else {
                                "変更のみ絞込"
                            }),
                    );

                let mut top_meta_row = div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(6.0))
                    .child(meta_left);

                if is_vp_hub && !self.hub_snap.lanes.is_empty() {
                    let resolved_lane = self.resolve_target_lane(&surf_id);
                    if self.hub_snap.lanes.len() == 1 {
                        if let Some(single) = resolved_lane {
                            top_meta_row = top_meta_row.child(
                                div()
                                    .min_w_0()
                                    .font(cx.resolve_creo_mono_font())
                                    .text_size(logical_px(10.5))
                                    .text_color(to_rgba(theme.text_tertiary))
                                    .truncate()
                                    .child(SharedString::from(format!("→ {single}"))),
                            );
                        }
                        dock = dock.child(top_meta_row);
                    } else {
                        let lane_opts: Vec<SharedString> = self
                            .hub_snap
                            .lanes
                            .iter()
                            .cloned()
                            .map(SharedString::from)
                            .collect();
                        let lane_idx = resolved_lane
                            .as_deref()
                            .and_then(|cur| self.hub_snap.lanes.iter().position(|l| l == cur))
                            .unwrap_or(0);
                        let lanes_for_cb = self.hub_snap.lanes.clone();
                        let surf_for_lane = surf_id.clone();
                        dock = dock.child(top_meta_row).child(
                            CreoSelect::new("rrail-dock-lane-select", lane_opts, lane_idx)
                                .on_select(cx.listener(move |this, idx: &usize, _win, cx| {
                                    if let Some(chosen) = lanes_for_cb.get(*idx) {
                                        // Selecting the current active lane returns to auto-follow mode.
                                        let is_active =
                                            this.lifecycle.shell_active_lane_wire.as_deref()
                                                == Some(chosen.as_str());
                                        this.tabs_core.state_mut(&surf_for_lane).selected_lane =
                                            if is_active {
                                                None
                                            } else {
                                                Some(chosen.clone())
                                            };
                                        cx.notify();
                                    }
                                })),
                        );
                    }
                } else {
                    dock = dock.child(top_meta_row);
                }

                let note_for_copy = review_note_input.clone();
                dock = dock.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(5.0))
                        .child(div().flex_1().min_w_0().child(review_note_input))
                        .child(
                            CreoButton::new(
                                "rrail-dock-send-wire",
                                if is_vp_hub {
                                    "wire 送信"
                                } else {
                                    "MD コピー"
                                },
                            )
                            .variant(CreoButtonVariant::Primary)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(
                                move |this, _ev, win, cx| {
                                    this.submit_review_for(&surf_for_send, win, cx);
                                },
                            )),
                        )
                        .child(
                            icon_toggle(
                                "rrail-dock-copy-md",
                                CreoIconName::Copy,
                                "Review Markdown をクリップボードへコピー",
                                false,
                                false,
                            )
                            .on_click(cx.listener(
                                move |this, _ev, _win, cx| {
                                    if let Some(s) = this
                                        .hub_snap
                                        .surfaces
                                        .iter()
                                        .find(|s| s.surface == surf_for_copy)
                                        .cloned()
                                    {
                                        let note = note_for_copy.read(cx).text().to_string();
                                        let changes = collect_review_changes(&s);
                                        let md = format_review_markdown(
                                            &s.app,
                                            &s.surface,
                                            &note,
                                            s.selection.as_ref(),
                                            &changes,
                                        );
                                        cx.write_to_clipboard(ClipboardItem::new_string(md));
                                        this.set_banner_with_expiry(
                                            &surf_for_copy,
                                            "✓ Review Markdown をコピーしました",
                                            cx,
                                        );
                                        cx.notify();
                                    }
                                },
                            )),
                        ),
                );
            }

            if let Some(msg) = local_banner {
                dock = dock.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(logical_px(6.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(logical_px(10.5))
                                .text_color(to_rgba(theme.text_secondary))
                                .child(SharedString::from(msg)),
                        )
                        .child(
                            icon_toggle(
                                "rrail-dock-dismiss-banner",
                                CreoIconName::Close,
                                "ステータスメッセージを閉じる",
                                false,
                                false,
                            )
                            .on_click(cx.listener(
                                move |this, _ev, _win, cx| {
                                    this.tabs_core.state_mut(&surf_for_dismiss).clear_banner();
                                    cx.notify();
                                },
                            )),
                        ),
                );
            }

            root = root.child(dock);
        }

        root.into_any_element()
    }
}

trait DivWhenExt: Sized {
    fn when(self, cond: bool, f: impl FnOnce(Self) -> Self) -> Self {
        if cond { f(self) } else { self }
    }
}

impl<T> DivWhenExt for T {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_defaults_to_lazy_hub_and_hardware_off() {
        let state = InspectorLifecycleState::new();
        assert!(!state.hub_started);
        assert!(!state.hardware_enabled);
        assert!(!state.auto_enabled_once);
        assert!(!state.user_disabled_vp_editor);
        assert!(state.shell_active_lane_wire.is_none());
    }

    #[test]
    fn lazy_hub_starts_only_when_inspector_open_or_editor_mode_on() {
        let mut state = InspectorLifecycleState::new();
        assert!(!state.mark_hub_started_if_needed(false, RrailTab::Prs, VpEditorMode::Off));
        assert!(!state.mark_hub_started_if_needed(true, RrailTab::Logs, VpEditorMode::Off));
        assert!(!state.mark_hub_started_if_needed(false, RrailTab::Inspector, VpEditorMode::Off));
        assert!(!state.hub_started);

        // Opening Inspector tab triggers lazy hub start exactly once.
        assert!(state.mark_hub_started_if_needed(true, RrailTab::Inspector, VpEditorMode::Off));
        assert!(state.hub_started);
        assert!(!state.mark_hub_started_if_needed(true, RrailTab::Inspector, VpEditorMode::On));

        // Fresh state: `EditorMode::On` even with drawer closed starts hub lazily.
        let mut state2 = InspectorLifecycleState::new();
        assert!(state2.mark_hub_started_if_needed(false, RrailTab::Prs, VpEditorMode::On));
        assert!(state2.hub_started);
    }

    #[test]
    fn first_open_auto_enables_editor_mode_once_and_respects_explicit_off() {
        let mut state = InspectorLifecycleState::new();
        // First open with EditorMode::Off -> auto-enable!
        assert!(state.on_open_inspector_tab(VpEditorMode::Off));
        // Second open with EditorMode::Off -> do not override.
        assert!(!state.on_open_inspector_tab(VpEditorMode::Off));

        // Explicit OFF before first open is respected.
        let mut state2 = InspectorLifecycleState::new();
        state2.note_vp_editor_mode_explicit(VpEditorMode::Off);
        assert!(!state2.on_open_inspector_tab(VpEditorMode::Off));

        // First open when already On does not trigger redundant enable, and subsequent Off stays Off.
        let mut state3 = InspectorLifecycleState::new();
        assert!(!state3.on_open_inspector_tab(VpEditorMode::On));
        assert!(!state3.on_open_inspector_tab(VpEditorMode::Off));
    }

    #[test]
    fn manual_hardware_toggle_starts_off_and_reports_transitions() {
        let mut state = InspectorLifecycleState::new();
        assert!(!state.hardware_enabled);
        assert!(!state.set_hardware_enabled(false));
        assert!(state.set_hardware_enabled(true));
        assert!(state.hardware_enabled);
        assert!(!state.set_hardware_enabled(true));
        assert!(state.set_hardware_enabled(false));
        assert!(!state.hardware_enabled);
    }

    #[test]
    fn lane_key_to_wire_address_maps_root_sub_legacy_unnamed_and_passthrough() {
        assert_eq!(lane_key_to_wire_address(""), None);
        assert_eq!(lane_key_to_wire_address("   "), None);
        assert_eq!(
            lane_key_to_wire_address("vantage-point/lane/<unnamed>"),
            None
        );
        assert_eq!(lane_key_to_wire_address("vantage-point/<unnamed>"), None);
        assert_eq!(
            lane_key_to_wire_address("vantage-point/lane/lead").as_deref(),
            Some("agent@vantage-point")
        );
        assert_eq!(
            lane_key_to_wire_address("vantage-point/lane/root").as_deref(),
            Some("agent@vantage-point")
        );
        assert_eq!(
            lane_key_to_wire_address("vantage-point/lane/main").as_deref(),
            Some("agent@vantage-point")
        );
        assert_eq!(
            lane_key_to_wire_address("vantage-point/root").as_deref(),
            Some("agent@vantage-point")
        );
        assert_eq!(
            lane_key_to_wire_address("vantage-point/sub/feat-a").as_deref(),
            Some("agent@vantage-point/feat-a")
        );
        assert_eq!(
            lane_key_to_wire_address("vantage-point/lane/rrail-inspector").as_deref(),
            Some("agent@vantage-point/rrail-inspector")
        );
        assert_eq!(
            lane_key_to_wire_address("agent@creo-ui/design").as_deref(),
            Some("agent@creo-ui/design")
        );
        assert_eq!(
            lane_key_to_wire_address("creo-ui").as_deref(),
            Some("agent@creo-ui")
        );
    }

    #[test]
    fn target_lane_auto_follows_vp_shell_active_lane_and_honors_manual_override() {
        let mut state = InspectorLifecycleState::new();
        let lanes = vec![
            "agent@vantage-point".to_string(),
            "agent@vantage-point/rrail-inspector".to_string(),
            "agent@creo-ui".to_string(),
        ];

        // Tracks active lane from VpShell automatically.
        assert!(state.set_shell_active_lane(Some("vantage-point/lane/rrail-inspector")));
        assert_eq!(
            state
                .resolve_target_lane(None, &lanes, Some("agent@vantage-point"))
                .as_deref(),
            Some("agent@vantage-point/rrail-inspector")
        );

        // Switching active lane in VpShell updates default target immediately.
        assert!(state.set_shell_active_lane(Some("vantage-point/lane/lead")));
        assert_eq!(
            state
                .resolve_target_lane(None, &lanes, Some("agent@creo-ui"))
                .as_deref(),
            Some("agent@vantage-point")
        );

        // Explicit manual selection overrides active lane when still present.
        assert_eq!(
            state
                .resolve_target_lane(Some("agent@creo-ui"), &lanes, Some("agent@vantage-point"))
                .as_deref(),
            Some("agent@creo-ui")
        );

        // Stale manual selection falls back to VpShell active lane.
        assert_eq!(
            state
                .resolve_target_lane(Some("agent@deleted-repo"), &lanes, Some("agent@creo-ui"))
                .as_deref(),
            Some("agent@vantage-point")
        );

        // When active lane isn't in hub_lanes, falls back to hub_active_lane -> first lane.
        assert!(state.set_shell_active_lane(Some("other/lane/sub")));
        assert_eq!(
            state
                .resolve_target_lane(None, &lanes, Some("agent@creo-ui"))
                .as_deref(),
            Some("agent@creo-ui")
        );
        assert_eq!(
            state.resolve_target_lane(None, &lanes, None).as_deref(),
            Some("agent@vantage-point")
        );
    }

    #[test]
    fn slim_bar_indicator_lights_up_on_editor_mode_on_or_unsent_changes() {
        assert_eq!(
            slim_bar_inspector_indicator(VpEditorMode::Off, 0),
            (None, false)
        );
        assert_eq!(
            slim_bar_inspector_indicator(VpEditorMode::On, 0),
            (None, true)
        );
        assert_eq!(
            slim_bar_inspector_indicator(VpEditorMode::Off, 3),
            (Some(3), true)
        );
        assert_eq!(
            slim_bar_inspector_indicator(VpEditorMode::On, 2),
            (Some(2), true)
        );
    }

    #[test]
    fn preferred_initial_tab_selects_component_when_surface_has_no_global_fields() {
        let mk_field = |id: &str, semantic: &str| LinkField {
            id: id.into(),
            label: id.into(),
            field_type: "number".into(),
            semantic: semantic.into(),
            scope: None,
            group: None,
            order: None,
            role: None,
            persistence: None,
            constraints: None,
            initial: json!(1.0),
            css_var: None,
            short: None,
            accent: None,
        };

        let mut vp_surface = SurfaceSnapshot::new("vp-app#0".into(), "Vantage Point".into());
        vp_surface
            .fields
            .push(mk_field("shell.lrail.width", "layout"));
        assert_eq!(
            preferred_initial_tab_for_surface(&vp_surface),
            InspectorTab::Component
        );

        let mut external_surface = SurfaceSnapshot::new("site#1".into(), "creo-ui".into());
        external_surface
            .fields
            .push(mk_field("brand.hue", "global"));
        external_surface.fields.push(mk_field("card.pad", "tool"));
        assert_eq!(
            preferred_initial_tab_for_surface(&external_surface),
            InspectorTab::Global
        );
    }
}
