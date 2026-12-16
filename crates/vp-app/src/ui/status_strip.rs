//! Bottom Status / Usage Strip (Wave 2-B):
//! - World の接続状態。バージョンと稼働 repo 数はホバーで表示
//! - Creo Memories の連携状態と Hub の接続状態
//! - AI engine usage quota meters from `usage.rs` + manual Refresh trigger
//! - Inspector status（R-Peek 内蔵 Inspector × editor link × Editor Mode）+ 開閉/切替
//! - Chains の地ステータス（走っている chain の phase と経過。Idle では何も描かない、design 98）
//! - Live Creo Theme switcher + live-tunable `status.height` from `CreoEditorHost`
//!
//! 右下の Inspector / Usage / Theme は「地（Ground）」の UI — 枠も背景も持たず、
//! hover のときだけ `surface_bg_emphasis` が浮く。文字は creo-ui のトークン（`TYPOGRAPHY_SIZE_XS`）
//! だけを使い、高さは固定せず同じ上下余白（`GROUND_ITEM_PAD_Y_PX`）で揃える。

use creo_ui_gpui::{
    CreoAppThemeExt, CreoIcon, CreoIconName, CreoIconSize, CreoPillVariant, EditorMode,
    PresenceDot, PresenceState, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, InteractiveElement, IntoElement, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, div,
};

use super::VpShell;
use super::editor_host::EditorMetrics;
use crate::usage::{EngineUsage, UsageWindow, display_name, summary_window};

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

/// Chains の地ステータスの判定に使う入力（data）
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChainStripInputs<'a> {
    /// 全 run（新しい順）
    pub(crate) runs: &'a [vp_chains::ChainRun],
    /// クリックして見た失敗の run
    pub(crate) dismissed_failed: &'a std::collections::HashSet<String>,
    pub(crate) now_ms: u64,
}

/// Chains の地ステータスの表示状態
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChainStripUiState {
    /// 何も描かない（静かな Ground）
    Idle,
    /// Running / Queued の run がある（`others` = それ以外の走っている・待っている run の数）
    Active {
        run_id: String,
        text: String,
        running: bool,
        others: usize,
    },
    /// 周の上限で一時停止して再開を待つ run（Resume / Cancel されるまで）
    Paused { run_id: String, text: String },
    /// 終わって 20 秒以内の成功（`app:swap:detached` の後の新しい vp-app でもすぐ見える）
    SettledSuccess { run_id: String, text: String },
    /// 失敗（クリアされるかクリックされるまで）
    SettledFailed { run_id: String, text: String },
}

impl ChainStripUiState {
    pub(crate) fn run_id(&self) -> Option<&str> {
        match self {
            Self::Idle => None,
            Self::Active { run_id, .. }
            | Self::Paused { run_id, .. }
            | Self::SettledSuccess { run_id, .. }
            | Self::SettledFailed { run_id, .. } => Some(run_id),
        }
    }
}

/// 入力から表示状態を決める（calculation）。走っている run（Running を Queued より先、新しい順）→
/// 再開待ち（Reborn）→ 20 秒以内の成功 → 見ていない最新の失敗 → Idle の順。
pub(crate) fn chain_strip_state(i: ChainStripInputs<'_>) -> ChainStripUiState {
    use vp_chains::ChainRunState;
    use vp_chains::run::format_elapsed;
    let active: Vec<&vp_chains::ChainRun> = i.runs.iter().filter(|r| r.state.is_active()).collect();
    let primary = active
        .iter()
        .find(|r| matches!(r.state, ChainRunState::Running { .. }))
        .or_else(|| active.first());
    if let Some(r) = primary {
        let others = active.len() - 1;
        let mut text = format!(
            "{} · {} {}",
            r.chain_id,
            r.progress_label(),
            format_elapsed(r.elapsed_ms(i.now_ms))
        );
        if others > 0 {
            text.push_str(&format!(" (+{others})"));
        }
        return ChainStripUiState::Active {
            run_id: r.run_id.clone(),
            text,
            running: matches!(r.state, ChainRunState::Running { .. }),
            others,
        };
    }
    if let Some(r) = i.runs.iter().find(|r| r.state.is_paused()) {
        return ChainStripUiState::Paused {
            run_id: r.run_id.clone(),
            text: format!("{} · {} · Resume 待ち", r.chain_id, r.progress_label()),
        };
    }
    let mut settled: Vec<&vp_chains::ChainRun> = i
        .runs
        .iter()
        .filter(|r| r.finished_at_ms.is_some())
        .collect();
    settled.sort_by_key(|r| std::cmp::Reverse(r.finished_at_ms));
    if let Some(r) = settled.iter().find(|r| {
        r.state == ChainRunState::Succeeded
            && r.finished_at_ms.is_some_and(|t| {
                i.now_ms.saturating_sub(t) < super::rrail_chains::SETTLED_SUCCESS_WINDOW_MS
            })
    }) {
        return ChainStripUiState::SettledSuccess {
            run_id: r.run_id.clone(),
            text: format!(
                "{} · Done ✓ {}",
                r.chain_id,
                format_elapsed(r.elapsed_ms(i.now_ms))
            ),
        };
    }
    if let Some(r) = settled.iter().find(|r| {
        matches!(r.state, ChainRunState::Failed { .. }) && !i.dismissed_failed.contains(&r.run_id)
    }) {
        let at = match r.state {
            ChainRunState::Failed {
                phase_index: Some(p),
                ..
            } => format!(" at {}/{}", p + 1, r.phases.len()),
            _ => String::new(),
        };
        return ChainStripUiState::SettledFailed {
            run_id: r.run_id.clone(),
            text: format!("{} · Failed{at}", r.chain_id),
        };
    }
    ChainStripUiState::Idle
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

fn ground_opacity(hovered: bool) -> f32 {
    if hovered { 1.0 } else { 0.62 }
}

fn creo_badge(act: &crate::pane::ActivitySnapshot) -> (&'static str, CreoPillVariant) {
    if !act.node_online {
        return ("Daemon 未接続", CreoPillVariant::Neutral);
    }
    let state = act
        .auth_targets
        .get("creo")
        .map(String::as_str)
        .unwrap_or("");
    super::settings_panel::auth_status_pill(act.auth_in_flight.as_deref(), "creo", state)
}

fn hub_hint(act: &crate::pane::ActivitySnapshot) -> (super::world_panel::HubTone, String) {
    use super::world_panel::{HubTone, hub_tone_and_summary};
    let (tone, summary) = hub_tone_and_summary(act);
    if tone != HubTone::Connected || act.hub_auth == "anonymous" || act.hub_nodes.is_empty() {
        return (tone, format!("Hub · {summary}"));
    }
    let online = act.hub_nodes.iter().filter(|n| n.connected).count();
    let mut text = format!("Hub · {online}/{} online", act.hub_nodes.len());
    for node in &act.hub_nodes {
        let name = [node.handle.trim(), node.node_id.trim()]
            .into_iter()
            .find(|name| !name.is_empty())
            .unwrap_or("名称不明");
        let (dot, state) = if node.connected {
            ("●", "オンライン")
        } else {
            ("○", "オフライン")
        };
        text.push_str(&format!(
            "\n{dot}  {}　{state}",
            name.replace(['\r', '\n'], " ")
        ));
    }
    (tone, text)
}

struct StatusHint(SharedString);

impl gpui::Render for StatusHint {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.creo_theme();
        div()
            .id("status-hint")
            .max_w(window.viewport_size().width * 0.9)
            .max_h(window.viewport_size().height * 0.7)
            .overflow_y_scroll()
            .p(logical_px(tokens::SPACING_S))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(to_rgba(theme.surface_surface))
            .border_1()
            .border_color(to_rgba(theme.surface_border))
            .text_size(logical_px(GROUND_TEXT_PX))
            .text_color(to_rgba(theme.text_primary))
            .child(self.0.clone())
    }
}

fn status_icon(
    id: &'static str,
    label: String,
    icon: CreoIconName,
    color: gpui::Hsla,
) -> impl IntoElement {
    let label = SharedString::from(label);
    div()
        .id(id)
        .role(Role::Image)
        .aria_label(label.clone())
        .flex()
        .items_center()
        .p(logical_px(3.))
        .opacity(ground_opacity(false))
        .hover(|s| s.opacity(ground_opacity(true)))
        .child(
            CreoIcon::new(icon)
                .size(CreoIconSize::Custom(logical_px(16.)))
                .color(color),
        )
        .hoverable_tooltip(move |_, cx| cx.new(|_| StatusHint(label.clone())).into())
}

fn usage_badge(
    usage: &EngineUsage,
) -> (
    super::lanes_panel::BrandAgentIcon,
    Option<u8>,
    CreoPillVariant,
) {
    let icon = super::lanes_panel::resolve_brand_agent_icon_or_robot(&usage.engine, None);
    let pct = summary_window(usage).map(|w| w.used_pct);
    (
        icon,
        pct.map(|p| p.round().clamp(0., 100.) as u8),
        pct.map_or(CreoPillVariant::Neutral, usage_pill_variant),
    )
}

fn limit_detail(w: &UsageWindow, offset: chrono::FixedOffset) -> String {
    let mut value = format!("{}%", w.used_pct.round() as i64);
    if let Some(at) = w
        .resets_at_ms
        .and_then(|ms| crate::usage::format_reset_at(ms, offset))
    {
        value.push_str(&format!(" · {at} にリセット"));
    }
    value
}

fn usage_color(variant: CreoPillVariant, theme: &creo_ui_gpui::CreoTheme) -> gpui::Rgba {
    to_rgba(match variant {
        CreoPillVariant::Error => theme.semantic_error,
        CreoPillVariant::Warning => theme.semantic_warning,
        _ => theme.semantic_success,
    })
}

fn usage_meter(
    fraction: f32,
    variant: CreoPillVariant,
    theme: &creo_ui_gpui::CreoTheme,
) -> impl IntoElement {
    let color = usage_color(variant, theme);
    div()
        .w_full()
        .h(logical_px(5.))
        .rounded_full()
        .overflow_hidden()
        .bg(to_rgba(theme.surface_border))
        .child(
            div()
                .h_full()
                .w(gpui::relative(fraction))
                .rounded_full()
                .bg(color),
        )
}

struct UsageDetails(EngineUsage);

impl gpui::Render for UsageDetails {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.creo_theme();
        let engine = &self.0;
        let offset = *chrono::Local::now().offset();
        let mut header = display_name(&engine.engine).to_string();
        if let Some(plan) = engine.plan.as_ref().or(engine.tier.as_ref()) {
            header.push_str(&format!(" · {plan}"));
        }
        let mut card = div()
            .id("usage-details")
            .flex()
            .flex_col()
            .w(logical_px(304.).min(window.viewport_size().width * 0.9))
            .max_h(window.viewport_size().height * 0.7)
            .overflow_y_scroll()
            .gap(logical_px(tokens::SPACING_S))
            .p(logical_px(tokens::SPACING_M))
            .rounded(logical_px(tokens::RADIUS_M))
            .shadow_lg()
            .bg(to_rgba(theme.surface_surface))
            .border_1()
            .border_color(to_rgba(theme.surface_border))
            .text_color(to_rgba(theme.text_primary))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .child(
                div()
                    .flex_shrink_0()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(header),
            );
        if engine.error.is_some() {
            card = card.child(
                div()
                    .text_color(to_rgba(theme.semantic_warning))
                    .child("使用率の更新に失敗しました"),
            );
        } else if engine.windows.is_empty() {
            card = card.child("使用率は未取得です");
        }
        for w in &engine.windows {
            card = card.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(logical_px(3.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(logical_px(6.))
                            .child(div().flex_1().min_w_0().truncate().child(w.label.clone()))
                            .child(div().flex_shrink_0().child(limit_detail(w, offset))),
                    )
                    .child(usage_meter(
                        (w.used_pct / 100.).clamp(0., 1.),
                        usage_pill_variant(w.used_pct),
                        &theme,
                    )),
            );
        }
        card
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

    let daemon_label = if act.node_online {
        match act.daemon_version.as_deref().filter(|v| !v.is_empty()) {
            Some(ver) => format!(
                "World · Daemon v{ver} ({}/{})",
                act.running_repo_count, act.repo_count
            ),
            None => format!(
                "World · Daemon ({}/{})",
                act.running_repo_count, act.repo_count
            ),
        }
    } else {
        "World · Daemon 接続待ち…".to_string()
    };

    use super::world_panel::HubTone;
    let (hub_tone, hub_summary) = hub_hint(act);
    let hub_color = match hub_tone {
        HubTone::Connected => theme.semantic_success,
        HubTone::Pending => theme.semantic_info,
        HubTone::Down => theme.semantic_warning,
        HubTone::Off => theme.text_tertiary,
    };
    let (creo_summary, creo_variant) = creo_badge(act);
    let creo_color = match creo_variant {
        CreoPillVariant::Success => theme.semantic_success,
        CreoPillVariant::Info => theme.semantic_info,
        CreoPillVariant::Warning => theme.semantic_warning,
        _ => theme.text_tertiary,
    };
    let world_color = if act.node_online {
        theme.semantic_success
    } else {
        theme.semantic_info
    };
    let mut left_group = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_S))
        .child(status_icon(
            "daemon-status",
            daemon_label,
            super::lrail::section_icon(super::NavSection::World),
            to_hsla(world_color),
        ))
        .child(
            div()
                .flex()
                .items_center()
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(theme.surface_border))
                .child(status_icon(
                    "creo-status",
                    format!("Creo Memories · {creo_summary}"),
                    CreoIconName::Sparkles,
                    to_hsla(creo_color),
                ))
                .child(
                    div()
                        .w(logical_px(1.))
                        .h(logical_px(12.))
                        .bg(to_rgba(theme.surface_border)),
                )
                .child(status_icon(
                    "hub-status",
                    hub_summary,
                    CreoIconName::PlugsConnected,
                    to_hsla(hub_color),
                )),
        );

    if let Some(usage) = shell.ui.sidebar_state.engine_usage.as_ref() {
        let mut meter_row = div()
            .flex()
            .items_center()
            .gap(logical_px(tokens::LAYOUT_GAP_TIGHT));
        let rows =
            crate::usage::usage_rows(usage, shell.ui.sidebar_state.activity.new_pane.as_ref());
        for engine in rows.iter().filter_map(|r| r.1) {
            let (icon, percent, variant) = usage_badge(engine);
            let label = crate::usage::tray_line(engine, *chrono::Local::now().offset());
            let details = engine.clone();
            const SIZE: f32 = 24.;
            let gauge = percent.map(|pct| {
                super::ambient_path::render_context_speedometer_gauge(
                    pct,
                    SIZE,
                    to_rgba(theme.text_tertiary),
                    usage_color(variant, &theme),
                )
            });
            meter_row = meter_row.child(
                div()
                    .id(SharedString::from(format!("usage-{}", engine.engine)))
                    .role(if percent.is_some() {
                        Role::Meter
                    } else {
                        Role::Image
                    })
                    .aria_label(SharedString::from(label))
                    .relative()
                    .flex_shrink_0()
                    .size(logical_px(SIZE))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .opacity(ground_opacity(false))
                    .hover(|s| {
                        s.opacity(ground_opacity(true))
                            .bg(to_rgba(theme.surface_bg_emphasis))
                    })
                    .children(gauge)
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(super::lanes_panel::render_brand_agent_icon(
                                icon,
                                12.,
                                to_hsla(theme.text_secondary),
                                1.,
                            )),
                    )
                    .children(percent.is_none().then(|| {
                        div()
                            .absolute()
                            .right_0()
                            .bottom_0()
                            .text_size(logical_px(10.))
                            .line_height(logical_px(10.))
                            .text_color(to_rgba(if engine.error.is_some() {
                                theme.semantic_warning
                            } else {
                                theme.text_tertiary
                            }))
                            .child(if engine.error.is_some() { "!" } else { "—" })
                    }))
                    .hoverable_tooltip(move |_, cx| {
                        cx.new(|_| UsageDetails(details.clone())).into()
                    })
                    .tooltip_show_delay(std::time::Duration::from_millis(200)),
            );
        }
        if rows.iter().any(|r| r.1.is_some()) {
            left_group = left_group.child(meter_row);
        }
    }

    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let inspector = render_inspector_cluster(inspector_state, cx);
    let chains = render_chain_cluster(shell, metrics, cx);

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
        .children(chains)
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

/// Chains の地ボタン: [dot ●─◉─○ app:swap:detached · 2/4 Build & Sign 01:12]。Idle では何も返さない。
/// 押すと R-Peek の Chains タブを開く（失敗はそこで見たことにして消える）。
fn render_chain_cluster(
    shell: &VpShell,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    use super::rrail_chains::{
        TrackInput, TrackPalette, paint_track, phase_nodes, settle_progress, settling_node,
    };
    let now = vp_chains::run::now_ms();
    let state = chain_strip_state(ChainStripInputs {
        runs: &shell.rrail_ui.chains.runs,
        dismissed_failed: &shell.rrail_ui.chains.dismissed_failed,
        now_ms: now,
    });
    let run = shell
        .rrail_ui
        .chains
        .runs
        .iter()
        .find(|r| Some(r.run_id.as_str()) == state.run_id())?;
    let theme = cx.creo_theme();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let (presence, color, text, dismiss) = match &state {
        ChainStripUiState::Idle => return None,
        ChainStripUiState::Active { text, running, .. } => (
            if *running {
                PresenceState::Online
            } else {
                PresenceState::Reconnecting
            },
            theme.text_secondary,
            text.clone(),
            None,
        ),
        ChainStripUiState::Paused { text, .. } => (
            PresenceState::Reconnecting,
            theme.semantic_warning,
            text.clone(),
            None,
        ),
        ChainStripUiState::SettledSuccess { text, .. } => (
            PresenceState::Online,
            theme.semantic_success,
            text.clone(),
            None,
        ),
        ChainStripUiState::SettledFailed { text, run_id } => (
            PresenceState::Grace,
            theme.semantic_error,
            text.clone(),
            Some(run_id.clone()),
        ),
    };
    let tuning =
        super::ambient_path::AmbientTuning::from_metrics(&metrics, cx.creo_reduced_motion());
    let track = TrackInput {
        nodes: phase_nodes(run),
        settling: settling_node(run).map(|(i, since)| (i, settle_progress(now, since))),
        palette: TrackPalette::from_theme(&theme),
        tuning,
        radius: 2.5,
    };
    let dots_w = (run.phases.len().max(1) as f32) * 9.0;
    let dots = gpui::canvas(
        |b, _, _| b,
        move |b, _, window, _| paint_track(window, b, &track),
    )
    .w(logical_px(dots_w))
    .h(logical_px(8.0));
    Some(
        div()
            .id("status-chain")
            .role(Role::Button)
            .aria_label(SharedString::from(format!("{text} — Chains を開く")))
            .cursor_pointer()
            .py(logical_px(GROUND_ITEM_PAD_Y_PX))
            .px(logical_px(GROUND_ITEM_PAD_X_PX))
            .rounded(logical_px(tokens::RADIUS_XS))
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.open_chains_from_strip(dismiss.clone(), cx);
            }))
            .flex()
            .items_center()
            .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
            .child(PresenceDot::new("status-chain-dot", presence).diameter(6.0))
            .child(dots)
            .child(
                div()
                    .text_size(logical_px(GROUND_TEXT_PX))
                    .text_color(to_rgba(color))
                    .child(SharedString::from(text)),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain_run(
        id: &str,
        state: vp_chains::ChainRunState,
        created: u64,
        finished: Option<u64>,
    ) -> vp_chains::ChainRun {
        let spec = vp_chains::ChainSpec {
            id: "app:swap:detached".into(),
            label: "App Swap".into(),
            description: None,
            slot: "app-swap".into(),
            detached: true,
            phases: ["Preflight", "Build & Sign", "Stop & Swap", "Launch & Ready"]
                .iter()
                .map(|l| {
                    vp_chains::ChainPhaseSpec::new(
                        l.to_lowercase().replace(' ', "-"),
                        *l,
                        vec!["true".into()],
                    )
                })
                .collect(),
            links: vec![],
        };
        let mut r = vp_chains::run::new_run(id.into(), std::path::Path::new("/r"), &spec, created);
        r.state = state;
        r.started_at_ms = Some(created);
        r.finished_at_ms = finished;
        r
    }

    #[test]
    fn chain_strip_is_idle_without_runs_and_shows_running_first() {
        use vp_chains::ChainRunState::*;
        let none = std::collections::HashSet::new();
        let idle = chain_strip_state(ChainStripInputs {
            runs: &[],
            dismissed_failed: &none,
            now_ms: 0,
        });
        assert_eq!(idle, ChainStripUiState::Idle);

        let runs = vec![
            chain_run("q", Queued, 50_000, None),
            chain_run("r", vp_chains::ChainRunState::running(1), 0, None),
        ];
        let st = chain_strip_state(ChainStripInputs {
            runs: &runs,
            dismissed_failed: &none,
            now_ms: 72_000,
        });
        assert_eq!(
            st,
            ChainStripUiState::Active {
                run_id: "r".into(),
                text: "app:swap:detached · 2/4 Build & Sign 01:12 (+1)".into(),
                running: true,
                others: 1,
            }
        );
    }

    #[test]
    fn chain_strip_shows_a_paused_spiral_until_it_is_resumed() {
        let none = std::collections::HashSet::new();
        let paused = chain_run(
            "p",
            vp_chains::ChainRunState::Reborn {
                phase_index: 1,
                round: 3,
                ceiling: 3,
                note: None,
            },
            0,
            Some(10_000),
        );
        let ok = chain_run("ok", vp_chains::ChainRunState::Succeeded, 0, Some(11_000));
        let st = chain_strip_state(ChainStripInputs {
            runs: &[ok, paused],
            dismissed_failed: &none,
            now_ms: 12_000,
        });
        assert_eq!(
            st,
            ChainStripUiState::Paused {
                run_id: "p".into(),
                text: "app:swap:detached · ↻ 2/4 Build & Sign R3/3 · Resume 待ち".into(),
            }
        );
    }

    #[test]
    fn chain_strip_settles_success_for_20s_and_keeps_failure_until_dismissed() {
        use vp_chains::ChainRunState::*;
        let mut dismissed = std::collections::HashSet::new();
        let ok = chain_run("ok", Succeeded, 0, Some(100_000));
        let st = chain_strip_state(ChainStripInputs {
            runs: std::slice::from_ref(&ok),
            dismissed_failed: &dismissed,
            now_ms: 110_000,
        });
        assert!(
            matches!(st, ChainStripUiState::SettledSuccess { ref text, .. } if text.contains("Done ✓"))
        );
        let st = chain_strip_state(ChainStripInputs {
            runs: std::slice::from_ref(&ok),
            dismissed_failed: &dismissed,
            now_ms: 120_000,
        });
        assert_eq!(st, ChainStripUiState::Idle, "20 秒で静かに消える");

        let failed = chain_run(
            "bad",
            Failed {
                phase_index: Some(2),
                round: None,
                exit_code: None,
                error: "x".into(),
            },
            0,
            Some(100_000),
        );
        let runs = vec![failed];
        let st = chain_strip_state(ChainStripInputs {
            runs: &runs,
            dismissed_failed: &dismissed,
            now_ms: 999_999,
        });
        assert_eq!(
            st,
            ChainStripUiState::SettledFailed {
                run_id: "bad".into(),
                text: "app:swap:detached · Failed at 3/4".into()
            }
        );
        dismissed.insert("bad".to_string());
        let st = chain_strip_state(ChainStripInputs {
            runs: &runs,
            dismissed_failed: &dismissed,
            now_ms: 999_999,
        });
        assert_eq!(st, ChainStripUiState::Idle);
    }

    #[test]
    fn hub_hint_lists_the_worlds_in_the_count() {
        use crate::pane::{ActivitySnapshot, HubNode};
        let mut act = ActivitySnapshot {
            node_online: true,
            hub: "connected".into(),
            hub_auth: "credentialed".into(),
            hub_nodes: vec![
                HubNode {
                    handle: "studio".into(),
                    connected: true,
                    ..Default::default()
                },
                HubNode {
                    node_id: "laptop".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            hub_hint(&act).1,
            "Hub · 1/2 online\n●  studio　オンライン\n○  laptop　オフライン"
        );
        act.hub_nodes[1].connected = true;
        assert_eq!(
            hub_hint(&act).1,
            "Hub · 2/2 online\n●  studio　オンライン\n●  laptop　オンライン"
        );
        act.hub_auth = "anonymous".into();
        assert_eq!(hub_hint(&act).1, "Hub · 未連携（匿名）");
        act.node_online = false;
        assert_eq!(hub_hint(&act).1, "Hub · Daemon 未接続");
    }

    #[test]
    fn creo_and_hub_report_independently() {
        use super::super::world_panel::HubTone;
        let mut act = crate::pane::ActivitySnapshot::default();
        act.auth_targets.insert("creo".into(), "valid".into());
        assert_eq!(creo_badge(&act).1, CreoPillVariant::Neutral);
        act.node_online = true;
        act.hub = "disconnected".into();
        assert_eq!(creo_badge(&act).1, CreoPillVariant::Success);
        assert_eq!(
            super::super::world_panel::hub_tone_and_summary(&act).0,
            HubTone::Down
        );
        act.hub = "connected".into();
        act.auth_targets.insert("creo".into(), "expired".into());
        assert_eq!(creo_badge(&act).0, "再連携が必要");
        assert_eq!(
            super::super::world_panel::hub_tone_and_summary(&act).0,
            HubTone::Connected
        );
    }

    #[test]
    fn settings_center_bottom_edge_shows_icon_and_meter() {
        assert!((0.5..0.8).contains(&ground_opacity(false)));
        assert_eq!(ground_opacity(true), 1.0);
        let usage: crate::usage::EngineUsage = serde_json::from_value(serde_json::json!({
            "engine":"claude","windows":[{"id":"day","label":"day","used_pct":85.0}]
        }))
        .unwrap();
        let (icon, percent, variant) = usage_badge(&usage);
        assert_eq!(icon, crate::ui::lanes_panel::BrandAgentIcon::Claude);
        assert_eq!(percent, Some(85u8));
        assert_eq!(usage_badge(&crate::usage::EngineUsage::default()).1, None);
        let offset = chrono::FixedOffset::east_opt(9 * 3600).unwrap();
        let mut w = usage.windows[0].clone();
        w.resets_at_ms = Some(0);
        assert_eq!(limit_detail(&w, offset), "85% · 01/01 09:00 にリセット");
        assert_eq!(variant, CreoPillVariant::Error);
    }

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
