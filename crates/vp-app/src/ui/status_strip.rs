//! Bottom Status / Usage Strip (Wave 2-B):
//! - Daemon connection `PresenceDot` + version + running repo ratio
//! - Hub connection status + connected peer count
//! - AI engine usage quota meters from `usage.rs` + manual Refresh trigger
//! - Inspector status（R-Peek 内蔵 Inspector × editor link × Editor Mode）+ 開閉/切替
//! - Live Creo Theme switcher + live-tunable `status.height` from `CreoEditorHost`
//!
//! 右下の Inspector / Usage / Theme は「地（Ground）」の UI — 枠も背景も持たず、
//! hover のときだけ `surface_bg_emphasis` が浮く。文字は creo-ui のトークン（`TYPOGRAPHY_SIZE_XS`）
//! だけを使い、高さは固定せず同じ上下余白（`GROUND_ITEM_PAD_Y_PX`）で揃える。

use creo_ui_gpui::{
    CreoAppThemeExt, CreoIcon, CreoIconName, CreoIconSize, CreoPill, CreoPillSize, CreoPillVariant,
    EditorMode, PresenceDot, PresenceState, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, div,
};

use super::VpShell;
use super::editor_host::EditorMetrics;
use crate::usage::{short_name, summary_window};

/// 右下の地 UI（Inspector / Usage / Theme）の上下余白。高さを固定すると、gpui の既定の行の高さ
/// （文字サイズ × φ）が収まらず文字がはみ出すので、余白だけ揃えて高さは中身に任せる。
/// どの項目も一番背の高い中身は `TYPOGRAPHY_SIZE_XS` の 1 行なので、高さとベースラインが揃う。
const GROUND_ITEM_PAD_Y_PX: f32 = 2.0;
/// 地 UI の左右余白（6〜8px の範囲で、hover 面が文字に詰まらない値）
const GROUND_ITEM_PAD_X_PX: f32 = 6.0;
/// 地 UI の文字サイズ。creo-ui のトークンを正本にする（それより小さいトークンは creo-ui に無い）
const GROUND_TEXT_PX: f32 = tokens::TYPOGRAPHY_SIZE_XS;
/// Theme の色見本ドットの直径
const THEME_SWATCH_PX: f32 = 8.0;

/// Inspector 表示の判定に使う入力（data）。描画からは `VpShell` の実物を詰めて渡す
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InspectorInputs {
    /// R-Peek の Inspector タブが開いているか
    pub(crate) inspector_open: bool,
    /// editor link（`CreoEditorHost`）が繋がっているか
    pub(crate) link_connected: bool,
    pub(crate) editor_mode: EditorMode,
    pub(crate) picking: bool,
}

/// Inspector の表示状態。上から順に優先する
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InspectorUiState {
    /// Editor Mode On・link 済みで、要素を選んでいる最中
    Picking,
    /// Editor Mode On・link 済み（`open` = R-Peek の Inspector タブも開いている）
    Active {
        open: bool,
    },
    /// R-Peek の Inspector タブが開いており link 済み（VP 本体の Editor Mode は明示的に Off）
    Open,
    /// Inspector 開または Editor Mode On だが、link がまだ繋がっていない
    Connecting,
    Off,
}

/// Inspector の隣に置く操作
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InspectorAction {
    /// R-Peek Inspector を開き Editor Mode On にする
    Open,
    /// Editor Mode Off にし、R-Peek Inspector を閉じる
    Close,
}

/// `VpShell` の実物から入力を集めて表示状態を決める。描画と MIDI の toggle が同じ判定を使う
pub(crate) fn current_inspector_ui_state(shell: &VpShell, cx: &gpui::App) -> InspectorUiState {
    let editor = shell.editor_host.read(cx);
    let inspector_open =
        shell.rrail_ui.open && shell.rrail_ui.active_tab == super::rrail::RrailTab::Inspector;
    inspector_ui_state(InspectorInputs {
        inspector_open,
        link_connected: editor.is_connected(),
        editor_mode: editor.mode(),
        picking: editor.picking(),
    })
}

/// 入力から表示状態を決める（calculation）
pub(crate) fn inspector_ui_state(i: InspectorInputs) -> InspectorUiState {
    let mode_on = i.editor_mode == EditorMode::On;
    let wanted = i.inspector_open || mode_on;
    if mode_on && i.link_connected && i.picking {
        InspectorUiState::Picking
    } else if mode_on && i.link_connected {
        InspectorUiState::Active {
            open: i.inspector_open,
        }
    } else if i.inspector_open && i.link_connected {
        InspectorUiState::Open
    } else if wanted {
        InspectorUiState::Connecting
    } else {
        InspectorUiState::Off
    }
}

impl InspectorUiState {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Picking => "Inspector · picking",
            Self::Active { open: true } => "Inspector · on",
            Self::Active { open: false } => "Inspector · linked",
            Self::Open => "Inspector · open",
            Self::Connecting => "Inspector · connecting",
            Self::Off => "Inspector · off",
        }
    }

    pub(crate) const fn presence(self) -> PresenceState {
        match self {
            Self::Picking | Self::Active { .. } | Self::Open => PresenceState::Online,
            Self::Connecting => PresenceState::Reconnecting,
            Self::Off => PresenceState::Offline,
        }
    }

    pub(crate) const fn action(self) -> InspectorAction {
        match self {
            Self::Off => InspectorAction::Open,
            Self::Picking | Self::Active { .. } | Self::Open | Self::Connecting => {
                InspectorAction::Close
            }
        }
    }
}

impl InspectorAction {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Open => "開く",
            Self::Close => "閉じる",
        }
    }
}

/// Inspector の操作の aria label
pub(crate) fn inspector_aria_label(state: InspectorUiState) -> String {
    format!("{} — {}", state.label(), state.action().label())
}

pub(crate) fn usage_pill_variant(used_pct: f32) -> CreoPillVariant {
    if used_pct >= 85.0 {
        CreoPillVariant::Error
    } else if used_pct >= 60.0 {
        CreoPillVariant::Warning
    } else {
        CreoPillVariant::Success
    }
}

pub(crate) fn render_status_strip(
    shell: &VpShell,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let theme_id = cx.creo_theme_id();
    let act = &shell.ui.sidebar_state.activity;
    let inspector_state = current_inspector_ui_state(shell, cx);

    let daemon_state = if act.node_online {
        PresenceState::Online
    } else {
        PresenceState::Reconnecting
    };
    let daemon_label = if act.node_online {
        match act.daemon_version.as_deref().filter(|v| !v.is_empty()) {
            Some(ver) => format!(
                "Daemon v{ver} ({}/{})",
                act.running_repo_count, act.repo_count
            ),
            None => format!("Daemon ({}/{})", act.running_repo_count, act.repo_count),
        }
    } else {
        "Daemon 接続待ち…".to_string()
    };

    let connected_peers = act.hub_nodes.iter().filter(|n| n.connected).count();
    let hub_label = if act.hub.is_empty() {
        "Hub: —".to_string()
    } else if connected_peers > 0 {
        format!("Hub: {} ({connected_peers})", act.hub)
    } else {
        format!("Hub: {}", act.hub)
    };
    let hub_variant = match act.hub.as_str() {
        "connected" | "online" => CreoPillVariant::Success,
        "connecting" | "reconnecting" => CreoPillVariant::Info,
        "" | "disabled" => CreoPillVariant::Neutral,
        _ => CreoPillVariant::Warning,
    };

    let mut left_group = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_S))
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(PresenceDot::new("daemon-status-dot", daemon_state).diameter(8.0))
                .child(
                    div()
                        .text_size(logical_px(GROUND_TEXT_PX))
                        .text_color(to_rgba(theme.text_secondary))
                        .child(SharedString::from(daemon_label)),
                ),
        )
        .child(
            CreoPill::new(SharedString::from(hub_label))
                .variant(hub_variant)
                .size(CreoPillSize::S),
        );

    if let Some(usage) = shell.ui.sidebar_state.engine_usage.as_ref() {
        let mut meter_row = div()
            .flex()
            .items_center()
            .gap(logical_px(tokens::LAYOUT_GAP_TIGHT));
        for engine in &usage.engines {
            let short = short_name(&engine.engine);
            let (label, variant) = match summary_window(engine) {
                Some(w) => (
                    format!("{short} {}%", w.used_pct.round() as i64),
                    usage_pill_variant(w.used_pct),
                ),
                None if engine.error.is_some() => {
                    (format!("{short} err"), CreoPillVariant::Neutral)
                }
                None => (format!("{short} —"), CreoPillVariant::Neutral),
            };
            meter_row = meter_row.child(
                CreoPill::new(SharedString::from(label))
                    .variant(variant)
                    .size(CreoPillSize::S),
            );
        }
        left_group = left_group.child(meter_row);
    }

    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let inspector = render_inspector_cluster(inspector_state, cx);

    let refresh_usage = div()
        .id("status-refresh-usage")
        .role(Role::Button)
        .aria_label("Refresh engine usage")
        .cursor_pointer()
        .py(logical_px(GROUND_ITEM_PAD_Y_PX))
        .px(logical_px(GROUND_ITEM_PAD_X_PX))
        .rounded(logical_px(tokens::RADIUS_XS))
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(|shell, _ev, _win, _cx| {
            shell.request_usage_refresh();
        }))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            CreoIcon::new(CreoIconName::Refresh)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_secondary)),
        )
        .child(
            div()
                .text_size(logical_px(GROUND_TEXT_PX))
                .text_color(to_rgba(theme.text_secondary))
                .child("Usage"),
        );

    let cycle_theme = div()
        .id("status-cycle-theme")
        .role(Role::Button)
        .aria_label("Cycle Creo theme")
        .cursor_pointer()
        .py(logical_px(GROUND_ITEM_PAD_Y_PX))
        .px(logical_px(GROUND_ITEM_PAD_X_PX))
        .rounded(logical_px(tokens::RADIUS_XS))
        .hover(move |s| s.bg(hover_bg))
        .on_click(|_ev, _win, cx| {
            cx.cycle_creo_theme();
        })
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            div()
                .flex_shrink_0()
                .size(logical_px(THEME_SWATCH_PX))
                .rounded(logical_px(tokens::RADIUS_FULL))
                .bg(to_rgba(theme.brand_primary))
                .border_1()
                .border_color(to_rgba(theme.surface_border)),
        )
        .child(
            div()
                .text_size(logical_px(GROUND_TEXT_PX))
                .text_color(to_rgba(theme.text_tertiary))
                .child("Theme"),
        )
        .child(
            div()
                .text_size(logical_px(GROUND_TEXT_PX))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(theme_id.as_str().to_string())),
        );

    let right_group = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(inspector)
        .child(refresh_usage)
        .child(cycle_theme);

    div()
        .w_full()
        .min_h(logical_px(metrics.status_height))
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_S))
        .child(left_group)
        .child(right_group)
        .into_any_element()
}

/// Inspector の地クラスター: [dot ⚙ Inspector · state] │ [開く / 閉じる]
/// 状態表示は押せない（読むだけ）。押せるのは右の動詞だけにして、何が起きるかを文字で示す。
fn render_inspector_cluster(state: InspectorUiState, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let status_fg = to_rgba(theme.text_secondary);
    let action = state.action();
    let aria = inspector_aria_label(state);

    let status = div()
        .id("status-inspector-state")
        .py(logical_px(GROUND_ITEM_PAD_Y_PX))
        .pl(logical_px(GROUND_ITEM_PAD_X_PX))
        .flex()
        .items_center()
        .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
        .child(PresenceDot::new("status-inspector-dot", state.presence()).diameter(6.0))
        .child(
            CreoIcon::new(CreoIconName::Faders)
                .size(CreoIconSize::Xs)
                .color(status_fg),
        )
        .child(
            div()
                .text_size(logical_px(GROUND_TEXT_PX))
                .text_color(status_fg)
                .child(state.label()),
        );

    let separator = div()
        .flex_shrink_0()
        .w(logical_px(1.0))
        .h(logical_px(10.0))
        .bg(to_rgba(theme.surface_border_subtle));

    let action_button = div()
        .id("status-inspector-action")
        .role(Role::Button)
        .aria_label(SharedString::from(aria))
        .cursor_pointer()
        .py(logical_px(GROUND_ITEM_PAD_Y_PX))
        .px(logical_px(GROUND_ITEM_PAD_X_PX))
        .rounded(logical_px(tokens::RADIUS_XS))
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(move |shell, _ev, _win, cx| match action {
            InspectorAction::Open => shell.start_inspector(cx),
            InspectorAction::Close => shell.stop_inspector(cx),
        }))
        .flex()
        .items_center()
        .child(
            div()
                .text_size(logical_px(GROUND_TEXT_PX))
                .text_color(to_rgba(theme.text_secondary))
                .child(action.label()),
        );

    div()
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .child(status)
        .child(separator)
        .child(action_button)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_pill_variant_thresholds_match_policy() {
        assert_eq!(usage_pill_variant(10.0), CreoPillVariant::Success);
        assert_eq!(usage_pill_variant(59.9), CreoPillVariant::Success);
        assert_eq!(usage_pill_variant(60.0), CreoPillVariant::Warning);
        assert_eq!(usage_pill_variant(84.9), CreoPillVariant::Warning);
        assert_eq!(usage_pill_variant(85.0), CreoPillVariant::Error);
        assert_eq!(usage_pill_variant(100.0), CreoPillVariant::Error);
    }

    fn inputs(
        inspector_open: bool,
        link_connected: bool,
        editor_mode: EditorMode,
        picking: bool,
    ) -> InspectorInputs {
        InspectorInputs {
            inspector_open,
            link_connected,
            editor_mode,
            picking,
        }
    }

    #[test]
    fn inspector_state_picking_needs_mode_on_link_and_picking() {
        let on = EditorMode::On;
        assert_eq!(
            inspector_ui_state(inputs(true, true, on, true)),
            InspectorUiState::Picking
        );
        assert_eq!(
            inspector_ui_state(inputs(false, true, on, true)),
            InspectorUiState::Picking
        );
        // mode Off の picking は Picking にしない（R-Peek が開いていれば Open）
        assert_eq!(
            inspector_ui_state(inputs(true, true, EditorMode::Off, true)),
            InspectorUiState::Open
        );
        // link が無い picking は Connecting
        assert_eq!(
            inspector_ui_state(inputs(true, false, on, true)),
            InspectorUiState::Connecting
        );
        assert_eq!(InspectorUiState::Picking.label(), "Inspector · picking");
        assert_eq!(InspectorUiState::Picking.presence(), PresenceState::Online);
        assert_eq!(InspectorUiState::Picking.action(), InspectorAction::Close);
    }

    #[test]
    fn inspector_state_distinguishes_active_open_and_linked() {
        assert_eq!(
            inspector_ui_state(inputs(true, true, EditorMode::On, false)),
            InspectorUiState::Active { open: true }
        );
        assert_eq!(
            inspector_ui_state(inputs(false, true, EditorMode::On, false)),
            InspectorUiState::Active { open: false }
        );
        assert_eq!(
            inspector_ui_state(inputs(true, true, EditorMode::Off, false)),
            InspectorUiState::Open
        );
        assert_eq!(
            InspectorUiState::Active { open: true }.label(),
            "Inspector · on"
        );
        assert_eq!(
            InspectorUiState::Active { open: false }.label(),
            "Inspector · linked"
        );
        assert_eq!(InspectorUiState::Open.label(), "Inspector · open");
        assert_eq!(
            InspectorUiState::Active { open: true }.presence(),
            PresenceState::Online
        );
        assert_eq!(InspectorUiState::Open.presence(), PresenceState::Online);
        assert_eq!(
            InspectorUiState::Active { open: true }.action(),
            InspectorAction::Close
        );
        assert_eq!(InspectorUiState::Open.action(), InspectorAction::Close);
    }

    #[test]
    fn inspector_state_connecting_when_wanted_but_not_linked() {
        assert_eq!(
            inspector_ui_state(inputs(true, false, EditorMode::Off, false)),
            InspectorUiState::Connecting
        );
        assert_eq!(
            inspector_ui_state(inputs(false, false, EditorMode::On, false)),
            InspectorUiState::Connecting
        );
        assert_eq!(
            InspectorUiState::Connecting.label(),
            "Inspector · connecting"
        );
        assert_eq!(
            InspectorUiState::Connecting.presence(),
            PresenceState::Reconnecting
        );
        assert_eq!(
            InspectorUiState::Connecting.action(),
            InspectorAction::Close
        );
    }

    #[test]
    fn inspector_state_off_ignores_link_without_inspector_or_mode() {
        for linked in [false, true] {
            for picking in [false, true] {
                assert_eq!(
                    inspector_ui_state(inputs(false, linked, EditorMode::Off, picking)),
                    InspectorUiState::Off
                );
            }
        }
        assert_eq!(InspectorUiState::Off.label(), "Inspector · off");
        assert_eq!(InspectorUiState::Off.presence(), PresenceState::Offline);
        assert_eq!(InspectorUiState::Off.action(), InspectorAction::Open);
    }

    #[test]
    fn inspector_action_labels_and_aria() {
        assert_eq!(InspectorAction::Open.label(), "開く");
        assert_eq!(InspectorAction::Close.label(), "閉じる");
        assert_eq!(
            inspector_aria_label(InspectorUiState::Off),
            "Inspector · off — 開く"
        );
        assert_eq!(
            inspector_aria_label(InspectorUiState::Active { open: true }),
            "Inspector · on — 閉じる"
        );
    }
}
