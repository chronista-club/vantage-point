//! `PaneSnapshot` の宣言的描画。`PaneNode` 10 種を creo-ui-gpui の既存プリミティブだけで描く。
//!
//! - 色は CreoTheme のトークンだけを使う。plugin が送る `accent`（色文字列）は描画に使わない
//!   （テーマ追従を plugin に破らせない。語彙の意味づけは `tone` / `presence` / `selected` で足りる）。
//! - アイコンは単色 Phosphor（`CreoIcon`）のみ。
//! - 操作はすべて `VpShell::dispatch_rpeek_action` へ。返答の `pane` は mod.rs 側で即時反映する。

use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName, CreoIconSize,
    CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList, CreoSegmentOption,
    CreoSegmented, CreoSegmentedSize, CreoSlider, CreoSurface, CreoSwitch, CreoSwitchSize,
    CreoTheme, PresenceDot, SliderSpec, SurfaceElevation, SurfacePadding, logical_px, to_hsla,
    to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use lnx_client::rpeek::{ActionValue, NoticeTone, PaneNode, PaneSection, PaneSnapshot};

use super::model::{self, ConnState, FoldKey, HostSlotKind};
use crate::ui::VpShell;

/// 描画中の plugin（id と、マニフェストが宣言した host-slot）。
struct PluginCtx {
    plugin_id: String,
    host_slots: Vec<String>,
}

fn el_id(plugin_id: &str, kind: &str, id: &str) -> SharedString {
    SharedString::from(format!("rpeek-{plugin_id}-{kind}-{id}"))
}

fn tone_color(theme: &CreoTheme, tone: Option<NoticeTone>) -> gpui::Rgba {
    match tone {
        Some(NoticeTone::Warning) => to_rgba(theme.semantic_warning_text),
        Some(NoticeTone::Error) => to_rgba(theme.semantic_error_text),
        Some(NoticeTone::Info) | None => to_rgba(theme.text_primary),
    }
}

fn small_text(theme: &CreoTheme, text: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(theme.text_secondary))
        .child(text.into())
}

/// R-Peek の `Plugins` タブ本文。
pub(crate) fn render_plugins_tab(shell: &mut VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let mut blocks: Vec<AnyElement> = Vec::new();
    if !shell.rpeek_host.has_plugins() {
        blocks.push(render_empty_state(shell, &theme));
    } else {
        let multi = shell.rpeek_host.plugins.len() > 1;
        let plugins: Vec<(String, String, String, Vec<String>)> = shell
            .rpeek_host
            .plugins
            .iter()
            .map(|c| {
                (
                    c.manifest.plugin_id.clone(),
                    c.manifest.title.clone(),
                    c.manifest.icon.clone(),
                    c.manifest.host_slots.clone(),
                )
            })
            .collect();
        for (plugin_id, title, icon, host_slots) in plugins {
            let pctx = PluginCtx {
                plugin_id,
                host_slots,
            };
            if multi {
                blocks.push(render_plugin_heading(shell, &pctx, &title, &icon, &theme));
            }
            blocks.extend(render_plugin_body(shell, &pctx, &theme, cx));
        }
    }
    CreoScrollList::new("rpeek-plugins-scroll")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::S)
        .track_scroll(&shell.rpeek_host.scroll)
        .children(blocks)
        .into_any_element()
}

fn render_empty_state(shell: &VpShell, theme: &CreoTheme) -> AnyElement {
    let dirs =
        super::discovery::manifest_dirs(&vp_paths::vp_config_dir(), dirs::home_dir().as_deref());
    let mut col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .text_color(to_rgba(theme.text_secondary))
                .child("R-Peek Plugin が見つかりません"),
        )
        .child(small_text(theme, "次の場所の *.kdl を探しています:"));
    for d in dirs {
        col = col.child(small_text(theme, d.display().to_string()));
    }
    for (path, err) in &shell.rpeek_host.discovery_errors {
        col = col.child(
            CreoPill::new(SharedString::from(format!(
                "{}: {err}",
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |f| f.to_string_lossy().into_owned()
                )
            )))
            .variant(CreoPillVariant::Error)
            .size(CreoPillSize::S),
        );
    }
    col.into_any_element()
}

fn render_plugin_heading(
    shell: &VpShell,
    pctx: &PluginCtx,
    title: &str,
    icon: &str,
    theme: &CreoTheme,
) -> AnyElement {
    let presence = shell
        .rpeek_host
        .sessions
        .get(&pctx.plugin_id)
        .map_or(ConnState::Idle.presence(), |s| s.conn.presence());
    div()
        .w_full()
        .pt(logical_px(tokens::SPACING_XS))
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoIcon::new(model::plugin_icon(icon))
                .size(CreoIconSize::S)
                .color(to_hsla(theme.text_primary)),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(title.to_string())),
        )
        .child(PresenceDot::new(el_id(&pctx.plugin_id, "presence", "head"), presence).diameter(8.0))
        .into_any_element()
}

/// 1 plugin 分（接続状態 → notice → section 群）。
fn render_plugin_body(
    shell: &mut VpShell,
    pctx: &PluginCtx,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> Vec<AnyElement> {
    let mut out = Vec::new();
    let (conn, pane, feedback) = match shell.rpeek_host.sessions.get(&pctx.plugin_id) {
        Some(s) => (s.conn.clone(), s.pane.clone(), s.feedback.clone()),
        None => (ConnState::Idle, None, None),
    };
    let Some(pane) = pane else {
        out.push(render_connection_state(shell, pctx, &conn, theme));
        return out;
    };
    if let Some((tone, message)) = feedback {
        out.push(
            CreoPill::new(SharedString::from(message))
                .variant(model::pill_variant(tone))
                .size(CreoPillSize::S)
                .into_any_element(),
        );
    }
    out.extend(render_snapshot(shell, pctx, &pane, theme, cx));
    out
}

/// 未接続・接続中・再接続待ちの表示（snapshot が無い間）。
fn render_connection_state(
    shell: &VpShell,
    pctx: &PluginCtx,
    conn: &ConnState,
    theme: &CreoTheme,
) -> AnyElement {
    let endpoint = shell
        .rpeek_host
        .plugins
        .iter()
        .find(|c| c.manifest.plugin_id == pctx.plugin_id)
        .map(|c| c.manifest.endpoint_file.display().to_string());
    let mut col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    PresenceDot::new(el_id(&pctx.plugin_id, "presence", "conn"), conn.presence())
                        .diameter(8.0),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .text_color(to_rgba(theme.text_secondary))
                        .child(SharedString::from(conn.summary())),
                ),
        );
    if let ConnState::Waiting { error, .. } = conn {
        col = col.child(small_text(theme, error.clone()));
    }
    if let Some(ep) = endpoint
        && !matches!(conn, ConnState::Connected)
    {
        col = col.child(small_text(theme, format!("endpoint: {ep}")));
    }
    CreoSurface::new()
        .elevation(SurfaceElevation::Subtle)
        .padding(SurfacePadding::S)
        .map_div(|d| d.w_full())
        .child(col)
        .into_any_element()
}

fn render_snapshot(
    shell: &mut VpShell,
    pctx: &PluginCtx,
    pane: &PaneSnapshot,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> Vec<AnyElement> {
    let mut out = Vec::new();
    if let Some(notice) = &pane.notice {
        out.push(
            CreoPill::new(SharedString::from(notice.message.clone()))
                .variant(model::pill_variant(notice.tone))
                .size(CreoPillSize::S)
                .into_any_element(),
        );
    }
    for section in &pane.sections {
        out.push(render_section(shell, pctx, section, theme, cx));
    }
    out
}

/// 開閉できる見出し（section / host-slot 共通）。
fn render_fold_header(
    key: FoldKey,
    title: &str,
    collapsible: bool,
    default_collapsed: bool,
    collapsed: bool,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let mut row = div()
        .id(el_id(&key.plugin_id, "fold", &key.id))
        .w_full()
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .pt(logical_px(tokens::SPACING_XS))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(to_rgba(theme.text_secondary));
    if collapsible {
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        row = row
            .role(Role::Button)
            .aria_label(SharedString::from(format!(
                "{title} を{}",
                if collapsed {
                    "開く"
                } else {
                    "折りたたむ"
                }
            )))
            .cursor_pointer()
            .rounded(logical_px(tokens::RADIUS_XS))
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |shell, _, _, cx| {
                shell.toggle_rpeek_fold(key.clone(), collapsible, default_collapsed, cx);
            }))
            .child(
                CreoIcon::new(if collapsed {
                    CreoIconName::ChevronRight
                } else {
                    CreoIconName::ChevronDown
                })
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_tertiary)),
            );
    }
    row.child(SharedString::from(title.to_string()))
        .into_any_element()
}

fn render_section(
    shell: &mut VpShell,
    pctx: &PluginCtx,
    section: &PaneSection,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let collapsed = shell
        .rpeek_host
        .folds
        .section_collapsed(&pctx.plugin_id, section);
    let mut col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));
    if section.title.is_some() || section.collapsible {
        let title = section.title.clone().unwrap_or_else(|| section.id.clone());
        col = col.child(render_fold_header(
            FoldKey::new(&pctx.plugin_id, &section.id),
            &title,
            section.collapsible,
            section.default_collapsed,
            collapsed,
            theme,
            cx,
        ));
    }
    if !collapsed {
        for node in &section.nodes {
            col = col.child(render_node(shell, pctx, "", node, theme, cx));
        }
    }
    col.into_any_element()
}

/// `PaneNode` 1 つ（`Card.children` は再帰）。`scope` は親 Card の id の連なりで、別の Card に
/// 同じ id の子（例: 機材ごとの `fader1`）があっても要素 id を衝突させない。
fn render_node(
    shell: &mut VpShell,
    pctx: &PluginCtx,
    scope: &str,
    node: &PaneNode,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let pid = pctx.plugin_id.clone();
    // 要素 id 用（操作の宛先は `pid`）
    let sid = format!("{}{scope}", pctx.plugin_id);
    match node {
        PaneNode::Chips {
            id,
            selected_id,
            items,
            action_id,
        } => {
            let mut row = div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(logical_px(4.0));
            for item in items {
                let selected = &item.id == selected_id;
                let (pid, aid, value) = (pid.clone(), action_id.clone(), item.id.clone());
                let mut chip = div().flex().items_center().gap(logical_px(2.0));
                if let Some(p) = item.presence {
                    chip = chip.child(
                        PresenceDot::new(
                            el_id(&sid, "chip-dot", &format!("{id}-{}", item.id)),
                            model::presence_state(p),
                        )
                        .diameter(6.0),
                    );
                }
                row = row.child(
                    chip.child(
                        CreoButton::new(
                            el_id(&sid, "chip", &format!("{id}-{}", item.id)),
                            SharedString::from(item.label.clone()),
                        )
                        .variant(if selected {
                            CreoButtonVariant::Primary
                        } else {
                            CreoButtonVariant::Secondary
                        })
                        .size(CreoButtonSize::S)
                        .selected(selected)
                        .on_click(cx.listener(move |shell, _, _, cx| {
                            shell.dispatch_rpeek_action(
                                &pid,
                                &aid,
                                ActionValue::Select(value.clone()),
                                cx,
                            );
                        })),
                    ),
                );
            }
            row.into_any_element()
        }
        PaneNode::Card {
            id,
            title,
            subtitle,
            presence,
            pills,
            trailing_switch,
            children,
        } => {
            let mut head_left = div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .min_w_0();
            if let Some(p) = presence {
                head_left = head_left.child(
                    PresenceDot::new(el_id(&sid, "card-dot", id), model::presence_state(*p))
                        .diameter(8.0),
                );
            }
            head_left = head_left.child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(to_rgba(theme.text_primary))
                            .truncate()
                            .child(SharedString::from(title.clone())),
                    )
                    .children(
                        subtitle
                            .as_ref()
                            .map(|s| small_text(theme, s.clone()).truncate()),
                    ),
            );
            let mut head = div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(head_left);
            if let Some(sw) = trailing_switch {
                let (pid, aid) = (pid.clone(), sw.action_id.clone());
                head = head.child(
                    CreoSwitch::new(
                        el_id(&sid, "card-switch", &format!("{id}-{}", sw.id)),
                        sw.checked,
                    )
                    .label(SharedString::from(sw.label.clone()))
                    .size(CreoSwitchSize::S)
                    .disabled(!sw.enabled)
                    .on_change(cx.listener(
                        move |shell, next: &bool, _, cx| {
                            shell.dispatch_rpeek_action(&pid, &aid, ActionValue::Bool(*next), cx);
                        },
                    )),
                );
            }
            let mut body = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(4.0))
                .child(head);
            if !pills.is_empty() {
                let mut row = div().flex().flex_wrap().items_center().gap(logical_px(4.0));
                for pill in pills {
                    row = row.child(
                        CreoPill::new(SharedString::from(pill.label.clone()))
                            .variant(model::pill_variant(pill.tone))
                            .size(CreoPillSize::S),
                    );
                }
                body = body.child(row);
            }
            // 1U → 2U–4U: 展開は server 側の状態（`gear.toggle_expand`）。children があれば中に積む。
            if !children.is_empty() {
                let mut inner = div()
                    .w_full()
                    .mt(logical_px(tokens::SPACING_XS))
                    .pt(logical_px(tokens::SPACING_XS))
                    .border_t_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .flex()
                    .flex_col()
                    .gap(logical_px(tokens::SPACING_XS));
                for child in children {
                    let child_scope = format!("{scope}/{id}");
                    inner = inner.child(render_node(shell, pctx, &child_scope, child, theme, cx));
                }
                body = body.child(inner);
            }
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| d.w_full())
                .child(body)
                .into_any_element()
        }
        PaneNode::ConfirmBanner {
            id,
            tone,
            message,
            confirm_label,
            confirm_action_id,
            cancel_label,
            cancel_action_id,
        } => {
            let border = match tone {
                NoticeTone::Info => to_rgba(theme.surface_border_subtle),
                NoticeTone::Warning => to_rgba(theme.semantic_warning),
                NoticeTone::Error => to_rgba(theme.semantic_error),
            };
            let (p1, a1) = (pid.clone(), confirm_action_id.clone());
            let (p2, a2) = (pid.clone(), cancel_action_id.clone());
            div()
                .w_full()
                .p(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_XS))
                .border_1()
                .border_color(border)
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(tone_color(theme, Some(*tone)))
                        .child(SharedString::from(message.clone())),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoButton::new(
                                el_id(&sid, "confirm", id),
                                SharedString::from(confirm_label.clone()),
                            )
                            .variant(if *tone == NoticeTone::Info {
                                CreoButtonVariant::Primary
                            } else {
                                CreoButtonVariant::Danger
                            })
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(
                                move |shell, _, _, cx| {
                                    shell.dispatch_rpeek_action(&p1, &a1, ActionValue::Click, cx);
                                },
                            )),
                        )
                        .child(
                            CreoButton::new(
                                el_id(&sid, "cancel", id),
                                SharedString::from(cancel_label.clone()),
                            )
                            .variant(CreoButtonVariant::Ghost)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(
                                move |shell, _, _, cx| {
                                    shell.dispatch_rpeek_action(&p2, &a2, ActionValue::Click, cx);
                                },
                            )),
                        ),
                )
                .into_any_element()
        }
        PaneNode::Segmented {
            id,
            selected_id,
            options,
            action_id,
        } => {
            let ids: Vec<String> = options.iter().map(|o| o.id.clone()).collect();
            let labels: Vec<CreoSegmentOption> = options
                .iter()
                .map(|o| CreoSegmentOption::new(SharedString::from(o.label.clone())))
                .collect();
            let aid = action_id.clone();
            CreoSegmented::new(
                el_id(&sid, "seg", id),
                labels,
                model::segment_index(options, selected_id),
            )
            .size(CreoSegmentedSize::S)
            .full_width(true)
            .on_select(cx.listener(move |shell, idx: &usize, _, cx| {
                if let Some(value) = ids.get(*idx) {
                    shell.dispatch_rpeek_action(&pid, &aid, ActionValue::Select(value.clone()), cx);
                }
            }))
            .into_any_element()
        }
        PaneNode::Slider {
            id,
            label,
            value,
            display_value,
            min,
            max,
            step,
            unit,
            accent: _,
            muted,
            mute_action_id,
            action_id,
        } => {
            let (lo, hi, st) = model::sanitize_slider_range(*min, *max, *step);
            let mut spec = SliderSpec::new(lo, hi).step(st);
            if let Some(u) = unit {
                spec = spec.unit(SharedString::from(u.clone()));
            }
            let (p1, a1) = (pid.clone(), action_id.clone());
            let slider = CreoSlider::new(
                el_id(&sid, "slider", id),
                SharedString::from(label.clone()),
                value.clamp(lo, hi),
                spec,
            )
            .disabled(action_id.is_empty())
            .on_change(cx.listener(move |shell, v: &f64, _, cx| {
                shell.dispatch_rpeek_action(&p1, &a1, ActionValue::Number(*v), cx);
            }));
            let mut row = div()
                .w_full()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(div().flex_1().min_w_0().child(slider))
                .child(small_text(theme, display_value.clone()).flex_shrink_0());
            match (muted, mute_action_id) {
                (Some(is_muted), Some(mute_aid)) => {
                    let (p2, a2, next) = (pid.clone(), mute_aid.clone(), !*is_muted);
                    row = row.child(
                        CreoButton::new(el_id(&sid, "mute", id), "Mute")
                            .variant(if *is_muted {
                                CreoButtonVariant::Danger
                            } else {
                                CreoButtonVariant::Ghost
                            })
                            .size(CreoButtonSize::S)
                            .selected(*is_muted)
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                shell.dispatch_rpeek_action(&p2, &a2, ActionValue::Bool(next), cx);
                            })),
                    );
                }
                (Some(true), None) => {
                    row = row.child(
                        CreoPill::new("Muted")
                            .variant(CreoPillVariant::Warning)
                            .size(CreoPillSize::S),
                    );
                }
                _ => {}
            }
            row.into_any_element()
        }
        PaneNode::Toggle {
            id,
            label,
            checked,
            accent: _,
            action_id,
        } => {
            let aid = action_id.clone();
            CreoSwitch::new(el_id(&sid, "toggle", id), *checked)
                .label(SharedString::from(label.clone()))
                .size(CreoSwitchSize::S)
                .disabled(action_id.is_empty())
                .on_change(cx.listener(move |shell, next: &bool, _, cx| {
                    shell.dispatch_rpeek_action(&pid, &aid, ActionValue::Bool(*next), cx);
                }))
                .into_any_element()
        }
        PaneNode::ButtonRow { id, label, buttons } => {
            let mut row = div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(logical_px(4.0));
            for b in buttons {
                let (p, a) = (pid.clone(), b.action_id.clone());
                row = row.child(
                    CreoButton::new(
                        el_id(&sid, "btn", &format!("{id}-{}", b.id)),
                        SharedString::from(b.label.clone()),
                    )
                    .variant(model::button_variant(b.variant, b.selected))
                    .size(CreoButtonSize::S)
                    .selected(b.selected)
                    .disabled(b.action_id.is_empty())
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell.dispatch_rpeek_action(&p, &a, ActionValue::Click, cx);
                    })),
                );
            }
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(2.0))
                .children(label.as_ref().map(|l| small_text(theme, l.clone())))
                .child(row)
                .into_any_element()
        }
        PaneNode::PromptInput {
            id,
            placeholder,
            submit_label,
            enabled,
            last_reply,
            action_id,
        } => {
            let mut col = div().w_full().flex().flex_col().gap(logical_px(4.0));
            if *enabled {
                let input = shell.ensure_rpeek_input(&pid, id, placeholder, action_id, cx);
                let (p, n, a) = (pid.clone(), id.clone(), action_id.clone());
                col = col.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(div().flex_1().min_w_0().child(input))
                        .child(
                            CreoButton::new(
                                el_id(&sid, "prompt-send", id),
                                SharedString::from(submit_label.clone()),
                            )
                            .variant(CreoButtonVariant::Secondary)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(
                                move |shell, _, window, cx| {
                                    shell.submit_rpeek_prompt(&p, &n, &a, window, cx);
                                },
                            )),
                        ),
                );
            } else {
                col = col.child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(placeholder.clone())),
                );
            }
            if let Some(reply) = last_reply {
                col = col.child(small_text(theme, reply.clone()));
            }
            col.into_any_element()
        }
        PaneNode::HostSlot {
            slot_id,
            title,
            collapsible,
            default_collapsed,
        } => {
            let key = FoldKey::new(&pid, slot_id);
            let collapsed =
                shell
                    .rpeek_host
                    .folds
                    .is_collapsed(&key, *collapsible, *default_collapsed);
            let mut col = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
                .child(render_fold_header(
                    key,
                    title,
                    *collapsible,
                    *default_collapsed,
                    collapsed,
                    theme,
                    cx,
                ));
            if !collapsed {
                match model::resolve_host_slot(slot_id, &pctx.host_slots) {
                    HostSlotKind::MidiNavigation => {
                        let midi_view = shell
                            .ui
                            .last_midi_use_result
                            .as_ref()
                            .map(crate::ui::devices_panel::parse_midi_use_status);
                        col = col.children(
                            crate::ui::devices_panel::render_midi_navigation_sections(
                                shell,
                                midi_view.as_ref(),
                                cx,
                            ),
                        );
                    }
                    HostSlotKind::Undeclared(s) => {
                        col = col.child(small_text(
                            theme,
                            format!("host-slot \"{s}\" はマニフェストで宣言されていません"),
                        ));
                    }
                    HostSlotKind::Unsupported(s) => {
                        col = col.child(small_text(
                            theme,
                            format!("host-slot \"{s}\" はこの VP では表示できません"),
                        ));
                    }
                }
            }
            col.into_any_element()
        }
        PaneNode::KeyValue { label, value, tone } => div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(tokens::SPACING_XS))
            .child(small_text(theme, label.clone()).flex_shrink_0())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(tone_color(theme, *tone))
                    .child(SharedString::from(value.clone())),
            )
            .into_any_element(),
    }
}
