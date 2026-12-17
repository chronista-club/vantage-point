//! Devices パネルの `Lane` Rack — creo-ui の `LaneRack`（`ChannelRack` + `ChannelRackLabels::vp_lane()`）を
//! VP の `#1..#8` ピン（`midi-pins.json`）と active Lane / Session に双方向で結ぶ。
//!
//! - **投影（data → rack）**: ピン 8 枠を 8 ch の strip に写す（[`build_lane_rack_channels`]）。
//!   nanoKONTROL2 の LNX 状態を `Linked` / `Standby` / `Virtual` に写し（[`lane_rack_link_state`]）、
//!   1U 折りたたみを機材の有無から決める（[`lane_rack_folded`]）。
//! - **操作（rack → VP）**: strip の `S` / `R` と transport を [`LaneRackCommand`] に解決し
//!   （[`resolve_lane_rack_button`] / [`resolve_lane_rack_transport`]）、`VpShell` の既存の入口
//!   （`select_pin_by_number` / `assign_active_lane_to_pin` / `select_midi_target_lane` / `select_session`）へ流す。
//!
//! 語彙は VP の `Lane` / `Session` だけを使う（`Track` / `Marker` は出さない）。

use std::collections::HashMap;

use creo_ui_gpui::{
    ChannelButtonRole, ChannelRackLabels, ChannelRackLayout, ChannelStripSpec,
    ChannelTransportAction, CreoRack, LaneRack, PresenceState, RackLinkState, tokens::Rgb,
};
use gpui::{AnyElement, Context, IntoElement};

use super::VpShell;
use super::devices_panel::{
    MidiGearEntry, MidiUseView, PIN_SLOT_COUNT, PinSettings, device_presence, gear_presence,
    pin_number_of, resolve_assignable_lane, restore_pin_settings, short_lane_label,
};
use super::midi_navigation::{find_available_pin_lane, parse_hex_rgb, resolve_step_lane};
use super::workspace::ui_focus_for_lane;
use super::workspace_panes::TabClick;
use crate::daemon_wire::LaneInfo;
use crate::pane::{DeviceSnapshot, SidebarState};

/// Lane Rack の操作が VP に求めること（calculation の出力）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneRackCommand {
    /// `#n`（1-based）のピンの Lane へ移る。
    SelectPin(usize),
    /// active Lane を `#n`（1-based）のピンに割り当てる。
    AssignActiveToPin(usize),
    /// 稼働中 Lane の並び（CURRENTs 順）で前後へ移る。端で止まる。
    StepLane(i64),
    /// active Lane の中で Session を前後へ移る。端で止まる。
    StepSession(i64),
    /// active Lane を空いている最初のピンに割り当てる。
    PinActiveToFreeSlot,
}

/// 1U 折りたたみの手動指定。指定した時の Link 種別が変わったら効力を失い、自動に戻る。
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

/// strip のボタンを VP の操作に解決する。`S` = そのピンへ移る、`R` = active Lane をそのピンに割り当てる。
/// `M` は VP にまだ意味が無いので何もしない。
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
        ChannelButtonRole::Solo => Some(LaneRackCommand::SelectPin(slot)),
        ChannelButtonRole::Record => Some(LaneRackCommand::AssignActiveToPin(slot)),
        ChannelButtonRole::Mute => None,
    }
}

/// transport を VP の操作に解決する。`LANE ◀ ▶` = Lane 移動、`SESSION ◀ ▶` = Session 移動、
/// `SET` = active Lane を空きピンへ。再生系（`◀◀` `▶▶` `■` `▶` `●` `CYCLE`）は VP に意味が無いので何もしない。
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
        ChannelTransportAction::SetMarker => Some(LaneRackCommand::PinActiveToFreeSlot),
        _ => None,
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
/// VP が lease 中 = `Linked`、接続されているが VP が持っていない = `Standby`、未接続 = `Virtual`。
/// LNX の snapshot（`midi_view`）が無い時は sidebar の device 一覧（`fallback`）で判定する。
#[must_use]
pub(crate) fn lane_rack_link_state(
    midi_view: Option<&MidiUseView>,
    fallback: &[DeviceSnapshot],
) -> RackLinkState {
    if let Some(view) = midi_view {
        let nk2: Vec<&MidiGearEntry> = view
            .gears
            .iter()
            .filter(|g| is_nk2_gear(&g.profile_id, &g.gear_id, &g.name))
            .collect();
        let session = view.session_id.as_deref();
        if nk2
            .iter()
            .any(|g| gear_presence(g, session) == PresenceState::Online)
        {
            return RackLinkState::linked();
        }
        if let Some(present) = nk2.iter().find(|g| g.present) {
            // 他のアプリが lease 中なら、そのことを faceplate に添える
            return if present.phase == "active" && present.lease_session_id.is_some() {
                RackLinkState::standby_with("他で使用中")
            } else {
                RackLinkState::Standby { detail: None }
            };
        }
        return RackLinkState::Virtual;
    }
    let nk2 = fallback
        .iter()
        .filter(|d| is_nk2_gear("", &d.gear_id, &d.name));
    let mut standby = false;
    for dev in nk2 {
        match device_presence(dev) {
            PresenceState::Online => return RackLinkState::linked(),
            PresenceState::Grace => standby = true,
            _ => {}
        }
    }
    if standby {
        RackLinkState::Standby { detail: None }
    } else {
        RackLinkState::Virtual
    }
}

/// 1U 折りたたみ。手動指定が今の Link 種別と同じ時はそれに従い、それ以外は
/// 機材が無い（`Virtual`）時だけ畳む。
#[must_use]
pub(crate) fn lane_rack_folded(
    link: &RackLinkState,
    user_override: Option<LaneRackFoldOverride>,
) -> bool {
    let kind = lane_rack_link_kind(link);
    match user_override {
        Some(o) if o.link_kind == kind => o.folded,
        _ => kind == LaneRackLinkKind::Virtual,
    }
}

/// ピン 8 枠を `LaneRack` の 8 strip に写す。
///
/// - 未割当: 空 strip（`#n`）
/// - 割当済み: 題名 = Lane の短縮名、accent = ピン色、`selected` / `S` = active Lane、
///   `M` = Lane が止まっている（offline）、`R` = 入力待ち（awaiting input）
/// - knob は中立（0.5）。fader は Lane の中でいま見ている Session の位置（`k / N`、Session 情報が無ければ 0）
#[must_use]
pub(crate) fn build_lane_rack_channels(
    state: &SidebarState,
    pins: &PinSettings,
    ui_focused: &HashMap<String, u32>,
) -> Vec<ChannelStripSpec> {
    let active = state.active_lane_address.as_deref();
    (0..PIN_SLOT_COUNT)
        .map(|idx| {
            let channel = (idx + 1) as u8;
            let Some(target) = pins.slots.get(idx).and_then(Option::as_ref) else {
                return ChannelStripSpec::empty(channel);
            };
            let lane = find_available_pin_lane(state, target);
            let fader = lane.map_or(0.0, |l| session_position_norm(l, ui_focused));
            let selected = active == Some(target.address.as_str());
            let awaiting = state
                .awaiting_input
                .get(&target.address)
                .copied()
                .unwrap_or(false);
            let accent = pins.colors.get(idx).map(|hex| {
                let [r, g, b] = parse_hex_rgb(hex);
                Rgb::new(r, g, b)
            });
            ChannelStripSpec::occupied(channel, short_lane_label(&target.address), 0.5, fader)
                .accent(accent)
                .selected(selected)
                .smr(selected, lane.is_none(), awaiting)
        })
        .collect()
}

/// Lane の中でいま見ている Session の位置（`k / N`）。Session 情報が無ければ 0。
fn session_position_norm(lane: &LaneInfo, ui_focused: &HashMap<String, u32>) -> f64 {
    let Some(reg) = lane.sessions.as_ref() else {
        return 0.0;
    };
    let count = reg.sessions.len();
    if count == 0 {
        return 0.0;
    }
    let focus = ui_focus_for_lane(ui_focused, lane);
    reg.sessions
        .iter()
        .position(|s| s.key == focus)
        .map_or(0.0, |pos| (pos + 1) as f64 / count as f64)
}

/// active Lane の中で Session を `delta` だけ動かした先（`(lane key, session key)`）。端では止まる。
#[must_use]
pub(crate) fn resolve_step_session(
    state: &SidebarState,
    ui_focused: &HashMap<String, u32>,
    delta: i64,
) -> Option<(String, u32)> {
    if delta == 0 {
        return None;
    }
    let addr = state.active_lane_address.as_deref()?;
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
    let channels =
        build_lane_rack_channels(&shell.ui.sidebar_state, &pins, &shell.ui_focused_session);
    let link = lane_rack_link_state(midi_view, &shell.ui.sidebar_state.devices);
    let folded = lane_rack_folded(&link, shell.devices_panel.lane_rack_fold_override);
    let link_kind = lane_rack_link_kind(&link);

    let rack = LaneRack::new("devices-lane-rack", channels)
        .labels(ChannelRackLabels::vp_lane())
        .layout(ChannelRackLayout::CompactStacked)
        .link_state(link)
        .folded(folded)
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
    /// Lane Rack の操作を VP の既存の入口へ流す（ピン・キーボード・MIDI と同じ経路）。
    pub(crate) fn apply_lane_rack_command(&mut self, cmd: LaneRackCommand, cx: &mut Context<Self>) {
        match cmd {
            LaneRackCommand::SelectPin(slot) => self.select_pin_by_number(slot, cx),
            LaneRackCommand::AssignActiveToPin(slot) => self.assign_active_lane_to_pin(slot, cx),
            LaneRackCommand::StepLane(delta) => {
                if let Some(target) = resolve_step_lane(&self.ui.sidebar_state, delta) {
                    self.select_midi_target_lane(target, cx);
                }
            }
            LaneRackCommand::StepSession(delta) => {
                if let Some((lane, session)) =
                    resolve_step_session(&self.ui.sidebar_state, &self.ui_focused_session, delta)
                {
                    self.click_session_tab(lane, session, TabClick::Solo, cx);
                }
            }
            LaneRackCommand::PinActiveToFreeSlot => {
                let Some(target) = resolve_assignable_lane(self) else {
                    return;
                };
                let theme = self.creo_theme(cx);
                let pins = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
                // 既にどこかのピンにいる Lane は動かさない（`assign_pin_slot` は同じ address の重複を交換で解消するため）
                if pin_number_of(&pins, &target.address).is_none() {
                    self.pin_lane_to_first_free_slot(target, cx);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;
    use crate::pane::RepoPaneState;
    use crate::ui::devices_panel::PinLaneTarget;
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

    fn sidebar() -> SidebarState {
        let mut state = SidebarState::default();
        state.processes = vec![
            RepoPaneState {
                path: "/r/alpha".into(),
                name: "alpha".into(),
                expanded: true,
                state: Some("running".into()),
                atlas: None,
            },
            RepoPaneState {
                path: "/r/stopped".into(),
                name: "stopped".into(),
                expanded: true,
                state: Some("stopped".into()),
                atlas: None,
            },
        ];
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
        state.active_lane_address = Some("alpha/lane/lead".into());
        state.awaiting_input.insert("alpha/lane/feat".into(), true);
        state
    }

    fn target(path: &str, address: &str) -> Option<PinLaneTarget> {
        Some(PinLaneTarget {
            path: path.into(),
            address: address.into(),
        })
    }

    fn pins() -> PinSettings {
        let mut slots = vec![None; PIN_SLOT_COUNT];
        slots[0] = target("/r/alpha", "alpha/lane/lead");
        slots[2] = target("/r/alpha", "alpha/lane/feat");
        slots[7] = target("/r/stopped", "stopped/lane/lead");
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
    fn buttons_map_solo_to_select_and_record_to_assign_and_ignore_mute() {
        assert_eq!(
            resolve_lane_rack_button(3, ChannelButtonRole::Solo),
            Some(LaneRackCommand::SelectPin(3))
        );
        assert_eq!(
            resolve_lane_rack_button(8, ChannelButtonRole::Record),
            Some(LaneRackCommand::AssignActiveToPin(8))
        );
        assert_eq!(resolve_lane_rack_button(1, ChannelButtonRole::Mute), None);
        // 範囲外の channel は捨てる
        assert_eq!(resolve_lane_rack_button(0, ChannelButtonRole::Solo), None);
        assert_eq!(resolve_lane_rack_button(9, ChannelButtonRole::Record), None);
    }

    #[test]
    fn transport_maps_lane_session_and_set_and_ignores_playback() {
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
            Some(LaneRackCommand::PinActiveToFreeSlot)
        );
        for action in [
            ChannelTransportAction::ToggleCycle,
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
    fn nk2_is_detected_by_profile_or_id_or_name() {
        assert!(is_nk2_gear("nanokontrol2", "x", "y"));
        assert!(is_nk2_gear("", "korg-nanoKONTROL2-1", ""));
        assert!(is_nk2_gear("", "", "nanoKONTROL2 SLIDER/KNOB"));
        assert!(!is_nk2_gear("roto-control", "roto-1", "ROTO-CONTROL"));
        assert!(!is_nk2_gear("lpd8", "lpd8-1", "LPD8"));
    }

    #[test]
    fn link_state_projects_lease_presence_and_absence() {
        // VP が lease 中 → Linked
        let held = view(vec![
            gear("roto-control", true, "active", Some("vp-session")),
            gear("nanokontrol2", true, "active", Some("vp-session")),
        ]);
        assert_eq!(
            lane_rack_link_state(Some(&held), &[]),
            RackLinkState::linked()
        );

        // 接続済みだが VP 以外が持つ → Standby（detail 付き）
        let peer = view(vec![gear("nanokontrol2", true, "active", Some("other"))]);
        assert!(matches!(
            lane_rack_link_state(Some(&peer), &[]),
            RackLinkState::Standby { detail: Some(_) }
        ));

        // 接続済みで誰も持っていない → Standby（detail なし）
        let idle = view(vec![gear("nanokontrol2", true, "idle", None)]);
        assert_eq!(
            lane_rack_link_state(Some(&idle), &[]),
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
    fn fold_follows_device_and_override_expires_when_link_kind_changes() {
        let linked = RackLinkState::linked();
        let standby = RackLinkState::standby_with("x");
        assert!(lane_rack_folded(&RackLinkState::Virtual, None));
        assert!(!lane_rack_folded(&linked, None));
        assert!(!lane_rack_folded(&standby, None));

        // Virtual の時に開いた → Virtual の間は開いたまま
        let open_virtual = LaneRackFoldOverride {
            folded: false,
            link_kind: LaneRackLinkKind::Virtual,
        };
        assert!(!lane_rack_folded(
            &RackLinkState::Virtual,
            Some(open_virtual)
        ));
        // 機材が来たら自動（開く）に戻る。Linked の時に畳んだ指定は Linked の間だけ効く
        let fold_linked = LaneRackFoldOverride {
            folded: true,
            link_kind: LaneRackLinkKind::Linked,
        };
        assert!(lane_rack_folded(&linked, Some(fold_linked)));
        assert!(!lane_rack_folded(&standby, Some(fold_linked)));
        assert_eq!(lane_rack_link_kind(&standby), LaneRackLinkKind::Standby);
    }

    #[test]
    fn channels_project_pins_active_lane_offline_and_attention() {
        let state = sidebar();
        let mut focused = HashMap::new();
        focused.insert("alpha/lane/lead".to_string(), 3);
        let ch = build_lane_rack_channels(&state, &pins(), &focused);
        assert_eq!(ch.len(), PIN_SLOT_COUNT);
        for (i, c) in ch.iter().enumerate() {
            assert_eq!(usize::from(c.channel), i + 1);
        }

        // #1 = active Lane（selected + S）、Session 3/4 を見ている → fader 0.75
        assert!(ch[0].occupied && ch[0].selected && ch[0].solo);
        assert!(!ch[0].mute && !ch[0].record);
        assert_eq!(ch[0].title.as_ref(), short_lane_label("alpha/lane/lead"));
        assert!((ch[0].fader_norm - 0.75).abs() < 1e-9);
        assert!((ch[0].knob_norm - 0.5).abs() < 1e-9);
        assert!(
            ch[0]
                .accent
                .is_some_and(|c| c.r == 0xff && c.g == 0 && c.b == 0)
        );

        // #2 = 未割当
        assert!(!ch[1].occupied && !ch[1].selected);
        assert_eq!(ch[1].title.as_ref(), "#2");

        // #3 = 入力待ち（R）、Session 情報なし → fader 0
        assert!(ch[2].occupied && !ch[2].selected && ch[2].record && !ch[2].mute);
        assert!(ch[2].fader_norm.abs() < 1e-9);

        // #8 = 止まっている repo → M（offline）
        assert!(ch[7].occupied && ch[7].mute && !ch[7].solo);
    }

    #[test]
    fn channels_fall_back_to_daemon_focus_when_ui_focus_is_unknown() {
        let state = sidebar();
        let ch = build_lane_rack_channels(&state, &pins(), &HashMap::new());
        // daemon の focused = 2 → 2/4
        assert!((ch[0].fader_norm - 0.5).abs() < 1e-9);
    }

    #[test]
    fn step_session_moves_within_active_lane_and_clamps() {
        let state = sidebar();
        let none = HashMap::new();
        // daemon focus 2 → +1 = 3, -1 = 1
        assert_eq!(
            resolve_step_session(&state, &none, 1),
            Some(("alpha/lane/lead".into(), 3))
        );
        assert_eq!(
            resolve_step_session(&state, &none, -1),
            Some(("alpha/lane/lead".into(), 1))
        );
        // UI focus 4 は末尾 → +1 は止まる
        let mut focused = HashMap::new();
        focused.insert("alpha/lane/lead".to_string(), 4);
        assert_eq!(resolve_step_session(&state, &focused, 1), None);
        assert_eq!(resolve_step_session(&state, &none, 0), None);

        // Session 情報の無い Lane / active Lane なし では動かない
        let mut feat = sidebar();
        feat.active_lane_address = Some("alpha/lane/feat".into());
        assert_eq!(resolve_step_session(&feat, &none, 1), None);
        let mut idle = sidebar();
        idle.active_lane_address = None;
        assert_eq!(resolve_step_session(&idle, &none, 1), None);
    }
}
