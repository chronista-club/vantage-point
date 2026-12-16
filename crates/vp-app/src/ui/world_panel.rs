//! World sidebar panel (Wave 2-B full implementation):
//! - World Agent (`agent@world`) card: 1-click focus to `activity.world_path`'s root lane
//!   (or start request if not yet running)
//! - Connected Worlds (Chronista Hub): Hub connection status (`PresenceDot`), remote node cards
//!   (`handle`, `PresenceDot` + borderless online/offline ground text), and unauthenticated Hub login flow

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconSize,
    CreoPill, CreoPillSize, CreoPillVariant, CreoSurface, PresenceDot, PresenceState,
    SurfaceElevation, SurfacePadding, logical_px, readable_brand_text, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};

use super::VpShell;
use super::lanes_panel::{is_sub_lane, lane_now_text, lane_presence};
use crate::daemon_wire::LaneInfo;
use crate::pane::{ActivitySnapshot, SidebarState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HubTone {
    Connected,
    Pending,
    Down,
    Off,
}

#[must_use]
pub(crate) const fn hub_node_status_label(connected: bool) -> &'static str {
    if connected {
        "オンライン"
    } else {
        "オフライン"
    }
}

#[must_use]
pub(crate) const fn world_agent_status_label(is_running: bool) -> &'static str {
    if is_running { "running" } else { "stopped" }
}

pub(crate) fn hub_tone_and_summary(act: &ActivitySnapshot) -> (HubTone, String) {
    if !act.node_online {
        return (HubTone::Off, "Daemon 未接続".to_string());
    }
    match act.hub.as_str() {
        "" | "disabled" => (HubTone::Off, "未設定".to_string()),
        "connecting" | "reconnecting" => (HubTone::Pending, "接続中…".to_string()),
        "disconnected" => (HubTone::Down, "切断".to_string()),
        "connected" | "online" => {
            if act.hub_auth == "anonymous" {
                return (HubTone::Connected, "未連携（匿名）".to_string());
            }
            let total = act.hub_nodes.len();
            if total == 0 {
                return (HubTone::Connected, "接続中".to_string());
            }
            let online: Vec<&str> = act
                .hub_nodes
                .iter()
                .filter(|n| n.connected)
                .map(|n| n.handle.as_str())
                .collect();
            let summary = if online.len() == 1 {
                format!("{} · 1/{total}", online[0])
            } else {
                format!("{}/{total} online", online.len())
            };
            (HubTone::Connected, summary)
        }
        other => (HubTone::Pending, other.to_string()),
    }
}

pub(crate) fn hub_presence_state(tone: HubTone) -> PresenceState {
    match tone {
        HubTone::Connected => PresenceState::Online,
        HubTone::Pending => PresenceState::Reconnecting,
        HubTone::Down => PresenceState::Grace,
        HubTone::Off => PresenceState::Offline,
    }
}

pub(crate) fn hub_is_configured(act: &ActivitySnapshot) -> bool {
    act.node_online && !act.hub.is_empty() && act.hub != "disabled"
}

pub(crate) fn hub_auth_state(act: &ActivitySnapshot) -> &str {
    act.auth_targets
        .get("hub")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(act.hub_auth.as_str())
}

pub(crate) fn hub_is_authenticated(act: &ActivitySnapshot) -> bool {
    matches!(hub_auth_state(act), "valid" | "credentialed")
}

pub(crate) fn hub_auth_button_label(in_flight: Option<&str>, state: &str) -> &'static str {
    if in_flight == Some("hub") {
        "キャンセル"
    } else {
        match state {
            "valid" | "credentialed" => "解除",
            "expired" => "再連携",
            _ => "連携する",
        }
    }
}

pub(crate) fn hub_cta_copy(in_flight: bool, state: &str) -> (&'static str, &'static str) {
    if in_flight {
        (
            "ブラウザで Chronista Hub の連携手続きを進めています…",
            "キャンセル",
        )
    } else if state == "expired" {
        (
            "Chronista Hub の連携期限が切れています。再連携すると接続中の World ノードが表示されます。",
            "Chronista Hub と再連携",
        )
    } else {
        (
            "Chronista Hub に未連携です。連携すると接続中の World ノードが表示されます。",
            "Chronista Hub と連携する",
        )
    }
}

pub(crate) fn auth_action_ipc(in_flight: Option<&str>, target: &str, valid: bool) -> String {
    if in_flight == Some(target) {
        serde_json::json!({ "t": "auth:cancel" }).to_string()
    } else if valid {
        serde_json::json!({ "t": "auth:logout", "target": target }).to_string()
    } else {
        serde_json::json!({ "t": "auth:login", "target": target }).to_string()
    }
}

pub(crate) fn resolve_world_root_lane(state: &SidebarState) -> Option<(&str, &LaneInfo)> {
    let world_path = state
        .activity
        .world_path
        .as_deref()
        .filter(|p| !p.is_empty())?;
    let lanes = state.lanes_by_repo.get(world_path)?;
    let root = lanes
        .iter()
        .find(|l| !is_sub_lane(l))
        .or_else(|| lanes.first())?;
    Some((world_path, root))
}

pub(crate) fn world_lane_count(state: &SidebarState) -> usize {
    state
        .activity
        .world_path
        .as_deref()
        .and_then(|p| state.lanes_by_repo.get(p))
        .map_or(0, Vec::len)
}

pub(crate) fn render_world_panel(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let state = &shell.ui.sidebar_state;
    let act = &state.activity;
    let world_lanes_count = world_lane_count(state);
    let active_addr = state.active_lane_address.as_deref();

    // --- 1. World Agent (`agent@world`) section ---
    let world_card: AnyElement = match resolve_world_root_lane(state) {
        Some((world_path, root_lane)) => {
            let root_addr = root_lane.address.key();
            let is_active = active_addr == Some(root_addr.as_str());
            let is_running = root_lane.pid.is_some() || root_lane.state == "running";
            let awaiting = state
                .awaiting_input
                .get(&root_addr)
                .copied()
                .unwrap_or(false);
            let now_line = lane_now_text(root_lane);
            let dot_state = lane_presence(root_lane, awaiting);

            let click_path = world_path.to_string();
            let click_addr = root_addr.clone();
            let start_path = world_path.to_string();
            let start_addr = root_addr.clone();

            let mut card = CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    let base = d
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS));
                    if is_active {
                        base.bg(to_rgba(theme.brand_primary_subtle))
                            .border_color(to_rgba(theme.brand_primary))
                    } else {
                        base
                    }
                })
                .child(
                    div()
                        .id("world-agent-card")
                        .w_full()
                        .cursor_pointer()
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.select_lane(click_path.clone(), click_addr.clone(), cx);
                        }))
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
                                .child(PresenceDot::new("world-agent-dot", dot_state).diameter(9.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(if is_active {
                                                    readable_brand_text(
                                                        &theme,
                                                        theme.brand_primary_subtle,
                                                    )
                                                } else {
                                                    to_rgba(theme.text_primary)
                                                })
                                                .truncate()
                                                .child("agent@world"),
                                        )
                                        .child(
                                            div()
                                                .text_size(logical_px(10.0))
                                                .text_color(to_rgba(theme.text_tertiary))
                                                .truncate()
                                                .child(SharedString::from(world_path.to_string())),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(if is_running {
                                    theme.text_secondary
                                } else {
                                    theme.text_tertiary
                                }))
                                .child(world_agent_status_label(is_running)),
                        ),
                );

            if let Some(now) = now_line {
                card = card.child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .truncate()
                        .child(SharedString::from(now)),
                );
            }

            let focus_path = world_path.to_string();
            let focus_addr = root_addr.clone();
            let mut btn_row = div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoButton::new(
                        "world-focus-root",
                        if is_active {
                            "フォーカス中"
                        } else {
                            "開く"
                        },
                    )
                    .variant(if is_active {
                        CreoButtonVariant::Secondary
                    } else {
                        CreoButtonVariant::Primary
                    })
                    .size(CreoButtonSize::S)
                    .selected(is_active)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.select_lane(focus_path.clone(), focus_addr.clone(), cx);
                    })),
                );

            if !is_running {
                btn_row = btn_row.child(
                    CreoButton::new("world-start-root", "起動")
                        .variant(CreoButtonVariant::Secondary)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            let msg = serde_json::json!({
                                "t": "lane:restart",
                                "path": start_path,
                                "address": start_addr,
                            })
                            .to_string();
                            shell.send_sidebar_ipc(&msg);
                            cx.notify();
                        })),
                );
            }

            card.child(btn_row).into_any_element()
        }
        None => {
            let world_path_opt = act.world_path.clone().filter(|p| !p.is_empty());
            let mut card = CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            PresenceDot::new("world-offline-dot", PresenceState::Offline)
                                .diameter(8.0),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child("agent@world"),
                        ),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .truncate()
                        .child(SharedString::from(
                            world_path_opt
                                .clone()
                                .unwrap_or_else(|| "World の接続を待っています…".to_string()),
                        )),
                );

            if let Some(wp) = world_path_opt {
                card = card.child(
                    CreoButton::new("world-boot-request", "World 起動リクエスト")
                        .variant(CreoButtonVariant::Secondary)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            let msg = serde_json::json!({
                                "t": "lane:restart",
                                "path": wp,
                                "address": format!("world/lane/{}", vp_paths::ROOT_LANE_NAME),
                            })
                            .to_string();
                            shell.send_sidebar_ipc(&msg);
                            cx.notify();
                        })),
                );
            }
            card.into_any_element()
        }
    };

    // Extra world lanes (if any sub-lanes exist under world_path)
    let mut extra_world_lanes = div().flex().flex_col().gap(logical_px(tokens::SPACING_XS));
    if let Some(world_path) = act.world_path.as_deref()
        && let Some(lanes) = state.lanes_by_repo.get(world_path)
    {
        for (lane_idx, lane) in lanes.iter().filter(|l| is_sub_lane(l)).enumerate() {
            let addr = lane.address.key();
            let is_active = active_addr == Some(addr.as_str());
            let awaiting = state.awaiting_input.get(&addr).copied().unwrap_or(false);
            let click_path = world_path.to_string();
            let click_addr = addr.clone();
            extra_world_lanes = extra_world_lanes.child(
                div()
                    .id(SharedString::from(format!("world-sub-{lane_idx}-{addr}")))
                    .w_full()
                    .px(logical_px(tokens::SPACING_S))
                    .py(logical_px(tokens::SPACING_XS))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .bg(if is_active {
                        to_rgba(theme.brand_primary_subtle)
                    } else {
                        to_rgba(theme.surface_surface).alpha(0.0)
                    })
                    .cursor_pointer()
                    .hover(move |s| {
                        if is_active {
                            s
                        } else {
                            s.bg(to_rgba(theme.surface_bg_emphasis))
                        }
                    })
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.select_lane(click_path.clone(), click_addr.clone(), cx);
                    }))
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        PresenceDot::new(
                            SharedString::from(format!("world-sub-dot-{lane_idx}-{addr}")),
                            lane_presence(lane, awaiting),
                        )
                        .diameter(7.0),
                    )
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_primary))
                            .truncate()
                            .child(SharedString::from(lane.address.name.clone())),
                    ),
            );
        }
    }

    // --- 2. Connected Worlds (Chronista Hub) section ---
    let (hub_tone, hub_text) = hub_tone_and_summary(act);
    let hub_dot = hub_presence_state(hub_tone);
    let hub_configured = hub_is_configured(act);
    let hub_state = hub_auth_state(act);
    let hub_authed = hub_is_authenticated(act);
    let hub_in_flight = act.auth_in_flight.as_deref() == Some("hub");

    let hub_auth_label = hub_auth_button_label(act.auth_in_flight.as_deref(), hub_state);
    let hub_ipc = auth_action_ipc(act.auth_in_flight.as_deref(), "hub", hub_authed);

    let mut hub_header = div()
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
                .child(PresenceDot::new("world-hub-dot", hub_dot).diameter(8.0))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(to_rgba(theme.text_secondary))
                        .truncate()
                        .child(SharedString::from(format!("Chronista Hub · {hub_text}"))),
                ),
        );

    if hub_configured {
        hub_header = hub_header.child(
            CreoButton::new("world-hub-auth-btn", hub_auth_label)
                .variant(if hub_authed || hub_in_flight {
                    CreoButtonVariant::Ghost
                } else {
                    CreoButtonVariant::Primary
                })
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.send_sidebar_ipc(&hub_ipc);
                    cx.notify();
                })),
        );
    }

    let mut nodes_col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    if hub_configured && !hub_authed {
        let login_ipc = auth_action_ipc(act.auth_in_flight.as_deref(), "hub", false);
        let (cta_desc, cta_btn_label) = hub_cta_copy(hub_in_flight, hub_state);
        nodes_col = nodes_col.child(
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .child(cta_desc),
                )
                .child(
                    CreoButton::new("world-hub-login-cta", cta_btn_label)
                        .variant(if hub_in_flight {
                            CreoButtonVariant::Secondary
                        } else {
                            CreoButtonVariant::Primary
                        })
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.send_sidebar_ipc(&login_ipc);
                            cx.notify();
                        })),
                ),
        );
    }

    if act.hub_nodes.is_empty() {
        nodes_col = nodes_col.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(if !act.node_online {
                    "Daemon に接続していません"
                } else if !hub_configured {
                    "Chronista Hub は未設定です"
                } else {
                    "接続中のリモートノードはありません"
                }),
        );
    } else {
        for (node_idx, node) in act.hub_nodes.iter().enumerate() {
            let dot_state = if node.connected {
                PresenceState::Online
            } else {
                PresenceState::Offline
            };
            nodes_col = nodes_col.child(
                CreoSurface::new()
                    .elevation(SurfaceElevation::Card)
                    .padding(SurfacePadding::S)
                    .map_div(|d| {
                        d.w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(logical_px(tokens::SPACING_XS))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_XS))
                            .min_w_0()
                            .child(
                                PresenceDot::new(
                                    SharedString::from(format!(
                                        "world-node-{node_idx}-{}-{}",
                                        node.handle, node.node_id
                                    )),
                                    dot_state,
                                )
                                .diameter(8.0),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(to_rgba(theme.text_primary))
                                            .truncate()
                                            .child(SharedString::from(node.handle.clone())),
                                    )
                                    .children((!node.node_id.is_empty()).then(|| {
                                        div()
                                            .text_size(logical_px(10.0))
                                            .text_color(to_rgba(theme.text_tertiary))
                                            .truncate()
                                            .child(SharedString::from(node.node_id.clone()))
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(if node.connected {
                                theme.text_secondary
                            } else {
                                theme.text_tertiary
                            }))
                            .child(hub_node_status_label(node.connected)),
                    ),
            );
        }
    }

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_M))
        .p(logical_px(tokens::SPACING_M))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoIcon::new(super::lrail::section_icon(super::NavSection::World))
                                .size(CreoIconSize::S)
                                .color(to_hsla(theme.text_secondary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child("World"),
                        ),
                )
                .child(
                    CreoPill::new(SharedString::from(format!("{world_lanes_count} lanes")))
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S),
                ),
        )
        .child(world_card)
        .child(extra_world_lanes)
        .child(
            div()
                .w_full()
                .pt(logical_px(tokens::SPACING_XS))
                .border_t_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_secondary))
                        .child("Connected Worlds"),
                )
                .child(hub_header)
                .child(nodes_col),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::HubNode;

    #[test]
    fn world_lane_count_and_root_resolution_handle_configured_world() {
        let mut state = SidebarState::default();
        assert_eq!(world_lane_count(&state), 0);
        assert!(resolve_world_root_lane(&state).is_none());

        state.activity.world_path = Some("/world".into());
        let sub: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "probe", "key": "world/lane/probe"}
        }))
        .unwrap();
        let root: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "lead", "key": "world/lane/lead"}
        }))
        .unwrap();
        state.lanes_by_repo.insert("/world".into(), vec![sub, root]);

        assert_eq!(world_lane_count(&state), 2);
        let (path, found) = resolve_world_root_lane(&state).expect("root lane found");
        assert_eq!(path, "/world");
        assert_eq!(found.address.key(), "world/lane/lead");
    }

    #[test]
    fn hub_summary_and_tone_cover_offline_anonymous_and_connected_nodes() {
        let mut act = ActivitySnapshot::default();
        assert_eq!(hub_tone_and_summary(&act).0, HubTone::Off);

        act.node_online = true;
        act.hub = "connected".into();
        act.hub_auth = "anonymous".into();
        let (tone, text) = hub_tone_and_summary(&act);
        assert_eq!(tone, HubTone::Connected);
        assert_eq!(text, "未連携（匿名）");
        assert!(!hub_is_authenticated(&act));

        act.hub_auth = "valid".into();
        act.hub_nodes.push(HubNode {
            handle: "studio-mac".into(),
            node_id: "node-1".into(),
            endpoints_count: 3,
            connected: true,
        });
        let (tone, text) = hub_tone_and_summary(&act);
        assert_eq!(tone, HubTone::Connected);
        assert!(text.contains("studio-mac"));
        assert!(hub_is_authenticated(&act));

        act.auth_targets.insert("hub".into(), "expired".into());
        assert!(!hub_is_authenticated(&act));
        act.auth_targets.insert("hub".into(), "credentialed".into());
        assert!(hub_is_authenticated(&act));
    }

    #[test]
    fn hub_auth_button_and_cta_use_service_integration_vocabulary() {
        assert_eq!(hub_auth_button_label(Some("hub"), "none"), "キャンセル");
        assert_eq!(hub_auth_button_label(None, "valid"), "解除");
        assert_eq!(hub_auth_button_label(None, "credentialed"), "解除");
        assert_eq!(hub_auth_button_label(None, "expired"), "再連携");
        assert_eq!(hub_auth_button_label(None, "none"), "連携する");
        assert_eq!(hub_auth_button_label(None, "anonymous"), "連携する");
        assert_eq!(hub_auth_button_label(None, ""), "連携する");

        let (desc, btn) = hub_cta_copy(false, "none");
        assert!(desc.contains("Chronista Hub") && desc.contains("未連携"));
        assert_eq!(btn, "Chronista Hub と連携する");

        let (desc_exp, btn_exp) = hub_cta_copy(false, "expired");
        assert!(desc_exp.contains("Chronista Hub") && desc_exp.contains("再連携"));
        assert_eq!(btn_exp, "Chronista Hub と再連携");

        let (desc_flight, btn_flight) = hub_cta_copy(true, "none");
        assert!(desc_flight.contains("Chronista Hub") && desc_flight.contains("連携"));
        assert_eq!(btn_flight, "キャンセル");
    }

    #[test]
    fn auth_action_ipc_switches_between_login_logout_and_cancel() {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&auth_action_ipc(None, "hub", false))
                .unwrap(),
            serde_json::json!({"t": "auth:login", "target": "hub"})
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&auth_action_ipc(None, "hub", true)).unwrap(),
            serde_json::json!({"t": "auth:logout", "target": "hub"})
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&auth_action_ipc(Some("hub"), "hub", false))
                .unwrap(),
            serde_json::json!({"t": "auth:cancel"})
        );
    }

    // Memory: mem_1Ci5oQDtSuzgAMjfjguGLZ
    #[test]
    fn presence_row_status_labels_use_ground_vocabulary_without_endpoint_jargon() {
        assert_eq!(hub_node_status_label(true), "オンライン");
        assert_eq!(hub_node_status_label(false), "オフライン");
        assert_eq!(world_agent_status_label(true), "running");
        assert_eq!(world_agent_status_label(false), "stopped");
    }
}
