//! Devices sidebar panel (Wave 1-A live summary; dedicated module for Wave 2/3 parallel development).

use creo_ui_gpui::{
    CreoAppThemeExt, CreoPill, CreoPillSize, CreoPillVariant, CreoSurface, PresenceDot,
    PresenceState, SurfaceElevation, SurfacePadding, logical_px, to_rgba, tokens,
};
use gpui::{AnyElement, Context, IntoElement, ParentElement, SharedString, Styled, div};

use super::VpShell;

pub(crate) fn device_presence(dev: &crate::pane::DeviceSnapshot) -> PresenceState {
    if dev.held {
        PresenceState::Online
    } else if dev.present {
        PresenceState::Grace
    } else {
        PresenceState::Offline
    }
}

pub(crate) fn render_devices_panel(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let devices = &shell.ui.sidebar_state.devices;
    let gear_dir = crate::gear::gear_root()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "—".into());

    let mut list = div().flex().flex_col().gap(logical_px(tokens::SPACING_XS));
    if devices.is_empty() {
        list = list.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("接続中の MIDI / Gear デバイスはありません"),
        );
    } else {
        for dev in devices {
            let state = device_presence(dev);
            list = list.child(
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
                    .child(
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
                    ),
            );
        }
    }

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_S))
        .p(logical_px(tokens::SPACING_M))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child("Devices"),
                )
                .child(
                    CreoPill::new(SharedString::from(format!("{} gears", devices.len())))
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S),
                ),
        )
        .child(list)
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(SharedString::from(format!("Gear root: {gear_dir}"))),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::DeviceSnapshot;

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
}
