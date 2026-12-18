//! Spatial spring HUD toast shown briefly at the top-left next to the left rail (`lrail`)
//! when switching lanes while the left sidebar is collapsed (`!sidebar_open`).
//!
//! Uses a monotonic generation counter (`hud_gen`) so rapid lane zapping (`⌘1..8`, nk2 `S1..8` /
//! `TRACK ◀▶`, switcher) always displays the latest lane and invalidates stale auto-dismiss timers.

use std::collections::HashMap;
use std::time::Duration;

use creo_ui_gpui::{
    CREO_TITLEBAR_HEIGHT_PX, CreoAppThemeExt, CreoPill, CreoPillSize, CreoPillVariant,
    CreoSpatialExt, CreoSurface, PeekAxis, SurfaceElevation, SurfacePadding, logical_px, to_rgba,
    tokens,
};
use gpui::{
    AnyElement, Context, CursorStyle, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Role, SharedString, StatefulInteractiveElement, Styled, div,
};

use super::VpShell;
use super::devices_panel::{PinSettings, pin_number_of_target, restore_pin_settings};
use super::lanes_panel::{
    is_lane_needs_you, is_lane_working, lane_branch_trimmed, lane_target_is_root,
    render_lead_compass,
};
use super::midi_navigation::parse_hex_rgba;
use crate::pane::SidebarState;

/// Auto-dismiss duration for the sidebar-collapsed lane switch HUD toast (~1.6s).
pub const LANE_SWITCH_HUD_DURATION: Duration = Duration::from_millis(1600);

/// Visual payload rendered inside the floating spatial HUD toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneSwitchHudPayload {
    pub address: String,
    pub lane_label: String,
    pub repo_label: String,
    pub branch: Option<String>,
    pub pin_number: Option<usize>,
    pub pin_color_hex: Option<String>,
    pub needs_you: bool,
    pub working: bool,
    /// 切替先が root（Lead）lane か。地ラベルに `Compass` を添える。
    pub is_root_lane: bool,
}

/// Generation-guarded state machine for the sidebar-collapsed lane switch HUD toast.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LaneSwitchHudState {
    pub visible: Option<LaneSwitchHudPayload>,
    pub hud_gen: u64,
}

impl LaneSwitchHudState {
    /// Show or replace the HUD toast when the sidebar is collapsed (`!sidebar_open`).
    ///
    /// Returns `Some(hud_gen)` when a timer should be scheduled, or `None` when the sidebar is
    /// open (clearing any stale HUD toast instead of firing a noisy overlay).
    pub fn trigger(&mut self, sidebar_open: bool, payload: LaneSwitchHudPayload) -> Option<u64> {
        if sidebar_open {
            self.dismiss_now();
            return None;
        }
        self.hud_gen = self.hud_gen.wrapping_add(1);
        self.visible = Some(payload);
        Some(self.hud_gen)
    }

    /// Dismiss the HUD toast only if `expected_gen` still matches the active generation.
    /// Returns `true` when visibility actually changed (caller should `cx.notify()`).
    pub fn dismiss_if_generation(&mut self, expected_gen: u64) -> bool {
        if self.hud_gen == expected_gen && self.visible.is_some() {
            self.visible = None;
            true
        } else {
            false
        }
    }

    /// Immediately dismiss any visible HUD toast and invalidate any in-flight timer.
    /// Returns `true` when a visible toast was dismissed.
    pub fn dismiss_now(&mut self) -> bool {
        self.hud_gen = self.hud_gen.wrapping_add(1);
        self.visible.take().is_some()
    }
}

/// Decide whether a `lane:select` transition should display the sidebar-collapsed HUD toast.
/// Requires the sidebar to be collapsed, the active lane to have genuinely changed, and the
/// requested lane to actually be active after `lane:select` IPC dispatch (preventing false toasts
/// when a stale or removed lane is rejected).
#[must_use]
pub const fn should_trigger_lane_switch_hud(
    sidebar_open: bool,
    was_same_active: bool,
    next_devices_active: bool,
    next_active_address: Option<&str>,
    requested_address: &str,
) -> bool {
    if sidebar_open || was_same_active || next_devices_active || requested_address.is_empty() {
        return false;
    }
    match next_active_address {
        Some(active) => {
            let a = active.as_bytes();
            let b = requested_address.as_bytes();
            if a.len() != b.len() {
                return false;
            }
            let mut i = 0;
            while i < a.len() {
                if a[i] != b[i] {
                    return false;
                }
                i += 1;
            }
            true
        }
        None => false,
    }
}

/// Build a [`LaneSwitchHudPayload`] for `(repo_path, address)` from current sidebar and pin state.
#[must_use]
pub fn build_lane_switch_hud_payload(
    state: &SidebarState,
    ui_focused: &HashMap<String, u32>,
    wire_unread_counts: &HashMap<String, usize>,
    pins: &PinSettings,
    repo_path: &str,
    address: &str,
) -> Option<LaneSwitchHudPayload> {
    if address.is_empty() {
        return None;
    }
    let lane = state
        .lanes_by_repo
        .get(repo_path)
        .and_then(|lanes| lanes.iter().find(|l| l.address.key() == address));
    let repo_name = state
        .processes
        .iter()
        .find(|p| p.path == repo_path)
        .map(|p| p.name.trim())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            lane.map(|l| l.address.repo.trim())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            address
                .split_once('/')
                .map(|(head, _)| head.trim())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");

    let custom_title = lane.and_then(|l| {
        super::workspace::resolve_lane_custom_session_title(l, ui_focused, &state.session_titles)
    });
    let lane_label = match lane {
        // lane 名スロットは利用者が付けた session 名を優先する（Workspace ヘッダと同じ規則）。
        Some(_) if custom_title.is_some() => custom_title.unwrap_or_default(),
        Some(l) if !l.address.name.trim().is_empty() => l.address.name.trim().to_string(),
        _ => address
            .rsplit('/')
            .next()
            .map(str::trim)
            .filter(|seg| !seg.is_empty())
            .unwrap_or(vp_paths::ROOT_LANE_NAME)
            .to_string(),
    };
    let repo_label = super::lanes_layers::display_repo_name(repo_name);

    let pin_number = pin_number_of_target(pins, repo_path, address);
    let pin_color_hex = pin_number.and_then(|n| pins.colors.get(n - 1).cloned());
    let branch = lane.and_then(lane_branch_trimmed);
    let needs_you = lane.is_some_and(|l| is_lane_needs_you(state, wire_unread_counts, l));
    let working = lane.is_some_and(is_lane_working);
    let is_root_lane = lane_target_is_root(lane, address);

    Some(LaneSwitchHudPayload {
        address: address.to_string(),
        lane_label,
        repo_label,
        branch,
        pin_number,
        pin_color_hex,
        needs_you,
        working,
        is_root_lane,
    })
}

impl VpShell {
    pub(crate) fn maybe_trigger_lane_switch_hud(
        &mut self,
        repo_path: &str,
        address: &str,
        cx: &mut Context<Self>,
    ) {
        if self.sidebar_open {
            self.lane_hud.dismiss_now();
            return;
        }
        let theme = self.creo_theme(cx);
        let pins = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
        let Some(payload) = build_lane_switch_hud_payload(
            &self.ui.sidebar_state,
            &self.ui_focused_session,
            &self.ui.wire_unread_counts,
            &pins,
            repo_path,
            address,
        ) else {
            return;
        };
        if let Some(hud_gen) = self.lane_hud.trigger(self.sidebar_open, payload) {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(LANE_SWITCH_HUD_DURATION)
                    .await;
                let _ = this.update(cx, |shell, cx| {
                    if shell.lane_hud.dismiss_if_generation(hud_gen) {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }
}

/// Compute the top-left `(left_px, top_px)` anchor for the sidebar-collapsed lane switch HUD,
/// placing it immediately to the right of the left rail (`lrail`) alongside the top Lanes icon.
#[must_use]
pub(crate) fn lane_hud_anchor_px(lrail_width_px: f32) -> (f32, f32) {
    let left_px = lrail_width_px.max(0.0) + 10.0;
    let top_px = CREO_TITLEBAR_HEIGHT_PX + 8.0;
    (left_px, top_px)
}

pub(crate) fn render_lane_switch_hud_overlay(
    shell: &VpShell,
    lrail_width_px: f32,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    if shell.sidebar_open || shell.lane_switcher.open {
        return None;
    }
    let payload = shell.lane_hud.visible.as_ref()?.clone();
    let hud_gen = shell.lane_hud.hud_gen;
    let theme = shell.creo_theme(cx);
    let reduced_motion = cx.creo_reduced_motion();

    let accent_border = payload
        .pin_color_hex
        .as_deref()
        .map(|hex| parse_hex_rgba(hex, 0.85))
        .unwrap_or_else(|| to_rgba(theme.brand_primary));

    let dot_color = if payload.needs_you {
        to_rgba(theme.semantic_warning)
    } else if payload.working {
        to_rgba(theme.semantic_info)
    } else {
        to_rgba(theme.semantic_success)
    };

    let mut content = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(logical_px(tokens::SPACING_S))
        .max_w(logical_px(480.0));

    if let Some(pin_num) = payload.pin_number {
        let pin_hex = payload.pin_color_hex.as_deref().unwrap_or("#3b82f6");
        content = content.child(
            div()
                .flex_shrink_0()
                .h(logical_px(20.0))
                .min_w(logical_px(24.0))
                .px(logical_px(6.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(parse_hex_rgba(pin_hex, 0.2))
                .border_1()
                .border_color(parse_hex_rgba(pin_hex, 0.9))
                .flex()
                .items_center()
                .justify_center()
                .text_size(logical_px(11.0))
                .font_weight(FontWeight::BOLD)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(format!("#{pin_num}"))),
        );
    }

    let mut identity_row = div()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_row()
        .items_center()
        .gap(logical_px(6.0))
        .child(
            div()
                .min_w_0()
                .flex_shrink(0.01)
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(payload.lane_label)),
        );
    if payload.is_root_lane || !payload.repo_label.is_empty() {
        // 地ラベル（Repo 表示名）。root（Lead）lane は先頭に地側の `Compass` を添える
        let mut ground = div()
            .min_w_0()
            .flex_shrink(1.0)
            .flex()
            .items_center()
            .gap(logical_px(3.0));
        if payload.is_root_lane {
            ground = ground.child(render_lead_compass(10.5, 1.0, &theme));
        }
        if !payload.repo_label.is_empty() {
            ground = ground.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(payload.repo_label)),
            );
        }
        identity_row = identity_row.child(ground);
    }

    content = content
        .child(
            div()
                .flex_shrink_0()
                .w(logical_px(8.0))
                .h(logical_px(8.0))
                .rounded(logical_px(999.0))
                .bg(dot_color),
        )
        .child(identity_row);

    if let Some(branch) = payload.branch {
        content = content.child(
            div()
                .flex_shrink_0()
                .max_w(logical_px(200.0))
                .overflow_hidden()
                .child(
                    CreoPill::new(SharedString::from(format!("⎇ {branch}")))
                        .variant(CreoPillVariant::Neutral)
                        .size(CreoPillSize::S),
                ),
        );
    }

    let card = div()
        .id("vp-lane-switch-hud-card")
        .role(Role::Button)
        .aria_label("Dismiss lane switch notification")
        .occlude()
        .cursor(CursorStyle::PointingHand)
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            if shell.lane_hud.dismiss_now() {
                cx.notify();
            }
        }))
        .child(
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .bordered(false)
                .map_div(|d| {
                    d.rounded(logical_px(tokens::RADIUS_M))
                        .border_1()
                        .border_color(accent_border)
                        .shadow_lg()
                })
                .child(content),
        )
        .with_panel_reveal(
            ("vp-lane-switch-hud", hud_gen),
            PeekAxis::Horizontal,
            reduced_motion,
        );

    let (left_px, top_px) = lane_hud_anchor_px(lrail_width_px);

    // Top-left anchored wrapper next to the left rail: sized strictly to the compact card so
    // workspace interactions outside the HUD remain unobstructed.
    Some(
        div()
            .absolute()
            .top(logical_px(top_px))
            .left(logical_px(left_px))
            .child(card)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;
    use crate::pane::RepoPaneState;
    use crate::ui::devices_panel::{PIN_SLOT_COUNT, PinLaneTarget};

    fn sample_payload(lane: &str, pin: Option<usize>) -> LaneSwitchHudPayload {
        LaneSwitchHudPayload {
            address: format!("vp/lane/{lane}"),
            lane_label: lane.to_string(),
            repo_label: "vantage-point".to_string(),
            branch: Some("wip/test".into()),
            pin_number: pin,
            pin_color_hex: pin.map(|_| "#3b82f6".into()),
            needs_you: false,
            working: false,
            is_root_lane: lane == "lead",
        }
    }

    #[test]
    fn hud_triggers_only_when_sidebar_is_closed() {
        let mut hud = LaneSwitchHudState::default();

        // Sidebar open -> suppressed
        assert_eq!(hud.trigger(true, sample_payload("lead", Some(1))), None);
        assert!(hud.visible.is_none());

        // Sidebar closed -> fires with generation token
        let g1 = hud
            .trigger(false, sample_payload("gpui", Some(2)))
            .expect("should fire when sidebar closed");
        assert_eq!(hud.visible.as_ref().unwrap().lane_label, "gpui");
        assert_eq!(hud.hud_gen, g1);

        // Triggering while sidebar open clears existing visible HUD
        assert_eq!(hud.trigger(true, sample_payload("lead", Some(1))), None);
        assert!(hud.visible.is_none());
    }

    #[test]
    fn hud_generation_counter_invalidates_stale_timers_during_rapid_zapping() {
        let mut hud = LaneSwitchHudState::default();

        let g1 = hud
            .trigger(false, sample_payload("lane-1", Some(1)))
            .expect("gen 1");
        let g2 = hud
            .trigger(false, sample_payload("lane-2", Some(2)))
            .expect("gen 2");
        let g3 = hud
            .trigger(false, sample_payload("lane-3", Some(3)))
            .expect("gen 3");

        assert_ne!(g1, g2);
        assert_ne!(g2, g3);
        assert_eq!(hud.visible.as_ref().unwrap().lane_label, "lane-3");

        // Stale timers from g1 and g2 must NOT dismiss g3
        assert!(!hud.dismiss_if_generation(g1));
        assert!(!hud.dismiss_if_generation(g2));
        assert_eq!(hud.visible.as_ref().unwrap().lane_label, "lane-3");

        // Matching timer g3 dismisses cleanly
        assert!(hud.dismiss_if_generation(g3));
        assert!(hud.visible.is_none());

        // Redundant dismiss returns false
        assert!(!hud.dismiss_if_generation(g3));
    }

    #[test]
    fn dismiss_now_clears_hud_and_invalidates_pending_timer() {
        let mut hud = LaneSwitchHudState::default();
        let g1 = hud
            .trigger(false, sample_payload("lane-1", Some(1)))
            .expect("gen 1");
        assert!(hud.dismiss_now());
        assert!(hud.visible.is_none());
        assert!(!hud.dismiss_now());
        assert!(!hud.dismiss_if_generation(g1));
    }

    #[test]
    fn should_trigger_hud_requires_closed_sidebar_real_change_and_confirmed_activation() {
        // Confirmed transition to a new lane while sidebar is closed -> true
        assert!(should_trigger_lane_switch_hud(
            false,
            false,
            false,
            Some("vp/lane/b"),
            "vp/lane/b"
        ));
        // Sidebar open -> false
        assert!(!should_trigger_lane_switch_hud(
            true,
            false,
            false,
            Some("vp/lane/b"),
            "vp/lane/b"
        ));
        // Already on the same active lane -> false
        assert!(!should_trigger_lane_switch_hud(
            false,
            true,
            false,
            Some("vp/lane/b"),
            "vp/lane/b"
        ));
        // Rejected / stale `lane:select` (active_lane_address stayed on old lane or None) -> false
        assert!(!should_trigger_lane_switch_hud(
            false,
            false,
            false,
            Some("vp/lane/a"),
            "vp/lane/stale"
        ));
        assert!(!should_trigger_lane_switch_hud(
            false,
            false,
            false,
            None,
            "vp/lane/stale"
        ));
        // Devices view still active -> false
        assert!(!should_trigger_lane_switch_hud(
            false,
            false,
            true,
            Some("vp/lane/b"),
            "vp/lane/b"
        ));
    }

    #[test]
    fn build_payload_extracts_pin_branch_and_status_for_root_and_sub_lanes() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState {
            name: "vantage-point".into(),
            path: "/repos/vp".into(),
            expanded: true,
            state: Some("running".into()),
            atlas: None,
        });
        let root: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": { "repo": "vp", "name": "lead", "key": "vp/lane/lead" },
            "branch": "nightly",
            "state": "running"
        }))
        .unwrap();
        let sub: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": { "repo": "vp", "name": "gpui-hud", "key": "vp/lane/gpui-hud" },
            "branch": "wip/gpui-hud",
            "flow_state": "working",
            "state": "running"
        }))
        .unwrap();
        state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![root, sub]);

        let mut slots = vec![None; PIN_SLOT_COUNT];
        slots[0] = Some(PinLaneTarget {
            path: "/repos/vp".into(),
            address: "vp/lane/lead".into(),
        });
        slots[3] = Some(PinLaneTarget {
            path: "/repos/vp".into(),
            address: "vp/lane/gpui-hud".into(),
        });
        let pins = PinSettings {
            slots,
            colors: vec!["#3b82f6".into(); PIN_SLOT_COUNT],
            dim_gain: 0.25,
        };

        let p_root = build_lane_switch_hud_payload(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &pins,
            "/repos/vp",
            "vp/lane/lead",
        )
        .expect("root payload");
        assert_eq!(p_root.lane_label, "lead");
        assert_eq!(p_root.repo_label, "Vantage Point");
        assert_eq!(p_root.pin_number, Some(1));
        assert_eq!(p_root.branch.as_deref(), Some("nightly"));
        assert!(!p_root.working);
        assert!(p_root.is_root_lane);

        let p_sub = build_lane_switch_hud_payload(
            &state,
            &HashMap::new(),
            &HashMap::from([("vp/lane/gpui-hud".into(), 1)]),
            &pins,
            "/repos/vp",
            "vp/lane/gpui-hud",
        )
        .expect("sub payload");
        assert_eq!(p_sub.lane_label, "gpui-hud");
        assert_eq!(p_sub.repo_label, "Vantage Point");
        assert_eq!(p_sub.pin_number, Some(4));
        assert_eq!(p_sub.branch.as_deref(), Some("wip/gpui-hud"));
        assert!(p_sub.working);
        assert!(p_sub.needs_you);
        assert!(!p_sub.is_root_lane);

        // Missing lane fallback extracts trailing segment as figure and repo as ground
        let p_fallback = build_lane_switch_hud_payload(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &pins,
            "/repos/vp",
            "vp/lane/missing-sub",
        )
        .expect("fallback payload");
        assert_eq!(p_fallback.lane_label, "missing-sub");
        assert_eq!(p_fallback.repo_label, "Vantage Point");
        assert!(!p_fallback.is_root_lane);

        // Trailing slash fallback defaults figure to ROOT_LANE_NAME ("lead")
        let p_empty_seg = build_lane_switch_hud_payload(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &pins,
            "/repos/vp",
            "vp/lane/",
        )
        .expect("empty segment fallback");
        assert_eq!(p_empty_seg.lane_label, vp_paths::ROOT_LANE_NAME);
        assert_eq!(p_empty_seg.repo_label, "Vantage Point");
        // 末尾が空のアドレスは lane 名を "lead" に倒すので、root として扱う
        assert!(p_empty_seg.is_root_lane);

        // Malformed single-segment address without matching process avoids duplicating repo ground
        let p_orphan = build_lane_switch_hud_payload(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &pins,
            "/repos/none",
            "orphan",
        )
        .expect("orphan payload");
        assert_eq!(p_orphan.lane_label, "orphan");
        assert_eq!(p_orphan.repo_label, "");
    }

    #[test]
    fn lane_hud_anchor_px_tracks_lrail_width_and_guards_negative_values() {
        // Default 48px lrail -> left 58px, top 34 + 8 = 42px
        assert_eq!(
            lane_hud_anchor_px(48.0),
            (58.0, CREO_TITLEBAR_HEIGHT_PX + 8.0)
        );
        assert_eq!(lane_hud_anchor_px(48.0), (58.0, 42.0));

        // Live-edited lrail width from CreoEditorHost
        assert_eq!(lane_hud_anchor_px(64.0), (74.0, 42.0));
        assert_eq!(lane_hud_anchor_px(36.5), (46.5, 42.0));

        // Zero, negative, and NaN widths clamp to 0.0 + 10.0
        assert_eq!(lane_hud_anchor_px(0.0), (10.0, 42.0));
        assert_eq!(lane_hud_anchor_px(-24.0), (10.0, 42.0));
        assert_eq!(lane_hud_anchor_px(f32::NAN), (10.0, 42.0));
    }
}
