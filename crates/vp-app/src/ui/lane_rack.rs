//! Devices パネルの `Lane` Rack — creo-ui の `LaneRack`（`ChannelRack` + `ChannelRackLabels::vp_lane()`）を
//! VP の `#1..#8` ピン（`midi-pins.json`）と Lane / Session に双方向で結ぶ。
//!
//! - **基準の Lane**: Rack が描かれるのは Devices 表示中だけで、その間 `active_lane_address` は空になる
//!   （`devices:select` が消す）。Rack は「Devices に入る直前の Lane」（`DevicesPanelState::last_active_lane`）を
//!   基準にする（[`lane_rack_focus_lane`]）。
//! - **投影（data → rack）**: ピン 8 枠を 8 ch の strip に写す（[`build_lane_rack_channels`]）。
//!   nanoKONTROL2 の LNX 状態を `Linked` / `Standby` / `Virtual` に写し（[`lane_rack_link_state`]）、
//!   1U 折りたたみを機材の有無から決める（[`lane_rack_folded`]）。
//! - **操作（rack → VP）**: strip の `S` / `R` と transport を [`LaneRackCommand`] に解決し
//!   （[`resolve_lane_rack_button`] / [`resolve_lane_rack_transport`]）、`VpShell` の既存の入口
//!   （`select_pin_by_number` / `select_midi_target_lane` / `click_session_tab` / `pin_lane_to_first_free_slot` /
//!   `toggle_editor_mode`）へ流す。`S` / `LANE ◀ ▶` / `CYC` は実機 nanoKONTROL2 の builtin Luau
//!   （`S` = ピン選択、`TRACK ◀ ▶` = Lane 移動、`CYCLE` = Editor 開閉）に揃える。`R`（入力待ちの点灯と移動）・
//!   `SESSION ◀ ▶`・`SET` は builtin に無い VP 独自の操作。
//! - Devices 表示中、実機 nanoKONTROL2 への投影（`build_fleet_feedback`）は active Lane を持たず、実機の
//!   `TRACK ◀ ▶` も `resolve_step_lane`（起点なし）を使う。画面の Rack だけが直前の Lane を基準にする。
//!
//! 語彙は VP の `Lane` / `Session` だけを使う（`Track` / `Marker` は出さない）。

use creo_ui_gpui::{
    ChannelButtonRole, ChannelRackLabels, ChannelRackLayout, ChannelStripSpec,
    ChannelTransportAction, ChannelTransportState, CreoRack, LaneRack, PresenceState,
    RackLinkState, tokens::Rgb,
};
use gpui::{AnyElement, Context, IntoElement};
use std::collections::HashMap;

use super::VpShell;
use super::devices_panel::{
    MidiUseView, PIN_SLOT_COUNT, PinLaneTarget, PinSettings, device_presence, gear_presence,
    pin_number_of, restore_pin_settings, short_lane_label,
};
use super::midi_navigation::{
    find_available_pin_lane, is_pin_available, parse_hex_rgb, resolve_step_lane_from,
};
use super::workspace::ui_focus_for_lane;
use super::workspace_panes::TabClick;
use crate::pane::{DeviceSnapshot, SidebarState};

/// Lane Rack の操作が VP に求めること（calculation の出力）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneRackCommand {
    /// `#n`（1-based）のピンの Lane へ移る。
    SelectPin(usize),
    /// 基準の Lane から、稼働中 Lane の並び（CURRENTs 順）で前後へ移る。端で止まる。
    StepLane(i64),
    /// 基準の Lane の中で Session を前後へ移る。端で止まる。
    StepSession(i64),
    /// 基準の Lane を空いている最初のピンに割り当てる（既にピンにいれば何もしない）。
    PinFocusToFreeSlot,
    /// Inspector（Editor Mode）の開閉。
    ToggleEditor,
}

/// 1U 折りたたみの手動指定。Devices を表示している間、かつ指定した時の Link 種別の間だけ効く。
/// 種別が変わった時点（[`reconcile_lane_rack_fold_override`]）と、Devices を開き直した時（`select_section`）に捨てる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaneRackFoldOverride {
    pub(crate) folded: bool,
    pub(crate) link_kind: LaneRackLinkKind,
}

/// [`RackLinkState`] の detail を落とした種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneRackLinkKind {
    Linked,
    Standby,
    Virtual,
}

#[must_use]
pub(crate) fn lane_rack_link_kind(state: &RackLinkState) -> LaneRackLinkKind {
    match state {
        RackLinkState::Linked { .. } => LaneRackLinkKind::Linked,
        RackLinkState::Standby { .. } => LaneRackLinkKind::Standby,
        RackLinkState::Virtual => LaneRackLinkKind::Virtual,
    }
}

/// Rack の基準にする Lane の address。Devices 表示中（`devices_active`）は `active_lane_address` が空なので、
/// Devices に入る直前の Lane（`last_active`）を使う。
#[must_use]
pub(crate) fn lane_rack_focus_lane(
    state: &SidebarState,
    last_active: Option<&PinLaneTarget>,
) -> Option<String> {
    if !state.devices_active
        && let Some(addr) = state.active_lane_address.as_deref()
    {
        return Some(addr.to_string());
    }
    last_active.map(|t| t.address.clone())
}

/// 基準の Lane をピンに入れられる形（repo の path 付き）にする。開けない Lane なら `None`。
#[must_use]
pub(crate) fn lane_rack_focus_target(
    state: &SidebarState,
    focus_lane: Option<&str>,
) -> Option<PinLaneTarget> {
    let addr = focus_lane?;
    let (path, _) = state
        .lanes_by_repo
        .iter()
        .find(|(_, lanes)| lanes.iter().any(|l| l.address.key() == addr))?;
    let target = PinLaneTarget {
        path: path.clone(),
        address: addr.to_string(),
    };
    is_pin_available(state, &target).then_some(target)
}

/// strip のボタンを VP の操作に解決する。`S` = そのピンへ移る。`R` は「注意（入力待ち）」の点灯なので、
/// 押したら同じくその Lane へ移る（割り当ては上書き事故を避けるため `SET` だけに任せる）。
/// `M` は VP が受けない。
#[must_use]
pub(crate) fn resolve_lane_rack_button(
    channel: u8,
    role: ChannelButtonRole,
) -> Option<LaneRackCommand> {
    let slot = usize::from(channel);
    if !(1..=PIN_SLOT_COUNT).contains(&slot) {
        return None;
    }
    match role {
        ChannelButtonRole::Solo | ChannelButtonRole::Record => {
            Some(LaneRackCommand::SelectPin(slot))
        }
        ChannelButtonRole::Mute => None,
    }
}

/// transport を VP の操作に解決する。`LANE ◀ ▶` = Lane 移動、`SESSION ◀ ▶` = Session 移動、
/// `SET` = 基準の Lane を空きピンへ、`CYC` = Inspector の開閉（実機 nanoKONTROL2 の `CYCLE` と同じ）。
/// `◀◀` `▶▶` `■` `▶` `●` は VP が受けない。
#[must_use]
pub(crate) fn resolve_lane_rack_transport(
    action: ChannelTransportAction,
) -> Option<LaneRackCommand> {
    match action {
        ChannelTransportAction::StepPrimary(d) if d != 0 => {
            Some(LaneRackCommand::StepLane(i64::from(d.signum())))
        }
        ChannelTransportAction::StepSecondary(d) if d != 0 => {
            Some(LaneRackCommand::StepSession(i64::from(d.signum())))
        }
        ChannelTransportAction::SetMarker => Some(LaneRackCommand::PinFocusToFreeSlot),
        ChannelTransportAction::ToggleCycle => Some(LaneRackCommand::ToggleEditor),
        _ => None,
    }
}

/// transport の点灯。`CYC` は Inspector が開いている間だけ点ける（実機 nanoKONTROL2 の CYCLE LED と同じ）。
/// 再生系は VP に状態が無いので消灯のまま。
#[must_use]
pub(crate) fn lane_rack_transport_state(inspector_open: bool) -> ChannelTransportState {
    ChannelTransportState {
        cycle_active: inspector_open,
        ..ChannelTransportState::default()
    }
}

/// nanoKONTROL2 かどうか（LNX の profile id、無ければ gear id / 名前で判定）。
#[must_use]
pub(crate) fn is_nk2_gear(profile_id: &str, gear_id: &str, name: &str) -> bool {
    profile_id == "nanokontrol2"
        || gear_id.to_ascii_lowercase().contains("nanokontrol")
        || name.to_ascii_lowercase().contains("nanokontrol")
}

/// nanoKONTROL2 の LNX 状態を Rack の Link 表示に写す。
/// VP（Devices の lease session）が lease 中 = `Linked`、接続されているがその lease ではない = `Standby`、
/// 未接続 = `Virtual`。誰が持っているかは Devices の Gear カードが示すので、ここでは添えない。
/// LNX の snapshot（`midi_view`）が無い時は sidebar の device 一覧（`fallback`）で判定する。
#[must_use]
pub(crate) fn lane_rack_link_state(
    midi_view: Option<&MidiUseView>,
    fallback: &[DeviceSnapshot],
) -> RackLinkState {
    let presence: Vec<PresenceState> = match midi_view {
        Some(view) => view
            .gears
            .iter()
            .filter(|g| is_nk2_gear(&g.profile_id, &g.gear_id, &g.name))
            .map(|g| gear_presence(g, view.session_id.as_deref()))
            .collect(),
        None => fallback
            .iter()
            .filter(|d| is_nk2_gear("", &d.gear_id, &d.name))
            .map(device_presence)
            .collect(),
    };
    if presence.contains(&PresenceState::Online) {
        RackLinkState::linked()
    } else if presence.contains(&PresenceState::Grace) {
        RackLinkState::Standby { detail: None }
    } else {
        RackLinkState::Virtual
    }
}

/// 手動指定を今の Link 種別と突き合わせる。種別が変わっていたら捨てる（機材の抜き差しで自動に戻す）。
#[must_use]
pub(crate) fn reconcile_lane_rack_fold_override(
    user_override: Option<LaneRackFoldOverride>,
    current: LaneRackLinkKind,
) -> Option<LaneRackFoldOverride> {
    user_override.filter(|o| o.link_kind == current)
}

/// 1U 折りたたみ。手動指定が今の Link 種別と同じ時はそれに従い、それ以外は
/// 機材が無い（`Virtual`）時だけ畳む。
#[must_use]
pub(crate) fn lane_rack_folded(
    link: &RackLinkState,
    user_override: Option<LaneRackFoldOverride>,
) -> bool {
    let kind = lane_rack_link_kind(link);
    match reconcile_lane_rack_fold_override(user_override, kind) {
        Some(o) => o.folded,
        None => kind == LaneRackLinkKind::Virtual,
    }
}

/// ピン 8 枠を `LaneRack` の 8 strip に写す。
///
/// - 未割当: 空 strip（`#n`）
/// - 割当済み: 題名 = Lane の短縮名、accent = ピン色、`selected` / `S` = 基準の Lane、
///   `M` = その Lane を今は開けない（repo 停止・Lane 削除）、`R` = 入力待ち（awaiting input）
/// - knob / fader は VP が投影しない（中立 0.5 / 0）。実機 nanoKONTROL2 の knob / fader は builtin Luau で
///   pane share と Editor のノブに使われており、ピンの状態とは別の意味を持つため。
#[must_use]
pub(crate) fn build_lane_rack_channels(
    state: &SidebarState,
    pins: &PinSettings,
    focus_lane: Option<&str>,
) -> Vec<ChannelStripSpec> {
    (0..PIN_SLOT_COUNT)
        .map(|idx| {
            let channel = (idx + 1) as u8;
            let Some(target) = pins.slots.get(idx).and_then(Option::as_ref) else {
                return ChannelStripSpec::empty(channel);
            };
            let available = find_available_pin_lane(state, target).is_some();
            let selected = focus_lane == Some(target.address.as_str());
            let awaiting = state
                .awaiting_input
                .get(&target.address)
                .copied()
                .unwrap_or(false);
            let accent = pins.colors.get(idx).map(|hex| {
                let [r, g, b] = parse_hex_rgb(hex);
                Rgb::new(r, g, b)
            });
            ChannelStripSpec::occupied(channel, short_lane_label(&target.address), 0.5, 0.0)
                .accent(accent)
                .selected(selected)
                .smr(selected, !available, awaiting)
        })
        .collect()
}

/// 基準の Lane の中で Session を `delta` だけ動かした先（`(lane key, session key)`）。端では止まる。
#[must_use]
pub(crate) fn resolve_step_session(
    state: &SidebarState,
    ui_focused: &HashMap<String, u32>,
    focus_lane: Option<&str>,
    delta: i64,
) -> Option<(String, u32)> {
    if delta == 0 {
        return None;
    }
    let addr = focus_lane?;
    let lane = state
        .lanes_by_repo
        .values()
        .flatten()
        .find(|l| l.address.key() == addr)?;
    let reg = lane.sessions.as_ref()?;
    let focus = ui_focus_for_lane(ui_focused, lane);
    let pos = reg.sessions.iter().position(|s| s.key == focus)?;
    let next = pos as i128 + i128::from(delta);
    if next < 0 || next >= reg.sessions.len() as i128 {
        return None;
    }
    Some((addr.to_string(), reg.sessions[next as usize].key))
}

// ---------------------------------------------------------------------------
// GPUI: Devices パネルへのマウントと操作のディスパッチ
// ---------------------------------------------------------------------------

/// Devices パネルに `CreoRack`（縦）+ `LaneRack`（VP 語彙 `LANE ◀ ▶` / `SESSION ◀ ▶`）を載せる。
pub(crate) fn render_lane_rack_section(
    shell: &VpShell,
    midi_view: Option<&MidiUseView>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let pins = restore_pin_settings(shell.runtime.midi_pins.borrow().value(), &theme);
    let focus = shell.lane_rack_focus_lane();
    let channels = build_lane_rack_channels(&shell.ui.sidebar_state, &pins, focus.as_deref());
    let link = lane_rack_link_state(midi_view, &shell.ui.sidebar_state.devices);
    let folded = lane_rack_folded(&link, shell.devices_panel.lane_rack_fold_override);
    let link_kind = lane_rack_link_kind(&link);
    // `toggle_editor_mode` と同じ判定（R-Peek の Inspector が開いている、または Editor Mode On）
    let inspector_open = matches!(
        super::midi_navigation::inspector_toggle_action(
            shell.rrail_ui.expanded(super::rrail::RrailTab::Inspector),
            shell.editor_host.read(cx).mode(),
        ),
        super::midi_navigation::InspectorToggleAction::Close
    );

    let rack = LaneRack::new("devices-lane-rack", channels)
        .labels(ChannelRackLabels::vp_lane())
        .layout(ChannelRackLayout::CompactStacked)
        .link_state(link)
        .folded(folded)
        .transport(lane_rack_transport_state(inspector_open))
        .on_channel_button(cx.listener(
            |shell, &(channel, role): &(u8, ChannelButtonRole), _win, cx| {
                if let Some(cmd) = resolve_lane_rack_button(channel, role) {
                    shell.apply_lane_rack_command(cmd, cx);
                }
            },
        ))
        .on_transport(
            cx.listener(|shell, action: &ChannelTransportAction, _win, cx| {
                if let Some(cmd) = resolve_lane_rack_transport(*action) {
                    shell.apply_lane_rack_command(cmd, cx);
                }
            }),
        )
        .on_toggle_fold(cx.listener(move |shell, folded: &bool, _win, cx| {
            shell.devices_panel.lane_rack_fold_override = Some(LaneRackFoldOverride {
                folded: *folded,
                link_kind,
            });
            cx.notify();
        }));

    CreoRack::vertical("devices-creo-rack")
        .unit(rack)
        .into_any_element()
}

impl VpShell {
    /// Rack の基準にする Lane（[`lane_rack_focus_lane`]）。
    pub(crate) fn lane_rack_focus_lane(&self) -> Option<String> {
        lane_rack_focus_lane(
            &self.ui.sidebar_state,
            self.devices_panel.last_active_lane.as_ref(),
        )
    }

    /// LNX / device の状態が届いた後に呼ぶ（`handle_event_batch`）。nanoKONTROL2 の Link 種別が変わっていたら
    /// 折りたたみの手動指定を捨てる。Devices を表示していない間は LNX snapshot が更新されないので、
    /// その間の抜き差しは Devices を開き直した時に指定ごと捨てて扱う（`select_section`）。
    pub(crate) fn reconcile_lane_rack_fold(&mut self) {
        if self.devices_panel.lane_rack_fold_override.is_none() {
            return;
        }
        let view = self
            .ui
            .last_midi_use_result
            .as_ref()
            .map(super::devices_panel::parse_midi_use_status);
        let kind = lane_rack_link_kind(&lane_rack_link_state(
            view.as_ref(),
            &self.ui.sidebar_state.devices,
        ));
        self.devices_panel.lane_rack_fold_override =
            reconcile_lane_rack_fold_override(self.devices_panel.lane_rack_fold_override, kind);
    }

    /// Lane Rack の操作を VP の既存の入口へ流す（ピン・キーボード・MIDI と同じ経路）。
    /// ピン選択と Lane 移動は `select_lane` を通るので、Devices から Lanes 表示へ移る（Devices のピン行の
    /// ジャンプと同じ）。Session 移動・`SET`・Inspector 開閉は Devices に留まる。
    pub(crate) fn apply_lane_rack_command(&mut self, cmd: LaneRackCommand, cx: &mut Context<Self>) {
        let focus = self.lane_rack_focus_lane();
        match cmd {
            LaneRackCommand::SelectPin(slot) => self.select_pin_by_number(slot, cx),
            LaneRackCommand::StepLane(delta) => {
                if let Some(target) =
                    resolve_step_lane_from(&self.ui.sidebar_state, focus.as_deref(), delta)
                {
                    self.select_midi_target_lane(target, cx);
                }
            }
            LaneRackCommand::StepSession(delta) => {
                if let Some((lane, session)) = resolve_step_session(
                    &self.ui.sidebar_state,
                    &self.ui_focused_session,
                    focus.as_deref(),
                    delta,
                ) {
                    self.click_session_tab(lane, session, TabClick::Solo, cx);
                }
            }
            LaneRackCommand::PinFocusToFreeSlot => {
                let Some(target) = lane_rack_focus_target(&self.ui.sidebar_state, focus.as_deref())
                else {
                    return;
                };
                let theme = self.creo_theme(cx);
                let pins = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
                // 既にどこかのピンにいる Lane は動かさない（`assign_pin_slot` は同じ address の重複を交換で解消するため）
                if pin_number_of(&pins, &target.address).is_none() {
                    self.pin_lane_to_first_free_slot(target, cx);
                }
            }
            LaneRackCommand::ToggleEditor => self.toggle_editor_mode(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;
    use crate::pane::RepoPaneState;
    use crate::ui::devices_panel::MidiGearEntry;
    use serde_json::json;

    fn lane(repo: &str, name: &str, sessions: Option<(u32, &[u32])>) -> LaneInfo {
        let mut v = json!({
            "address": {"repo": repo, "name": name, "key": format!("{repo}/lane/{name}")}
        });
        if let Some((focused, keys)) = sessions {
            v["sessions"] = json!({
                "root": keys.first().copied().unwrap_or(1),
                "focused": focused,
                "sessions": keys.iter().map(|k| json!({"key": k})).collect::<Vec<_>>(),
            });
        }
        serde_json::from_value(v).expect("LaneInfo")
    }

    fn repo(path: &str, name: &str, state: &str) -> RepoPaneState {
        RepoPaneState {
            path: path.into(),
            name: name.into(),
            expanded: true,
            state: Some(state.into()),
            atlas: None,
        }
    }

    /// Devices 表示中の実際の状態: `devices:select` が `active_lane_address` を消している。
    fn devices_sidebar() -> SidebarState {
        let mut state = SidebarState {
            processes: vec![
                repo("/r/alpha", "alpha", "running"),
                repo("/r/stopped", "stopped", "stopped"),
            ],
            devices_active: true,
            active_lane_address: None,
            ..SidebarState::default()
        };
        state.lanes_by_repo.insert(
            "/r/alpha".into(),
            vec![
                lane("alpha", "lead", Some((2, &[1, 2, 3, 4]))),
                lane("alpha", "feat", None),
            ],
        );
        state
            .lanes_by_repo
            .insert("/r/stopped".into(), vec![lane("stopped", "lead", None)]);
        state.awaiting_input.insert("alpha/lane/feat".into(), true);
        state
    }

    fn target(path: &str, address: &str) -> PinLaneTarget {
        PinLaneTarget {
            path: path.into(),
            address: address.into(),
        }
    }

    fn last_lead() -> PinLaneTarget {
        target("/r/alpha", "alpha/lane/lead")
    }

    fn pins() -> PinSettings {
        let mut slots = vec![None; PIN_SLOT_COUNT];
        slots[0] = Some(target("/r/alpha", "alpha/lane/lead"));
        slots[2] = Some(target("/r/alpha", "alpha/lane/feat"));
        slots[7] = Some(target("/r/stopped", "stopped/lane/lead"));
        PinSettings {
            slots,
            colors: vec!["#ff0000".into(); PIN_SLOT_COUNT],
            dim_gain: 0.25,
        }
    }

    fn gear(profile: &str, present: bool, phase: &str, lease: Option<&str>) -> MidiGearEntry {
        MidiGearEntry {
            gear_id: format!("{profile}-1"),
            profile_id: profile.into(),
            name: profile.to_uppercase(),
            present,
            phase: phase.into(),
            client_id: None,
            revision: 1,
            lease_session_id: lease.map(str::to_string),
            error: None,
        }
    }

    fn view(gears: Vec<MidiGearEntry>) -> MidiUseView {
        MidiUseView {
            connected: true,
            session_id: Some("vp-session".into()),
            gears,
            ..MidiUseView::default()
        }
    }

    #[test]
    fn focus_lane_uses_last_active_lane_while_devices_is_shown() {
        let state = devices_sidebar();
        let last = last_lead();
        // Devices 表示中は active_lane_address が空 → 直前の Lane
        assert_eq!(
            lane_rack_focus_lane(&state, Some(&last)).as_deref(),
            Some("alpha/lane/lead")
        );
        assert_eq!(lane_rack_focus_lane(&state, None), None);
        // Devices でなければ active Lane が優先
        let mut lanes = devices_sidebar();
        lanes.devices_active = false;
        lanes.active_lane_address = Some("alpha/lane/feat".into());
        assert_eq!(
            lane_rack_focus_lane(&lanes, Some(&last)).as_deref(),
            Some("alpha/lane/feat")
        );
    }

    #[test]
    fn focus_target_resolves_repo_path_and_rejects_unavailable_lanes() {
        let state = devices_sidebar();
        assert_eq!(
            lane_rack_focus_target(&state, Some("alpha/lane/feat")),
            Some(target("/r/alpha", "alpha/lane/feat"))
        );
        assert_eq!(
            lane_rack_focus_target(&state, Some("stopped/lane/lead")),
            None
        );
        assert_eq!(lane_rack_focus_target(&state, Some("ghost/lane/x")), None);
        assert_eq!(lane_rack_focus_target(&state, None), None);
    }

    #[test]
    fn buttons_map_solo_and_record_to_select_and_ignore_mute() {
        assert_eq!(
            resolve_lane_rack_button(3, ChannelButtonRole::Solo),
            Some(LaneRackCommand::SelectPin(3))
        );
        // R は注意の点灯。押したら上書きせず、その Lane へ移る
        assert_eq!(
            resolve_lane_rack_button(8, ChannelButtonRole::Record),
            Some(LaneRackCommand::SelectPin(8))
        );
        assert_eq!(resolve_lane_rack_button(1, ChannelButtonRole::Mute), None);
        assert_eq!(resolve_lane_rack_button(0, ChannelButtonRole::Solo), None);
        assert_eq!(resolve_lane_rack_button(9, ChannelButtonRole::Record), None);
    }

    #[test]
    fn transport_maps_lane_session_set_and_cycle_and_ignores_playback() {
        assert_eq!(
            resolve_lane_rack_transport(ChannelTransportAction::StepPrimary(-1)),
            Some(LaneRackCommand::StepLane(-1))
        );
        assert_eq!(
            resolve_lane_rack_transport(ChannelTransportAction::StepSecondary(1)),
            Some(LaneRackCommand::StepSession(1))
        );
        assert_eq!(
            resolve_lane_rack_transport(ChannelTransportAction::SetMarker),
            Some(LaneRackCommand::PinFocusToFreeSlot)
        );
        assert_eq!(
            resolve_lane_rack_transport(ChannelTransportAction::ToggleCycle),
            Some(LaneRackCommand::ToggleEditor)
        );
        for action in [
            ChannelTransportAction::Rewind,
            ChannelTransportAction::FastForward,
            ChannelTransportAction::Stop,
            ChannelTransportAction::Play,
            ChannelTransportAction::Record,
            ChannelTransportAction::StepPrimary(0),
            ChannelTransportAction::StepSecondary(0),
        ] {
            assert_eq!(resolve_lane_rack_transport(action), None, "{action:?}");
        }
    }

    #[test]
    fn transport_lights_only_cycle_while_inspector_is_open() {
        let open = lane_rack_transport_state(true);
        assert!(open.cycle_active && !open.playing && !open.recording && !open.stopped);
        assert_eq!(
            lane_rack_transport_state(false),
            ChannelTransportState::default()
        );
    }

    #[test]
    fn nk2_is_detected_by_profile_or_id_or_name() {
        assert!(is_nk2_gear("nanokontrol2", "x", "y"));
        assert!(is_nk2_gear("", "korg-nanoKONTROL2-1", ""));
        assert!(is_nk2_gear("", "", "nanoKONTROL2 SLIDER/KNOB"));
        assert!(!is_nk2_gear("roto-control", "roto-1", "ROTO-CONTROL"));
        assert!(!is_nk2_gear("lpd8", "lpd8-1", "LPD8"));
    }

    #[test]
    fn link_state_projects_lease_presence_and_absence() {
        let held = view(vec![
            gear("roto-control", true, "active", Some("vp-session")),
            gear("nanokontrol2", true, "active", Some("vp-session")),
        ]);
        assert_eq!(
            lane_rack_link_state(Some(&held), &[]),
            RackLinkState::linked()
        );

        // 接続済みだが Devices の lease ではない（他 client / Inspector の bridge / 未 lease）→ Standby
        for g in [
            gear("nanokontrol2", true, "active", Some("other")),
            gear("nanokontrol2", true, "idle", None),
        ] {
            assert_eq!(
                lane_rack_link_state(Some(&view(vec![g])), &[]),
                RackLinkState::Standby { detail: None }
            );
        }
        // session id が分からない時は VP の lease と断定しない
        let mut unknown = view(vec![gear(
            "nanokontrol2",
            true,
            "active",
            Some("vp-session"),
        )]);
        unknown.session_id = None;
        assert_eq!(
            lane_rack_link_state(Some(&unknown), &[]),
            RackLinkState::Standby { detail: None }
        );

        // 未接続・nK2 なし → Virtual（ROTO だけ Linked でも nK2 の rack は Virtual）
        let unplugged = view(vec![gear("nanokontrol2", false, "idle", None)]);
        assert_eq!(
            lane_rack_link_state(Some(&unplugged), &[]),
            RackLinkState::Virtual
        );
        let roto_only = view(vec![gear(
            "roto-control",
            true,
            "active",
            Some("vp-session"),
        )]);
        assert_eq!(
            lane_rack_link_state(Some(&roto_only), &[]),
            RackLinkState::Virtual
        );
    }

    #[test]
    fn link_state_falls_back_to_sidebar_devices_without_lnx_snapshot() {
        let dev = |present, held| DeviceSnapshot {
            gear_id: "nanokontrol2-1".into(),
            name: "nanoKONTROL2".into(),
            present,
            held,
        };
        assert_eq!(
            lane_rack_link_state(None, &[dev(true, true)]),
            RackLinkState::linked()
        );
        assert_eq!(
            lane_rack_link_state(None, &[dev(true, false)]),
            RackLinkState::Standby { detail: None }
        );
        assert_eq!(
            lane_rack_link_state(None, &[dev(false, false)]),
            RackLinkState::Virtual
        );
        assert_eq!(lane_rack_link_state(None, &[]), RackLinkState::Virtual);
    }

    #[test]
    fn fold_follows_device_and_manual_override_is_dropped_on_link_change() {
        let linked = RackLinkState::linked();
        assert!(lane_rack_folded(&RackLinkState::Virtual, None));
        assert!(!lane_rack_folded(&linked, None));
        assert!(!lane_rack_folded(
            &RackLinkState::Standby { detail: None },
            None
        ));

        // Linked の時に手で畳む → Linked の間は畳んだまま
        let fold_linked = LaneRackFoldOverride {
            folded: true,
            link_kind: LaneRackLinkKind::Linked,
        };
        assert!(lane_rack_folded(&linked, Some(fold_linked)));

        // 抜く（Virtual）→ reconcile で指定を捨てる → 挿し直す（Linked）と自動（開く）に戻る
        let mut ov = Some(fold_linked);
        ov = reconcile_lane_rack_fold_override(ov, LaneRackLinkKind::Virtual);
        assert_eq!(ov, None);
        assert!(lane_rack_folded(&RackLinkState::Virtual, ov));
        ov = reconcile_lane_rack_fold_override(ov, LaneRackLinkKind::Linked);
        assert!(!lane_rack_folded(&linked, ov));

        // 種別が同じ間は残る
        assert_eq!(
            reconcile_lane_rack_fold_override(Some(fold_linked), LaneRackLinkKind::Linked),
            Some(fold_linked)
        );
    }

    #[test]
    fn channels_project_pins_focus_lane_offline_and_attention_in_devices_state() {
        let state = devices_sidebar();
        let ch = build_lane_rack_channels(&state, &pins(), Some("alpha/lane/lead"));
        assert_eq!(ch.len(), PIN_SLOT_COUNT);
        for (i, c) in ch.iter().enumerate() {
            assert_eq!(usize::from(c.channel), i + 1);
        }

        // #1 = 基準の Lane（selected + S）。knob / fader は投影しない
        assert!(ch[0].occupied && ch[0].selected && ch[0].solo);
        assert!(!ch[0].mute && !ch[0].record);
        assert_eq!(ch[0].title.as_ref(), short_lane_label("alpha/lane/lead"));
        assert!((ch[0].knob_norm - 0.5).abs() < 1e-9);
        assert!(ch[0].fader_norm.abs() < 1e-9);
        assert!(
            ch[0]
                .accent
                .is_some_and(|c| c.r == 0xff && c.g == 0 && c.b == 0)
        );

        // #2 = 未割当
        assert!(!ch[1].occupied && !ch[1].selected);
        assert_eq!(ch[1].title.as_ref(), "#2");

        // #3 = 入力待ち（R）
        assert!(ch[2].occupied && !ch[2].selected && ch[2].record && !ch[2].mute);

        // #8 = 止まっている repo → M
        assert!(ch[7].occupied && ch[7].mute && !ch[7].solo);

        // 基準の Lane が無ければ何も選ばれない
        let none = build_lane_rack_channels(&state, &pins(), None);
        assert!(none.iter().all(|c| !c.selected && !c.solo));
    }

    #[test]
    fn step_session_moves_within_focus_lane_and_clamps() {
        let state = devices_sidebar();
        let none = HashMap::new();
        let lead = Some("alpha/lane/lead");
        // daemon focus 2 → +1 = 3, -1 = 1（Devices 表示中でも基準の Lane で動く）
        assert_eq!(
            resolve_step_session(&state, &none, lead, 1),
            Some(("alpha/lane/lead".into(), 3))
        );
        assert_eq!(
            resolve_step_session(&state, &none, lead, -1),
            Some(("alpha/lane/lead".into(), 1))
        );
        // UI focus 4 は末尾 → +1 は止まる
        let mut focused = HashMap::new();
        focused.insert("alpha/lane/lead".to_string(), 4);
        assert_eq!(resolve_step_session(&state, &focused, lead, 1), None);
        assert_eq!(resolve_step_session(&state, &none, lead, 0), None);
        // Session 情報の無い Lane / 基準の Lane なし では動かない
        assert_eq!(
            resolve_step_session(&state, &none, Some("alpha/lane/feat"), 1),
            None
        );
        assert_eq!(resolve_step_session(&state, &none, None, 1), None);
    }

    #[test]
    fn step_lane_from_focus_moves_relatively_in_devices_state() {
        let state = devices_sidebar();
        // 直前の Lane（lead）から +1 = feat。active_lane_address が空でも先頭へ飛ばない
        assert_eq!(
            resolve_step_lane_from(&state, Some("alpha/lane/lead"), 1),
            Some(target("/r/alpha", "alpha/lane/feat"))
        );
        // 端（feat の次）は止まる
        assert_eq!(
            resolve_step_lane_from(&state, Some("alpha/lane/feat"), 1),
            None
        );
    }
}
