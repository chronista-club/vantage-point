//! Devices sidebar panel (GPUI Wave 3 full implementation):
//! - Connected MIDI / LNX Gear cards with presence dot, owner/revision/phase, `.glb`/`.json` manifest
//!   verification, Lease ON/OFF `CreoSwitch` + explicit Takeover confirmation, and Luau script status
//! - `ROTO` / `LPD8` are Inspect-only (owned by `creo-inspector`): their cards show an `Inspect 専用` pill and an
//!   "open Inspect" button instead of the VP Lease switch (`is_inspect_dedicated_gear`); a stale VP lease gets a
//!   one-click release-to-Inspect (`needs_release_to_inspect`)
//! - `Lane` Rack (`CreoRack` + `LaneRack`, nanoKONTROL2 = Lane & Session) projecting the #1..#8 pins
//!   and dispatching `S` / `R` / `LANE ◀ ▶` / `SESSION ◀ ▶` / `SET` / `CYC` back into VP (`ui/lane_rack.rs`)
//! - MIDI Lane Pins (#1..#8) backed by `midi-pins.json` (`midi:navigation` IPC) with assign/jump/unpin
//! - Live connected MIDI ports and hardware control / Luau script feedback indicator

use std::collections::BTreeMap;

use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoColorSwatch, CreoIcon, CreoIconSize,
    CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList, CreoSurface, CreoSwitch,
    CreoSwitchSize, CreoTheme, PresenceDot, PresenceState, SurfaceElevation, SurfacePadding,
    logical_px, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, div,
};
use serde_json::Value;

use super::VpShell;
use super::board_pane::rgb_to_css;
use crate::pane::DeviceSnapshot;

pub const PIN_SLOT_COUNT: usize = 8;
pub const DEFAULT_DIM_GAIN: f64 = 0.25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiScriptSummary {
    pub gear_id: String,
    pub path: String,
    pub source: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiGearEntry {
    pub gear_id: String,
    pub profile_id: String,
    pub name: String,
    pub present: bool,
    pub phase: String,
    pub client_id: Option<String>,
    pub revision: u64,
    pub lease_session_id: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MidiUseView {
    pub legacy_master_off: bool,
    pub connected: bool,
    pub error: Option<String>,
    pub request_error: Option<String>,
    pub session_id: Option<String>,
    pub sequence: u64,
    pub gears: Vec<MidiGearEntry>,
    pub supported_gears: Vec<String>,
    pub scripts: Vec<MidiScriptSummary>,
    pub scripts_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakeoverPrompt {
    pub gear_id: String,
    pub name: String,
    pub owner: String,
    pub revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GearAssetPresence {
    pub has_glb: bool,
    pub has_json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinLaneTarget {
    pub path: String,
    pub address: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PinSettings {
    pub slots: Vec<Option<PinLaneTarget>>,
    pub colors: Vec<String>,
    pub dim_gain: f64,
}

pub(crate) struct DevicesPanelState {
    pub(crate) scroll: ScrollHandle,
    pub(crate) pending_takeover: Option<TakeoverPrompt>,
    pub(crate) pending_request: bool,
    pub(crate) last_notice: Option<String>,
    pub(crate) last_active_lane: Option<PinLaneTarget>,
    pub(crate) gear_assets: BTreeMap<String, GearAssetPresence>,
    /// Lane Rack の 1U 折りたたみの手動指定（nanoKONTROL2 の Link 種別が変わった時点で捨て、自動に戻る）。
    pub(crate) lane_rack_fold_override: Option<super::lane_rack::LaneRackFoldOverride>,
}

impl Default for DevicesPanelState {
    fn default() -> Self {
        Self {
            scroll: ScrollHandle::new(),
            pending_takeover: None,
            pending_request: false,
            last_notice: None,
            last_active_lane: None,
            gear_assets: BTreeMap::new(),
            lane_rack_fold_override: None,
        }
    }
}

impl DevicesPanelState {
    pub(crate) fn refresh_gear_manifest(&mut self) {
        self.gear_assets = load_gear_manifest_from_disk();
    }

    pub(crate) fn on_midi_use_result(&mut self, payload: &Value) {
        self.pending_request = false;
        if let Some(err) = payload.get("request_error").and_then(Value::as_str) {
            self.last_notice = Some(format!("エラー: {err}"));
        } else if let Some(err) = payload.get("error").and_then(Value::as_str) {
            self.last_notice = Some(format!("MIDI サービス: {err}"));
        } else {
            self.last_notice = None;
        }
        // snapshot が届いた時だけ、古い Takeover 確認を実物に合わせて捨てる。
        // snapshot の無い応答は Gear の状態を語らないので判断しない。
        if payload.get("snapshot").is_some_and(Value::is_object) {
            prune_stale_takeover(&mut self.pending_takeover, &parse_midi_use_status(payload));
        }
    }
}

// ---------------------------------------------------------------------------
// Pure Parsers, Predicates & Pin Normalization
// ---------------------------------------------------------------------------

pub(crate) fn device_presence(dev: &DeviceSnapshot) -> PresenceState {
    if dev.held {
        PresenceState::Online
    } else if dev.present {
        PresenceState::Grace
    } else {
        PresenceState::Offline
    }
}

#[must_use]
pub fn gear_presence(gear: &MidiGearEntry, session_id: Option<&str>) -> PresenceState {
    let held_by_vp = gear.phase == "active"
        && session_id.is_some()
        && gear.lease_session_id.as_deref() == session_id;
    if held_by_vp {
        PresenceState::Online
    } else if gear.present {
        PresenceState::Grace
    } else {
        PresenceState::Offline
    }
}

#[must_use]
pub fn parse_midi_use_status(value: &Value) -> MidiUseView {
    let legacy_master_off = value
        .get("enabled")
        .and_then(Value::as_bool)
        .is_some_and(|enabled| !enabled);
    let connected = value
        .get("connected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let error = value
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let request_error = value
        .get("request_error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let snapshot = value.get("snapshot").and_then(Value::as_object);
    let sequence = snapshot
        .and_then(|s| s.get("sequence"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let session_id = snapshot
        .and_then(|s| s.get("session_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let gears = snapshot
        .and_then(|s| s.get("gears"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_gear_entry).collect())
        .unwrap_or_default();

    let supported_gears = value
        .get("supported_gears")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let scripts = value
        .get("scripts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|raw| {
                    let gear_id = raw.get("gear_id").and_then(Value::as_str)?.to_string();
                    let path = raw
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let source = raw
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("builtin")
                        .to_string();
                    let error = raw
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    Some(MidiScriptSummary {
                        gear_id,
                        path,
                        source,
                        error,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let scripts_dir = value
        .get("scripts_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    MidiUseView {
        legacy_master_off,
        connected,
        error,
        request_error,
        session_id,
        sequence,
        gears,
        supported_gears,
        scripts,
        scripts_dir,
    }
}

fn parse_gear_entry(raw: &Value) -> Option<MidiGearEntry> {
    // Support both flat (`{gear_id, profile_id, ...}`) and nested `lnx_client` (`{state: {...}, assignment: {...}}`) shapes.
    let state = raw.get("state").unwrap_or(raw);
    let gear_id = state
        .get("gear_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let profile_id = state
        .get("profile_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let name = state
        .get("name")
        .or_else(|| raw.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&gear_id)
        .to_string();
    let present = state
        .get("present")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let phase = state
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("idle")
        .to_ascii_lowercase();
    let assignment = raw.get("assignment").or_else(|| state.get("assignment"));
    let client_id = assignment
        .and_then(|a| a.get("client_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let revision = assignment
        .and_then(|a| a.get("revision"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let lease_session_id = state
        .get("lease")
        .or_else(|| raw.get("lease"))
        .and_then(|l| l.get("session_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let error = state
        .get("error")
        .or_else(|| raw.get("error"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(MidiGearEntry {
        gear_id,
        profile_id,
        name,
        present,
        phase,
        client_id,
        revision,
        lease_session_id,
        error,
    })
}

#[must_use]
pub fn is_gear_supported(gear: &MidiGearEntry, supported: &[String]) -> bool {
    if supported.is_empty() {
        return true;
    }
    supported
        .iter()
        .any(|id| id == &gear.gear_id || (!gear.profile_id.is_empty() && id == &gear.profile_id))
}

/// ROTO / LPD8 は R-Peek `Inspect`（`creo-inspector` / Setup 9）が一元所有する Inspect 専用機材。
/// VP の Lane 用 Lease（Setup 8）で掴むと取り合うので、Devices では Lease 操作を出さない。
/// profile / gear / 表示名のいずれかに、英数字トークンとして `roto*` か `lpd8*` が現れれば該当する
/// （`Protocol` のような部分一致は拾わない）。
#[must_use]
pub fn is_inspect_dedicated_gear(profile_id: &str, gear_id: &str, name: &str) -> bool {
    [profile_id, gear_id, name].iter().any(|s| {
        s.to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| t.starts_with("roto") || t.starts_with("lpd8"))
    })
}

/// Inspect 専用機材を VP がまだ握っている（旧設定の名残）か。
/// 握っている = VP に割り当て済み、またはこの session の lease が active。
#[must_use]
pub fn needs_release_to_inspect(gear: &MidiGearEntry, session_id: Option<&str>) -> bool {
    gear.client_id.as_deref() == Some("vp")
        || (gear.phase == "active"
            && session_id.is_some()
            && gear.lease_session_id.as_deref() == session_id)
}

#[must_use]
pub fn needs_takeover_confirmation(gear: &MidiGearEntry, next_enabled: bool) -> bool {
    next_enabled
        && gear
            .client_id
            .as_deref()
            .is_some_and(|owner| !owner.is_empty() && owner != "vp")
}

/// この Gear のカードに出すべき Takeover 確認を返す（無ければ `None`）。
///
/// 確認は「この Gear が、確認を求めた時と同じ owner / revision のまま、まだ VP 以外に
/// 割り当てられている」時だけ有効。owner や revision が変わったら、ユーザーが確認した
/// 前提が崩れているので出さない（Takeover は確認時の revision を `expected_revision` として送る）。
#[must_use]
pub fn active_takeover_for_gear<'a>(
    prompt: Option<&'a TakeoverPrompt>,
    gear: &MidiGearEntry,
) -> Option<&'a TakeoverPrompt> {
    prompt.filter(|p| {
        p.gear_id == gear.gear_id
            && needs_takeover_confirmation(gear, true)
            && gear.client_id.as_deref() == Some(p.owner.as_str())
            && gear.revision == p.revision
    })
}

/// snapshot に照らして、もう有効でない Takeover 確認を捨てる。
/// 対象 Gear が消えた・VP 所有 / 未割当になった・owner や revision が変わった場合。
pub fn prune_stale_takeover(prompt: &mut Option<TakeoverPrompt>, view: &MidiUseView) {
    let still_valid = prompt.as_ref().is_some_and(|p| {
        view.gears
            .iter()
            .any(|gear| active_takeover_for_gear(Some(p), gear).is_some())
    });
    if !still_valid {
        *prompt = None;
    }
}

#[must_use]
pub fn build_midi_use_set_payload(
    gear_id: &str,
    enabled: bool,
    expected_revision: u64,
    takeover: bool,
) -> Value {
    serde_json::json!({
        "set": {
            "gear_id": gear_id,
            "enabled": enabled,
            "expected_revision": expected_revision,
            "takeover": takeover,
        }
    })
}

#[must_use]
pub fn gear_status_label(gear: &MidiGearEntry, view: &MidiUseView) -> String {
    if let Some(err) = gear.error.as_deref() {
        return format!("接続エラー: {err}");
    }
    if !view.connected {
        return "状態未確認（サービス未接続）".to_string();
    }
    if view.legacy_master_off {
        return "旧 daemon の MIDI 停止中".to_string();
    }
    if gear.phase == "releasing" {
        return "切り替え中…".to_string();
    }
    if !gear.present {
        return if gear.client_id.as_deref() == Some("vp") {
            "使用 ON・未接続（接続すると再開）".to_string()
        } else {
            "未接続".to_string()
        };
    }
    if !is_gear_supported(gear, &view.supported_gears) {
        return "VP の操作割り当て未対応".to_string();
    }
    if gear.phase == "active"
        && view.session_id.is_some()
        && gear.lease_session_id == view.session_id
    {
        return "VP で使用中".to_string();
    }
    match gear.client_id.as_deref() {
        Some(owner) if !owner.is_empty() => format!("{owner} に割り当て済み"),
        _ => "使用 OFF".to_string(),
    }
}

#[must_use]
pub fn parse_gear_manifest(bytes: &[u8]) -> BTreeMap<String, GearAssetPresence> {
    let mut out = BTreeMap::new();
    let Ok(manifest) = serde_json::from_slice::<Value>(bytes) else {
        return out;
    };
    if manifest.get("schema").and_then(Value::as_u64) != Some(1) {
        return out;
    }
    let Some(gear_map) = manifest.get("gear").and_then(Value::as_object) else {
        return out;
    };
    for (id, entry) in gear_map {
        let has_glb = entry.get("glb").is_some_and(Value::is_object);
        let has_json = entry.get("json").is_some_and(Value::is_object);
        out.insert(id.clone(), GearAssetPresence { has_glb, has_json });
    }
    out
}

fn load_gear_manifest_from_disk() -> BTreeMap<String, GearAssetPresence> {
    let Some(root) = crate::gear::gear_root() else {
        return BTreeMap::new();
    };
    let Some((bytes, _ct)) = crate::gear::read_asset(&root, "manifest.json") else {
        return BTreeMap::new();
    };
    parse_gear_manifest(&bytes)
}

#[must_use]
pub fn default_pin_colors(theme: &CreoTheme) -> Vec<String> {
    let slots = [
        theme.brand_primary,
        theme.semantic_info,
        theme.brand_secondary,
        theme.semantic_warning,
        theme.semantic_success,
        theme.semantic_error,
        theme.brand_primary_hover,
        theme.brand_secondary_hover,
    ];
    slots.into_iter().map(rgb_to_css).collect()
}

fn is_valid_hex_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s.bytes().skip(1).all(|b| b.is_ascii_hexdigit())
}

#[must_use]
pub fn restore_pin_settings(value: &Value, theme: &CreoTheme) -> PinSettings {
    let fallback_colors = default_pin_colors(theme);
    let default = || PinSettings {
        slots: vec![None; PIN_SLOT_COUNT],
        colors: fallback_colors.clone(),
        dim_gain: DEFAULT_DIM_GAIN,
    };
    let Some(obj) = value.as_object() else {
        return default();
    };
    let Some(raw_slots) = obj.get("slots").and_then(Value::as_array) else {
        return default();
    };
    let Some(raw_colors) = obj.get("colors").and_then(Value::as_array) else {
        return default();
    };
    if raw_slots.len() != raw_colors.len()
        || (raw_slots.len() != 4 && raw_slots.len() != PIN_SLOT_COUNT)
    {
        return default();
    }
    let mut colors = fallback_colors.clone();
    for (i, c) in raw_colors.iter().enumerate() {
        let Some(hex) = c.as_str().filter(|s| is_valid_hex_color(s)) else {
            return default();
        };
        colors[i] = hex.to_string();
    }
    let mut slots = vec![None; PIN_SLOT_COUNT];
    for (i, entry) in raw_slots.iter().enumerate() {
        if entry.is_null() {
            continue;
        }
        let Some(path) = entry
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return default();
        };
        let Some(address) = entry
            .get("address")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return default();
        };
        slots[i] = Some(PinLaneTarget {
            path: path.to_string(),
            address: address.to_string(),
        });
    }
    let dim_gain = obj
        .get("dimGain")
        .and_then(Value::as_f64)
        .filter(|g| g.is_finite() && (0.0..=1.0).contains(g))
        .unwrap_or(DEFAULT_DIM_GAIN);

    PinSettings {
        slots,
        colors,
        dim_gain,
    }
}

#[must_use]
pub fn assign_pin_slot(
    settings: &PinSettings,
    slot: usize,
    target: Option<PinLaneTarget>,
) -> PinSettings {
    if slot >= PIN_SLOT_COUNT {
        return settings.clone();
    }
    let mut next = settings.clone();
    let Some(new_t) = target else {
        // 解除: 対象スロットだけ空にする
        if let Some(existing) = next.slots.get_mut(slot) {
            *existing = None;
        }
        return next;
    };
    // 自 Lane が既に別スロットにいるなら、更新先の旧住人を元スロットへ戻して交換にする
    let prev_slot = next
        .slots
        .iter()
        .take(PIN_SLOT_COUNT)
        .position(|cur| cur.as_ref().is_some_and(|t| t.address == new_t.address));
    let displaced = match prev_slot {
        Some(from) if from != slot => next.slots.get(slot).cloned().flatten(),
        _ => None,
    };
    let swap_back = prev_slot.filter(|&from| from != slot);
    // 壊れたデータの重複は一意性のため消す（更新先・戻し先は後で書く）
    for existing in next.slots.iter_mut() {
        if existing
            .as_ref()
            .is_some_and(|t| t.address == new_t.address)
        {
            *existing = None;
        }
    }
    if let Some(existing) = next.slots.get_mut(slot) {
        *existing = Some(new_t);
    }
    if let Some(from) = swap_back
        && let Some(existing) = next.slots.get_mut(from)
    {
        *existing = displaced;
    }
    next
}

#[must_use]
pub fn pin_settings_to_json(settings: &PinSettings) -> Value {
    let slots: Vec<Value> = settings
        .slots
        .iter()
        .map(|slot| match slot {
            Some(target) => serde_json::json!({
                "path": target.path,
                "address": target.address,
            }),
            None => Value::Null,
        })
        .collect();
    serde_json::json!({
        "slots": slots,
        "colors": settings.colors,
        "dimGain": settings.dim_gain,
    })
}

#[must_use]
pub fn pin_number_of(pins: &PinSettings, address: &str) -> Option<usize> {
    if address.is_empty() {
        return None;
    }
    pins.slots
        .iter()
        .take(PIN_SLOT_COUNT)
        .position(|slot| slot.as_ref().is_some_and(|t| t.address == address))
        .map(|idx| idx + 1)
}

#[must_use]
pub fn pin_number_of_target(pins: &PinSettings, path: &str, address: &str) -> Option<usize> {
    if path.is_empty() || address.is_empty() {
        return None;
    }
    pins.slots
        .iter()
        .take(PIN_SLOT_COUNT)
        .position(|slot| {
            slot.as_ref()
                .is_some_and(|t| t.path == path && t.address == address)
        })
        .map(|idx| idx + 1)
}

#[must_use]
pub fn first_free_pin_slot(pins: &PinSettings) -> Option<usize> {
    (0..PIN_SLOT_COUNT).find(|&idx| pins.slots.get(idx).is_none_or(Option::is_none))
}

#[must_use]
pub fn short_lane_label(address: &str) -> String {
    let repo = address.split('/').next().unwrap_or(address);
    let lane = address.rsplit('/').next().unwrap_or("");
    if lane.is_empty() || lane == repo {
        repo.to_string()
    } else {
        format!("{repo}/{lane}")
    }
}

// ---------------------------------------------------------------------------
// GPUI Rendering
// ---------------------------------------------------------------------------

#[must_use]
pub(crate) fn resolve_assignable_lane_in(
    state: &crate::pane::SidebarState,
    last_active_lane: Option<&PinLaneTarget>,
) -> Option<PinLaneTarget> {
    if let Some((repo_path, lane)) = super::workspace::find_active_lane_in(state) {
        let candidate = PinLaneTarget {
            path: repo_path.to_string(),
            address: lane.address.key(),
        };
        if super::midi_navigation::is_pin_available(state, &candidate) {
            return Some(candidate);
        }
    }
    if let Some(last) = last_active_lane
        && super::midi_navigation::is_pin_available(state, last)
    {
        return Some(last.clone());
    }
    for proc in super::lanes_panel::ordered_repos(state) {
        if let Some(lanes) = state.lanes_by_repo.get(&proc.path) {
            for lane in lanes {
                let candidate = PinLaneTarget {
                    path: proc.path.clone(),
                    address: lane.address.key(),
                };
                if super::midi_navigation::is_pin_available(state, &candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub(crate) fn resolve_assignable_lane(shell: &VpShell) -> Option<PinLaneTarget> {
    resolve_assignable_lane_in(
        &shell.ui.sidebar_state,
        shell.devices_panel.last_active_lane.as_ref(),
    )
}

pub(crate) fn render_devices_panel(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let midi_view = shell
        .ui
        .last_midi_use_result
        .as_ref()
        .map(parse_midi_use_status);
    let fallback_devices = &shell.ui.sidebar_state.devices;
    let gear_count = midi_view.as_ref().map_or(fallback_devices.len(), |v| {
        v.gears.len().max(fallback_devices.len())
    });
    let connected = midi_view.as_ref().is_some_and(|v| v.connected);

    // 1. Header
    let header = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .pt(logical_px(tokens::SPACING_M))
        .pb(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoIcon::new(super::lrail::section_icon(super::NavSection::Devices))
                        .size(CreoIconSize::S)
                        .rgb(theme.brand_primary),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child("Devices"),
                )
                .child(
                    CreoPill::new(SharedString::from(format!("{gear_count}")))
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(4.0))
                .child(
                    PresenceDot::new(
                        "devices-service-dot",
                        if connected {
                            PresenceState::Online
                        } else if midi_view.is_some() {
                            PresenceState::Offline
                        } else {
                            PresenceState::Grace
                        },
                    )
                    .diameter(8.0),
                )
                .child(
                    CreoButton::new("devices-refresh-btn", "更新")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .disabled(shell.devices_panel.pending_request)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.refresh_midi_devices(cx);
                        })),
                ),
        );

    let mut sections: Vec<AnyElement> = Vec::new();

    // 2. Service / Request Status Notices
    if let Some(ref view) = midi_view {
        if !view.connected {
            sections.push(
                CreoPill::new(SharedString::from(
                    view.error
                        .clone()
                        .unwrap_or_else(|| "LNX MIDI サービス未接続".to_string()),
                ))
                .variant(CreoPillVariant::Warning)
                .size(CreoPillSize::S)
                .into_any_element(),
            );
        }
        if view.legacy_master_off {
            sections.push(
                CreoPill::new("旧 daemon MIDI 停止中（daemon 再起動で有効化）")
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S)
                    .into_any_element(),
            );
        }
    }
    if let Some(ref notice) = shell.devices_panel.last_notice {
        let variant = if notice.starts_with("エラー:") {
            CreoPillVariant::Error
        } else {
            CreoPillVariant::Warning
        };
        sections.push(
            CreoPill::new(SharedString::from(notice.clone()))
                .variant(variant)
                .size(CreoPillSize::S)
                .into_any_element(),
        );
    }

    // 3. Connected Gear Cards
    sections.push(
        div()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(to_rgba(theme.text_secondary))
            .child("LNX Gear / MIDI Lease")
            .into_any_element(),
    );

    if let Some(ref view) = midi_view
        && !view.gears.is_empty()
    {
        for (idx, gear) in view.gears.iter().enumerate() {
            sections.push(render_rich_gear_card(shell, gear, view, idx, cx));
        }
    } else if !fallback_devices.is_empty() {
        for dev in fallback_devices {
            sections.push(render_fallback_gear_card(shell, dev, cx));
        }
    } else {
        sections.push(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("接続中の MIDI / Gear デバイスはありません")
                .into_any_element(),
        );
    }

    // 4〜6. Lane Rack / MIDI Lane Pins / Luau Scripts（R-Peek の HostSlot `vp.midi_navigation` と共有）
    sections.extend(render_midi_navigation_sections(
        shell,
        midi_view.as_ref(),
        cx,
    ));

    let body = CreoScrollList::new("devices-panel-scroll")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::M)
        .track_scroll(&shell.devices_panel.scroll)
        .children(sections);

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(body)
        .into_any_element()
}

fn render_rich_gear_card(
    shell: &VpShell,
    gear: &MidiGearEntry,
    view: &MidiUseView,
    idx: usize,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let presence = gear_presence(gear, view.session_id.as_deref());
    let supported = is_gear_supported(gear, &view.supported_gears);
    let checked = gear.client_id.as_deref() == Some("vp");
    let switch_disabled = !view.connected
        || view.legacy_master_off
        || !supported
        || gear.phase == "releasing"
        || shell.devices_panel.pending_request;

    let assets = shell
        .devices_panel
        .gear_assets
        .get(&gear.gear_id)
        .or_else(|| shell.devices_panel.gear_assets.get(&gear.profile_id));

    let script = view.scripts.iter().find(|s| {
        s.gear_id == gear.gear_id || (!gear.profile_id.is_empty() && s.gear_id == gear.profile_id)
    });

    let status_text = gear_status_label(gear, view);

    // ROTO / LPD8 は Inspect 専用。VP の Lease トグルは出さず、Inspect への導線だけを置く
    let inspect_only = is_inspect_dedicated_gear(&gear.profile_id, &gear.gear_id, &gear.name);
    let release_needed = inspect_only && needs_release_to_inspect(gear, view.session_id.as_deref());

    let weak = cx.weak_entity();
    let gear_for_toggle = gear.clone();
    let gear_for_release = gear.clone();
    // 解放ボタンもスイッチと同じ理由で押せなくする（未接続・旧 master 停止・解放中・要求中）。
    // Inspect 専用なので「対応 Gear か」は問わない。単なる「開く」は常に押せる
    let release_disabled = release_needed
        && (!view.connected
            || view.legacy_master_off
            || gear.phase == "releasing"
            || shell.devices_panel.pending_request);

    // 2 行コンパクト: 2 行目は状態 + メタ情報を「 · 」で 1 行にまとめて truncate する。
    // Luau のエラーだけは見落とさないよう、ある時に限り独立した追加行で出す。
    let luau_error = script.and_then(|sc| sc.error.clone());
    let luau_label = script.and_then(|sc| {
        if sc.error.is_some() {
            None
        } else if sc.source == "user" {
            let file = std::path::Path::new(&sc.path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("user");
            Some(format!("Luau: {file}"))
        } else {
            Some("Luau: builtin".to_string())
        }
    });
    let subtitle = compact_gear_subtitle(
        &status_text,
        gear.revision,
        gear.client_id.as_deref(),
        assets.is_some_and(|a| a.has_glb),
        assets.is_some_and(|a| a.has_json),
        luau_label.as_deref(),
    );

    // Takeover 確認は対象 Gear のカードの中だけに出す（エリア先頭には出さない）
    let takeover = active_takeover_for_gear(shell.devices_panel.pending_takeover.as_ref(), gear)
        .filter(|_| !inspect_only)
        .map(|prompt| render_inline_takeover(prompt, idx, &theme, cx));
    let has_takeover = takeover.is_some();

    CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        // 既定の縁取りは render 時に後から積まれて border_color を上書きするので、
        // 確認中は既定を外して自前の警告色の縁取りを効かせる（太さは同じ 1px）
        .bordered(!has_takeover)
        .map_div(move |d| {
            let d = d.w_full().flex().flex_col().gap(logical_px(4.0));
            if has_takeover {
                // 確認待ちのカードだと一目で分かるよう、控えめな警告の縁取り
                d.border_1().border_color(warning_tint(&theme, 0.55))
            } else {
                d
            }
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .min_w_0()
                        .child(
                            PresenceDot::new(
                                SharedString::from(format!("dev-rich-dot-{idx}")),
                                presence,
                            )
                            .diameter(8.0),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .truncate()
                                .child(SharedString::from(gear.name.clone())),
                        ),
                )
                .child(if inspect_only {
                    CreoPill::new("Inspect 専用")
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S)
                        .into_any_element()
                } else {
                    CreoSwitch::new(
                        SharedString::from(format!("dev-lease-switch-{idx}")),
                        checked,
                    )
                    .size(CreoSwitchSize::S)
                    .disabled(switch_disabled)
                    .on_change(move |next, _win, cx| {
                        let next_enabled = *next;
                        let target = gear_for_toggle.clone();
                        let _ = weak.update(cx, |shell, cx| {
                            shell.request_gear_lease_toggle(&target, next_enabled, cx);
                        });
                    })
                    .into_any_element()
                }),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .truncate()
                .child(SharedString::from(subtitle)),
        )
        .children(luau_error.map(|err| {
            div()
                .w_full()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.semantic_error_text))
                .truncate()
                .child(SharedString::from(format!("Luau err: {err}")))
        }))
        .children(inspect_only.then(|| {
            let (label, variant) = if release_needed {
                ("VP から解放して Inspect へ渡す", CreoButtonVariant::Danger)
            } else {
                ("Inspect を開く", CreoButtonVariant::Secondary)
            };
            CreoButton::new(
                SharedString::from(format!("devices-inspect-open-{idx}")),
                label,
            )
            .disabled(release_disabled)
            .variant(variant)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                // 旧設定で VP が握っていれば、先に VP 側の Lease を OFF にしてから Inspect を開く
                if release_needed {
                    shell.request_gear_lease_toggle(&gear_for_release, false, cx);
                }
                shell.reveal_tool(super::rrail::RrailTab::Inspector, cx);
            }))
            .into_any_element()
        }))
        .children(takeover)
        .into_any_element()
}

/// Gear カード 2 行目の 1 行サブタイトル（状態 + メタ情報を「 · 」区切り）。
#[must_use]
fn compact_gear_subtitle(
    status: &str,
    revision: u64,
    owner: Option<&str>,
    has_glb: bool,
    has_json: bool,
    luau: Option<&str>,
) -> String {
    let mut parts = vec![status.to_string(), format!("rev {revision}")];
    if let Some(o) = owner {
        parts.push(format!("owner:{o}"));
    }
    if has_glb {
        parts.push(".glb".into());
    }
    if has_json {
        parts.push(".json".into());
    }
    if let Some(l) = luau {
        parts.push(l.to_string());
    }
    parts.join(" · ")
}

/// Takeover 確認の文言。デバイス名はカード見出しにあるので owner だけを語る。
#[must_use]
pub fn takeover_message(prompt: &TakeoverPrompt) -> String {
    format!("{} に割り当て済みです。VP に切り替えますか？", prompt.owner)
}

/// 警告色を α で薄めた色（確認待ちカードの控えめな縁取り・区切り線用）。
fn warning_tint(theme: &CreoTheme, alpha: f32) -> gpui::Rgba {
    let mut c = to_rgba(theme.semantic_warning);
    c.a = (c.a * alpha).clamp(0.0, 1.0);
    c
}

/// カード内の Takeover 確認領域（上境界線 + 控えめな警告トーン）。
/// デバイス名はカード見出しに出ているので、文言では繰り返さない。
fn render_inline_takeover(
    prompt: &TakeoverPrompt,
    idx: usize,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let gear_id = prompt.gear_id.clone();
    let revision = prompt.revision;
    div()
        .w_full()
        .mt(logical_px(tokens::SPACING_XS))
        .pt(logical_px(tokens::SPACING_XS))
        .border_t_1()
        .border_color(warning_tint(theme, 0.35))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.semantic_warning_text))
                .child(SharedString::from(takeover_message(prompt))),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoButton::new(
                        SharedString::from(format!("devices-takeover-confirm-{idx}")),
                        "Takeover (VP に切替)",
                    )
                    .variant(CreoButtonVariant::Danger)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.confirm_gear_takeover(gear_id.clone(), revision, cx);
                    })),
                )
                .child(
                    CreoButton::new(
                        SharedString::from(format!("devices-takeover-cancel-{idx}")),
                        "キャンセル",
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                        shell.cancel_gear_takeover(cx);
                    })),
                ),
        )
        .into_any_element()
}

fn render_fallback_gear_card(
    shell: &VpShell,
    dev: &DeviceSnapshot,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let state = device_presence(dev);
    let assets = shell.devices_panel.gear_assets.get(&dev.gear_id);

    let mut badges = div().flex().items_center().gap(logical_px(4.0)).child(
        CreoPill::new(if dev.held {
            "Held"
        } else if dev.present {
            "Present"
        } else {
            "Offline"
        })
        .variant(if dev.held {
            CreoPillVariant::Success
        } else {
            CreoPillVariant::Neutral
        })
        .size(CreoPillSize::S),
    );

    if let Some(a) = assets {
        if a.has_glb {
            badges = badges.child(
                CreoPill::new(".glb")
                    .variant(CreoPillVariant::Info)
                    .size(CreoPillSize::S),
            );
        }
        if a.has_json {
            badges = badges.child(
                CreoPill::new(".json")
                    .variant(CreoPillVariant::Info)
                    .size(CreoPillSize::S),
            );
        }
    }

    CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| d.w_full().flex().items_center().justify_between())
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    PresenceDot::new(
                        SharedString::from(format!("dev-dot-{}", dev.gear_id)),
                        state,
                    )
                    .diameter(8.0),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(dev.name.clone())),
                ),
        )
        .child(badges)
        .into_any_element()
}

fn render_midi_pins_section(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let pins = restore_pin_settings(shell.runtime.midi_pins.borrow().value(), &theme);
    let assignable = resolve_assignable_lane(shell);

    let mut rows = div().w_full().flex().flex_col().gap(logical_px(4.0));

    for slot in 0..PIN_SLOT_COUNT {
        let number = slot + 1;
        let pin = pins.slots.get(slot).and_then(|s| s.clone());
        let color = pins
            .colors
            .get(slot)
            .cloned()
            .unwrap_or_else(|| rgb_to_css(theme.brand_primary));

        let mut row = div()
            .w_full()
            .px(logical_px(tokens::SPACING_XS))
            .py(logical_px(4.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(to_rgba(theme.surface_surface))
            .border_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(6.0))
                    .min_w_0()
                    .flex_1()
                    .child(CreoColorSwatch::new(
                        SharedString::from(format!("midi-pin-swatch-{number}")),
                        SharedString::from(color),
                    ))
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(to_rgba(theme.text_secondary))
                            .child(SharedString::from(format!("#{number}"))),
                    )
                    .child(match pin.clone() {
                        Some(target) => {
                            let is_avail = super::midi_navigation::is_pin_available(
                                &shell.ui.sidebar_state,
                                &target,
                            );
                            let label = short_lane_label(&target.address);
                            let mut jump = div()
                                .id(SharedString::from(format!("midi-pin-jump-{number}")))
                                .flex_1()
                                .min_w_0()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(if is_avail {
                                    theme.text_primary
                                } else {
                                    theme.text_tertiary
                                }))
                                .truncate()
                                .child(SharedString::from(if is_avail {
                                    label
                                } else {
                                    format!("{label} (offline)")
                                }));
                            if is_avail {
                                jump = jump.cursor_pointer().on_click(cx.listener(
                                    move |shell, _ev, _win, cx| {
                                        shell.select_pin_by_number(number, cx);
                                    },
                                ));
                            }
                            jump.into_any_element()
                        }
                        None => div()
                            .flex_1()
                            .min_w_0()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child("未割当")
                            .into_any_element(),
                    }),
            );

        let mut btn_group = div().flex().items_center().gap(logical_px(2.0));
        if let Some(ref target) = assignable {
            let assign_target = target.clone();
            let already_same = pin.as_ref().is_some_and(|cur| {
                cur.path == assign_target.path && cur.address == assign_target.address
            });
            if !already_same {
                btn_group = btn_group.child(
                    CreoButton::new(
                        SharedString::from(format!("midi-pin-assign-{number}")),
                        if pin.is_some() { "上書" } else { "割当" },
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.set_midi_pin(slot, Some(assign_target.clone()), cx);
                    })),
                );
            }
        }
        if pin.is_some() {
            btn_group = btn_group.child(
                CreoButton::new(SharedString::from(format!("midi-pin-clear-{number}")), "✕")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.set_midi_pin(slot, None, cx);
                    })),
            );
        }
        row = row.child(btn_group);
        rows = rows.child(row);
    }

    let assign_caption = match assignable {
        Some(t) => format!("割当対象 Lane: {}", short_lane_label(&t.address)),
        None => "割当可能な Lane がありません".to_string(),
    };

    div()
        .w_full()
        .pt(logical_px(tokens::SPACING_XS))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div().flex().items_center().justify_between().child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(to_rgba(theme.text_secondary))
                    .child("MIDI Lane Pins (#1–#8)"),
            ),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(SharedString::from(assign_caption)),
        )
        .child(rows)
        .into_any_element()
}

/// Devices パネルと R-Peek Plugin の `HostSlot { slot_id: "vp.midi_navigation" }` が共有する 3 セクション:
/// Lane Rack（nanoKONTROL2 = Lane & Session、#1..#8 ピンと双方向）・MIDI Lane Pins (#1..#8)・
/// Luau Scripts & Live Hardware Status。描画元は 1 つ（コードを複製しない）。
pub(crate) fn render_midi_navigation_sections(
    shell: &VpShell,
    midi_view: Option<&MidiUseView>,
    cx: &mut Context<VpShell>,
) -> Vec<AnyElement> {
    vec![
        super::lane_rack::render_lane_rack_section(shell, midi_view, cx),
        render_midi_pins_section(shell, cx),
        render_hardware_and_scripts_section(shell, midi_view, cx),
    ]
}

fn render_hardware_and_scripts_section(
    shell: &VpShell,
    midi_view: Option<&MidiUseView>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let gear_dir = crate::gear::gear_root()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "—".into());

    let mut box_el = div()
        .w_full()
        .pt(logical_px(tokens::SPACING_XS))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_secondary))
                .child("Hardware / Luau Status"),
        );

    // Recent hardware control / script feedback
    if let Some(ref act) = shell.ui.last_device_activity {
        box_el = box_el.child(
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::Xs)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(logical_px(4.0))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(4.0))
                        .min_w_0()
                        .child(
                            CreoPill::new(SharedString::from(act.kind.clone()))
                                .variant(CreoPillVariant::Brand)
                                .size(CreoPillSize::S),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_primary))
                                .truncate()
                                .child(SharedString::from(format!(
                                    "{}: {}",
                                    act.source, act.summary
                                ))),
                        ),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(format!("#{}", act.seq))),
                ),
        );
    }

    // Connected MIDI ports
    if !shell.ui.connected_midi_ports.is_empty() {
        let mut port_list = div().flex().flex_col().gap(logical_px(4.0));
        for port in shell.ui.connected_midi_ports.values() {
            let mut pills = div().flex().items_center().gap(logical_px(4.0));
            if port.has_input {
                pills = pills.child(
                    CreoPill::new("IN")
                        .variant(CreoPillVariant::Neutral)
                        .size(CreoPillSize::S),
                );
            }
            if port.has_output {
                pills = pills.child(
                    CreoPill::new("OUT")
                        .variant(CreoPillVariant::Neutral)
                        .size(CreoPillSize::S),
                );
            }
            if port.held {
                pills = pills.child(
                    CreoPill::new("Held")
                        .variant(CreoPillVariant::Success)
                        .size(CreoPillSize::S),
                );
            }
            port_list = port_list.child(
                div()
                    .w_full()
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(3.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(to_rgba(theme.surface_surface))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(4.0))
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_primary))
                            .truncate()
                            .child(SharedString::from(port.port_name.clone())),
                    )
                    .child(pills),
            );
        }
        box_el = box_el.child(port_list);
    }

    if let Some(dir) = midi_view.and_then(|v| v.scripts_dir.as_deref()) {
        box_el = box_el.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(SharedString::from(format!("Luau scripts: {dir}"))),
        );
    }

    box_el
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(SharedString::from(format!("Gear root: {gear_dir}"))),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// VpShell Devices Actions
// ---------------------------------------------------------------------------

impl VpShell {
    pub(crate) fn remember_active_lane_for_devices(&mut self) {
        if let Some((repo_path, lane)) =
            super::workspace::find_active_lane_in(&self.ui.sidebar_state)
        {
            let addr = lane.address.key();
            if !super::world_center::is_world_lane_in(&self.ui.sidebar_state, repo_path, &addr) {
                self.devices_panel.last_active_lane = Some(PinLaneTarget {
                    path: repo_path.to_string(),
                    address: addr,
                });
            }
        }
    }

    pub(crate) fn refresh_midi_devices(&mut self, cx: &mut Context<Self>) {
        self.devices_panel.refresh_gear_manifest();
        self.devices_panel.pending_request = true;
        crate::app::dispatch_window_event(
            crate::events::AppEvent::MidiUseCommand {
                payload: serde_json::json!({}),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn request_gear_lease_toggle(
        &mut self,
        gear: &MidiGearEntry,
        next_enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if needs_takeover_confirmation(gear, next_enabled) {
            self.devices_panel.pending_takeover = Some(TakeoverPrompt {
                gear_id: gear.gear_id.clone(),
                name: gear.name.clone(),
                owner: gear.client_id.clone().unwrap_or_default(),
                revision: gear.revision,
            });
            cx.notify();
            return;
        }
        self.devices_panel.pending_takeover = None;
        self.devices_panel.pending_request = true;
        crate::app::dispatch_window_event(
            crate::events::AppEvent::MidiUseCommand {
                payload: build_midi_use_set_payload(
                    &gear.gear_id,
                    next_enabled,
                    gear.revision,
                    false,
                ),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn confirm_gear_takeover(
        &mut self,
        gear_id: String,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        self.devices_panel.pending_takeover = None;
        self.devices_panel.pending_request = true;
        crate::app::dispatch_window_event(
            crate::events::AppEvent::MidiUseCommand {
                payload: build_midi_use_set_payload(&gear_id, true, revision, true),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn cancel_gear_takeover(&mut self, cx: &mut Context<Self>) {
        self.devices_panel.pending_takeover = None;
        cx.notify();
    }
}

/// Remove every slot pointing to `target` (including corrupt duplicates).
#[must_use]
pub(crate) fn clear_pin_slots_for_target(
    pins: &PinSettings,
    target: &PinLaneTarget,
) -> PinSettings {
    let mut next = pins.clone();
    next.slots.resize(PIN_SLOT_COUNT, None);
    for slot in next.slots.iter_mut().take(PIN_SLOT_COUNT) {
        if slot.as_ref() == Some(target) {
            *slot = None;
        }
    }
    next
}

impl VpShell {
    /// ピンを書き換える前に、他の書き手の変更を取り込む。
    pub(crate) fn refresh_midi_pins(&self) {
        if self.runtime.midi_pins.borrow_mut().refresh_from_disk() {
            self.lanes_panel
                .spatial
                .borrow_mut()
                .refresh_processings_order();
        }
    }

    pub(crate) fn set_midi_pin(
        &mut self,
        slot: usize,
        target: Option<PinLaneTarget>,
        cx: &mut Context<Self>,
    ) {
        let theme = self.creo_theme(cx);
        self.refresh_midi_pins();
        let current = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
        let next = assign_pin_slot(&current, slot, target);
        // サイドバーがホバー中でも並びを即時に反映する（lanes_panel の ✕ ボタンと同じ）
        self.lanes_panel
            .spatial
            .borrow_mut()
            .refresh_processings_order();
        let settings_str = pin_settings_to_json(&next).to_string();
        let msg = serde_json::json!({
            "t": "midi:navigation",
            "settings": settings_str,
        })
        .to_string();
        self.send_sidebar_ipc(&msg);
        self.sync_midi_feedback(cx);
        cx.notify();
    }

    pub(crate) fn clear_midi_pin_target(&mut self, target: &PinLaneTarget, cx: &mut Context<Self>) {
        let theme = self.creo_theme(cx);
        self.refresh_midi_pins();
        let current = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
        let next = clear_pin_slots_for_target(&current, target);
        self.lanes_panel
            .spatial
            .borrow_mut()
            .refresh_processings_order();
        let settings_str = pin_settings_to_json(&next).to_string();
        let msg = serde_json::json!({
            "t": "midi:navigation",
            "settings": settings_str,
        })
        .to_string();
        self.send_sidebar_ipc(&msg);
        self.sync_midi_feedback(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::compact_gear_subtitle;

    #[test]
    fn compact_subtitle_joins_meta_on_one_line() {
        assert_eq!(
            compact_gear_subtitle("接続中", 3, Some("vp"), true, true, Some("Luau: builtin")),
            "接続中 · rev 3 · owner:vp · .glb · .json · Luau: builtin"
        );
        assert_eq!(
            compact_gear_subtitle("未接続", 1, None, false, false, None),
            "未接続 · rev 1"
        );
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn device_presence_maps_held_present_offline() {
        let held = DeviceSnapshot {
            gear_id: "roto".into(),
            name: "ROTO".into(),
            present: true,
            held: true,
        };
        let present = DeviceSnapshot {
            held: false,
            ..held.clone()
        };
        let offline = DeviceSnapshot {
            present: false,
            ..present.clone()
        };
        assert_eq!(device_presence(&held), PresenceState::Online);
        assert_eq!(device_presence(&present), PresenceState::Grace);
        assert_eq!(device_presence(&offline), PresenceState::Offline);
    }

    #[test]
    fn parse_midi_use_status_reads_gears_scripts_and_takeover_conditions() {
        let payload = json!({
            "enabled": true,
            "connected": true,
            "snapshot": {
                "sequence": 12,
                "session_id": "sess-vp-1",
                "gears": [
                    {
                        "state": {
                            "gear_id": "roto",
                            "profile_id": "roto-control",
                            "name": "ROTO-CONTROL",
                            "present": true,
                            "phase": "active",
                            "lease": {"session_id": "sess-vp-1"}
                        },
                        "assignment": {"client_id": "vp", "revision": 7}
                    },
                    {
                        "gear_id": "nk2",
                        "profile_id": "nanokontrol2",
                        "name": "nanoKONTROL2",
                        "present": true,
                        "phase": "idle",
                        "assignment": {"client_id": "daw", "revision": 3}
                    }
                ]
            },
            "supported_gears": ["roto-control", "nanokontrol2"],
            "scripts": [
                {"gear_id": "roto-control", "path": "/scripts/roto.luau", "source": "user", "error": null}
            ],
            "scripts_dir": "/scripts"
        });

        let view = parse_midi_use_status(&payload);
        assert!(view.connected);
        assert!(!view.legacy_master_off);
        assert_eq!(view.gears.len(), 2);
        assert_eq!(
            gear_presence(&view.gears[0], view.session_id.as_deref()),
            PresenceState::Online
        );
        assert_eq!(gear_status_label(&view.gears[0], &view), "VP で使用中");
        assert!(!needs_takeover_confirmation(&view.gears[0], true));

        assert_eq!(
            gear_presence(&view.gears[1], view.session_id.as_deref()),
            PresenceState::Grace
        );
        assert_eq!(
            gear_status_label(&view.gears[1], &view),
            "daw に割り当て済み"
        );
        assert!(needs_takeover_confirmation(&view.gears[1], true));
        assert!(!needs_takeover_confirmation(&view.gears[1], false));

        let set_payload = build_midi_use_set_payload("nk2", true, 3, true);
        assert_eq!(set_payload["set"]["gear_id"], "nk2");
        assert_eq!(set_payload["set"]["expected_revision"], 3);
        assert_eq!(set_payload["set"]["takeover"], true);
    }

    #[test]
    fn restore_and_assign_pin_settings_deduplicates_lane_across_slots() {
        let theme = CreoTheme::MINT_DARK;
        let restored = restore_pin_settings(&Value::Null, &theme);
        assert_eq!(restored.slots.len(), PIN_SLOT_COUNT);
        assert_eq!(restored.colors.len(), PIN_SLOT_COUNT);

        let lane_a = PinLaneTarget {
            path: "/repos/vp".into(),
            address: "vp/lane/lead".into(),
        };
        let step1 = assign_pin_slot(&restored, 0, Some(lane_a.clone()));
        assert_eq!(step1.slots[0], Some(lane_a.clone()));

        let step2 = assign_pin_slot(&step1, 3, Some(lane_a.clone()));
        assert_eq!(step2.slots[0], None);
        assert_eq!(step2.slots[3], Some(lane_a));

        let serialized = pin_settings_to_json(&step2);
        let roundtrip = restore_pin_settings(&serialized, &theme);
        assert_eq!(roundtrip.slots, step2.slots);
        assert_eq!(roundtrip.colors, step2.colors);
    }

    fn pin_target(name: &str) -> PinLaneTarget {
        PinLaneTarget {
            path: "/repos/vp".into(),
            address: format!("vp/lane/{name}"),
        }
    }

    fn pins_with(slots: &[(usize, &str)]) -> PinSettings {
        let mut pins = restore_pin_settings(&Value::Null, &CreoTheme::MINT_DARK);
        for (i, name) in slots {
            pins.slots[*i] = Some(pin_target(name));
        }
        pins
    }

    #[test]
    fn assign_pin_slot_swaps_with_occupied_destination() {
        let pins = pins_with(&[(0, "a"), (1, "b")]);
        let next = assign_pin_slot(&pins, 1, Some(pin_target("a")));
        assert_eq!(next.slots[1], Some(pin_target("a")));
        assert_eq!(next.slots[0], Some(pin_target("b")));
        assert_eq!(next.colors, pins.colors);
    }

    #[test]
    fn assign_pin_slot_moves_into_empty_destination() {
        let pins = pins_with(&[(0, "a")]);
        let next = assign_pin_slot(&pins, 3, Some(pin_target("a")));
        assert_eq!(next.slots[3], Some(pin_target("a")));
        assert_eq!(next.slots[0], None);
    }

    #[test]
    fn assign_pin_slot_overwrites_when_lane_is_unassigned() {
        let pins = pins_with(&[(1, "b")]);
        let next = assign_pin_slot(&pins, 1, Some(pin_target("c")));
        assert_eq!(next.slots[1], Some(pin_target("c")));
        assert!(
            next.slots
                .iter()
                .flatten()
                .all(|t| t.address != "vp/lane/b")
        );
    }

    #[test]
    fn assign_pin_slot_same_slot_is_noop() {
        let pins = pins_with(&[(0, "x"), (1, "a"), (2, "y")]);
        let next = assign_pin_slot(&pins, 1, Some(pin_target("a")));
        assert_eq!(next.slots, pins.slots);
    }

    #[test]
    fn assign_pin_slot_none_clears_only_target_slot() {
        let pins = pins_with(&[(0, "a"), (1, "b")]);
        let next = assign_pin_slot(&pins, 0, None);
        assert_eq!(next.slots[0], None);
        assert_eq!(next.slots[1], Some(pin_target("b")));
    }

    #[test]
    fn clear_pin_slots_for_target_removes_all_duplicate_slots() {
        let dup = pin_target("dup");
        let other = pin_target("other");
        let pins = pins_with(&[(0, "dup"), (2, "other"), (5, "dup")]);
        let cleared = clear_pin_slots_for_target(&pins, &dup);
        assert_eq!(cleared.slots[0], None);
        assert_eq!(cleared.slots[2], Some(other));
        assert_eq!(cleared.slots[5], None);
    }

    #[test]
    fn assign_pin_slot_restores_uniqueness_from_corrupt_duplicates() {
        let pins = pins_with(&[(0, "a"), (1, "b"), (4, "a")]);
        let next = assign_pin_slot(&pins, 1, Some(pin_target("a")));
        assert_eq!(next.slots[1], Some(pin_target("a")));
        assert_eq!(next.slots[0], Some(pin_target("b")));
        assert_eq!(next.slots[4], None);
    }

    #[test]
    fn parse_gear_manifest_detects_glb_and_json_entries() {
        let bytes = br#"{"schema":1,"gear":{"roto":{"glb":{"bytes":10,"sha256":"aa"},"json":{"bytes":5,"sha256":"bb"}},"lpd8":{"json":{"bytes":5,"sha256":"cc"}}}}"#;
        let map = parse_gear_manifest(bytes);
        assert_eq!(
            map.get("roto"),
            Some(&GearAssetPresence {
                has_glb: true,
                has_json: true
            })
        );
        assert_eq!(
            map.get("lpd8"),
            Some(&GearAssetPresence {
                has_glb: false,
                has_json: true
            })
        );
    }

    #[test]
    fn pin_number_of_and_first_free_pin_slot_track_slots_accurately() {
        let theme = CreoTheme::MINT_DARK;
        let mut pins = restore_pin_settings(&Value::Null, &theme);
        assert_eq!(pin_number_of(&pins, "vp/lane/lead"), None);
        assert_eq!(pin_number_of(&pins, ""), None);
        assert_eq!(first_free_pin_slot(&pins), Some(0));

        pins = assign_pin_slot(
            &pins,
            0,
            Some(PinLaneTarget {
                path: "/repos/vp".into(),
                address: "vp/lane/lead".into(),
            }),
        );
        pins = assign_pin_slot(
            &pins,
            2,
            Some(PinLaneTarget {
                path: "/repos/vp".into(),
                address: "vp/lane/sub".into(),
            }),
        );
        assert_eq!(pin_number_of(&pins, "vp/lane/lead"), Some(1));
        assert_eq!(pin_number_of(&pins, "vp/lane/sub"), Some(3));
        assert_eq!(pin_number_of(&pins, "vp/lane/other"), None);
        assert_eq!(first_free_pin_slot(&pins), Some(1));

        for slot in 0..PIN_SLOT_COUNT {
            pins = assign_pin_slot(
                &pins,
                slot,
                Some(PinLaneTarget {
                    path: "/repos/vp".into(),
                    address: format!("vp/lane/s{slot}"),
                }),
            );
        }
        assert_eq!(pin_number_of(&pins, "vp/lane/s7"), Some(8));
        assert_eq!(first_free_pin_slot(&pins), None);

        // `pin_number_of_target` requires both path and address to match (rejects stale paths)
        assert_eq!(
            pin_number_of_target(&pins, "/repos/vp", "vp/lane/s7"),
            Some(8)
        );
        assert_eq!(
            pin_number_of_target(&pins, "/repos/old-vp", "vp/lane/s7"),
            None
        );
    }

    #[test]
    fn resolve_assignable_lane_in_skips_stopped_and_removed_repos() {
        let mut state = crate::pane::SidebarState::default();
        let make_lane = |repo: &str, name: &str| -> crate::daemon_wire::LaneInfo {
            serde_json::from_value(json!({
                "address": {"repo": repo, "name": name, "key": format!("{repo}/lane/{name}")},
                "state": "running"
            }))
            .unwrap()
        };
        state.processes.push(crate::pane::RepoPaneState {
            path: "/repos/stopped".into(),
            name: "stopped".into(),
            expanded: false,
            state: Some("stopped".into()),
            atlas: None,
        });
        state
            .lanes_by_repo
            .insert("/repos/stopped".into(), vec![make_lane("stopped", "lead")]);
        state
            .lanes_by_repo
            .insert("/repos/removed".into(), vec![make_lane("removed", "lead")]);

        let stopped_last = PinLaneTarget {
            path: "/repos/stopped".into(),
            address: "stopped/lane/lead".into(),
        };
        state.active_lane_address = Some("stopped/lane/lead".into());
        assert_eq!(
            resolve_assignable_lane_in(&state, Some(&stopped_last)),
            None
        );

        // Adding a running repo yields its lane as assignable fallback
        state.processes.push(crate::pane::RepoPaneState {
            path: "/repos/live".into(),
            name: "live".into(),
            expanded: true,
            state: Some("running".into()),
            atlas: None,
        });
        state
            .lanes_by_repo
            .insert("/repos/live".into(), vec![make_lane("live", "lead")]);
        assert_eq!(
            resolve_assignable_lane_in(&state, Some(&stopped_last)),
            Some(PinLaneTarget {
                path: "/repos/live".into(),
                address: "live/lane/lead".into(),
            })
        );
    }

    fn takeover_gear(gear_id: &str, owner: Option<&str>, revision: u64) -> MidiGearEntry {
        MidiGearEntry {
            gear_id: gear_id.into(),
            profile_id: String::new(),
            name: gear_id.to_uppercase(),
            present: true,
            phase: "idle".into(),
            client_id: owner.map(str::to_string),
            revision,
            lease_session_id: None,
            error: None,
        }
    }

    fn prompt_for(gear: &MidiGearEntry) -> TakeoverPrompt {
        TakeoverPrompt {
            gear_id: gear.gear_id.clone(),
            name: gear.name.clone(),
            owner: gear.client_id.clone().unwrap_or_default(),
            revision: gear.revision,
        }
    }

    fn view_with(gears: Vec<MidiGearEntry>) -> MidiUseView {
        MidiUseView {
            connected: true,
            gears,
            ..MidiUseView::default()
        }
    }

    #[test]
    fn takeover_message_names_owner_without_repeating_device_name() {
        let prompt = prompt_for(&takeover_gear("nk2", Some("daw"), 3));
        assert_eq!(
            takeover_message(&prompt),
            "daw に割り当て済みです。VP に切り替えますか？"
        );
    }

    #[test]
    fn active_takeover_for_gear_matches_only_the_target_gear() {
        let nk2 = takeover_gear("nk2", Some("daw"), 3);
        let roto = takeover_gear("roto", Some("daw"), 5);
        let prompt = prompt_for(&nk2);

        assert_eq!(active_takeover_for_gear(Some(&prompt), &nk2), Some(&prompt));
        // 別 Gear のカードには漏れない（同じ owner が他機材を持っていても）
        assert_eq!(active_takeover_for_gear(Some(&prompt), &roto), None);
        assert_eq!(active_takeover_for_gear(None, &nk2), None);
    }

    #[test]
    fn active_takeover_for_gear_hides_when_takeover_no_longer_needed() {
        let prompt = prompt_for(&takeover_gear("nk2", Some("daw"), 3));

        // 既に vp 所有になった
        let now_vp = takeover_gear("nk2", Some("vp"), 4);
        assert_eq!(active_takeover_for_gear(Some(&prompt), &now_vp), None);
        // 未割当になった
        let unassigned = takeover_gear("nk2", None, 4);
        assert_eq!(active_takeover_for_gear(Some(&prompt), &unassigned), None);
        // 別の owner に移った / revision が進んだ（確認した前提が変わった）
        let other_owner = takeover_gear("nk2", Some("live"), 4);
        assert_eq!(active_takeover_for_gear(Some(&prompt), &other_owner), None);
        let bumped = takeover_gear("nk2", Some("daw"), 4);
        assert_eq!(active_takeover_for_gear(Some(&prompt), &bumped), None);
    }

    #[test]
    fn prune_stale_takeover_keeps_valid_prompt_and_drops_stale_ones() {
        let nk2 = takeover_gear("nk2", Some("daw"), 3);
        let roto = takeover_gear("roto", Some("vp"), 1);

        // 対象 Gear が同じ状態のまま → 残る
        let mut prompt = Some(prompt_for(&nk2));
        prune_stale_takeover(&mut prompt, &view_with(vec![roto.clone(), nk2.clone()]));
        assert_eq!(prompt, Some(prompt_for(&nk2)));

        // 対象 Gear が snapshot から消えた → 消える
        let mut prompt = Some(prompt_for(&nk2));
        prune_stale_takeover(&mut prompt, &view_with(vec![roto.clone()]));
        assert_eq!(prompt, None);

        // vp 所有に変化 → 消える
        let mut prompt = Some(prompt_for(&nk2));
        prune_stale_takeover(
            &mut prompt,
            &view_with(vec![takeover_gear("nk2", Some("vp"), 4)]),
        );
        assert_eq!(prompt, None);

        // 未割当に変化 → 消える
        let mut prompt = Some(prompt_for(&nk2));
        prune_stale_takeover(&mut prompt, &view_with(vec![takeover_gear("nk2", None, 4)]));
        assert_eq!(prompt, None);

        // None はそのまま
        let mut prompt: Option<TakeoverPrompt> = None;
        prune_stale_takeover(&mut prompt, &view_with(vec![nk2]));
        assert_eq!(prompt, None);
    }

    #[test]
    fn on_midi_use_result_prunes_takeover_only_when_snapshot_is_present() {
        let nk2 = takeover_gear("nk2", Some("daw"), 3);

        // snapshot の無い応答では判断材料が無いので残す
        let mut state = DevicesPanelState {
            pending_takeover: Some(prompt_for(&nk2)),
            ..DevicesPanelState::default()
        };
        state.on_midi_use_result(&json!({"request_error": "revision mismatch"}));
        assert_eq!(state.pending_takeover, Some(prompt_for(&nk2)));

        // snapshot で vp 所有に変わったら消える
        state.on_midi_use_result(&json!({
            "connected": true,
            "snapshot": {
                "sequence": 2,
                "gears": [
                    {"gear_id": "nk2", "name": "NK2", "present": true, "phase": "active",
                     "assignment": {"client_id": "vp", "revision": 4}}
                ]
            }
        }));
        assert_eq!(state.pending_takeover, None);
    }

    #[test]
    fn is_inspect_dedicated_gear_matches_roto_and_lpd8_only() {
        // ROTO / LPD8 は profile・gear・表示名のどれで来ても Inspect 専用
        assert!(is_inspect_dedicated_gear("roto", "x", "x"));
        assert!(is_inspect_dedicated_gear("roto-control", "x", "x"));
        assert!(is_inspect_dedicated_gear("", "", "ROTO-CONTROL"));
        assert!(is_inspect_dedicated_gear("lpd8", "x", "x"));
        assert!(is_inspect_dedicated_gear("", "", "LPD8"));
        assert!(is_inspect_dedicated_gear("", "lpd8-mk2", ""));
        // Lane 専用機材と、部分文字列だけ似た名前は対象外
        assert!(!is_inspect_dedicated_gear(
            "nanokontrol",
            "nk2",
            "nanoKONTROL2"
        ));
        assert!(!is_inspect_dedicated_gear("fgdp", "fgdp", "FGDP"));
        assert!(!is_inspect_dedicated_gear("", "", "Protocol Bridge"));
        assert!(!is_inspect_dedicated_gear("", "", ""));
    }

    #[test]
    fn needs_release_to_inspect_detects_vp_lease_only() {
        let mut roto = takeover_gear("roto", Some("vp"), 2);
        // VP が割り当て済み → 解放が要る
        assert!(needs_release_to_inspect(&roto, None));
        // 他のクライアント所有 → VP からは触らない
        roto.client_id = Some("creo-inspector".into());
        assert!(!needs_release_to_inspect(&roto, None));
        // 未割り当てでも、この session の lease を実際に握っていれば解放が要る
        roto.client_id = None;
        roto.phase = "active".into();
        roto.lease_session_id = Some("s1".into());
        assert!(needs_release_to_inspect(&roto, Some("s1")));
        assert!(!needs_release_to_inspect(&roto, Some("other")));
    }
}
