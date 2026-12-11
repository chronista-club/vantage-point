//! Settings sidebar panel (Wave 2-B full implementation):
//! 1. Theme (Creo Design System 8 themes)
//! 2. Default Repo Folder (`settings:pick_repo_root`)
//! 3. Creo ID & Hub Auth (`auth:login`, `auth:logout`, `auth:cancel`)
//! 4. Default Lane Agent & Model (`settings:save`)
//! 5. `+` Menu & `⌘D` Shortcut Matrix (`new_pane_order`, `new_pane_hidden`, `quick_pane`)
//! 6. Runtime & Maintenance (Idle Timeout, Log Level, Developer Mode, App Update, Daemon Restart)

use std::collections::HashSet;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoInput, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    CreoSelect, CreoSurface, CreoSwitch, CreoSwitchSize, CreoThemeId, SurfaceElevation,
    SurfacePadding, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, InteractiveElement, IntoElement,
    ParentElement, Role, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window,
    div,
};

use super::VpShell;
use super::world_panel::auth_action_ipc;
use crate::app::on_sidebar::{confirmed_daemon_seq, settings_snapshot};
use crate::pane::PaneSlot;

const SELECTABLE_AGENTS: &[(&str, &str)] = &[
    ("", "(既定: claude)"),
    ("claude", "claude"),
    ("codex", "codex"),
    ("agy", "agy"),
    ("grok", "grok"),
];

const LOG_LEVELS: &[(&str, &str)] = &[
    ("", "(既定)"),
    ("trace", "trace"),
    ("debug", "debug"),
    ("info", "info"),
    ("warn", "warn"),
    ("error", "error"),
];

const ENGINE_LABELS: &[(&str, &str)] = &[
    ("claude", "Claude"),
    ("codex", "Codex"),
    ("agy", "Antigravity"),
    ("grok", "Grok"),
    ("opencode", "OpenCode"),
    ("muse", "Muse"),
    ("shell", "Shell"),
];

#[cfg(target_os = "macos")]
pub(crate) const QUICK_SHORTCUT_LABEL: &str = "⌘D";
#[cfg(not(target_os = "macos"))]
pub(crate) const QUICK_SHORTCUT_LABEL: &str = "Ctrl+Shift+D";

pub(crate) fn engine_display_label(engine: &str) -> &str {
    ENGINE_LABELS
        .iter()
        .find(|(id, _)| *id == engine)
        .map_or(engine, |(_, label)| *label)
}

/// Pure model for the `+` Menu & `⌘D` quick-pane matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewPaneMatrixState {
    pub(crate) order: Vec<String>,
    pub(crate) hidden: Vec<PaneSlot>,
    pub(crate) quick: Option<PaneSlot>,
    pub(crate) slots: Vec<PaneSlot>,
}

impl NewPaneMatrixState {
    pub(crate) fn from_json(raw: &serde_json::Value) -> Option<Self> {
        let obj = raw.as_object()?;
        let slots = parse_slots(obj.get("slots")?)?;
        if slots.is_empty() {
            return None;
        }
        let order = obj
            .get("order")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let hidden = obj.get("hidden").and_then(parse_slots).unwrap_or_default();
        let quick = match obj.get("quick") {
            Some(serde_json::Value::Null) => None,
            Some(v) => parse_slot(v),
            None => Some(PaneSlot {
                engine: "shell".into(),
                mode: "tui".into(),
            }),
        };
        Some(Self {
            order,
            hidden,
            quick,
            slots,
        })
    }

    /// Engines ordered according to `self.order`, appending any remaining offered engines stably.
    pub(crate) fn ordered_engines(&self) -> Vec<String> {
        let mut unique_offered: Vec<String> = Vec::new();
        for s in &self.slots {
            if !unique_offered.iter().any(|e| e == &s.engine) {
                unique_offered.push(s.engine.clone());
            }
        }
        let mut out: Vec<String> = Vec::with_capacity(unique_offered.len());
        for eng in &self.order {
            if unique_offered.iter().any(|e| e == eng) && !out.iter().any(|e| e == eng) {
                out.push(eng.clone());
            }
        }
        for eng in unique_offered {
            if !out.iter().any(|e| e == &eng) {
                out.push(eng);
            }
        }
        out
    }

    pub(crate) fn offers(&self, engine: &str, mode: &str) -> bool {
        self.slots
            .iter()
            .any(|s| s.engine == engine && s.mode == mode)
    }

    pub(crate) fn is_hidden(&self, engine: &str, mode: &str) -> bool {
        self.hidden
            .iter()
            .any(|s| s.engine == engine && s.mode == mode)
    }

    pub(crate) fn is_visible(&self, engine: &str, mode: &str) -> bool {
        self.offers(engine, mode) && !self.is_hidden(engine, mode)
    }

    pub(crate) fn is_quick(&self, engine: &str, mode: &str) -> bool {
        self.quick
            .as_ref()
            .is_some_and(|q| q.engine == engine && q.mode == mode)
    }

    pub(crate) fn visible_slot_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| !self.is_hidden(&s.engine, &s.mode))
            .count()
    }

    /// Minimum-1-slot-ON guard: returns false if turning this slot OFF would leave 0 visible slots.
    pub(crate) fn can_toggle_visibility(&self, engine: &str, mode: &str) -> bool {
        if !self.offers(engine, mode) {
            return false;
        }
        if self.is_hidden(engine, mode) {
            return true;
        }
        self.visible_slot_count() > 1
    }

    /// Move an engine row up (`-1`) or down (`+1`), returning the updated state & `new_pane_order`.
    pub(crate) fn move_engine(&self, engine: &str, delta: isize) -> Option<(Self, Vec<String>)> {
        let mut engines = self.ordered_engines();
        let idx = engines.iter().position(|e| e == engine)?;
        let next_idx = idx as isize + delta;
        if next_idx < 0 || next_idx >= engines.len() as isize {
            return None;
        }
        engines.swap(idx, next_idx as usize);
        let mut next = self.clone();
        next.order = engines.clone();
        Some((next, engines))
    }

    /// Toggle visibility for an offered slot while enforcing the minimum-1-slot-ON invariant.
    pub(crate) fn toggle_slot_visibility(
        &self,
        engine: &str,
        mode: &str,
    ) -> Option<(Self, Vec<PaneSlot>)> {
        if !self.can_toggle_visibility(engine, mode) {
            return None;
        }
        let mut next_hidden = self.hidden.clone();
        if self.is_hidden(engine, mode) {
            next_hidden.retain(|s| !(s.engine == engine && s.mode == mode));
        } else {
            next_hidden.push(PaneSlot {
                engine: engine.to_string(),
                mode: mode.to_string(),
            });
        }
        let mut next = self.clone();
        next.hidden = next_hidden.clone();
        Some((next, next_hidden))
    }

    /// Toggle `⌘D` quick slot: selecting the currently active slot clears it to `None`.
    pub(crate) fn toggle_quick_slot(
        &self,
        engine: &str,
        mode: &str,
    ) -> Option<(Self, Option<PaneSlot>)> {
        if !self.offers(engine, mode) {
            return None;
        }
        let next_quick = if self.is_quick(engine, mode) {
            None
        } else {
            Some(PaneSlot {
                engine: engine.to_string(),
                mode: mode.to_string(),
            })
        };
        let mut next = self.clone();
        next.quick = next_quick.clone();
        Some((next, next_quick))
    }
}

fn parse_slot(v: &serde_json::Value) -> Option<PaneSlot> {
    let obj = v.as_object()?;
    let engine = obj.get("engine")?.as_str()?.trim();
    let mode = obj.get("mode")?.as_str()?.trim();
    if engine.is_empty() || mode.is_empty() {
        return None;
    }
    Some(PaneSlot {
        engine: engine.to_string(),
        mode: mode.to_string(),
    })
}

fn parse_slots(v: &serde_json::Value) -> Option<Vec<PaneSlot>> {
    let arr = v.as_array()?;
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(slot) = parse_slot(item)
            && seen.insert((slot.engine.clone(), slot.mode.clone()))
        {
            out.push(slot);
        }
    }
    Some(out)
}

pub(crate) fn build_new_pane_order_ipc(seq: i64, order: &[String]) -> String {
    serde_json::json!({
        "t": "settings:save",
        "seq": seq,
        "new_pane_order": order,
    })
    .to_string()
}

pub(crate) fn build_new_pane_hidden_ipc(seq: i64, hidden: &[PaneSlot]) -> String {
    serde_json::json!({
        "t": "settings:save",
        "seq": seq,
        "new_pane_hidden": hidden,
    })
    .to_string()
}

pub(crate) fn build_quick_pane_ipc(seq: i64, quick: Option<&PaneSlot>) -> String {
    let val = match quick {
        Some(slot) => serde_json::json!(slot),
        None => serde_json::json!("none"),
    };
    serde_json::json!({
        "t": "settings:save",
        "seq": seq,
        "quick_pane": val,
    })
    .to_string()
}

pub(crate) fn parse_idle_timeout_minutes(raw: &str) -> Option<i64> {
    let n = raw.trim().parse::<i64>().ok()?;
    (n > 0).then_some(n)
}

pub(crate) struct SettingsPanelState {
    pub(crate) scroll: ScrollHandle,
    pub(crate) idle_input: Entity<CreoInput>,
    pub(crate) model_input: Entity<CreoInput>,
    pub(crate) checking_update: bool,
    pub(crate) optimistic_new_pane: Option<NewPaneMatrixState>,
    pub(crate) latest_new_pane_seq: i64,
    pub(crate) confirm_daemon_restart: bool,
    pub(crate) idle_input_error: Option<String>,
    synced_idle_value: Option<i64>,
    synced_model_value: Option<String>,
}

impl SettingsPanelState {
    pub(crate) fn new(cx: &mut Context<VpShell>) -> Self {
        let weak_idle = cx.weak_entity();
        let idle_input = cx.new(|cx| {
            CreoInput::new("5", cx).on_submit(move |_text, window, cx| {
                let weak = weak_idle.clone();
                window.defer(cx, move |_window, cx| {
                    let _ = weak.update(cx, |shell, cx| {
                        save_idle_timeout(shell, cx);
                    });
                });
            })
        });
        let weak_model = cx.weak_entity();
        let model_input = cx.new(|cx| {
            CreoInput::new("model 名（空で既定）", cx).on_submit(move |_text, window, cx| {
                let weak = weak_model.clone();
                window.defer(cx, move |_window, cx| {
                    let _ = weak.update(cx, |shell, cx| {
                        save_default_model(shell, cx);
                    });
                });
            })
        });
        Self {
            scroll: ScrollHandle::new(),
            idle_input,
            model_input,
            checking_update: false,
            optimistic_new_pane: None,
            latest_new_pane_seq: 0,
            confirm_daemon_restart: false,
            idle_input_error: None,
            synced_idle_value: None,
            synced_model_value: None,
        }
    }

    pub(crate) fn on_update_check_result(&mut self) {
        self.checking_update = false;
    }

    pub(crate) fn on_daemon_settings_fetched(&mut self, confirmed_seq: i64) {
        if confirmed_seq >= self.latest_new_pane_seq {
            self.optimistic_new_pane = None;
        }
    }

    pub(crate) fn sync_inputs_if_needed(
        &mut self,
        idle_minutes: Option<i64>,
        default_model: Option<&str>,
        window: &mut Window,
        cx: &mut Context<VpShell>,
    ) {
        let idle_busy = {
            let inp = self.idle_input.read(cx);
            inp.is_composing() || inp.focus_handle(cx).is_focused(window)
        };
        if !idle_busy && idle_minutes.is_some() && self.synced_idle_value != idle_minutes {
            self.synced_idle_value = idle_minutes;
            let text = idle_minutes.map_or_else(String::new, |m| m.to_string());
            self.idle_input
                .update(cx, |input, cx| input.set_text(text, window, cx));
        }
        let model_busy = {
            let inp = self.model_input.read(cx);
            inp.is_composing() || inp.focus_handle(cx).is_focused(window)
        };
        let model_owned = default_model.map(str::to_string);
        if !model_busy && self.synced_model_value != model_owned {
            self.synced_model_value = model_owned.clone();
            let text = model_owned.unwrap_or_default();
            self.model_input
                .update(cx, |input, cx| input.set_text(text, window, cx));
        }
    }

    fn next_new_pane_seq(&mut self) -> i64 {
        self.latest_new_pane_seq += 1;
        self.latest_new_pane_seq
    }
}

fn save_idle_timeout(shell: &mut VpShell, cx: &mut Context<VpShell>) {
    let raw = shell.settings_panel.idle_input.read(cx).text().to_string();
    match parse_idle_timeout_minutes(&raw) {
        Some(minutes) => {
            shell.settings_panel.idle_input_error = None;
            let msg = serde_json::json!({
                "t": "settings:save",
                "idle_timeout_minutes": minutes,
            })
            .to_string();
            shell.send_sidebar_ipc(&msg);
        }
        None => {
            shell.settings_panel.idle_input_error = Some("1 以上の整数を入力してください".into());
        }
    }
    cx.notify();
}

fn save_default_model(shell: &mut VpShell, cx: &mut Context<VpShell>) {
    let model = shell
        .settings_panel
        .model_input
        .read(cx)
        .text()
        .trim()
        .to_string();
    let msg = serde_json::json!({
        "t": "settings:save",
        "default_model": model,
    })
    .to_string();
    shell.send_sidebar_ipc(&msg);
    cx.notify();
}

fn active_matrix(
    shell: &VpShell,
    snap_new_pane: Option<&serde_json::Value>,
) -> Option<NewPaneMatrixState> {
    if let Some(opt) = shell.settings_panel.optimistic_new_pane.as_ref() {
        return Some(opt.clone());
    }
    snap_new_pane.and_then(NewPaneMatrixState::from_json)
}

fn current_matrix_live(shell: &VpShell) -> Option<NewPaneMatrixState> {
    let daemon_new_pane = shell
        .ui
        .last_daemon_settings
        .as_ref()
        .and_then(|d| d.new_pane.as_ref());
    active_matrix(shell, daemon_new_pane)
}

fn auth_status_label(in_flight: Option<&str>, target: &str, state: &str) -> String {
    if in_flight == Some(target) {
        "ブラウザ待機中…".to_string()
    } else if state.is_empty() {
        "未確認".to_string()
    } else {
        state.to_string()
    }
}

fn auth_btn_label(in_flight: Option<&str>, target: &str, valid: bool) -> &'static str {
    if in_flight == Some(target) {
        "キャンセル"
    } else if valid {
        "ログアウト"
    } else {
        "ログイン"
    }
}

pub(crate) fn render_settings_panel(
    shell: &mut VpShell,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let active_theme_id = cx.creo_theme_id();
    let snap = settings_snapshot(
        &shell.ui.settings,
        &shell.ui.sidebar_state,
        shell.ui.dev_mode,
        shell.ui.last_daemon_settings.as_ref(),
        Some(confirmed_daemon_seq(shell.ui.last_daemon_settings.as_ref())),
    );
    shell.settings_panel.sync_inputs_if_needed(
        snap.idle_timeout_minutes,
        snap.default_model.as_deref(),
        window,
        cx,
    );

    let act = &shell.ui.sidebar_state.activity;
    let in_flight = act.auth_in_flight.as_deref();
    let hub_state = act
        .auth_targets
        .get("hub")
        .map(String::as_str)
        .unwrap_or(act.hub_auth.as_str());
    let hub_valid = hub_state == "valid";
    let creo_state = act
        .auth_targets
        .get("creo")
        .map(String::as_str)
        .unwrap_or("");
    let creo_valid = creo_state == "valid";

    let mut cards: Vec<AnyElement> = Vec::new();

    // --- 1. Theme (Creo Design System 8 themes) ---
    let mut theme_buttons = div().flex().flex_wrap().gap(logical_px(tokens::SPACING_XS));
    for id in CreoThemeId::ALL {
        let is_active = id == active_theme_id;
        theme_buttons = theme_buttons.child(
            CreoButton::new(
                SharedString::from(format!("settings-theme-{}", id.as_str())),
                SharedString::from(id.as_str()),
            )
            .variant(CreoButtonVariant::Secondary)
            .size(CreoButtonSize::S)
            .selected(is_active)
            .on_click(move |_ev, _win, cx| {
                cx.set_creo_theme_id(id);
            }),
        );
    }
    cards.push(
        section_card(&theme, "Theme (Creo Design System)")
            .child(theme_buttons)
            .into_any_element(),
    );

    // --- 2. Default Repo Folder ---
    let repo_root_display = snap
        .default_repo_root
        .as_deref()
        .or(snap.resolved_repo_root.as_deref())
        .unwrap_or("—")
        .to_string();
    cards.push(
        section_card(&theme, "Default Repo Folder")
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_secondary))
                            .truncate()
                            .child(SharedString::from(repo_root_display)),
                    )
                    .child(
                        CreoButton::new("settings-pick-repo-root", "変更…")
                            .variant(CreoButtonVariant::Secondary)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(|shell, _ev, _win, cx| {
                                shell.send_sidebar_ipc(r#"{"t":"settings:pick_repo_root"}"#);
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element(),
    );

    // --- 3. Creo ID & Hub Auth ---
    let hub_ipc = auth_action_ipc(in_flight, "hub", hub_valid);
    let creo_ipc = auth_action_ipc(in_flight, "creo", creo_valid);
    cards.push(
        section_card(&theme, "Creo ID & Hub Auth")
            .child(
                div()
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
                            .child(
                                div()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                    .text_color(to_rgba(theme.text_primary))
                                    .child("Hub"),
                            )
                            .child(
                                CreoPill::new(SharedString::from(auth_status_label(
                                    in_flight, "hub", hub_state,
                                )))
                                .variant(if hub_valid {
                                    CreoPillVariant::Success
                                } else if in_flight == Some("hub") {
                                    CreoPillVariant::Info
                                } else {
                                    CreoPillVariant::Neutral
                                })
                                .size(CreoPillSize::S),
                            ),
                    )
                    .child(
                        CreoButton::new(
                            "settings-auth-hub",
                            auth_btn_label(in_flight, "hub", hub_valid),
                        )
                        .variant(if hub_valid || in_flight == Some("hub") {
                            CreoButtonVariant::Secondary
                        } else {
                            CreoButtonVariant::Primary
                        })
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                shell.send_sidebar_ipc(&hub_ipc);
                                cx.notify();
                            },
                        )),
                    ),
            )
            .child(
                div()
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
                            .child(
                                div()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                    .text_color(to_rgba(theme.text_primary))
                                    .child("Creo ID"),
                            )
                            .child(
                                CreoPill::new(SharedString::from(auth_status_label(
                                    in_flight, "creo", creo_state,
                                )))
                                .variant(if creo_valid {
                                    CreoPillVariant::Success
                                } else if in_flight == Some("creo") {
                                    CreoPillVariant::Info
                                } else {
                                    CreoPillVariant::Neutral
                                })
                                .size(CreoPillSize::S),
                            ),
                    )
                    .child(
                        CreoButton::new(
                            "settings-auth-creo",
                            auth_btn_label(in_flight, "creo", creo_valid),
                        )
                        .variant(if creo_valid || in_flight == Some("creo") {
                            CreoButtonVariant::Secondary
                        } else {
                            CreoButtonVariant::Primary
                        })
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                shell.send_sidebar_ipc(&creo_ipc);
                                cx.notify();
                            },
                        )),
                    ),
            )
            .into_any_element(),
    );

    // --- 4. Default Lane Agent & Model ---
    let mut agent_card = section_card(&theme, "Default Lane Agent & Model");
    if !snap.daemon_reachable {
        agent_card = agent_card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("daemon 未接続（Sync で再取得）"),
        );
    } else {
        let cur_agent = snap.default_agent.as_deref().unwrap_or("");
        let agent_idx = SELECTABLE_AGENTS
            .iter()
            .position(|(val, _)| *val == cur_agent)
            .unwrap_or(0);
        agent_card = agent_card.child(
            CreoSelect::new(
                "settings-default-agent",
                SELECTABLE_AGENTS.iter().map(|(_, label)| *label),
                agent_idx,
            )
            .label("既定 Agent")
            .on_select(cx.listener(|shell, idx, _win, cx| {
                if let Some((val, _)) = SELECTABLE_AGENTS.get(*idx) {
                    let msg = serde_json::json!({
                        "t": "settings:save",
                        "default_agent": val,
                        "default_model": "",
                    })
                    .to_string();
                    shell.send_sidebar_ipc(&msg);
                    cx.notify();
                }
            })),
        );

        if snap.default_agent_takes_model {
            agent_card = agent_card.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_secondary))
                            .child("既定 Model"),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_XS))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(shell.settings_panel.model_input.clone()),
                            )
                            .child(
                                CreoButton::new("settings-save-model", "保存")
                                    .variant(CreoButtonVariant::Secondary)
                                    .size(CreoButtonSize::S)
                                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                                        save_default_model(shell, cx);
                                    })),
                            ),
                    ),
            );
        }
    }
    cards.push(agent_card.into_any_element());

    // --- 5. + Menu & ⌘D Shortcut Matrix ---
    let mut matrix_card = section_card(
        &theme,
        &format!("+ メニューと {QUICK_SHORTCUT_LABEL} ショートカット"),
    );
    if !snap.daemon_reachable {
        matrix_card = matrix_card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("daemon 未接続"),
        );
    } else if let Some(matrix) = active_matrix(shell, snap.new_pane.as_ref()) {
        matrix_card = matrix_card.child(render_new_pane_matrix(&matrix, &theme, cx));
    } else {
        matrix_card = matrix_card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("この daemon は未対応、または未取得です（Sync で再取得）"),
        );
    }
    cards.push(matrix_card.into_any_element());

    // --- 6. Runtime & Maintenance ---
    let mut runtime_card = section_card(&theme, "Runtime & Maintenance");

    // Idle timeout
    if snap.daemon_reachable {
        runtime_card = runtime_card.child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .child("Idle Timeout (分)"),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            div()
                                .w(logical_px(84.0))
                                .child(shell.settings_panel.idle_input.clone()),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child("分"),
                        )
                        .child(
                            CreoButton::new("settings-save-idle", "保存")
                                .variant(CreoButtonVariant::Secondary)
                                .size(CreoButtonSize::S)
                                .on_click(cx.listener(|shell, _ev, _win, cx| {
                                    save_idle_timeout(shell, cx);
                                })),
                        ),
                )
                .children(shell.settings_panel.idle_input_error.as_deref().map(|err| {
                    CreoPill::new(SharedString::from(err.to_string()))
                        .variant(CreoPillVariant::Warning)
                        .size(CreoPillSize::S)
                })),
        );

        // Log Level
        let cur_log = snap.log_level.as_deref().unwrap_or("");
        let log_idx = LOG_LEVELS
            .iter()
            .position(|(val, _)| *val == cur_log)
            .unwrap_or(0);
        runtime_card = runtime_card.child(
            CreoSelect::new(
                "settings-log-level",
                LOG_LEVELS.iter().map(|(_, label)| *label),
                log_idx,
            )
            .label("Log Level（再起動後に反映）")
            .on_select(cx.listener(|shell, idx, _win, cx| {
                if let Some((val, _)) = LOG_LEVELS.get(*idx) {
                    let msg = serde_json::json!({
                        "t": "settings:save",
                        "log_level": val,
                    })
                    .to_string();
                    shell.send_sidebar_ipc(&msg);
                    cx.notify();
                }
            })),
        );
    }

    // Developer Mode
    let dev_locked = snap.developer_mode_locked;
    runtime_card = runtime_card.child(
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(logical_px(2.0))
            .child(
                CreoSwitch::new("settings-developer-mode", snap.developer_mode)
                    .label("Developer Mode")
                    .size(CreoSwitchSize::S)
                    .disabled(dev_locked)
                    .on_change(cx.listener(|shell, next, _win, cx| {
                        let msg = serde_json::json!({
                            "t": "settings:save",
                            "developer_mode": *next,
                        })
                        .to_string();
                        shell.send_sidebar_ipc(&msg);
                        cx.notify();
                    })),
            )
            .children(dev_locked.then(|| {
                div()
                    .text_size(logical_px(10.0))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("環境変数 VP_DEVELOPER_MODE で固定されています")
            })),
    );

    // App Update
    let checking_update = shell.settings_panel.checking_update;
    let update_applying = act.update_applying;
    let latest_version: Option<String> = if checking_update {
        None
    } else if let Some(checked) = shell.ui.last_update_check.as_ref() {
        if checked.error.is_none() && checked.update_available {
            checked.latest_version.clone()
        } else {
            None
        }
    } else if act.update_available {
        act.latest_version.clone()
    } else {
        None
    };

    let update_status_text = if update_applying {
        "アップデートを適用中…".to_string()
    } else if checking_update {
        "最新版を確認しています…".to_string()
    } else if let Some(err) = shell
        .ui
        .last_update_check
        .as_ref()
        .and_then(|r| r.error.as_deref())
    {
        format!("確認失敗: {err}")
    } else if let Some(ver) = latest_version.as_deref() {
        format!("新バージョン v{ver} が利用可能です")
    } else if shell.ui.last_update_check.is_some() {
        "最新版です".to_string()
    } else {
        format!("現在 v{}", env!("CARGO_PKG_VERSION"))
    };

    let mut update_actions = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoButton::new(
                "settings-update-check",
                if checking_update {
                    "確認中…"
                } else {
                    "今すぐ確認"
                },
            )
            .variant(CreoButtonVariant::Secondary)
            .size(CreoButtonSize::S)
            .disabled(checking_update || update_applying)
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.settings_panel.checking_update = true;
                shell.send_sidebar_ipc(r#"{"t":"update:check"}"#);
                cx.notify();
            })),
        );

    if let Some(ver) = latest_version {
        let apply_ver = ver.clone();
        update_actions = update_actions.child(
            CreoButton::new(
                "settings-update-apply",
                if update_applying {
                    "適用中…".to_string()
                } else {
                    format!("v{ver} に更新")
                },
            )
            .variant(CreoButtonVariant::Primary)
            .size(CreoButtonSize::S)
            .disabled(update_applying)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                let msg = serde_json::json!({
                    "t": "update:apply",
                    "version": apply_ver,
                })
                .to_string();
                shell.send_sidebar_ipc(&msg);
                cx.notify();
            })),
        );
    }

    runtime_card = runtime_card.child(
        div()
            .w_full()
            .pt(logical_px(tokens::SPACING_XS))
            .border_t_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .flex_col()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(to_rgba(theme.text_secondary))
                            .child("App Update"),
                    )
                    .child(
                        CreoPill::new(SharedString::from(format!(
                            "v{}",
                            env!("CARGO_PKG_VERSION")
                        )))
                        .variant(CreoPillVariant::Neutral)
                        .size(CreoPillSize::S),
                    ),
            )
            .child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(update_status_text)),
            )
            .child(update_actions),
    );

    // Daemon Restart (2-click safety confirm)
    let confirming_restart = shell.settings_panel.confirm_daemon_restart;
    let restart_row = if confirming_restart {
        div()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                CreoButton::new("settings-daemon-restart-ok", "本当に再起動する")
                    .variant(CreoButtonVariant::Danger)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                        shell.settings_panel.confirm_daemon_restart = false;
                        shell.send_sidebar_ipc(r#"{"t":"daemon:restart"}"#);
                        cx.notify();
                    })),
            )
            .child(
                CreoButton::new("settings-daemon-restart-cancel", "キャンセル")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                        shell.settings_panel.confirm_daemon_restart = false;
                        cx.notify();
                    })),
            )
    } else {
        div().child(
            CreoButton::new("settings-daemon-restart", "Daemon を再起動…")
                .variant(CreoButtonVariant::Danger)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.settings_panel.confirm_daemon_restart = true;
                    cx.notify();
                })),
        )
    };

    runtime_card = runtime_card.child(
        div()
            .w_full()
            .pt(logical_px(tokens::SPACING_XS))
            .border_t_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .flex_col()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(to_rgba(theme.text_secondary))
                    .child("Daemon Restart"),
            )
            .child(restart_row),
    );

    cards.push(runtime_card.into_any_element());

    let header = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoIcon::new(super::lrail::section_icon(super::NavSection::Settings))
                        .size(CreoIconSize::S)
                        .color(to_hsla(theme.text_secondary)),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child("Settings"),
                ),
        )
        .child(
            CreoButton::new("settings-sync", "Sync")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.fetch_daemon_settings(cx);
                })),
        );

    let scroll_list = CreoScrollList::new("settings-scroll-list")
        .gap(CreoListGap::M)
        .padding(SurfacePadding::S)
        .aria_label("Settings")
        .track_scroll(&shell.settings_panel.scroll)
        .children(cards);

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(scroll_list)
        .into_any_element()
}

fn section_card(theme: &creo_ui_gpui::CreoTheme, title: &str) -> CreoSurface {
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
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(title.to_string())),
        )
}

fn render_new_pane_matrix(
    matrix: &NewPaneMatrixState,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let engines = matrix.ordered_engines();
    let total = engines.len();

    let mut table = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .pb(logical_px(2.0))
                .border_b_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .child(
                    div()
                        .text_size(logical_px(10.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child("Engine"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_S))
                        .child(
                            div()
                                .w(logical_px(64.0))
                                .text_size(logical_px(10.0))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child("Chat"),
                        )
                        .child(
                            div()
                                .w(logical_px(64.0))
                                .text_size(logical_px(10.0))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child("Console"),
                        ),
                ),
        );

    for (idx, engine) in engines.into_iter().enumerate() {
        let can_up = idx > 0;
        let can_down = idx + 1 < total;
        let label = engine_display_label(&engine).to_string();

        let up_engine = engine.clone();
        let down_engine = engine.clone();

        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        let mut up_btn = div()
            .id(SharedString::from(format!("np-up-{engine}")))
            .role(Role::Button)
            .aria_label(SharedString::from(format!("Move {label} up")))
            .w(logical_px(18.0))
            .h(logical_px(18.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .flex()
            .items_center()
            .justify_center()
            .child(
                CreoIcon::new(CreoIconName::ChevronUp)
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(theme.text_secondary)),
            );
        if can_up {
            up_btn = up_btn
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    if let Some(cur) = current_matrix_live(shell)
                        && let Some((next, order)) = cur.move_engine(&up_engine, -1)
                    {
                        let seq = shell.settings_panel.next_new_pane_seq();
                        shell.settings_panel.optimistic_new_pane = Some(next);
                        let msg = build_new_pane_order_ipc(seq, &order);
                        shell.send_sidebar_ipc(&msg);
                        cx.notify();
                    }
                }));
        } else {
            up_btn = up_btn.opacity(0.3);
        }

        let mut down_btn = div()
            .id(SharedString::from(format!("np-down-{engine}")))
            .role(Role::Button)
            .aria_label(SharedString::from(format!("Move {label} down")))
            .w(logical_px(18.0))
            .h(logical_px(18.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .flex()
            .items_center()
            .justify_center()
            .child(
                CreoIcon::new(CreoIconName::ChevronDown)
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(theme.text_secondary)),
            );
        if can_down {
            down_btn = down_btn
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    if let Some(cur) = current_matrix_live(shell)
                        && let Some((next, order)) = cur.move_engine(&down_engine, 1)
                    {
                        let seq = shell.settings_panel.next_new_pane_seq();
                        shell.settings_panel.optimistic_new_pane = Some(next);
                        let msg = build_new_pane_order_ipc(seq, &order);
                        shell.send_sidebar_ipc(&msg);
                        cx.notify();
                    }
                }));
        } else {
            down_btn = down_btn.opacity(0.3);
        }

        let chat_cell = render_matrix_slot_cell(matrix, &engine, "gui", theme, cx);
        let console_cell = render_matrix_slot_cell(matrix, &engine, "tui", theme, cx);

        table = table.child(
            div()
                .w_full()
                .py(logical_px(2.0))
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(logical_px(2.0))
                        .child(up_btn)
                        .child(down_btn)
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(to_rgba(theme.text_primary))
                                .truncate()
                                .child(SharedString::from(label)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_S))
                        .flex_shrink_0()
                        .child(chat_cell)
                        .child(console_cell),
                ),
        );
    }

    table.into_any_element()
}

fn render_matrix_slot_cell(
    matrix: &NewPaneMatrixState,
    engine: &str,
    mode: &'static str,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    if !matrix.offers(engine, mode) {
        return div()
            .w(logical_px(64.0))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_tertiary))
            .child("—")
            .into_any_element();
    }

    let shown = matrix.is_visible(engine, mode);
    let can_toggle = matrix.can_toggle_visibility(engine, mode);
    let is_quick = matrix.is_quick(engine, mode);

    let toggle_engine = engine.to_string();
    let quick_engine = engine.to_string();

    let quick_bg = if is_quick {
        to_rgba(theme.brand_primary_subtle)
    } else {
        to_rgba(theme.surface_surface).alpha(0.0)
    };
    let quick_border = if is_quick {
        to_rgba(theme.brand_primary)
    } else {
        to_rgba(theme.surface_border)
    };
    let quick_fg = if is_quick {
        to_rgba(theme.brand_primary)
    } else {
        to_rgba(theme.text_tertiary)
    };

    div()
        .w(logical_px(64.0))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            CreoSwitch::new(SharedString::from(format!("np-sw-{engine}-{mode}")), shown)
                .size(CreoSwitchSize::S)
                .disabled(!can_toggle)
                .on_change(cx.listener(move |shell, _next, _win, cx| {
                    if let Some(cur) = current_matrix_live(shell)
                        && let Some((next_matrix, hidden)) =
                            cur.toggle_slot_visibility(&toggle_engine, mode)
                    {
                        let seq = shell.settings_panel.next_new_pane_seq();
                        shell.settings_panel.optimistic_new_pane = Some(next_matrix);
                        let msg = build_new_pane_hidden_ipc(seq, &hidden);
                        shell.send_sidebar_ipc(&msg);
                        cx.notify();
                    }
                })),
        )
        .child(
            div()
                .id(SharedString::from(format!("np-quick-{engine}-{mode}")))
                .role(Role::Button)
                .aria_label(SharedString::from(format!(
                    "Set {engine}/{mode} as {QUICK_SHORTCUT_LABEL}"
                )))
                .cursor_pointer()
                .px(logical_px(4.0))
                .py(logical_px(1.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(quick_bg)
                .border_1()
                .border_color(quick_border)
                .text_size(logical_px(9.5))
                .text_color(quick_fg)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    if let Some(cur) = current_matrix_live(shell)
                        && let Some((next_matrix, quick)) =
                            cur.toggle_quick_slot(&quick_engine, mode)
                    {
                        let seq = shell.settings_panel.next_new_pane_seq();
                        shell.settings_panel.optimistic_new_pane = Some(next_matrix);
                        let msg = build_quick_pane_ipc(seq, quick.as_ref());
                        shell.send_sidebar_ipc(&msg);
                        cx.notify();
                    }
                }))
                .child(QUICK_SHORTCUT_LABEL),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_matrix() -> NewPaneMatrixState {
        NewPaneMatrixState::from_json(&serde_json::json!({
            "order": ["claude", "codex", "shell"],
            "hidden": [],
            "quick": { "engine": "shell", "mode": "tui" },
            "slots": [
                { "engine": "claude", "mode": "gui" },
                { "engine": "claude", "mode": "tui" },
                { "engine": "codex", "mode": "gui" },
                { "engine": "shell", "mode": "tui" }
            ]
        }))
        .expect("parse matrix")
    }

    #[test]
    fn matrix_parses_order_offers_and_moves_rows_safely() {
        let m = sample_matrix();
        assert_eq!(m.ordered_engines(), vec!["claude", "codex", "shell"]);
        assert!(m.offers("claude", "gui"));
        assert!(!m.offers("shell", "gui"));

        assert!(m.move_engine("claude", -1).is_none());
        assert!(m.move_engine("shell", 1).is_none());

        let (moved, order) = m.move_engine("codex", -1).expect("move codex up");
        assert_eq!(order, vec!["codex", "claude", "shell"]);
        assert_eq!(moved.ordered_engines(), vec!["codex", "claude", "shell"]);

        let ipc: serde_json::Value =
            serde_json::from_str(&build_new_pane_order_ipc(3, &order)).unwrap();
        assert_eq!(ipc["t"], "settings:save");
        assert_eq!(ipc["seq"], 3);
        assert_eq!(
            ipc["new_pane_order"],
            serde_json::json!(["codex", "claude", "shell"])
        );
    }

    #[test]
    fn matrix_enforces_minimum_one_visible_slot_guard() {
        let mut m = sample_matrix();
        assert_eq!(m.visible_slot_count(), 4);

        for (eng, mode) in [("claude", "gui"), ("claude", "tui"), ("codex", "gui")] {
            assert!(m.can_toggle_visibility(eng, mode));
            let (next, _) = m.toggle_slot_visibility(eng, mode).expect("hide slot");
            m = next;
        }
        assert_eq!(m.visible_slot_count(), 1);
        assert!(m.is_visible("shell", "tui"));
        // Last remaining visible slot cannot be hidden!
        assert!(!m.can_toggle_visibility("shell", "tui"));
        assert!(m.toggle_slot_visibility("shell", "tui").is_none());

        // Re-enabling a hidden slot is always allowed.
        assert!(m.can_toggle_visibility("claude", "gui"));
        let (re_enabled, hidden) = m
            .toggle_slot_visibility("claude", "gui")
            .expect("show slot again");
        assert_eq!(re_enabled.visible_slot_count(), 2);
        assert_eq!(hidden.len(), 2);

        let ipc: serde_json::Value =
            serde_json::from_str(&build_new_pane_hidden_ipc(5, &hidden)).unwrap();
        assert_eq!(ipc["seq"], 5);
        assert_eq!(ipc["new_pane_hidden"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn matrix_quick_slot_toggles_and_serializes_none_sentinel() {
        let m = sample_matrix();
        assert!(m.is_quick("shell", "tui"));

        // Clicking current quick slot clears it to None ("none" on wire).
        let (cleared, quick) = m.toggle_quick_slot("shell", "tui").expect("clear quick");
        assert!(quick.is_none());
        let ipc: serde_json::Value =
            serde_json::from_str(&build_quick_pane_ipc(1, quick.as_ref())).unwrap();
        assert_eq!(ipc["quick_pane"], "none");

        // Selecting another offered slot sets it.
        let (set, quick2) = cleared
            .toggle_quick_slot("claude", "gui")
            .expect("set claude/gui");
        assert!(set.is_quick("claude", "gui"));
        let ipc2: serde_json::Value =
            serde_json::from_str(&build_quick_pane_ipc(2, quick2.as_ref())).unwrap();
        assert_eq!(
            ipc2["quick_pane"],
            serde_json::json!({ "engine": "claude", "mode": "gui" })
        );

        // Unoffered slot is rejected.
        assert!(set.toggle_quick_slot("shell", "gui").is_none());
    }

    #[test]
    fn idle_timeout_parser_rejects_zero_negative_and_non_numeric() {
        assert_eq!(parse_idle_timeout_minutes("15"), Some(15));
        assert_eq!(parse_idle_timeout_minutes(" 1 "), Some(1));
        assert_eq!(parse_idle_timeout_minutes("0"), None);
        assert_eq!(parse_idle_timeout_minutes("-5"), None);
        assert_eq!(parse_idle_timeout_minutes(""), None);
        assert_eq!(parse_idle_timeout_minutes("abc"), None);
    }
}
