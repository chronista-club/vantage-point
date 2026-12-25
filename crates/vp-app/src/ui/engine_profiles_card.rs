//! 設定 ＞ 動作 ＞ Agent & Model: 新しい Lane の既定 Agent と、engine 別の既定プロファイル。
//!
//! 値・候補・選べる軸はすべて daemon が `engine_profiles` で返す。ここは候補表を持たない。
//! 1 クリックで保存し、確定値は `settings:result` で戻る。

use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName, CreoIconSize,
    logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use serde::Deserialize;

use super::VpShell;
use super::lanes_panel::render_lane_agent_icon;
use super::settings_panel::{engine_display_label, section_card};
use crate::chat::engine_strip::codex_permission_needs_confirmation;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ProfileChoice {
    value: String,
    label: String,
    #[serde(default)]
    disabled_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ProfileAxis {
    axis: String,
    /// 空 = engine の既定。
    value: String,
    /// `None` = daemon がまだ候補を観測していない。
    choices: Option<Vec<ProfileChoice>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct EngineProfile {
    engine: String,
    default_lane: bool,
    is_default_lane: bool,
    #[serde(default)]
    mode_chat_only: bool,
    #[serde(default)]
    auto_approves: bool,
    axes: Vec<ProfileAxis>,
}

impl ProfileAxis {
    fn title(&self) -> &str {
        match self.axis.as_str() {
            "model" => "Model",
            "effort" => "Effort",
            "mode" => "Mode",
            other => other,
        }
    }

    /// その値がどこまで効くか。
    fn scope_notes(&self, engine: &EngineProfile) -> Vec<&'static str> {
        let mut notes = Vec::new();
        if self.axis == "mode" && engine.mode_chat_only {
            notes.push("Chat のみに効きます。Console は engine 自身の設定で始まります。");
        }
        if self.axis == "mode" && engine.auto_approves {
            notes.push(
                "engine が承認を求めても、VP の Chat は尋ねずに許可します（承認の画面は未対応）。",
            );
        }
        notes
    }

    /// 「既定」+ 候補 + （候補に無い）保存済みの値。
    fn options(&self) -> Vec<ProfileChoice> {
        let plain = |value: &str, label: &str| ProfileChoice {
            value: value.into(),
            label: label.into(),
            disabled_reason: None,
        };
        let mut options = vec![plain("", "既定")];
        options.extend(self.choices.iter().flatten().cloned());
        if !options.iter().any(|o| o.value == self.value) {
            options.push(plain(&self.value, &self.value));
        }
        options
    }

    fn current_label(&self) -> String {
        self.options()
            .into_iter()
            .find(|o| o.value == self.value)
            .map_or_else(|| self.value.clone(), |o| o.label)
    }

    /// 候補が並ばない理由。
    fn note(&self, engine: &EngineProfile) -> Option<String> {
        match self.choices.as_deref() {
            Some(choices)
                if self.axis == "mode"
                    && !self.value.is_empty()
                    && !choices.iter().any(|c| c.value == self.value) =>
            {
                Some(format!(
                    "保存済みの「{}」は候補にありません。効かない Mode のままでは、新しい Session は始まりません。",
                    self.value
                ))
            }
            None => Some(format!(
                "候補は未取得です。{} の Chat を一度開くと選べます。",
                engine_display_label(&engine.engine)
            )),
            Some([])
                if engine.engine == "codex"
                    && self.axis == "effort"
                    && engine.value_of("model").is_empty() =>
            {
                Some("先に Model を選んでください。".into())
            }
            Some([]) => Some("今の Model では選べません。".into()),
            Some(_) => None,
        }
    }
}

impl EngineProfile {
    fn value_of(&self, axis: &str) -> &str {
        self.axes
            .iter()
            .find(|a| a.axis == axis)
            .map_or("", |a| &a.value)
    }
}

fn parse(raw: Option<&serde_json::Value>) -> Option<Vec<EngineProfile>> {
    raw.and_then(|v| serde_json::from_value(v.clone()).ok())
}

fn needs_confirmation(engine: &str, axis: &str, value: &str) -> bool {
    engine == "codex" && axis == "mode" && codex_permission_needs_confirmation(value)
}

fn profile_ipc(engine: &str, axis: &str, value: &str) -> String {
    serde_json::json!({
        "t": "settings:save",
        "engine_profile": { "engine": engine, axis: value },
    })
    .to_string()
}

/// 開いている選択肢（1 つだけ）と、確認待ちの値。
#[derive(Debug, Default)]
pub(crate) struct EngineProfilesUi {
    open: Option<(String, String)>,
    confirm: Option<String>,
}

impl EngineProfilesUi {
    pub(crate) fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub(crate) fn close(&mut self) {
        *self = Self::default();
    }

    fn is_open_at(&self, engine: &str, axis: &str) -> bool {
        self.open
            .as_ref()
            .is_some_and(|(e, a)| e == engine && a == axis)
    }

    fn toggle(&mut self, engine: &str, axis: &str) {
        let next = (!self.is_open_at(engine, axis)).then(|| (engine.into(), axis.into()));
        *self = Self {
            open: next,
            confirm: None,
        };
    }

    /// 選んだ値を今すぐ保存するなら `true`。確認が要る値は、確認待ちにして開いたままにする。
    fn pick(&mut self, engine: &str, axis: &str, value: &str) -> bool {
        if needs_confirmation(engine, axis, value) && self.confirm.as_deref() != Some(value) {
            self.confirm = Some(value.into());
            return false;
        }
        self.close();
        true
    }
}

fn caption(theme: &creo_ui_gpui::CreoTheme, text: impl Into<SharedString>) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(theme.text_tertiary))
        .child(text.into())
}

fn pick_value(
    shell: &mut VpShell,
    engine: &str,
    axis: &str,
    value: &str,
    cx: &mut Context<VpShell>,
) {
    if shell
        .settings_panel
        .engine_profiles
        .pick(engine, axis, value)
    {
        shell.send_sidebar_ipc(&profile_ipc(engine, axis, value));
    }
    cx.notify();
}

pub(super) fn render(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    snap: &crate::generated::sidebar_ipc::SettingsResult,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let card = section_card(theme, "Agent & Model");
    if !snap.daemon_reachable {
        return card
            .child(caption(theme, "daemon 未接続（Sync で再取得）"))
            .into_any_element();
    }
    let Some(engines) = parse(snap.engine_profiles.as_ref()) else {
        return card
            .child(caption(
                theme,
                "この daemon は未対応、または未取得です（Sync で再取得）",
            ))
            .into_any_element();
    };
    let mut rows = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));
    for engine in &engines {
        rows = rows.child(render_engine_row(
            engine,
            &shell.settings_panel.engine_profiles,
            theme,
            cx,
        ));
    }
    card.child(section_label(theme, "新規 Lane の既定 Agent"))
        .child(render_default_agent_picker(&engines, theme, cx))
        .child(section_label(theme, "Agent ごとの既定"))
        .child(caption(
            theme,
            "新しく作る Lane と Session の初期設定です。動いている Session は変わりません。",
        ))
        .child(rows)
        .into_any_element()
}

fn section_label(theme: &creo_ui_gpui::CreoTheme, text: &'static str) -> gpui::Div {
    div()
        .pt(logical_px(tokens::SPACING_XS))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(to_rgba(theme.text_secondary))
        .child(text)
}

fn render_default_agent_picker(
    engines: &[EngineProfile],
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let focus_ring = to_rgba(theme.focus_ring_color);
    let mut group = div()
        .id("settings-default-lane-agent")
        .role(Role::RadioGroup)
        .aria_label("新規 Lane の既定 Agent")
        .w_full()
        .flex()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS));
    for engine in engines.iter().filter(|e| e.default_lane) {
        let selected = engine.is_default_lane;
        let label = engine_display_label(&engine.engine).to_string();
        let save = serde_json::json!({
            "t": "settings:save",
            "default_agent": engine.engine,
        })
        .to_string();
        let mut item = div()
            .id(SharedString::from(format!(
                "default-lane-agent-{}",
                engine.engine
            )))
            .role(Role::RadioButton)
            .aria_label(SharedString::from(label.clone()))
            .aria_selected(selected)
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .h(logical_px(26.0))
            .px(logical_px(tokens::SPACING_XS))
            .rounded(logical_px(tokens::RADIUS_XS))
            .border_1()
            .border_color(to_rgba(if selected {
                theme.brand_primary
            } else {
                theme.surface_border
            }))
            .hover(move |s| s.bg(hover_bg))
            .focus_visible(move |s| s.border_2().border_color(focus_ring))
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .children(render_lane_agent_icon(
                &engine.engine,
                None,
                14.0,
                to_hsla(theme.text_secondary),
                1.0,
            ))
            .child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(if selected {
                        theme.text_primary
                    } else {
                        theme.text_secondary
                    }))
                    .child(SharedString::from(label)),
            )
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.send_sidebar_ipc(&save);
                cx.notify();
            }));
        if selected {
            item = item.bg(to_rgba(theme.surface_bg_emphasis)).child(
                CreoIcon::new(CreoIconName::Check)
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(theme.brand_primary)),
            );
        }
        group = group.child(item);
    }
    group.into_any_element()
}

fn render_engine_row(
    engine: &EngineProfile,
    ui: &EngineProfilesUi,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let label = engine_display_label(&engine.engine).to_string();
    let mut chips = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(4.0));
    if engine.axes.is_empty() {
        chips = chips.child(caption(theme, format!("{label} 側の設定で選びます")));
    }
    for axis in &engine.axes {
        chips = chips.child(render_axis_chip(
            engine,
            axis,
            ui.is_open_at(&engine.engine, &axis.axis),
            theme,
            cx,
        ));
    }
    let picker = engine
        .axes
        .iter()
        .find(|a| ui.is_open_at(&engine.engine, &a.axis))
        .map(|axis| render_axis_picker(engine, axis, ui.confirm.as_deref(), theme, cx));
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(logical_px(4.0))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .children(render_lane_agent_icon(
                    &engine.engine,
                    None,
                    14.0,
                    to_hsla(theme.text_secondary),
                    1.0,
                ))
                .child(
                    div()
                        .w(logical_px(84.0))
                        .flex_shrink_0()
                        .truncate()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(label)),
                )
                .child(chips),
        )
        .children(picker)
        .into_any_element()
}

fn render_axis_chip(
    engine: &EngineProfile,
    axis: &ProfileAxis,
    is_open: bool,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let focus_ring = to_rgba(theme.focus_ring_color);
    let current = axis.current_label();
    let (engine_id, axis_id) = (engine.engine.clone(), axis.axis.clone());
    div()
        .id(SharedString::from(format!(
            "engine-profile-{engine_id}-{axis_id}"
        )))
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "{} の既定 {}: {current}",
            engine_display_label(&engine.engine),
            axis.title()
        )))
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .min_w_0()
        .h(logical_px(22.0))
        .px(logical_px(6.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .border_1()
        .border_color(to_rgba(if is_open {
            theme.brand_primary
        } else {
            theme.surface_border_subtle
        }))
        .hover(move |s| s.bg(hover_bg))
        .focus_visible(move |s| s.border_2().border_color(focus_ring))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(10.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(
                    if axis.axis == "mode" && engine.mode_chat_only {
                        format!("{}（Chat のみ）", axis.title())
                    } else {
                        axis.title().to_string()
                    },
                )),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(if axis.value.is_empty() {
                    theme.text_tertiary
                } else {
                    theme.text_primary
                }))
                .child(SharedString::from(current)),
        )
        .child(
            CreoIcon::new(if is_open {
                CreoIconName::ChevronUp
            } else {
                CreoIconName::ChevronDown
            })
            .size(CreoIconSize::Xs)
            .color(to_hsla(theme.text_tertiary)),
        )
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell
                .settings_panel
                .engine_profiles
                .toggle(&engine_id, &axis_id);
            cx.notify();
        }))
        .into_any_element()
}

fn render_axis_picker(
    engine: &EngineProfile,
    axis: &ProfileAxis,
    confirm: Option<&str>,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let button = |id: String, label: String, value: String, cx: &mut Context<VpShell>| {
        let (engine, axis) = (engine.engine.clone(), axis.axis.clone());
        CreoButton::new(SharedString::from(id), SharedString::from(label))
            .size(CreoButtonSize::S)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                pick_value(shell, &engine, &axis, &value, cx);
            }))
    };
    let prefix = format!("engine-profile-pick-{}-{}", engine.engine, axis.axis);
    let mut choices = div()
        .w_full()
        .flex()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS));
    let mut notes: Vec<String> = axis.note(engine).into_iter().collect();
    for option in axis.options() {
        if let Some(reason) = &option.disabled_reason {
            notes.push(format!("{}: {reason}", option.label));
        }
        choices = choices.child(
            button(
                format!("{prefix}-{}", option.value),
                option.label,
                option.value.clone(),
                cx,
            )
            .variant(CreoButtonVariant::Secondary)
            .selected(option.value == axis.value)
            .disabled(option.disabled_reason.is_some()),
        );
    }
    let mut panel = div()
        .w_full()
        .min_w_0()
        .p(logical_px(tokens::SPACING_XS))
        .rounded(logical_px(tokens::RADIUS_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(4.0))
        .child(choices);
    if !notes.is_empty() {
        panel = panel.child(caption(theme, notes.join(" / ")));
    }
    for note in axis.scope_notes(engine) {
        panel = panel.child(caption(theme, note));
    }
    if let Some(value) = confirm {
        panel = panel
            .child(caption(
                theme,
                "新しい Codex の Session が、ファイルとネットワークの制限なし・承認なしで始まります。",
            ))
            .child(
                div().flex().child(
                    button(
                        format!("{prefix}-confirm"),
                        "フルアクセスを既定にする".into(),
                        value.to_string(),
                        cx,
                    )
                    .variant(CreoButtonVariant::Danger),
                ),
            );
    }
    panel.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engines() -> Vec<EngineProfile> {
        parse(Some(&serde_json::json!([
            { "engine": "claude", "default_lane": true, "is_default_lane": true, "axes": [
                { "axis": "model", "value": "opus",
                  "choices": [{ "value": "opus", "label": "Opus" }] },
                { "axis": "effort", "value": "", "choices": [] },
            ]},
            { "engine": "codex", "default_lane": true, "is_default_lane": false, "axes": [
                { "axis": "model", "value": "", "choices": [{ "value": "gpt", "label": "GPT" }] },
                { "axis": "effort", "value": "", "choices": [] },
            ]},
            { "engine": "agy", "default_lane": true, "is_default_lane": false, "axes": [
                { "axis": "model", "value": "gemini", "choices": null },
            ]},
            { "engine": "opencode", "default_lane": false, "is_default_lane": false, "axes": [] },
        ])))
        .expect("daemon の形")
    }

    #[test]
    fn options_always_offer_the_default_and_keep_a_saved_value() {
        let engines = engines();
        let values = |a: &ProfileAxis| a.options().into_iter().map(|o| o.value).collect::<Vec<_>>();
        assert_eq!(values(&engines[0].axes[0]), ["", "opus"]);
        assert_eq!(engines[0].axes[0].current_label(), "Opus");
        assert_eq!(engines[0].axes[1].current_label(), "既定");
        assert_eq!(values(&engines[2].axes[0]), ["", "gemini"]);
        assert_eq!(engines[2].axes[0].current_label(), "gemini");
    }

    #[test]
    fn notes_explain_why_choices_are_missing() {
        let engines = engines();
        let note = |e: usize, a: usize| engines[e].axes[a].note(&engines[e]);
        assert_eq!(note(0, 0), None);
        assert_eq!(note(0, 1).as_deref(), Some("今の Model では選べません。"));
        assert_eq!(note(1, 1).as_deref(), Some("先に Model を選んでください。"));
        assert!(note(2, 0).unwrap().contains("未取得"));
        let mut stale = engines[0].clone();
        stale.axes[0].axis = "mode".into();
        stale.axes[0].value = "Plan".into();
        assert!(stale.axes[0].note(&stale).unwrap().contains("Plan"));
    }

    #[test]
    fn a_mode_says_where_it_does_not_apply() {
        let mut engine = engines()[0].clone();
        let mut mode = engine.axes[0].clone();
        mode.axis = "mode".into();
        assert!(mode.scope_notes(&engine).is_empty());
        engine.mode_chat_only = true;
        engine.auto_approves = true;
        assert_eq!(mode.scope_notes(&engine).len(), 2);
        assert!(
            engine.axes[0].scope_notes(&engine).is_empty(),
            "Model には付けない"
        );
    }

    #[test]
    fn one_click_saves_except_codex_full_access() {
        let mut ui = EngineProfilesUi::default();
        ui.toggle("claude", "mode");
        assert!(ui.pick("claude", "mode", "bypassPermissions"));
        assert!(!ui.is_open());

        ui.toggle("codex", "mode");
        assert!(!ui.pick("codex", "mode", "full-access"));
        assert!(ui.is_open(), "確認が済むまで閉じない");
        assert!(ui.pick("codex", "mode", "full-access"));

        ui.toggle("codex", "mode");
        assert!(!ui.pick("codex", "mode", "full-access"));
        ui.toggle("codex", "model");
        assert_eq!(ui.confirm, None, "別の軸を開いたら確認は取り消す");
    }

    #[test]
    fn save_sends_only_the_changed_axis() {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&profile_ipc("agy", "mode", "")).unwrap(),
            serde_json::json!({
                "t": "settings:save",
                "engine_profile": { "engine": "agy", "mode": "" },
            })
        );
    }

    #[test]
    fn an_older_daemon_is_reported_as_unsupported() {
        assert_eq!(parse(None), None);
        assert_eq!(
            parse(Some(&serde_json::json!([{ "engine": "claude" }]))),
            None
        );
    }
}
