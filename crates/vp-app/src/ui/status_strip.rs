//! Bottom Status / Usage Strip (Wave 2-B):
//! - 左下（アプリ共有の状態）:
//!   - World の接続状態。バージョンと稼働 repo 数はホバーで表示
//!   - Creo Memories の連携状態と Hub の接続状態
//!   - AI engine usage quota meters from `usage.rs`
//! - 右下（Window 個別エリア）:
//!   - Chains の地ステータス（走っている chain の phase と経過。Idle では何も描かない、design 98）
//!   - Window ごとの Creo Theme 切替（パレットアイコン + theme id、`session.<N>.json` へ永続化）
//!   - live-tunable `status.height` from `CreoEditorHost`
//!
//! 右下の Chains / Theme は「地（Ground）」の UI — 枠も背景も持たず、
//! hover のときだけ `surface_bg_emphasis` が浮く。文字は creo-ui のトークン（`TYPOGRAPHY_SIZE_XS`）
//! だけを使い、高さは固定せず同じ上下余白（`GROUND_ITEM_PAD_Y_PX`）で揃える。

use std::sync::{Arc, LazyLock};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoIcon, CreoIconName, CreoIconSize, CreoInspectableExt, CreoPillVariant,
    PresenceDot, PresenceState, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, InteractiveElement, IntoElement, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, Window, div,
};

use super::VpShell;
use super::editor_host::{EditorMetrics, vp_status_strip_controls};
use crate::usage::{EngineUsage, UsageWindow, display_name, summary_window};

/// 右下の地 UI（Chains / Theme）の上下余白。高さを固定すると、gpui の既定の行の高さ
/// （文字サイズ × φ）が収まらず文字がはみ出すので、余白だけ揃えて高さは中身に任せる。
/// どの項目も一番背の高い中身は `TYPOGRAPHY_SIZE_XS` の 1 行なので、高さとベースラインが揃う。
const GROUND_ITEM_PAD_Y_PX: f32 = 2.0;
/// 地 UI の左右余白（6〜8px の範囲で、hover 面が文字に詰まらない値）
const GROUND_ITEM_PAD_X_PX: f32 = 6.0;
/// 地 UI の文字サイズ。creo-ui のトークンを正本にする（それより小さいトークンは creo-ui に無い）
const GROUND_TEXT_PX: f32 = tokens::TYPOGRAPHY_SIZE_XS;

/// Phosphor `palette`（Regular、`@iconify-json/ph` 1.2.2、MIT `assets/brand/PHOSPHOR-LICENSE.txt`）
pub(crate) const SVG_PALETTE_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" d="M200.77 53.89A103.27 103.27 0 0 0 128 24h-1.07A104 104 0 0 0 24 128c0 43 26.58 79.06 69.36 94.17A32 32 0 0 0 136 192a16 16 0 0 1 16-16h46.21a31.81 31.81 0 0 0 31.2-24.88a104.4 104.4 0 0 0 2.59-24a103.28 103.28 0 0 0-31.23-73.23m13 93.71a15.89 15.89 0 0 1-15.56 12.4H152a32 32 0 0 0-32 32a16 16 0 0 1-21.31 15.07C62.49 194.3 40 164 40 128a88 88 0 0 1 87.09-88h.9a88.35 88.35 0 0 1 88 87.25a89 89 0 0 1-2.18 20.35ZM140 76a12 12 0 1 1-12-12a12 12 0 0 1 12 12m-44 24a12 12 0 1 1-12-12a12 12 0 0 1 12 12m0 56a12 12 0 1 1-12-12a12 12 0 0 1 12 12m88-56a12 12 0 1 1-12-12a12 12 0 0 1 12 12"/></svg>"##;
static SVG_PALETTE: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_PALETTE_BYTES));

/// Chains の地ステータスの判定に使う入力（data）
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChainStripInputs<'a> {
    /// 全 run（新しい順）
    pub(crate) runs: &'a [vp_chains::ChainRun],
    /// クリックして見た失敗の run
    pub(crate) dismissed_failed: &'a std::collections::HashSet<String>,
    /// `×` で閉じた時刻（epoch ms）。`finished_at_ms` がこれ以下の `Failed` は出さない（永続、0 = 無し）
    pub(crate) dismissed_failed_before_ms: u64,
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
        matches!(r.state, ChainRunState::Failed { .. })
            && !i.dismissed_failed.contains(&r.run_id)
            && r.finished_at_ms
                .is_some_and(|t| t > i.dismissed_failed_before_ms)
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
        let theme = cx.creo_theme_for_window(window);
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
        let theme = cx.creo_theme_for_window(window);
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
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme_for_window(window);
    let theme_id = shell.effective_window_theme_id(cx);
    let act = &shell.ui.sidebar_state.activity;

    let daemon_label = if act.node_online {
        match act.daemon_version.as_deref().filter(|v| !v.is_empty()) {
            Some(ver) => format!(
                "Machine · Daemon v{ver} ({}/{})",
                act.running_repo_count, act.repo_count
            ),
            None => format!(
                "Machine · Daemon ({}/{})",
                act.running_repo_count, act.repo_count
            ),
        }
    } else {
        "Machine · Daemon 接続待ち…".to_string()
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
    let chains = render_chain_cluster(shell, metrics, cx);

    let cycle_theme = div()
        .id("status-cycle-theme")
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "ウィンドウのテーマを切り替え（現在: {}）",
            theme_id.as_str()
        )))
        .cursor_pointer()
        .py(logical_px(GROUND_ITEM_PAD_Y_PX))
        .px(logical_px(GROUND_ITEM_PAD_X_PX))
        .rounded(logical_px(tokens::RADIUS_XS))
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(|shell, _ev, win, cx| {
            shell.cycle_window_theme(win, cx);
        }))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            CreoIcon::from_svg_bytes(SVG_PALETTE.clone())
                .id("status-theme-palette-icon")
                .aria_label("Theme")
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_secondary)),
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
        .controls(
            "vp-status-strip",
            "Status Strip",
            &vp_status_strip_controls(),
            window,
            cx,
        )
        .into_any_element()
}

/// Chains の地ボタン: [dot ●─◉─○ app:swap:detached · 2/4 Build & Sign 01:12]。Idle では何も返さない。
/// 押すと R-Peek の Chains タブを開く（失敗はそこで見たことにして消える）。
fn render_chain_cluster(
    shell: &VpShell,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    use super::rrail_chains::{TrackInput, TrackPalette, paint_track};
    let now = vp_chains::run::now_ms();
    let state = chain_strip_state(ChainStripInputs {
        runs: &shell.rrail_ui.chains.runs,
        dismissed_failed: &shell.rrail_ui.chains.dismissed_failed,
        dismissed_failed_before_ms: shell.ui.settings.dismissed_failed_before_ms.unwrap_or(0),
        now_ms: now,
    });
    let run = shell
        .rrail_ui
        .chains
        .runs
        .iter()
        .find(|r| Some(r.run_id.as_str()) == state.run_id())?;
    let theme = shell.creo_theme(cx);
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
    let track = TrackInput::for_run(
        run,
        now,
        TrackPalette::from_theme(&theme),
        tuning,
        2.5,
        false,
    );
    let dots_w = (run.phases.len().max(1) as f32) * 9.0;
    let dots = gpui::canvas(
        |b, _, _| b,
        move |b, _, window, cx| paint_track(window, cx, b, &track),
    )
    .w(logical_px(dots_w))
    .h(logical_px(8.0));
    let show_close = dismiss.is_some();
    let button = div()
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
        );
    let close = show_close.then(|| render_failed_close_button(&theme, cx));
    Some(
        div()
            .flex()
            .items_center()
            .child(button)
            .children(close)
            .into_any_element(),
    )
}

/// 失敗表示の右隣の `×`。押すとその時点までの `Failed` をまとめて閉じる（R-Peek は開かない）。
fn render_failed_close_button(
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    div()
        .id("status-chain-failed-close")
        .role(Role::Button)
        .aria_label("失敗通知を閉じる")
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .p(logical_px(GROUND_ITEM_PAD_Y_PX))
        .rounded(logical_px(tokens::RADIUS_XS))
        .opacity(ground_opacity(false))
        .hover(move |s| s.opacity(ground_opacity(true)).bg(hover_bg))
        .child(
            CreoIcon::new(CreoIconName::Close)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_secondary)),
        )
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            cx.stop_propagation();
            shell.dismiss_all_failed_from_strip(cx);
        }))
        .hoverable_tooltip(|_, cx| cx.new(|_| StatusHint("失敗通知を閉じる".into())).into())
        .into_any_element()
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
            dismissed_failed_before_ms: 0,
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
            dismissed_failed_before_ms: 0,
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
            dismissed_failed_before_ms: 0,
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
            dismissed_failed_before_ms: 0,
            now_ms: 110_000,
        });
        assert!(
            matches!(st, ChainStripUiState::SettledSuccess { ref text, .. } if text.contains("Done ✓"))
        );
        let st = chain_strip_state(ChainStripInputs {
            runs: std::slice::from_ref(&ok),
            dismissed_failed: &dismissed,
            dismissed_failed_before_ms: 0,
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
            dismissed_failed_before_ms: 0,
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
            dismissed_failed_before_ms: 0,
            now_ms: 999_999,
        });
        assert_eq!(st, ChainStripUiState::Idle);
    }

    #[test]
    fn dismiss_before_hides_all_past_failures_but_not_newer_ones() {
        use vp_chains::ChainRunState::*;
        let fail = || Failed {
            phase_index: Some(0),
            round: None,
            exit_code: None,
            error: "x".into(),
        };
        let none = std::collections::HashSet::new();
        // 新しい順: 最新の失敗 + 1 つ前の古い失敗
        let runs = vec![
            chain_run("new", fail(), 0, Some(200_000)),
            chain_run("old", fail(), 0, Some(100_000)),
        ];
        let state = |runs: &[vp_chains::ChainRun], before| {
            chain_strip_state(ChainStripInputs {
                runs,
                dismissed_failed: &none,
                dismissed_failed_before_ms: before,
                now_ms: 999_999,
            })
        };
        assert!(matches!(
            state(&runs, 0),
            ChainStripUiState::SettledFailed { .. }
        ));
        // × で「最新の finished_at」まで閉じる → 古い Failed も湧かず Idle
        assert_eq!(state(&runs, 200_000), ChainStripUiState::Idle);
        // 閉じたあとに起きた Failed は従来どおり出る
        let mut later = vec![chain_run("later", fail(), 0, Some(300_000))];
        later.extend(runs);
        assert_eq!(
            state(&later, 200_000),
            ChainStripUiState::SettledFailed {
                run_id: "later".into(),
                text: "app:swap:detached · Failed at 1/4".into()
            }
        );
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

    // Memory: mem_1Ci5DPcraNqsGro5LcckCt
    #[test]
    fn palette_svg_is_valid_opaque_mask() {
        let svg_str = std::str::from_utf8(SVG_PALETTE_BYTES).expect("UTF-8 SVG");
        assert!(svg_str.starts_with("<svg "));
        assert!(svg_str.contains("viewBox=\"0 0 256 256\""));
        assert!(svg_str.contains("fill=\"#000000\""));
        assert!(!svg_str.contains("currentColor"));
    }
}
