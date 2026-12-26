//! Unified desktop window titlebar (`CreoTitlebar`) for `VpShell`'s `up_edge`:
//! - Leading slot: subdued `"Vantage Point"` title + Left Sidebar toggle (`[◧]`, `Cmd+[` / `Ctrl+[`)
//! - Center slot: Option B integrated `#1`–`#8` Pin Deck (inactive compact cells + active Pin expanded
//!   inline with perimeter `border_1` + top 2px pin-color accent bar; no bottom line) + unpinned
//!   current-lane pill + `+` assign button + `⌘K` switcher button
//! - Trailing slot: Right Panel (Rrail drawer) toggle (`[◨]`, `Cmd+]` / `Ctrl+]`)
//! - Board controls intentionally remain in the Workspace header & Rrail bar.

use std::collections::HashMap;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoIcon, CreoIconName, CreoIconSize, CreoTitlebar, CreoTitlebarButton,
    creo_titlebar_options, logical_px, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, CursorStyle, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, Role, SharedString, StatefulInteractiveElement, Styled,
    TitlebarOptions, Window, div,
};

use super::VpShell;
use super::devices_panel::{
    PIN_SLOT_COUNT, PinLaneTarget, PinSettings, first_free_pin_slot, pin_number_of_target,
    resolve_assignable_lane_in, restore_pin_settings,
};
use super::lanes_layers::{display_repo_name, pin_readout_word};
use super::lanes_panel::{
    PinDeckSlotStatus, inspect_pin_deck_slot, is_lane_needs_you, is_lane_working, is_sub_lane,
    lane_target_is_root, pin_display_label, pin_display_parts, pin_repo_display_name,
    pin_shortcut_hint, render_lead_compass, render_pin_cell_icon, repo_sub_lane_count,
};
use super::midi_navigation::parse_hex_rgba;
use super::repo_icon::RepoIconCtx;
use super::repo_icon_luau::{IconRhythm, IconState};
use super::workspace::find_active_lane_in;
use crate::pane::SidebarState;

pub(crate) const VP_WINDOW_TITLE: &str = "Vantage Point";
pub(crate) const TITLEBAR_ID: &str = "vp-titlebar";
pub(crate) const TITLEBAR_APP_TITLE_ID: &str = "titlebar-app-title";
pub(crate) const TITLEBAR_TOGGLE_SIDEBAR_ID: &str = "titlebar-toggle-sidebar";
pub(crate) const TITLEBAR_PIN_DECK_ID: &str = "titlebar-pin-deck";
pub(crate) const TITLEBAR_ACTIVE_LANE_PILL_ID: &str = "titlebar-active-lane-pill";
pub(crate) const TITLEBAR_PIN_ASSIGN_ID: &str = "titlebar-pin-assign";
pub(crate) const TITLEBAR_SWITCHER_BUTTON_ID: &str = "titlebar-switcher-button";
pub(crate) const TITLEBAR_TOGGLE_RRAIL_ID: &str = "titlebar-toggle-rrail";

const TITLEBAR_CONTROL_HEIGHT_PX: f32 = 24.0;
const TITLEBAR_TOP_ACCENT_PX: f32 = 2.0;
const TITLEBAR_INACTIVE_ICON_PX: f32 = 14.0;
const TITLEBAR_ACTIVE_ICON_PX: f32 = 13.0;
const TITLEBAR_APP_TITLE_FONT_PX: f32 = 11.0;
const TITLEBAR_LANE_TITLE_FONT_PX: f32 = 11.5;
const TITLEBAR_REPO_LABEL_FONT_PX: f32 = 10.5;

/// Platform-aware `gpui::TitlebarOptions` for the main Vantage Point window.
#[must_use]
pub(crate) fn vp_titlebar_options() -> TitlebarOptions {
    creo_titlebar_options(VP_WINDOW_TITLE)
}

#[must_use]
pub(crate) const fn sidebar_toggle_aria_label(open: bool, is_macos: bool) -> &'static str {
    match (open, is_macos) {
        (true, true) => "Collapse Sidebar (⌘[)",
        (false, true) => "Expand Sidebar (⌘[)",
        (true, false) => "Collapse Sidebar (Ctrl+[)",
        (false, false) => "Expand Sidebar (Ctrl+[)",
    }
}

#[must_use]
pub(crate) const fn rrail_toggle_aria_label(open: bool, is_macos: bool) -> &'static str {
    match (open, is_macos) {
        (true, true) => "Collapse Right Panel (⌘])",
        (false, true) => "Expand Right Panel (⌘])",
        (true, false) => "Collapse Right Panel (Ctrl+])",
        (false, false) => "Expand Right Panel (Ctrl+])",
    }
}

#[must_use]
pub(crate) const fn switcher_shortcut_hint(is_macos: bool) -> &'static str {
    if is_macos { "⌘K" } else { "Ctrl+K" }
}

/// Pure view model for the clickable active-lane pill centered in [`CreoTitlebar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TitlebarLanePillModel {
    pub(crate) lane_label: String,
    pub(crate) repo_label: Option<String>,
    pub(crate) pin_number: Option<usize>,
    pub(crate) pin_color_hex: Option<String>,
    pub(crate) needs_you: bool,
    pub(crate) working: bool,
    pub(crate) has_active_lane: bool,
    /// active lane が root（Lead）lane か。地ラベルに `Compass` を添える。
    pub(crate) is_root_lane: bool,
    pub(crate) shortcut_hint: &'static str,
    pub(crate) aria_label: String,
}

/// Resolve the titlebar center pill label & pin metadata from current sidebar and pin state.
#[must_use]
pub(crate) fn resolve_titlebar_lane_pill(
    state: &SidebarState,
    ui_focused: &HashMap<String, u32>,
    wire_unread_counts: &HashMap<String, usize>,
    pins: &PinSettings,
    is_macos: bool,
) -> TitlebarLanePillModel {
    let shortcut_hint = switcher_shortcut_hint(is_macos);
    if !state.devices_active
        && let Some((repo_path, lane)) = find_active_lane_in(state)
    {
        let addr = lane.address.key();
        let repo_name = state
            .processes
            .iter()
            .find(|p| p.path == repo_path)
            .map(|p| p.name.trim())
            .filter(|name| !name.is_empty())
            .unwrap_or(lane.address.repo.trim());
        let pin_number = pin_number_of_target(pins, repo_path, &addr);
        let pin_color_hex = pin_number.and_then(|n| pins.colors.get(n - 1).cloned());
        // lane 名スロットは利用者が付けた session 名を優先する（Workspace ヘッダと同じ規則）。
        let lane_label = super::workspace::resolve_lane_custom_session_title(
            lane,
            ui_focused,
            &state.session_titles,
        )
        .unwrap_or_else(|| super::workspace::workspace_lane_label(&lane.address.name));
        let repo_display = display_repo_name(repo_name);
        let repo_label = (!repo_display.is_empty()).then_some(repo_display);
        let needs_you = is_lane_needs_you(state, wire_unread_counts, lane);
        let working = is_lane_working(lane);
        let aria_identity = match repo_label.as_deref() {
            Some(repo) => format!("{lane_label} ({repo})"),
            None => lane_label.clone(),
        };
        let aria_label = match pin_number {
            Some(num) => {
                format!("Active lane #{num} · {aria_identity} — Switch Lane ({shortcut_hint})")
            }
            None => format!("Active lane {aria_identity} — Switch Lane ({shortcut_hint})"),
        };
        return TitlebarLanePillModel {
            lane_label,
            repo_label,
            pin_number,
            pin_color_hex,
            needs_you,
            working,
            has_active_lane: true,
            is_root_lane: !is_sub_lane(lane),
            shortcut_hint,
            aria_label,
        };
    }

    TitlebarLanePillModel {
        lane_label: "Switch Lane…".to_string(),
        repo_label: None,
        pin_number: None,
        pin_color_hex: None,
        needs_you: false,
        working: false,
        has_active_lane: false,
        is_root_lane: false,
        shortcut_hint,
        aria_label: format!("Switch Lane ({shortcut_hint})"),
    }
}

/// Pure view model for one filled `#1`–`#8` pin cell in the titlebar center strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TitlebarPinSlotModel {
    pub(crate) slot: usize,
    pub(crate) number: usize,
    pub(crate) path: String,
    pub(crate) address: String,
    pub(crate) pin_color_hex: String,
    pub(crate) is_active: bool,
    pub(crate) is_offline: bool,
    pub(crate) needs_you: bool,
    pub(crate) working: bool,
    pub(crate) is_root_lane: bool,
    pub(crate) lane_label: String,
    pub(crate) repo_label: Option<String>,
    pub(crate) display_parts: (String, Option<String>),
    pub(crate) state_word: &'static str,
    pub(crate) tooltip_text: String,
    pub(crate) aria_label: String,
}

pub(crate) struct TitlebarPinTooltip {
    pub(crate) text: SharedString,
}

impl Render for TitlebarPinTooltip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.creo_theme_for_window(window);
        div()
            .px(logical_px(6.0))
            .py(logical_px(3.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(to_rgba(theme.surface_surface))
            .border_1()
            .border_color(to_rgba(theme.surface_border))
            .shadow_sm()
            .text_size(logical_px(10.5))
            .text_color(to_rgba(theme.text_primary))
            .child(self.text.clone())
    }
}

/// Pure view model for the integrated Option B pin deck centered in [`CreoTitlebar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TitlebarPinDeckModel {
    pub(crate) pins: Vec<TitlebarPinSlotModel>,
    pub(crate) active_lane_pill: TitlebarLanePillModel,
    pub(crate) has_expanded_pin: bool,
    /// アクティブな Pin が展開されていないとき（未 Pin の Lane / World / Devices / Pin 0 件）に
    /// 現在地ピルを隣に表示して迷子を防ぐ。
    pub(crate) show_unpinned_pill: bool,
    /// 8 スロットに空きがあり、未 Pin の割り当て可能 Lane があるときの次の空き Pin 番号（`1..=8`）。
    pub(crate) next_free_pin_number: Option<usize>,
    pub(crate) switcher_hint: &'static str,
}

/// Resolve the titlebar integrated Pin Deck view model from sidebar, pin, and focus state.
#[must_use]
pub(crate) fn resolve_titlebar_pin_deck(
    state: &SidebarState,
    ui_focused: &HashMap<String, u32>,
    wire_unread_counts: &HashMap<String, usize>,
    pins: &PinSettings,
    last_active_lane: Option<&PinLaneTarget>,
    workspace_lane_visible: bool,
    is_macos: bool,
) -> TitlebarPinDeckModel {
    let shortcut_hint = switcher_shortcut_hint(is_macos);
    let active_lane_pill =
        resolve_titlebar_lane_pill(state, ui_focused, wire_unread_counts, pins, is_macos);

    let mut pin_models = Vec::new();
    let mut has_expanded_pin = false;

    for slot in 0..PIN_SLOT_COUNT {
        let Some(target) = pins.slots.get(slot).and_then(Option::as_ref) else {
            continue;
        };
        let number = slot + 1;
        let slot_state = inspect_pin_deck_slot(state, wire_unread_counts, Some(target));
        let is_offline = slot_state.status == PinDeckSlotStatus::Offline;
        // 同一 Lane が万一複数スロットに重複登録されていても、最初の 1 スロットだけを展開する
        let is_active = slot_state.is_active && !is_offline && !has_expanded_pin;
        if is_active {
            has_expanded_pin = true;
        }
        let pin_color_hex = pins
            .colors
            .get(slot)
            .cloned()
            .unwrap_or_else(|| "#3b82f6".to_string());
        let live_lane = super::midi_navigation::find_available_pin_lane(state, target);
        let is_root_lane = lane_target_is_root(live_lane, &target.address);
        let display_parts = pin_display_parts(state, ui_focused, target);
        let label_text = pin_display_label(state, ui_focused, target);

        let (lane_label, repo_label) = if is_active && active_lane_pill.has_active_lane {
            (
                active_lane_pill.lane_label.clone(),
                active_lane_pill.repo_label.clone(),
            )
        } else {
            let repo_name = state
                .processes
                .iter()
                .find(|p| p.path == target.path)
                .map(|p| p.name.trim())
                .filter(|name| !name.is_empty())
                .unwrap_or(target.address.split('/').next().unwrap_or("").trim());
            let repo_display = display_repo_name(repo_name);
            let lane_name = if let Some(lane) = live_lane {
                super::workspace::resolve_lane_custom_session_title(
                    lane,
                    ui_focused,
                    &state.session_titles,
                )
                .unwrap_or_else(|| super::workspace::workspace_lane_label(&lane.address.name))
            } else {
                display_parts.0.clone()
            };
            (
                lane_name,
                (!repo_display.is_empty()).then_some(repo_display),
            )
        };

        let status_text = live_lane.map_or("idle", |lane| {
            let awaiting = state
                .awaiting_input
                .get(&target.address)
                .copied()
                .unwrap_or(false);
            if slot_state.needs_you || awaiting {
                "you"
            } else if slot_state.working {
                "run"
            } else {
                lane.flow_state
                    .as_deref()
                    .filter(|s| *s == "ready")
                    .unwrap_or("idle")
            }
        });
        let state_word = pin_readout_word(
            is_offline,
            slot_state.needs_you,
            slot_state.working,
            status_text,
        );
        let tooltip_identity = match repo_label.as_deref() {
            Some(repo) => format!("{lane_label} ({repo})"),
            None => lane_label.clone(),
        };
        let tooltip_text = format!("#{number} · {tooltip_identity} · {state_word}");
        let jump_hint = pin_shortcut_hint(number);
        let aria_label = if is_offline {
            format!("Pin #{number}: {label_text} (offline, right-click to unpin)")
        } else if is_active {
            format!(
                "Active pin #{number}: {label_text} — Switch Lane ({shortcut_hint}, right-click to unpin)"
            )
        } else {
            format!(
                "Pin #{number}: {label_text} — {state_word} ({jump_hint}, right-click to unpin)"
            )
        };

        pin_models.push(TitlebarPinSlotModel {
            slot,
            number,
            path: target.path.clone(),
            address: target.address.clone(),
            pin_color_hex,
            is_active,
            is_offline,
            needs_you: slot_state.needs_you,
            working: slot_state.working,
            is_root_lane,
            lane_label,
            repo_label,
            display_parts,
            state_word,
            tooltip_text,
            aria_label,
        });
    }

    let next_free_pin_number = if workspace_lane_visible {
        first_free_pin_slot(pins).and_then(|free_idx| {
            let assignable = resolve_assignable_lane_in(state, last_active_lane)?;
            pin_number_of_target(pins, &assignable.path, &assignable.address)
                .is_none()
                .then_some(free_idx + 1)
        })
    } else {
        None
    };

    TitlebarPinDeckModel {
        pins: pin_models,
        active_lane_pill,
        has_expanded_pin,
        show_unpinned_pill: !has_expanded_pin,
        next_free_pin_number,
        switcher_hint: shortcut_hint,
    }
}

fn pin_top_accent_bar(color: gpui::Rgba) -> gpui::Div {
    div()
        .w_full()
        .h(logical_px(TITLEBAR_TOP_ACCENT_PX))
        .flex_shrink_0()
        .bg(color)
}

fn render_titlebar_status_dot(
    needs_you: bool,
    working: bool,
    size_px: f32,
    theme: &creo_ui_gpui::CreoTheme,
) -> Option<gpui::Div> {
    if !needs_you && !working {
        return None;
    }
    let dot_color = if needs_you {
        to_rgba(theme.semantic_error)
    } else {
        to_rgba(theme.semantic_info)
    };
    Some(
        div()
            .flex_shrink_0()
            .w(logical_px(size_px))
            .h(logical_px(size_px))
            .rounded(logical_px(999.0))
            .bg(dot_color),
    )
}

fn render_titlebar_pin_cell(
    shell: &VpShell,
    model: &TitlebarPinSlotModel,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let switcher_open = shell.lane_switcher.open;
    let slot = model.slot;
    let number = model.number;
    let pin_hex = model.pin_color_hex.as_str();
    let badge = shell.repo_badge(&model.path);
    let monogram_source =
        pin_repo_display_name(&badge, model.display_parts.clone(), model.is_root_lane);
    let icon_state = if model.is_offline {
        IconState::Paused
    } else if model.needs_you {
        IconState::NeedsYou
    } else if model.working {
        IconState::Working
    } else {
        IconState::Idle
    };
    let icon_ctx = RepoIconCtx::new(
        &theme,
        icon_state,
        repo_sub_lane_count(&shell.ui.sidebar_state, &model.path),
        model.is_active,
        IconRhythm::STILL,
    );
    let icon_px = if model.is_active {
        TITLEBAR_ACTIVE_ICON_PX
    } else {
        TITLEBAR_INACTIVE_ICON_PX
    };
    let icon = render_pin_cell_icon(
        &badge,
        &monogram_source,
        &icon_ctx,
        icon_px,
        !model.is_root_lane,
        if model.is_active { 1.0 } else { 0.78 },
        &theme,
    );

    if model.is_active {
        let hover_bg = if switcher_open {
            to_rgba(theme.brand_primary_subtle)
        } else {
            to_rgba(theme.surface_bg_emphasis)
        };
        let border_color = if switcher_open {
            to_rgba(theme.brand_primary)
        } else {
            parse_hex_rgba(pin_hex, 0.78)
        };
        let top_bar_color = if switcher_open {
            to_rgba(theme.brand_primary)
        } else {
            parse_hex_rgba(pin_hex, 1.0)
        };
        let mut content = div()
            .flex_1()
            .min_w_0()
            .px(logical_px(6.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(logical_px(4.5))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(logical_px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(format!("#{number}"))),
            )
            .child(icon);
        if let Some(dot) = render_titlebar_status_dot(model.needs_you, model.working, 5.5, &theme) {
            content = content.child(dot);
        }

        let mut label_row = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .gap(logical_px(4.0))
            .child(
                div()
                    .min_w_0()
                    .flex_shrink(0.01)
                    .truncate()
                    .text_size(logical_px(TITLEBAR_LANE_TITLE_FONT_PX))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(to_rgba(theme.text_secondary))
                    .child(SharedString::from(model.lane_label.clone())),
            );
        if model.is_root_lane || model.repo_label.is_some() {
            let mut ground = div()
                .min_w_0()
                .flex_shrink(1.0)
                .flex()
                .items_center()
                .gap(logical_px(2.5));
            if model.is_root_lane {
                ground = ground.child(render_lead_compass(10.0, 0.9, &theme));
            }
            if let Some(repo_label) = model.repo_label.clone() {
                ground = ground.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(logical_px(TITLEBAR_REPO_LABEL_FONT_PX))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(repo_label)),
                );
            }
            label_row = label_row.child(ground);
        }
        content = content.child(label_row);

        let cell = div()
            .id(SharedString::from(format!("titlebar-pin-slot-{number}")))
            .role(Role::Button)
            .aria_label(SharedString::from(model.aria_label.clone()))
            .occlude()
            .h(logical_px(TITLEBAR_CONTROL_HEIGHT_PX))
            .min_w(logical_px(108.0))
            .max_w(logical_px(280.0))
            .flex_shrink(1.0)
            .rounded(logical_px(tokens::RADIUS_XS))
            .overflow_hidden()
            .border_1()
            .border_color(border_color)
            .bg(if switcher_open {
                to_rgba(theme.brand_primary_subtle)
            } else {
                to_rgba(theme.surface_bg_emphasis).alpha(0.72)
            })
            .cursor(CursorStyle::PointingHand)
            .hover(move |s| s.bg(hover_bg))
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    shell
                        .lanes_panel
                        .spatial
                        .borrow_mut()
                        .refresh_processings_order();
                    shell.set_midi_pin(slot, None, cx);
                }),
            )
            .on_click(cx.listener(|shell, _ev, win, cx| {
                shell.toggle_lane_switcher(win, cx);
            }))
            .child(pin_top_accent_bar(top_bar_color))
            .child(content);
        return cell.into_any_element();
    }

    // 非アクティブな Pin: コンパクトなアイコンセル（周囲 border_1 + 上部 2px アクセント）
    let border_color = if model.is_offline {
        to_rgba(theme.surface_border_subtle)
    } else if model.needs_you {
        to_rgba(theme.semantic_error)
    } else if model.working {
        to_rgba(theme.semantic_info).alpha(0.8)
    } else {
        parse_hex_rgba(pin_hex, 0.42)
    };
    let top_bar_color = if model.is_offline {
        parse_hex_rgba(pin_hex, 0.28)
    } else {
        parse_hex_rgba(pin_hex, 0.72)
    };
    let mut content = div()
        .flex_1()
        .px(logical_px(4.5))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(logical_px(3.0))
        .child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(9.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if model.is_offline {
                    to_rgba(theme.text_tertiary)
                } else {
                    to_rgba(theme.text_secondary)
                })
                .child(SharedString::from(number.to_string())),
        )
        .child(icon);
    if let Some(dot) = render_titlebar_status_dot(model.needs_you, model.working, 4.5, &theme) {
        content = content.child(dot);
    }

    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let tooltip_text = model.tooltip_text.clone();
    let mut cell = div()
        .id(SharedString::from(format!("titlebar-pin-slot-{number}")))
        .role(Role::Button)
        .aria_label(SharedString::from(model.aria_label.clone()))
        .occlude()
        .h(logical_px(TITLEBAR_CONTROL_HEIGHT_PX))
        .flex_shrink_0()
        .rounded(logical_px(tokens::RADIUS_XS))
        .overflow_hidden()
        .border_1()
        .border_color(border_color)
        .bg(to_rgba(theme.surface_bg_subtle).alpha(0.45))
        .flex()
        .flex_col()
        .tooltip(move |_window, cx| {
            let text = tooltip_text.clone();
            cx.new(|_| TitlebarPinTooltip {
                text: SharedString::from(text),
            })
            .into()
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                shell
                    .lanes_panel
                    .spatial
                    .borrow_mut()
                    .refresh_processings_order();
                shell.set_midi_pin(slot, None, cx);
            }),
        )
        .child(pin_top_accent_bar(top_bar_color))
        .child(content);
    if model.is_offline {
        cell = cell.opacity(0.45);
    } else {
        cell = cell
            .cursor(CursorStyle::PointingHand)
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell
                    .lanes_panel
                    .spatial
                    .borrow_mut()
                    .cancel_pending_focus();
                shell.select_pin_by_number(number, cx);
            }));
    }
    cell.into_any_element()
}

fn render_unpinned_lane_pill(
    model: &TitlebarLanePillModel,
    switcher_open: bool,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let hover_bg = if switcher_open {
        to_rgba(theme.brand_primary_subtle)
    } else {
        to_rgba(theme.surface_bg_emphasis)
    };
    let border_color = if switcher_open {
        to_rgba(theme.brand_primary)
    } else {
        to_rgba(theme.surface_border_subtle)
    };

    let mut pill = div()
        .id(TITLEBAR_ACTIVE_LANE_PILL_ID)
        .role(Role::Button)
        .aria_label(SharedString::from(model.aria_label.clone()))
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(|shell, _ev, win, cx| {
            shell.toggle_lane_switcher(win, cx);
        }))
        .h(logical_px(TITLEBAR_CONTROL_HEIGHT_PX))
        .max_w(logical_px(260.0))
        .min_w(logical_px(88.0))
        .flex_shrink(1.0)
        .px(logical_px(tokens::SPACING_XS))
        .rounded(logical_px(tokens::RADIUS_XS))
        .border_1()
        .border_color(border_color)
        .bg(if switcher_open {
            to_rgba(theme.brand_primary_subtle)
        } else {
            to_rgba(theme.surface_bg_subtle).alpha(0.55)
        })
        .cursor(CursorStyle::PointingHand)
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .flex_row()
        .items_center()
        .gap(logical_px(4.5));

    if !model.has_active_lane {
        pill = pill.child(
            CreoIcon::new(CreoIconName::Search)
                .size(CreoIconSize::Xs)
                .rgb(theme.text_tertiary),
        );
    } else if let Some(dot) = render_titlebar_status_dot(model.needs_you, model.working, 5.5, theme)
    {
        pill = pill.child(dot);
    }

    if model.has_active_lane {
        let mut label_row = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .gap(logical_px(4.0))
            .child(
                div()
                    .min_w_0()
                    .flex_shrink(0.01)
                    .truncate()
                    .text_size(logical_px(TITLEBAR_LANE_TITLE_FONT_PX))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(to_rgba(theme.text_secondary))
                    .child(SharedString::from(model.lane_label.clone())),
            );
        if model.is_root_lane || model.repo_label.is_some() {
            let mut ground = div()
                .min_w_0()
                .flex_shrink(1.0)
                .flex()
                .items_center()
                .gap(logical_px(2.5));
            if model.is_root_lane {
                ground = ground.child(render_lead_compass(10.0, 0.9, theme));
            }
            if let Some(repo_label) = model.repo_label.clone() {
                ground = ground.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(logical_px(TITLEBAR_REPO_LABEL_FONT_PX))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(repo_label)),
                );
            }
            label_row = label_row.child(ground);
        }
        pill = pill.child(label_row);
    } else {
        pill = pill.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(logical_px(TITLEBAR_LANE_TITLE_FONT_PX))
                .font_weight(FontWeight::NORMAL)
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(model.lane_label.clone())),
        );
    }

    pill.into_any_element()
}

fn render_titlebar_pin_deck(
    shell: &VpShell,
    is_macos: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let pins = restore_pin_settings(shell.runtime.midi_pins.borrow().value(), &theme);
    let deck = resolve_titlebar_pin_deck(
        &shell.ui.sidebar_state,
        &shell.ui_focused_session,
        &shell.ui.wire_unread_counts,
        &pins,
        shell.devices_panel.last_active_lane.as_ref(),
        shell.is_workspace_lane_visible(),
        is_macos,
    );
    let switcher_open = shell.lane_switcher.open;
    let show_hints = shell.ui.settings.show_shortcut_hints_enabled();

    let mut row = div()
        .id(TITLEBAR_PIN_DECK_ID)
        .min_w_0()
        .max_w_full()
        .overflow_hidden()
        .flex()
        .flex_row()
        .items_center()
        .gap(logical_px(3.5));

    for pin_model in &deck.pins {
        row = row.child(render_titlebar_pin_cell(shell, pin_model, cx));
    }

    if deck.show_unpinned_pill {
        row = row.child(render_unpinned_lane_pill(
            &deck.active_lane_pill,
            switcher_open,
            &theme,
            cx,
        ));
    }

    if let Some(free_num) = deck.next_free_pin_number {
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        let hover_fg = to_rgba(theme.text_primary);
        row = row.child(
            div()
                .id(TITLEBAR_PIN_ASSIGN_ID)
                .role(Role::Button)
                .aria_label(SharedString::from(format!(
                    "Assign active lane to Pin #{free_num}"
                )))
                .occlude()
                .flex_shrink_0()
                .w(logical_px(22.0))
                .h(logical_px(TITLEBAR_CONTROL_HEIGHT_PX))
                .rounded(logical_px(tokens::RADIUS_XS))
                .border_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .flex()
                .items_center()
                .justify_center()
                .cursor(CursorStyle::PointingHand)
                .text_color(to_rgba(theme.text_tertiary))
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.assign_active_lane_to_pin(free_num, cx);
                }))
                .child(
                    CreoIcon::new(CreoIconName::Plus)
                        .size(CreoIconSize::Xs)
                        .rgb(theme.text_tertiary),
                ),
        );
    }

    let switcher_hover_bg = if switcher_open {
        to_rgba(theme.brand_primary_subtle)
    } else {
        to_rgba(theme.surface_bg_emphasis)
    };
    let mut switcher_btn = div()
        .id(TITLEBAR_SWITCHER_BUTTON_ID)
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "Switch Lane ({})",
            deck.switcher_hint
        )))
        .occlude()
        .flex_shrink_0()
        .h(logical_px(TITLEBAR_CONTROL_HEIGHT_PX))
        .px(logical_px(5.5))
        .rounded(logical_px(tokens::RADIUS_XS))
        .border_1()
        .border_color(if switcher_open {
            to_rgba(theme.brand_primary)
        } else {
            to_rgba(theme.surface_border_subtle)
        })
        .bg(if switcher_open {
            to_rgba(theme.brand_primary_subtle)
        } else {
            to_rgba(theme.surface_bg_subtle).alpha(0.55)
        })
        .cursor(CursorStyle::PointingHand)
        .hover(move |s| s.bg(switcher_hover_bg))
        .flex()
        .flex_row()
        .items_center()
        .gap(logical_px(3.5))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(|shell, _ev, win, cx| {
            shell.toggle_lane_switcher(win, cx);
        }))
        .child(
            CreoIcon::new(CreoIconName::Search)
                .size(CreoIconSize::Xs)
                .rgb(theme.text_tertiary),
        );
    if show_hints {
        switcher_btn = switcher_btn.child(
            div()
                .text_size(logical_px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_tertiary))
                .child(deck.switcher_hint),
        );
    }
    row = row.child(switcher_btn);

    row.into_any_element()
}

pub(crate) fn render_titlebar(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let is_macos = cfg!(target_os = "macos");
    let theme = shell.creo_theme(cx);

    let app_title = div()
        .id(TITLEBAR_APP_TITLE_ID)
        .text_size(logical_px(TITLEBAR_APP_TITLE_FONT_PX))
        .line_height(logical_px(
            TITLEBAR_APP_TITLE_FONT_PX * tokens::TYPOGRAPHY_LINE_HEIGHT_TIGHT,
        ))
        .font_weight(FontWeight::MEDIUM)
        .text_color(to_rgba(theme.text_tertiary))
        .whitespace_nowrap()
        .mr(logical_px(tokens::SPACING_XS))
        .child(VP_WINDOW_TITLE);

    let left_sidebar_toggle =
        CreoTitlebarButton::new(TITLEBAR_TOGGLE_SIDEBAR_ID, CreoIconName::SidebarLeft)
            .active(shell.sidebar_open)
            .aria_label(sidebar_toggle_aria_label(shell.sidebar_open, is_macos))
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.toggle_sidebar(cx);
            }));

    let center_pin_deck = render_titlebar_pin_deck(shell, is_macos, cx);

    let right_rrail_toggle =
        CreoTitlebarButton::new(TITLEBAR_TOGGLE_RRAIL_ID, CreoIconName::SidebarRight)
            .active(shell.rrail_ui.open)
            .aria_label(rrail_toggle_aria_label(shell.rrail_ui.open, is_macos))
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.toggle_rrail(cx);
            }));

    CreoTitlebar::new()
        .id(TITLEBAR_ID)
        .left_child(app_title)
        .left_child(left_sidebar_toggle)
        .center_child(center_pin_deck)
        .right_child(right_rrail_toggle)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;
    use crate::pane::RepoPaneState;
    use crate::ui::devices_panel::{PIN_SLOT_COUNT, PinLaneTarget};
    use creo_ui_gpui::{
        CREO_MACOS_TRAFFIC_LIGHT_X_PX, CREO_TITLEBAR_HEIGHT_PX, logical_px,
        macos_traffic_light_y_px,
    };
    use gpui::point;

    fn make_lane(repo: &str, name: &str, flow_state: Option<&str>) -> LaneInfo {
        let key = format!("{repo}/lane/{name}");
        serde_json::from_value(serde_json::json!({
            "address": { "repo": repo, "name": name, "key": key },
            "flow_state": flow_state,
            "state": "running"
        }))
        .expect("valid LaneInfo")
    }

    fn make_pins(entries: &[(usize, &str, &str)]) -> PinSettings {
        let mut slots = vec![None; PIN_SLOT_COUNT];
        for &(idx, path, addr) in entries {
            slots[idx] = Some(PinLaneTarget {
                path: path.into(),
                address: addr.into(),
            });
        }
        PinSettings {
            slots,
            colors: vec![
                "#3b82f6".into(),
                "#10b981".into(),
                "#f59e0b".into(),
                "#ec4899".into(),
                "#8b5cf6".into(),
                "#06b6d4".into(),
                "#f97316".into(),
                "#84cc16".into(),
            ],
            dim_gain: 0.25,
        }
    }

    #[test]
    fn vp_titlebar_options_match_platform_window_chrome_contract() {
        let opts = vp_titlebar_options();
        assert_eq!(opts.title.as_deref(), Some(VP_WINDOW_TITLE));
        assert_eq!(opts.appears_transparent, cfg!(target_os = "macos"));
        if cfg!(target_os = "macos") {
            assert_eq!(
                opts.traffic_light_position,
                Some(point(
                    logical_px(CREO_MACOS_TRAFFIC_LIGHT_X_PX),
                    logical_px(macos_traffic_light_y_px(CREO_TITLEBAR_HEIGHT_PX)),
                ))
            );
        } else {
            assert_eq!(opts.traffic_light_position, None);
        }
    }

    #[test]
    fn toggle_aria_labels_reflect_open_state_and_platform_shortcuts() {
        assert_eq!(
            sidebar_toggle_aria_label(true, true),
            "Collapse Sidebar (⌘[)"
        );
        assert_eq!(
            sidebar_toggle_aria_label(false, true),
            "Expand Sidebar (⌘[)"
        );
        assert_eq!(
            sidebar_toggle_aria_label(true, false),
            "Collapse Sidebar (Ctrl+[)"
        );
        assert_eq!(
            sidebar_toggle_aria_label(false, false),
            "Expand Sidebar (Ctrl+[)"
        );

        assert_eq!(
            rrail_toggle_aria_label(true, true),
            "Collapse Right Panel (⌘])"
        );
        assert_eq!(
            rrail_toggle_aria_label(false, true),
            "Expand Right Panel (⌘])"
        );
        assert_eq!(
            rrail_toggle_aria_label(true, false),
            "Collapse Right Panel (Ctrl+])"
        );
        assert_eq!(
            rrail_toggle_aria_label(false, false),
            "Expand Right Panel (Ctrl+])"
        );
    }

    #[test]
    fn titlebar_element_ids_are_distinct_and_stable() {
        assert_eq!(TITLEBAR_ID, "vp-titlebar");
        assert_eq!(TITLEBAR_APP_TITLE_ID, "titlebar-app-title");
        assert_eq!(TITLEBAR_TOGGLE_SIDEBAR_ID, "titlebar-toggle-sidebar");
        assert_eq!(TITLEBAR_PIN_DECK_ID, "titlebar-pin-deck");
        assert_eq!(TITLEBAR_ACTIVE_LANE_PILL_ID, "titlebar-active-lane-pill");
        assert_eq!(TITLEBAR_PIN_ASSIGN_ID, "titlebar-pin-assign");
        assert_eq!(TITLEBAR_SWITCHER_BUTTON_ID, "titlebar-switcher-button");
        assert_eq!(TITLEBAR_TOGGLE_RRAIL_ID, "titlebar-toggle-rrail");
        let ids = [
            TITLEBAR_ID,
            TITLEBAR_APP_TITLE_ID,
            TITLEBAR_TOGGLE_SIDEBAR_ID,
            TITLEBAR_PIN_DECK_ID,
            TITLEBAR_ACTIVE_LANE_PILL_ID,
            TITLEBAR_PIN_ASSIGN_ID,
            TITLEBAR_SWITCHER_BUTTON_ID,
            TITLEBAR_TOGGLE_RRAIL_ID,
        ];
        let unique: std::collections::HashSet<&str> = ids.into_iter().collect();
        assert_eq!(unique.len(), ids.len());
    }

    #[test]
    fn resolve_titlebar_pin_deck_expands_active_pin_and_hides_assign_when_already_pinned() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState {
            name: "vantage-point".into(),
            path: "/repos/vp".into(),
            expanded: true,
            state: Some("running".into()),
            atlas: None,
        });
        state.lanes_by_repo.insert(
            "/repos/vp".into(),
            vec![
                make_lane("vp", "lead", None),
                make_lane("vp", "feat-a", Some("working")),
            ],
        );
        state.active_lane_address = Some("vp/lane/feat-a".into());
        let pins = make_pins(&[
            (0, "/repos/vp", "vp/lane/lead"),
            (2, "/repos/vp", "vp/lane/feat-a"),
        ]);

        let deck = resolve_titlebar_pin_deck(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &pins,
            None,
            true,
            true,
        );
        assert_eq!(deck.pins.len(), 2);
        assert_eq!(deck.pins[0].number, 1);
        assert!(!deck.pins[0].is_active);
        assert!(deck.pins[0].is_root_lane);
        assert!(deck.pins[0].tooltip_text.contains("#1"));
        assert!(deck.pins[0].tooltip_text.contains("idle"));
        assert_eq!(deck.pins[1].number, 3);
        assert!(deck.pins[1].is_active);
        assert!(!deck.pins[1].is_root_lane);
        assert!(deck.pins[1].working);
        assert_eq!(deck.pins[1].lane_label, "feat-a");
        assert_eq!(deck.pins[1].repo_label.as_deref(), Some("Vantage Point"));
        assert!(deck.pins[1].tooltip_text.contains("run"));
        assert!(deck.has_expanded_pin);
        assert!(!deck.show_unpinned_pill);
        assert_eq!(
            deck.next_free_pin_number, None,
            "active lane is already pinned so '+' is hidden"
        );
        assert_eq!(deck.switcher_hint, "⌘K");
    }

    #[test]
    fn resolve_titlebar_pin_deck_expands_only_first_slot_when_active_lane_is_duplicated() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState {
            name: "vantage-point".into(),
            path: "/repos/vp".into(),
            expanded: true,
            state: Some("running".into()),
            atlas: None,
        });
        state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![make_lane("vp", "feat-a", None)]);
        state.active_lane_address = Some("vp/lane/feat-a".into());
        let dup_pins = make_pins(&[
            (0, "/repos/vp", "vp/lane/feat-a"),
            (2, "/repos/vp", "vp/lane/feat-a"),
        ]);
        let deck = resolve_titlebar_pin_deck(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &dup_pins,
            None,
            true,
            true,
        );
        assert!(deck.pins[0].is_active);
        assert!(!deck.pins[1].is_active);
        assert_eq!(deck.pins.iter().filter(|p| p.is_active).count(), 1);
    }

    #[test]
    fn resolve_titlebar_pin_deck_shows_unpinned_pill_and_assign_for_unpinned_active_lane() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState {
            name: "vantage-point".into(),
            path: "/repos/vp".into(),
            expanded: true,
            state: Some("running".into()),
            atlas: None,
        });
        state.lanes_by_repo.insert(
            "/repos/vp".into(),
            vec![
                make_lane("vp", "lead", None),
                make_lane("vp", "unpinned", Some("working")),
            ],
        );
        state.active_lane_address = Some("vp/lane/unpinned".into());
        let pins = make_pins(&[(0, "/repos/vp", "vp/lane/lead")]);

        let deck = resolve_titlebar_pin_deck(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &pins,
            None,
            true,
            false,
        );
        assert_eq!(deck.pins.len(), 1);
        assert!(!deck.pins[0].is_active);
        assert!(!deck.has_expanded_pin);
        assert!(deck.show_unpinned_pill);
        assert!(deck.active_lane_pill.has_active_lane);
        assert_eq!(deck.active_lane_pill.lane_label, "unpinned");
        assert_eq!(deck.next_free_pin_number, Some(2));
        assert_eq!(deck.switcher_hint, "Ctrl+K");
    }

    #[test]
    fn resolve_titlebar_pin_deck_handles_devices_offline_pin_and_full_slots() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState {
            name: "vantage-point".into(),
            path: "/repos/vp".into(),
            expanded: true,
            state: Some("running".into()),
            atlas: None,
        });
        state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![make_lane("vp", "lead", None)]);
        state.active_lane_address = Some("vp/lane/lead".into());
        state.devices_active = true;

        let pins = make_pins(&[(0, "/repos/vp", "vp/lane/ghost")]);
        // workspace_lane_visible=false (e.g. Devices / Settings / World) hides '+' button
        let deck = resolve_titlebar_pin_deck(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &pins,
            None,
            false,
            true,
        );
        assert_eq!(deck.pins.len(), 1);
        assert!(deck.pins[0].is_offline);
        assert!(!deck.pins[0].is_active);
        assert!(deck.pins[0].tooltip_text.contains("offline"));
        assert!(!deck.has_expanded_pin);
        assert!(deck.show_unpinned_pill);
        assert!(!deck.active_lane_pill.has_active_lane);
        assert_eq!(deck.next_free_pin_number, None);

        // Full 8 slots -> no '+' button even when active lane is unpinned & visible
        state.devices_active = false;
        let full_pins = make_pins(&[
            (0, "/repos/vp", "vp/lane/a"),
            (1, "/repos/vp", "vp/lane/b"),
            (2, "/repos/vp", "vp/lane/c"),
            (3, "/repos/vp", "vp/lane/d"),
            (4, "/repos/vp", "vp/lane/e"),
            (5, "/repos/vp", "vp/lane/f"),
            (6, "/repos/vp", "vp/lane/g"),
            (7, "/repos/vp", "vp/lane/h"),
        ]);
        let full_deck = resolve_titlebar_pin_deck(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &full_pins,
            None,
            true,
            true,
        );
        assert_eq!(full_deck.pins.len(), 8);
        assert_eq!(full_deck.next_free_pin_number, None);
        assert!(full_deck.show_unpinned_pill);
    }

    #[test]
    fn titlebar_lane_slot_uses_claude_rename_when_registry_title_is_absent() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState {
            name: "vantage-point".into(),
            path: "/repos/vp".into(),
            expanded: true,
            state: Some("running".into()),
            atlas: None,
        });
        state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![make_lane("vp", "gpui-font", None)]);
        state.active_lane_address = Some("vp/lane/gpui-font".into());
        // session 一覧の無い lane は session 1 を見る。Claude の明示 /rename がそのまま lane 名枠に出る。
        state
            .session_titles
            .insert("vp/lane/gpui-font#1".into(), "フォント調整".into());
        let pill = resolve_titlebar_lane_pill(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &make_pins(&[]),
            true,
        );
        assert_eq!(pill.lane_label, "フォント調整");
        assert_eq!(pill.repo_label.as_deref(), Some("Vantage Point"));
    }

    #[test]
    fn resolve_titlebar_lane_pill_formats_pinned_root_sub_unpinned_and_empty_states() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState {
            name: "vantage-point".into(),
            path: "/repos/vp".into(),
            expanded: true,
            state: Some("running".into()),
            atlas: None,
        });
        state.lanes_by_repo.insert(
            "/repos/vp".into(),
            vec![
                make_lane("vp", "lead", None),
                make_lane("vp", "gpui-font", Some("working")),
            ],
        );

        // 1. No active lane -> fallback
        let empty_pins = make_pins(&[]);
        let fallback =
            resolve_titlebar_lane_pill(&state, &HashMap::new(), &HashMap::new(), &empty_pins, true);
        assert!(!fallback.has_active_lane);
        assert!(!fallback.is_root_lane);
        assert_eq!(fallback.lane_label, "Switch Lane…");
        assert_eq!(fallback.repo_label, None);
        assert_eq!(fallback.pin_number, None);
        assert_eq!(fallback.shortcut_hint, "⌘K");
        assert_eq!(fallback.aria_label, "Switch Lane (⌘K)");

        // 2. Unpinned root lane -> Figure = "lead", Ground = Some("Vantage Point")
        state.active_lane_address = Some("vp/lane/lead".into());
        let unpinned_root = resolve_titlebar_lane_pill(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &empty_pins,
            false,
        );
        assert!(unpinned_root.has_active_lane);
        assert_eq!(unpinned_root.lane_label, "lead");
        assert!(unpinned_root.is_root_lane);
        assert_eq!(unpinned_root.repo_label.as_deref(), Some("Vantage Point"));
        assert_eq!(unpinned_root.pin_number, None);
        assert_eq!(unpinned_root.shortcut_hint, "Ctrl+K");
        assert_eq!(
            unpinned_root.aria_label,
            "Active lane lead (Vantage Point) — Switch Lane (Ctrl+K)"
        );

        // 3. Pinned root lane -> pin #1 + Figure = "lead", Ground = Some("Vantage Point")
        let pins = make_pins(&[
            (0, "/repos/vp", "vp/lane/lead"),
            (2, "/repos/vp", "vp/lane/gpui-font"),
        ]);
        let pinned_root =
            resolve_titlebar_lane_pill(&state, &HashMap::new(), &HashMap::new(), &pins, true);
        assert_eq!(pinned_root.pin_number, Some(1));
        assert_eq!(pinned_root.pin_color_hex.as_deref(), Some("#3b82f6"));
        assert_eq!(pinned_root.lane_label, "lead");
        assert_eq!(pinned_root.repo_label.as_deref(), Some("Vantage Point"));
        assert_eq!(
            pinned_root.aria_label,
            "Active lane #1 · lead (Vantage Point) — Switch Lane (⌘K)"
        );

        // 4. Pinned sub-lane -> pin #3 + Figure = "gpui-font", Ground = Some("Vantage Point")
        state.active_lane_address = Some("vp/lane/gpui-font".into());
        let pinned_sub =
            resolve_titlebar_lane_pill(&state, &HashMap::new(), &HashMap::new(), &pins, true);
        assert_eq!(pinned_sub.pin_number, Some(3));
        assert_eq!(pinned_sub.pin_color_hex.as_deref(), Some("#f59e0b"));
        assert_eq!(pinned_sub.lane_label, "gpui-font");
        assert!(!pinned_sub.is_root_lane);
        assert_eq!(pinned_sub.repo_label.as_deref(), Some("Vantage Point"));
        assert_eq!(
            pinned_sub.aria_label,
            "Active lane #3 · gpui-font (Vantage Point) — Switch Lane (⌘K)"
        );
        assert!(pinned_sub.working);
        assert!(!pinned_sub.needs_you);

        // 5. Devices section active -> fallback
        state.devices_active = true;
        let on_devices =
            resolve_titlebar_lane_pill(&state, &HashMap::new(), &HashMap::new(), &pins, true);
        assert!(!on_devices.has_active_lane);
        assert_eq!(on_devices.lane_label, "Switch Lane…");
        assert_eq!(on_devices.repo_label, None);
    }
}
