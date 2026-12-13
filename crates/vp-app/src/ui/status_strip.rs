//! Bottom Status / Usage Strip (Wave 2-B):
//! - Daemon connection `PresenceDot` + version + running repo ratio
//! - Hub connection status + connected peer count
//! - AI engine usage quota meters from `usage.rs` + manual Refresh trigger
//! - Inspector status（creo-inspector プロセス × editor link × Editor Mode）+ 起動/停止
//! - Live Creo Theme switcher + live-tunable `status.height` from `CreoEditorHost`
//!
//! 右下の Inspector / Usage / Theme は「地（Ground）」の UI — 枠も背景も持たず、
//! hover のときだけ `surface_bg_emphasis` が浮く。高さは `GROUND_ITEM_HEIGHT_PX` で揃える。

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

/// 右下の地 UI（Inspector / Usage / Theme）の共通の高さ。chat の engine chip（20px）と同じにして、
/// 並べたときに hover 面の上下と文字のベースラインが揃うようにする。
const GROUND_ITEM_HEIGHT_PX: f32 = 20.0;
/// 地 UI の左右余白（6〜8px の範囲で、hover 面が文字に詰まらない値）
const GROUND_ITEM_PAD_X_PX: f32 = 6.0;
/// 小見出し（"Theme" など）の文字サイズ。engine chip の title と同じ
const GROUND_CAPTION_TEXT_PX: f32 = 10.0;
/// Theme の色見本ドットの直径
const THEME_SWATCH_PX: f32 = 8.0;

/// `last_error` のうち creo-inspector の起動失敗を示す prefix（`inspector_process` の文言と対）
const INSPECTOR_ERROR_PREFIX: &str = "creo-inspector ";

/// Inspector 表示の判定に使う入力（data）。描画からは `VpShell` の実物を詰めて渡す
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InspectorInputs {
    /// VP が起こした creo-inspector の子プロセスが生きているか
    pub(crate) inspector_running: bool,
    /// editor link（`CreoEditorHost`）が繋がっているか
    pub(crate) link_connected: bool,
    pub(crate) editor_mode: EditorMode,
    pub(crate) picking: bool,
    /// `last_error` が creo-inspector の起動失敗か
    pub(crate) has_launch_error: bool,
}

/// Inspector の表示状態。上から順に優先する
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InspectorUiState {
    /// 起動に失敗した（`last_error` が creo-inspector のもの）
    Error,
    /// Editor Mode On・link 済みで、要素を選んでいる最中
    Picking,
    /// link 済み。`running` = VP が起こした creo-inspector の子プロセスがある
    /// （無ければ Editor Mode On で editor link の WebSocket が繋がっているだけ）
    Connected {
        running: bool,
    },
    /// 起動中または Editor Mode On だが、link がまだ無い
    Connecting,
    Off,
}

/// Inspector の隣に置く操作
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InspectorAction {
    /// Editor Mode On + creo-inspector を起こす（失敗後の再試行も同じ）
    Start,
    /// Editor Mode Off + creo-inspector を止める
    Stop,
}

/// 入力から表示状態を決める（calculation）
pub(crate) fn inspector_ui_state(i: InspectorInputs) -> InspectorUiState {
    let mode_on = i.editor_mode == EditorMode::On;
    let wanted = i.inspector_running || mode_on;
    if i.has_launch_error {
        InspectorUiState::Error
    } else if mode_on && i.link_connected && i.picking {
        InspectorUiState::Picking
    } else if wanted && i.link_connected {
        InspectorUiState::Connected {
            running: i.inspector_running,
        }
    } else if wanted {
        InspectorUiState::Connecting
    } else {
        InspectorUiState::Off
    }
}

impl InspectorUiState {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Error => "Inspector · err",
            Self::Picking => "Inspector · picking",
            Self::Connected { running: true } => "Inspector · connected",
            Self::Connected { running: false } => "Inspector · linked",
            Self::Connecting => "Inspector · connecting",
            Self::Off => "Inspector · off",
        }
    }

    pub(crate) const fn presence(self) -> PresenceState {
        match self {
            Self::Picking | Self::Connected { .. } => PresenceState::Online,
            Self::Connecting => PresenceState::Reconnecting,
            Self::Error | Self::Off => PresenceState::Offline,
        }
    }

    pub(crate) const fn action(self) -> InspectorAction {
        match self {
            Self::Error | Self::Off => InspectorAction::Start,
            Self::Picking | Self::Connected { .. } | Self::Connecting => InspectorAction::Stop,
        }
    }
}

impl InspectorAction {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Start => "起動",
            Self::Stop => "停止",
        }
    }
}

/// `last_error` が creo-inspector の起動失敗なら、その先頭行を返す
pub(crate) fn inspector_launch_error(last_error: Option<&str>) -> Option<&str> {
    let err = last_error.filter(|e| e.starts_with(INSPECTOR_ERROR_PREFIX))?;
    Some(err.lines().next().unwrap_or(err))
}

/// 状態判定用。表示用の `inspector_launch_error` と同じ述語を使い、食い違わせない
pub(crate) fn has_inspector_launch_error(last_error: Option<&str>) -> bool {
    inspector_launch_error(last_error).is_some()
}

/// Inspector の操作の aria label。Error のときは理由（先頭行）を添える
pub(crate) fn inspector_aria_label(state: InspectorUiState, error_line: Option<&str>) -> String {
    let base = format!("{} — {}", state.label(), state.action().label());
    match (state, error_line) {
        (InspectorUiState::Error, Some(line)) => format!("{base}（{line}）"),
        _ => base,
    }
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

pub(crate) fn next_editor_mode(current: EditorMode) -> EditorMode {
    match current {
        EditorMode::On => EditorMode::Off,
        EditorMode::Off => EditorMode::On,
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
    let editor_read = shell.editor_host.read(cx);
    let launch_error = inspector_launch_error(shell.ui.last_error.as_deref());
    let inspector_state = inspector_ui_state(InspectorInputs {
        inspector_running: shell.inspector_proc.has_managed_child(),
        link_connected: editor_read.is_connected(),
        editor_mode: editor_read.mode(),
        picking: editor_read.picking(),
        has_launch_error: launch_error.is_some(),
    });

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
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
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
    let inspector = render_inspector_cluster(inspector_state, launch_error, cx);

    let refresh_usage = div()
        .id("status-refresh-usage")
        .role(Role::Button)
        .aria_label("Refresh engine usage")
        .cursor_pointer()
        .h(logical_px(GROUND_ITEM_HEIGHT_PX))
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
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child("Usage"),
        );

    let cycle_theme = div()
        .id("status-cycle-theme")
        .role(Role::Button)
        .aria_label("Cycle Creo theme")
        .cursor_pointer()
        .h(logical_px(GROUND_ITEM_HEIGHT_PX))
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
                .text_size(logical_px(GROUND_CAPTION_TEXT_PX))
                .text_color(to_rgba(theme.text_tertiary))
                .child("Theme"),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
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

/// Inspector の地クラスター: [dot ⚙ Inspector · state] │ [起動 / 停止]
/// 状態表示は押せない（読むだけ）。押せるのは右の動詞だけにして、何が起きるかを文字で示す。
fn render_inspector_cluster(
    state: InspectorUiState,
    launch_error: Option<&str>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let is_error = state == InspectorUiState::Error;
    let status_fg = if is_error {
        to_rgba(theme.semantic_error)
    } else {
        to_rgba(theme.text_secondary)
    };
    let action = state.action();
    let aria = inspector_aria_label(state, launch_error);

    let status = div()
        .id("status-inspector-state")
        .h(logical_px(GROUND_ITEM_HEIGHT_PX))
        .pl(logical_px(GROUND_ITEM_PAD_X_PX))
        .flex()
        .items_center()
        .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
        .child(PresenceDot::new("status-inspector-dot", state.presence()).diameter(6.0))
        .child(
            CreoIcon::new(CreoIconName::Sliders)
                .size(CreoIconSize::Xs)
                .color(status_fg),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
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
        .h(logical_px(GROUND_ITEM_HEIGHT_PX))
        .px(logical_px(GROUND_ITEM_PAD_X_PX))
        .rounded(logical_px(tokens::RADIUS_XS))
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(move |shell, _ev, _win, cx| match action {
            InspectorAction::Start => shell.start_inspector(cx),
            InspectorAction::Stop => shell.stop_inspector(cx),
        }))
        .flex()
        .items_center()
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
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
        inspector_running: bool,
        link_connected: bool,
        editor_mode: EditorMode,
        picking: bool,
        has_launch_error: bool,
    ) -> InspectorInputs {
        InspectorInputs {
            inspector_running,
            link_connected,
            editor_mode,
            picking,
            has_launch_error,
        }
    }

    #[test]
    fn inspector_state_error_wins_over_every_other_signal() {
        // 起動失敗は、mode On・接続済み・picking 中でも最優先で見せる
        for running in [false, true] {
            for linked in [false, true] {
                for mode in [EditorMode::Off, EditorMode::On] {
                    for picking in [false, true] {
                        let state =
                            inspector_ui_state(inputs(running, linked, mode, picking, true));
                        assert_eq!(state, InspectorUiState::Error);
                    }
                }
            }
        }
        assert_eq!(InspectorUiState::Error.label(), "Inspector · err");
        assert_eq!(InspectorUiState::Error.presence(), PresenceState::Offline);
        assert_eq!(InspectorUiState::Error.action(), InspectorAction::Start);
    }

    #[test]
    fn inspector_state_picking_needs_mode_on_link_and_picking() {
        let on = EditorMode::On;
        assert_eq!(
            inspector_ui_state(inputs(true, true, on, true, false)),
            InspectorUiState::Picking
        );
        // inspector プロセスが無くても mode On + link + picking なら picking
        assert_eq!(
            inspector_ui_state(inputs(false, true, on, true, false)),
            InspectorUiState::Picking
        );
        // mode Off の picking は Picking にしない（running なので Connected）
        assert_eq!(
            inspector_ui_state(inputs(true, true, EditorMode::Off, true, false)),
            InspectorUiState::Connected { running: true }
        );
        // link が無い picking は Connecting
        assert_eq!(
            inspector_ui_state(inputs(true, false, on, true, false)),
            InspectorUiState::Connecting
        );
        assert_eq!(InspectorUiState::Picking.label(), "Inspector · picking");
        assert_eq!(InspectorUiState::Picking.presence(), PresenceState::Online);
        assert_eq!(InspectorUiState::Picking.action(), InspectorAction::Stop);
    }

    #[test]
    fn inspector_state_connected_distinguishes_running_and_linked() {
        assert_eq!(
            inspector_ui_state(inputs(true, true, EditorMode::Off, false, false)),
            InspectorUiState::Connected { running: true }
        );
        assert_eq!(
            inspector_ui_state(inputs(true, true, EditorMode::On, false, false)),
            InspectorUiState::Connected { running: true }
        );
        assert_eq!(
            inspector_ui_state(inputs(false, true, EditorMode::On, false, false)),
            InspectorUiState::Connected { running: false }
        );
        let running = InspectorUiState::Connected { running: true };
        let linked = InspectorUiState::Connected { running: false };
        assert_eq!(running.label(), "Inspector · connected");
        assert_eq!(linked.label(), "Inspector · linked");
        assert_eq!(running.presence(), PresenceState::Online);
        assert_eq!(linked.presence(), PresenceState::Online);
        assert_eq!(running.action(), InspectorAction::Stop);
        assert_eq!(linked.action(), InspectorAction::Stop);
    }

    #[test]
    fn inspector_state_connecting_when_wanted_but_not_linked() {
        assert_eq!(
            inspector_ui_state(inputs(true, false, EditorMode::Off, false, false)),
            InspectorUiState::Connecting
        );
        assert_eq!(
            inspector_ui_state(inputs(false, false, EditorMode::On, false, false)),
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
        assert_eq!(InspectorUiState::Connecting.action(), InspectorAction::Stop);
    }

    #[test]
    fn inspector_state_off_ignores_link_without_inspector_or_mode() {
        // 旧 UI の不具合: inspector 未起動でも link だけで緑ドットになっていた。今は Off
        for linked in [false, true] {
            for picking in [false, true] {
                assert_eq!(
                    inspector_ui_state(inputs(false, linked, EditorMode::Off, picking, false)),
                    InspectorUiState::Off
                );
            }
        }
        assert_eq!(InspectorUiState::Off.label(), "Inspector · off");
        assert_eq!(InspectorUiState::Off.presence(), PresenceState::Offline);
        assert_eq!(InspectorUiState::Off.action(), InspectorAction::Start);
    }

    #[test]
    fn inspector_action_labels_are_japanese_verbs() {
        assert_eq!(InspectorAction::Start.label(), "起動");
        assert_eq!(InspectorAction::Stop.label(), "停止");
    }

    #[test]
    fn inspector_launch_error_matches_only_creo_inspector_prefix() {
        assert_eq!(inspector_launch_error(None), None);
        assert_eq!(
            inspector_launch_error(Some("フォント設定の保存に失敗しました: x")),
            None
        );
        // prefix は "creo-inspector "（空白込み）。似た別名は拾わない
        assert_eq!(inspector_launch_error(Some("creo-inspectorX failed")), None);
        assert_eq!(
            inspector_launch_error(Some(
                crate::ui::inspector_process::CREO_INSPECTOR_NOT_FOUND_ERR
            )),
            Some(crate::ui::inspector_process::CREO_INSPECTOR_NOT_FOUND_ERR)
        );
        // 複数行のエラーは先頭行だけを表示・aria に使う
        assert_eq!(
            inspector_launch_error(Some(
                "creo-inspector の起動に失敗しました (x): boom\ndetail"
            )),
            Some("creo-inspector の起動に失敗しました (x): boom")
        );
    }

    #[test]
    fn has_launch_error_and_inspector_launch_error_agree() {
        // 状態判定（has_launch_error）と表示（先頭行）が食い違うと err なのに理由が出ない等の不整合になる
        for err in [
            None,
            Some("creo-inspector が見つかりません"),
            Some("creo-inspector の起動に失敗しました\n2 行目"),
            Some("別のエラー"),
            Some(""),
        ] {
            assert_eq!(
                has_inspector_launch_error(err),
                inspector_launch_error(err).is_some(),
                "err = {err:?}"
            );
        }
        // エラーが消えたら（start 成功で last_error = None）Error から抜ける
        assert_eq!(
            inspector_ui_state(inputs(
                true,
                true,
                EditorMode::On,
                false,
                has_inspector_launch_error(None)
            )),
            InspectorUiState::Connected { running: true }
        );
    }

    #[test]
    fn inspector_aria_label_carries_error_reason() {
        let aria = inspector_aria_label(
            InspectorUiState::Error,
            Some("creo-inspector が見つかりません"),
        );
        assert!(aria.contains("creo-inspector が見つかりません"), "{aria}");
        assert!(aria.contains("起動"), "{aria}");
        let aria = inspector_aria_label(InspectorUiState::Off, None);
        assert_eq!(aria, "Inspector · off — 起動");
    }

    #[test]
    fn next_editor_mode_toggles_between_on_and_off() {
        assert_eq!(next_editor_mode(EditorMode::Off), EditorMode::On);
        assert_eq!(next_editor_mode(EditorMode::On), EditorMode::Off);
    }
}
