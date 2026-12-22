//! Settings center panel (tabbed into 3 categories, default: `表示`):
//! - `表示` (`SettingsTab::Display`):
//!   1. UI 表示 (Shortcut hints ON/OFF)
//!   2. Chat ユーザーアイコン (8 presets, `vp-app.kdl` の `user-chat-icon`)
//!   3. Theme (Creo Design System 8 themes)
//!   4. Typography (UI & Monospace system font pickers with OS default fallback)
//! - `動作` (`SettingsTab::Workspace`):
//!   5. Default Repo Folder (`settings:pick_repo_root`)
//!   6. Default Lane Agent & Model (`settings:save`)
//!   7. `+` Menu & `⌘D` Shortcut Matrix (`new_pane_order`, `new_pane_hidden`, `quick_pane`)
//! - `システム` (`SettingsTab::System`):
//!   8. サービス連携 (`auth:login`, `auth:logout`, `auth:cancel`)
//!   9. Runtime & Maintenance (Idle Timeout, Log Level, Developer Mode, App Update, Daemon Restart)

use std::collections::HashSet;
use std::rc::Rc;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoInput, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    CreoSelect, CreoSurface, CreoThemeId, FontPlatform, GPUI_SYSTEM_UI_FONT_SENTINEL,
    SurfaceElevation, SurfacePadding, logical_px, on_solid_fill, readable_brand_text, to_hsla,
    to_rgba, tokens,
};
use gpui::{
    AnyElement, App, AppContext, Context, CursorStyle, ElementId, Entity, Focusable,
    InteractiveElement, IntoElement, ParentElement, Role, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Toggled, Window, div,
};

use super::VpShell;
use super::world_panel::auth_action_ipc;
use crate::app::on_sidebar::{confirmed_daemon_seq, settings_snapshot};
use crate::chat::user_icon::{UserChatIcon, user_chat_icon};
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
    ("bokka", "Bokka"),
    ("vpcode", "VPCode"),
    ("shell", "Shell"),
];

#[cfg(target_os = "macos")]
pub(crate) const QUICK_SHORTCUT_LABEL: &str = "⌘D";
#[cfg(not(target_os = "macos"))]
pub(crate) const QUICK_SHORTCUT_LABEL: &str = "Ctrl+Shift+D";

/// 既知の engine id（完全一致）の表示名。未知は `None`。Engine 表示名の正本はこの表だけにする。
pub(crate) fn known_engine_label(engine: &str) -> Option<&'static str> {
    ENGINE_LABELS
        .iter()
        .find(|(id, _)| *id == engine)
        .map(|(_, label)| *label)
}

pub(crate) fn engine_display_label(engine: &str) -> &str {
    known_engine_label(engine).unwrap_or(engine)
}

fn mode_display_label(mode: &str) -> &str {
    match mode {
        "gui" => "Chat",
        "tui" => "Console",
        other => other,
    }
}

const MATRIX_SLOT_COL_WIDTH_PX: f32 = 34.0;
const MATRIX_SLOT_COL_GAP_PX: f32 = 4.0;
const MATRIX_REORDER_BTN_W_PX: f32 = 14.0;
const MATRIX_REORDER_BTN_H_PX: f32 = 16.0;
const MATRIX_REORDER_BTN_GAP_PX: f32 = 1.0;

pub(crate) const fn xs_switch_metrics() -> (f32, f32, f32, f32) {
    (24.0, 14.0, 10.0, 2.0)
}

pub(crate) const fn matrix_reorder_icons() -> (CreoIconName, CreoIconName) {
    (CreoIconName::ArrowUp, CreoIconName::ArrowDown)
}

pub(crate) fn theme_card_caption(default_id: CreoThemeId, window_id: CreoThemeId) -> String {
    if window_id == default_id {
        "新規ウィンドウの既定テーマ（ウィンドウ個別の上書きは右下のパレットで切替）".to_string()
    } else {
        format!(
            "新規ウィンドウの既定テーマ（このウィンドウは {} に上書き表示中）",
            window_id.as_str()
        )
    }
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

    /// Options for the consolidated `⌘D` quick-pane selector.
    ///
    /// Index `0` is always `(None, "なし (無効)")`, followed by every offered slot in
    /// `ordered_engines()` × `["gui", "tui"]` order. If `self.quick` holds a slot outside
    /// `self.slots`, append it at the end so the active selection remains intact.
    pub(crate) fn quick_select_options(&self) -> Vec<(Option<PaneSlot>, String)> {
        let mut options = Vec::with_capacity(self.slots.len() + 2);
        options.push((None, "なし (無効)".to_string()));
        for engine in self.ordered_engines() {
            for mode in ["gui", "tui"] {
                if self.offers(&engine, mode) {
                    let label = format!(
                        "{} · {}",
                        engine_display_label(&engine),
                        mode_display_label(mode)
                    );
                    options.push((
                        Some(PaneSlot {
                            engine: engine.clone(),
                            mode: mode.to_string(),
                        }),
                        label,
                    ));
                }
            }
        }
        if let Some(ref current) = self.quick
            && !options
                .iter()
                .any(|(slot, _)| slot.as_ref() == Some(current))
        {
            let label = format!(
                "{} · {} (未提供)",
                engine_display_label(&current.engine),
                mode_display_label(&current.mode)
            );
            options.push((Some(current.clone()), label));
        }
        options
    }

    pub(crate) fn selected_quick_option_index(
        &self,
        options: &[(Option<PaneSlot>, String)],
    ) -> usize {
        match self.quick.as_ref() {
            None => 0,
            Some(current) => options
                .iter()
                .position(|(slot, _)| slot.as_ref() == Some(current))
                .unwrap_or(0),
        }
    }

    /// Set `⌘D` quick slot directly (`None` disables the shortcut).
    /// Returns `None` if the target slot is unoffered or unchanged (no-op).
    pub(crate) fn set_quick_slot(
        &self,
        next_quick: Option<PaneSlot>,
    ) -> Option<(Self, Option<PaneSlot>)> {
        if let Some(ref slot) = next_quick
            && !self.offers(&slot.engine, &slot.mode)
        {
            return None;
        }
        if self.quick == next_quick {
            return None;
        }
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

const MAX_VISIBLE_FONT_CANDIDATES: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontSlotKind {
    Ui,
    Mono,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FontStatusDisplay {
    pub(crate) pill_text: String,
    pub(crate) variant: CreoPillVariant,
    pub(crate) show_reset: bool,
}

pub(crate) fn describe_font_status(
    configured: Option<&str>,
    effective: Option<&SharedString>,
    missing: bool,
) -> FontStatusDisplay {
    let configured_norm = crate::settings::normalized_font_name(configured);
    match (configured_norm, effective, missing) {
        (None, _, _) => FontStatusDisplay {
            pill_text: "システム標準 (OS Default)".to_string(),
            variant: CreoPillVariant::Neutral,
            show_reset: false,
        },
        (Some(name), None, true) => FontStatusDisplay {
            pill_text: format!("{name} (未検出・OS 標準で代替中)"),
            variant: CreoPillVariant::Warning,
            show_reset: true,
        },
        (Some(_), Some(eff), _) => FontStatusDisplay {
            pill_text: eff.to_string(),
            variant: CreoPillVariant::Brand,
            show_reset: true,
        },
        (Some(name), None, false) => FontStatusDisplay {
            pill_text: name,
            variant: CreoPillVariant::Brand,
            show_reset: true,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SettingsTab {
    #[default]
    Display,
    Workspace,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SettingsSection {
    ShortcutHints,
    UserChatIcon,
    Theme,
    Typography,
    DefaultRepoFolder,
    DefaultLaneAgent,
    NewPaneMatrix,
    CreoAuth,
    RuntimeMaintenance,
}

impl SettingsTab {
    pub(crate) const ALL: [Self; 3] = [Self::Display, Self::Workspace, Self::System];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Display => "表示",
            Self::Workspace => "動作",
            Self::System => "システム",
        }
    }

    pub(crate) const fn element_id(self) -> &'static str {
        match self {
            Self::Display => "settings-tab-display",
            Self::Workspace => "settings-tab-workspace",
            Self::System => "settings-tab-system",
        }
    }

    pub(crate) const fn index(self) -> usize {
        match self {
            Self::Display => 0,
            Self::Workspace => 1,
            Self::System => 2,
        }
    }

    pub(crate) const fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Workspace,
            2 => Self::System,
            _ => Self::Display,
        }
    }

    pub(crate) const fn sections(self) -> &'static [SettingsSection] {
        match self {
            Self::Display => &[
                SettingsSection::ShortcutHints,
                SettingsSection::UserChatIcon,
                SettingsSection::Theme,
                SettingsSection::Typography,
            ],
            Self::Workspace => &[
                SettingsSection::DefaultRepoFolder,
                SettingsSection::DefaultLaneAgent,
                SettingsSection::NewPaneMatrix,
            ],
            Self::System => &[
                SettingsSection::CreoAuth,
                SettingsSection::RuntimeMaintenance,
            ],
        }
    }
}

pub(crate) fn switch_settings_tab(active: &mut SettingsTab, next: SettingsTab) -> bool {
    if *active == next {
        return false;
    }
    *active = next;
    true
}

pub(crate) fn shortcut_hints_description(is_macos: bool) -> String {
    let hint = super::titlebar::switcher_shortcut_hint(is_macos);
    format!("ウィンドウバーの {hint} などのキーヒントを表示します")
}

pub(crate) struct SettingsPanelState {
    return_focus: Option<gpui::FocusHandle>,
    focus: gpui::FocusHandle,
    pub(crate) active_tab: SettingsTab,
    pub(crate) scroll: ScrollHandle,
    pub(crate) idle_input: Entity<CreoInput>,
    pub(crate) model_input: Entity<CreoInput>,
    pub(crate) ui_font_filter: Entity<CreoInput>,
    pub(crate) mono_font_filter: Entity<CreoInput>,
    pub(crate) ui_font_scroll: ScrollHandle,
    pub(crate) mono_font_scroll: ScrollHandle,
    pub(crate) ui_font_picker_open: bool,
    pub(crate) mono_font_picker_open: bool,
    pub(crate) quick_pane_picker_open: bool,
    pub(crate) quick_pane_scroll: ScrollHandle,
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
        let ui_font_filter =
            cx.new(|cx| CreoInput::new("フォント名を検索（例: Gen Interface, Hiragino）…", cx));
        let mono_font_filter =
            cx.new(|cx| CreoInput::new("等幅フォントを検索（例: UDEV Gothic, Menlo）…", cx));
        cx.observe(&ui_font_filter, |_, _, cx| cx.notify()).detach();
        cx.observe(&mono_font_filter, |_, _, cx| cx.notify())
            .detach();
        Self {
            return_focus: None,
            focus: cx.focus_handle(),
            active_tab: SettingsTab::default(),
            scroll: ScrollHandle::new(),
            idle_input,
            model_input,
            ui_font_filter,
            mono_font_filter,
            ui_font_scroll: ScrollHandle::new(),
            mono_font_scroll: ScrollHandle::new(),
            ui_font_picker_open: false,
            mono_font_picker_open: false,
            quick_pane_picker_open: false,
            quick_pane_scroll: ScrollHandle::new(),
            checking_update: false,
            optimistic_new_pane: None,
            latest_new_pane_seq: 0,
            confirm_daemon_restart: false,
            idle_input_error: None,
            synced_idle_value: None,
            synced_model_value: None,
        }
    }

    pub(crate) fn select_tab(&mut self, next: SettingsTab) -> bool {
        if !switch_settings_tab(&mut self.active_tab, next) {
            return false;
        }
        self.confirm_daemon_restart = false;
        self.quick_pane_picker_open = false;
        self.scroll.scroll_to_item(0);
        true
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

fn is_auth_state_connected(state: &str) -> bool {
    matches!(state, "valid" | "credentialed")
}

pub(super) fn auth_status_pill(
    in_flight: Option<&str>,
    target: &str,
    state: &str,
) -> (&'static str, CreoPillVariant) {
    if in_flight == Some(target) {
        ("連携手続き中…", CreoPillVariant::Info)
    } else {
        match state {
            "valid" | "credentialed" => ("連携中", CreoPillVariant::Success),
            "expired" => ("再連携が必要", CreoPillVariant::Warning),
            "none" | "anonymous" => ("未連携", CreoPillVariant::Neutral),
            _ => ("確認中…", CreoPillVariant::Neutral),
        }
    }
}

fn auth_btn_label(in_flight: Option<&str>, target: &str, state: &str) -> &'static str {
    if in_flight == Some(target) {
        "キャンセル"
    } else {
        match state {
            "valid" | "credentialed" => "解除",
            "expired" => "再連携",
            _ => "連携する",
        }
    }
}

fn auth_btn_variant(in_flight: Option<&str>, target: &str, state: &str) -> CreoButtonVariant {
    if in_flight == Some(target) || is_auth_state_connected(state) {
        CreoButtonVariant::Secondary
    } else {
        CreoButtonVariant::Primary
    }
}

impl SettingsPanelState {
    pub(crate) fn is_open(&self) -> bool {
        self.return_focus.is_some()
    }
}

impl VpShell {
    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_panel.is_open() {
            return;
        }
        self.close_lane_switcher(window, cx);
        self.chat_ui.new_pane_menu_open = false;
        self.board_ui.hide_webview();
        self.lane_hud.dismiss_now();
        self.settings_panel.return_focus = Some(
            window
                .focused(cx)
                .unwrap_or_else(|| self.focus_handle.clone()),
        );
        window.focus(&self.settings_panel.focus, cx);
        self.fetch_daemon_settings(cx);
        cx.notify();
    }

    pub(crate) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = &mut self.settings_panel;
        if let Some(previous) = panel.return_focus.take() {
            panel.confirm_daemon_restart = false;
            panel.quick_pane_picker_open = false;
            panel.ui_font_picker_open = false;
            panel.mono_font_picker_open = false;
            window.focus(&previous, cx);
            cx.notify();
        }
    }
}

pub(crate) fn render_settings_overlay(
    shell: &mut VpShell,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme_for_window(window);
    if !shell.settings_panel.focus.contains_focused(window, cx) {
        window.focus(&shell.settings_panel.focus, cx);
    }
    let panel = render_settings_panel(shell, window, cx);
    let card = div()
        .id("settings-center")
        .occlude()
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .w(gpui::relative(0.92))
        .max_w(logical_px(720.))
        .h(gpui::relative(0.88))
        .max_h(logical_px(760.))
        .rounded(logical_px(tokens::RADIUS_M))
        .overflow_hidden()
        .shadow_lg()
        .border_1()
        .border_color(to_rgba(theme.surface_border))
        .child(
            creo_ui_gpui::CreoEdgeShell::new()
                .id("settings-shell")
                .center(panel),
        );
    div()
        .id("settings-scrim")
        .role(Role::Dialog)
        .aria_label("設定")
        .track_focus(&shell.settings_panel.focus)
        .tab_group()
        .key_context("Settings")
        .absolute()
        .inset_0()
        .occlude()
        .bg(gpui::rgba(0x00000070))
        .flex()
        .items_center()
        .justify_center()
        .on_key_down(cx.listener(|shell, ev: &gpui::KeyDownEvent, win, cx| {
            if ev.keystroke.key == "escape" {
                cx.stop_propagation();
                let panel = &mut shell.settings_panel;
                if panel.ui_font_picker_open
                    || panel.mono_font_picker_open
                    || panel.quick_pane_picker_open
                {
                    panel.ui_font_picker_open = false;
                    panel.mono_font_picker_open = false;
                    panel.quick_pane_picker_open = false;
                    cx.notify();
                } else {
                    shell.close_settings(win, cx);
                }
            }
        }))
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(|shell, _, win, cx| shell.close_settings(win, cx)),
        )
        .child(card)
        .into_any_element()
}

fn render_settings_panel(
    shell: &mut VpShell,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme_for_window(window);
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

    let active_tab = shell.settings_panel.active_tab;
    let cards: Vec<AnyElement> = active_tab
        .sections()
        .iter()
        .map(|section| match section {
            SettingsSection::ShortcutHints => render_shortcut_hints_card(shell, &theme, cx),
            SettingsSection::UserChatIcon => render_user_chat_icon_card(shell, &theme, cx),
            SettingsSection::Theme => render_theme_card(shell, &theme, cx),
            SettingsSection::Typography => render_typography_card(shell, &theme, cx),
            SettingsSection::DefaultRepoFolder => {
                render_default_repo_folder_card(&theme, &snap, cx)
            }
            SettingsSection::DefaultLaneAgent => {
                render_default_lane_agent_card(shell, &theme, &snap, cx)
            }
            SettingsSection::NewPaneMatrix => render_new_pane_matrix_card(shell, &theme, &snap, cx),
            SettingsSection::CreoAuth => render_auth_card(shell, &theme, cx),
            SettingsSection::RuntimeMaintenance => render_runtime_card(shell, &theme, &snap, cx),
        })
        .collect();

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
                        .child("設定"),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    CreoButton::new("settings-sync", "Sync")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.fetch_daemon_settings(cx);
                        })),
                )
                .child(
                    CreoButton::new("settings-close", "閉じる")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _, win, cx| shell.close_settings(win, cx))),
                ),
        );

    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let focus_ring = to_rgba(theme.focus_ring_color);
    let transparent = to_rgba(theme.surface_surface).alpha(0.0);
    let mut tab_strip = div()
        .id("settings-category-tabs")
        .role(Role::TabList)
        .aria_label("Settings Categories")
        .w_full()
        .p(logical_px(2.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_row()
        .items_center()
        .gap(logical_px(2.0));

    for tab in SettingsTab::ALL {
        let selected = tab == active_tab;
        let tab_idx = tab.index();
        let (bg, border, fg, weight) = if selected {
            (
                to_rgba(theme.brand_primary_subtle),
                to_rgba(theme.brand_primary),
                readable_brand_text(&theme, theme.brand_primary_subtle),
                gpui::FontWeight::SEMIBOLD,
            )
        } else {
            (
                transparent,
                transparent,
                to_rgba(theme.text_secondary),
                gpui::FontWeight::MEDIUM,
            )
        };
        tab_strip = tab_strip.child(
            div()
                .id(tab.element_id())
                .role(Role::Tab)
                .aria_label(tab.label())
                .focusable()
                .tab_stop(true)
                .cursor_pointer()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .py(logical_px(4.0))
                .px(logical_px(4.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(bg)
                .border_1()
                .border_color(border)
                .flex()
                .items_center()
                .justify_center()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .line_height(logical_px(14.0))
                .font_weight(weight)
                .text_color(fg)
                .hover(move |s| if selected { s } else { s.bg(hover_bg) })
                .focus_visible(move |s| s.border_color(focus_ring))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    let next = SettingsTab::from_index(tab_idx);
                    if shell.settings_panel.select_tab(next) {
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .max_w_full()
                        .min_w_0()
                        .whitespace_nowrap()
                        .truncate()
                        .child(tab.label()),
                ),
        );
    }

    let tab_bar = div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .child(tab_strip);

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
        .child(tab_bar)
        .child(scroll_list)
        .into_any_element()
}

fn render_shortcut_hints_card(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let enabled = shell.ui.settings.show_shortcut_hints_enabled();
    let desc = shortcut_hints_description(cfg!(target_os = "macos"));
    section_card(theme, "UI 表示")
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(2.0))
                .child(render_xs_switch(
                    "settings-show-shortcut-hints",
                    enabled,
                    Some(SharedString::from("ショートカット表記を表示")),
                    SharedString::from("ショートカット表記を表示"),
                    false,
                    theme,
                    cx.listener(|shell, next, _win, cx| {
                        shell.set_show_shortcut_hints(*next, cx);
                    }),
                ))
                .child(
                    div()
                        .text_size(logical_px(10.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(desc)),
                ),
        )
        .into_any_element()
}

/// Chat ユーザーアイコン選択タイルの一辺（px）。
const USER_CHAT_ICON_TILE_PX: f32 = 32.0;

fn render_user_chat_icon_card(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let current = shell.ui.settings.user_chat_icon();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let mut buttons = div().flex().flex_wrap().gap(logical_px(tokens::SPACING_XS));
    for icon in UserChatIcon::ALL {
        let selected = icon == current;
        // 選択中は Chat ヘッダーのバッジと同じブランド色トーンにして、見たままを選べるようにする
        let (bg, border, fg) = if selected {
            (
                to_rgba(theme.brand_primary_subtle),
                to_rgba(theme.brand_primary),
                readable_brand_text(theme, theme.brand_primary_subtle),
            )
        } else {
            (
                to_rgba(theme.surface_bg_subtle),
                to_rgba(theme.surface_border),
                to_rgba(theme.text_secondary),
            )
        };
        let mut tile = div()
            .id(SharedString::from(format!(
                "settings-user-chat-icon-{}",
                icon.slug()
            )))
            .role(Role::Button)
            .aria_label(SharedString::from(icon.label()))
            .aria_toggled(if selected {
                Toggled::True
            } else {
                Toggled::False
            })
            .cursor_pointer()
            .size(logical_px(USER_CHAT_ICON_TILE_PX))
            .rounded(logical_px(tokens::RADIUS_S))
            .border_1()
            .border_color(border)
            .bg(bg)
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.set_user_chat_icon(icon, cx);
            }))
            .child(
                user_chat_icon(icon)
                    .size(CreoIconSize::Custom(logical_px(16.0)))
                    .color(fg),
            );
        if !selected {
            tile = tile.hover(move |s| s.bg(hover_bg));
        }
        buttons = buttons.child(tile);
    }
    section_card(theme, "Chat ユーザーアイコン")
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
                .child(buttons)
                .child(
                    div()
                        .text_size(logical_px(10.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(format!(
                            "Chat の自分の発言に出すアイコン（{}）",
                            current.label()
                        ))),
                ),
        )
        .into_any_element()
}

fn render_theme_card(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let default_id = shell.ui.settings.default_theme_id();
    let window_id = shell.effective_window_theme_id(cx);
    let caption = theme_card_caption(default_id, window_id);
    let mut theme_buttons = div().flex().flex_wrap().gap(logical_px(tokens::SPACING_XS));
    for id in CreoThemeId::ALL {
        let is_default = id == default_id;
        theme_buttons = theme_buttons.child(
            CreoButton::new(
                SharedString::from(format!("settings-theme-{}", id.as_str())),
                SharedString::from(id.as_str()),
            )
            .variant(CreoButtonVariant::Secondary)
            .size(CreoButtonSize::S)
            .selected(is_default)
            .on_click(cx.listener(move |shell, _ev, win, cx| {
                shell.set_default_theme(id, win, cx);
            })),
        );
    }
    section_card(theme, "Theme (Creo Design System)")
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
                .child(theme_buttons)
                .child(
                    div()
                        .text_size(logical_px(10.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(caption)),
                ),
        )
        .into_any_element()
}

fn render_default_repo_folder_card(
    theme: &creo_ui_gpui::CreoTheme,
    snap: &crate::generated::sidebar_ipc::SettingsResult,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let repo_root_display = snap
        .default_repo_root
        .as_deref()
        .or(snap.resolved_repo_root.as_deref())
        .unwrap_or("—")
        .to_string();
    section_card(theme, "Default Repo Folder")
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
        .into_any_element()
}

fn render_auth_card(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let act = &shell.ui.sidebar_state.activity;
    let in_flight = act.auth_in_flight.as_deref();
    let hub_state = act
        .auth_targets
        .get("hub")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(act.hub_auth.as_str());
    let hub_valid = is_auth_state_connected(hub_state);
    let creo_state = act
        .auth_targets
        .get("creo")
        .map(String::as_str)
        .unwrap_or("");
    let creo_valid = is_auth_state_connected(creo_state);
    let hub_ipc = auth_action_ipc(in_flight, "hub", hub_valid);
    let creo_ipc = auth_action_ipc(in_flight, "creo", creo_valid);
    let (hub_pill_label, hub_pill_variant) = auth_status_pill(in_flight, "hub", hub_state);
    let (creo_pill_label, creo_pill_variant) = auth_status_pill(in_flight, "creo", creo_state);
    section_card(theme, "サービス連携")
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
                                .child("Chronista Hub"),
                        )
                        .child(
                            CreoPill::new(hub_pill_label)
                                .variant(hub_pill_variant)
                                .size(CreoPillSize::S),
                        ),
                )
                .child(
                    CreoButton::new(
                        "settings-auth-hub",
                        auth_btn_label(in_flight, "hub", hub_state),
                    )
                    .variant(auth_btn_variant(in_flight, "hub", hub_state))
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.send_sidebar_ipc(&hub_ipc);
                        cx.notify();
                    })),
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
                                .child("Creo Memories"),
                        )
                        .child(
                            CreoPill::new(creo_pill_label)
                                .variant(creo_pill_variant)
                                .size(CreoPillSize::S),
                        ),
                )
                .child(
                    CreoButton::new(
                        "settings-auth-creo",
                        auth_btn_label(in_flight, "creo", creo_state),
                    )
                    .variant(auth_btn_variant(in_flight, "creo", creo_state))
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.send_sidebar_ipc(&creo_ipc);
                        cx.notify();
                    })),
                ),
        )
        .into_any_element()
}

fn render_default_lane_agent_card(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    snap: &crate::generated::sidebar_ipc::SettingsResult,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let mut agent_card = section_card(theme, "Default Lane Agent & Model");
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
    agent_card.into_any_element()
}

fn render_new_pane_matrix_card(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    snap: &crate::generated::sidebar_ipc::SettingsResult,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let mut matrix_card = section_card(
        theme,
        &format!("エンジンの表示と {QUICK_SHORTCUT_LABEL} ショートカット"),
    );
    if !snap.daemon_reachable {
        matrix_card = matrix_card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("daemon 未接続"),
        );
    } else if let Some(matrix) = active_matrix(shell, snap.new_pane.as_ref()) {
        let help = div()
            .w_full()
            .min_w_0()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_secondary))
            .child(concat!(
                "＋メニューと使用率の一覧は、この順に並びます。",
                "Chat と Console を両方オフにすると、画面下部とメニューバーの使用率表示からも外れます。"
            ));
        matrix_card = matrix_card.child(help).child(render_new_pane_matrix(
            &matrix,
            shell.ui.sidebar_state.engine_usage.as_ref(),
            shell.settings_panel.quick_pane_picker_open,
            &shell.settings_panel.quick_pane_scroll,
            theme,
            cx,
        ));
    } else {
        matrix_card = matrix_card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("この daemon は未対応、または未取得です（Sync で再取得）"),
        );
    }
    matrix_card.into_any_element()
}

fn render_runtime_card(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    snap: &crate::generated::sidebar_ipc::SettingsResult,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let act = &shell.ui.sidebar_state.activity;
    let mut runtime_card = section_card(theme, "Runtime & Maintenance");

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
            .child(render_xs_switch(
                "settings-developer-mode",
                snap.developer_mode,
                Some(SharedString::from("Developer Mode")),
                SharedString::from("Developer Mode"),
                dev_locked,
                theme,
                cx.listener(|shell, next, _win, cx| {
                    let msg = serde_json::json!({
                        "t": "settings:save",
                        "developer_mode": *next,
                    })
                    .to_string();
                    shell.send_sidebar_ipc(&msg);
                    cx.notify();
                }),
            ))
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

    runtime_card.into_any_element()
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

fn apply_preview_font<E: Styled>(mut el: E, family: Option<&str>, is_mono: bool) -> E {
    let platform = FontPlatform::current();
    let ts = el.text_style();
    ts.font_family = Some(match family {
        Some(fam) => SharedString::from(fam.to_owned()),
        None if is_mono => SharedString::new_static(platform.default_mono_family()),
        None => SharedString::new_static(GPUI_SYSTEM_UI_FONT_SENTINEL),
    });
    ts.font_fallbacks = Some(if is_mono {
        platform.mono_fallbacks()
    } else {
        platform.ui_fallbacks()
    });
    el
}

fn render_typography_card(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let ((effective_ui, ui_missing), (effective_mono, mono_missing)) =
        shell.resolved_font_settings();

    let ui_block = render_font_slot_block(
        shell,
        theme,
        FontSlotKind::Ui,
        shell.ui.settings.ui_font_family.as_deref(),
        effective_ui.as_ref(),
        ui_missing,
        cx,
    );
    let mono_block = render_font_slot_block(
        shell,
        theme,
        FontSlotKind::Mono,
        shell.ui.settings.mono_font_family.as_deref(),
        effective_mono.as_ref(),
        mono_missing,
        cx,
    );

    CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_S))
        })
        .child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_secondary))
                                .child("Typography (フォント)"),
                        )
                        .child(
                            div()
                                .text_size(logical_px(10.0))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(SharedString::from(format!(
                                    "{} 書体",
                                    shell.installed_fonts.len()
                                ))),
                        ),
                )
                .child(
                    CreoButton::new("settings-fonts-reload", "再読込")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, window, cx| {
                            shell.reload_system_fonts(window, cx);
                        })),
                ),
        )
        .child(ui_block)
        .child(
            div()
                .w_full()
                .pt(logical_px(tokens::SPACING_XS))
                .border_t_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .child(mono_block),
        )
        .into_any_element()
}

fn render_font_slot_block(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    kind: FontSlotKind,
    configured: Option<&str>,
    effective: Option<&SharedString>,
    missing: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let (id_prefix, label, preview_sample, picker_open, filter_input, scroll_handle, is_mono) =
        match kind {
            FontSlotKind::Ui => (
                "ui",
                "メイン UI フォント",
                "Aa あいう 0123 — Vantage Point",
                shell.settings_panel.ui_font_picker_open,
                shell.settings_panel.ui_font_filter.clone(),
                shell.settings_panel.ui_font_scroll.clone(),
                false,
            ),
            FontSlotKind::Mono => (
                "mono",
                "等幅フォント (Code / Console)",
                "fn main() { /* あいう 0123 */ }",
                shell.settings_panel.mono_font_picker_open,
                shell.settings_panel.mono_font_filter.clone(),
                shell.settings_panel.mono_font_scroll.clone(),
                true,
            ),
        };

    let status = describe_font_status(configured, effective, missing);
    let is_os_default = crate::settings::normalized_font_name(configured).is_none();

    let mut actions = div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoButton::new(
                SharedString::from(format!("settings-font-toggle-{id_prefix}")),
                if picker_open {
                    "閉じる"
                } else {
                    "変更…"
                },
            )
            .variant(if picker_open {
                CreoButtonVariant::Primary
            } else {
                CreoButtonVariant::Secondary
            })
            .size(CreoButtonSize::S)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                match kind {
                    FontSlotKind::Ui => {
                        let next = !shell.settings_panel.ui_font_picker_open;
                        shell.settings_panel.ui_font_picker_open = next;
                        if next {
                            shell.settings_panel.mono_font_picker_open = false;
                        }
                    }
                    FontSlotKind::Mono => {
                        let next = !shell.settings_panel.mono_font_picker_open;
                        shell.settings_panel.mono_font_picker_open = next;
                        if next {
                            shell.settings_panel.ui_font_picker_open = false;
                        }
                    }
                }
                cx.notify();
            })),
        );
    if status.show_reset {
        actions = actions.child(
            CreoButton::new(
                SharedString::from(format!("settings-font-reset-{id_prefix}")),
                "OS 標準に戻す",
            )
            .variant(CreoButtonVariant::Ghost)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(move |shell, _ev, _win, cx| match kind {
                FontSlotKind::Ui => shell.set_ui_font_family(None, cx),
                FontSlotKind::Mono => shell.set_mono_font_family(None, cx),
            })),
        );
    }

    let preview_box = apply_preview_font(
        div()
            .w_full()
            .px(logical_px(tokens::SPACING_XS))
            .py(logical_px(4.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(to_rgba(theme.surface_bg_subtle))
            .border_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_primary))
            .truncate()
            .child(preview_sample),
        effective.map(SharedString::as_ref),
        is_mono,
    );

    let mut block = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_primary))
                .child(label),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .max_w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
                .child(
                    CreoPill::new(SharedString::from(status.pill_text))
                        .variant(status.variant)
                        .size(CreoPillSize::S),
                ),
        )
        .child(preview_box)
        .child(actions);

    if picker_open {
        let query = filter_input.read(cx).text().to_string();
        let filtered = crate::settings::filter_font_names(&shell.installed_fonts, &query);
        let total_matches = filtered.len();
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        let active_bg = to_rgba(theme.brand_primary_subtle);
        let active_border = to_rgba(theme.brand_primary);
        let transparent = to_rgba(theme.surface_surface).alpha(0.0);

        let mut search_row = div()
            .w_full()
            .flex()
            .items_center()
            .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
            .child(div().flex_1().min_w_0().child(filter_input.clone()));
        if !query.is_empty() {
            let clear_input = filter_input.clone();
            search_row = search_row.child(
                CreoButton::new(
                    SharedString::from(format!("settings-font-clear-{id_prefix}")),
                    "✕",
                )
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(move |_ev, window, cx| {
                    clear_input.update(cx, |inp, cx| inp.set_text("", window, cx));
                }),
            );
        }

        let mut list = div()
            .id(SharedString::from(format!(
                "settings-font-list-{id_prefix}"
            )))
            .role(Role::List)
            .w_full()
            .max_h(logical_px(180.0))
            .overflow_y_scroll()
            .track_scroll(&scroll_handle)
            .rounded(logical_px(tokens::RADIUS_S))
            .border_1()
            .border_color(to_rgba(theme.surface_border))
            .bg(to_rgba(theme.surface_bg_subtle))
            .p(logical_px(tokens::LAYOUT_GAP_TIGHT))
            .flex()
            .flex_col()
            .gap(logical_px(2.0));

        // Always keep OS Default pinned at the top of the list.
        let default_row = div()
            .id(SharedString::from(format!(
                "settings-font-opt-{id_prefix}-os-default"
            )))
            .role(Role::Button)
            .cursor_pointer()
            .w_full()
            .px(logical_px(tokens::SPACING_XS))
            .py(logical_px(4.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(if is_os_default {
                active_bg
            } else {
                transparent
            })
            .border_1()
            .border_color(if is_os_default {
                active_border
            } else {
                transparent
            })
            .hover(move |s| s.bg(hover_bg))
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(tokens::SPACING_XS))
            .on_click(cx.listener(move |shell, _ev, _win, cx| match kind {
                FontSlotKind::Ui => shell.set_ui_font_family(None, cx),
                FontSlotKind::Mono => shell.set_mono_font_family(None, cx),
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .font_weight(if is_os_default {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(to_rgba(theme.text_primary))
                    .truncate()
                    .child("システム標準 (OS Default)"),
            )
            .child(apply_preview_font(
                div()
                    .flex_shrink_0()
                    .text_size(logical_px(10.5))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("Aa あ 01"),
                None,
                is_mono,
            ));
        list = list.child(default_row);

        if filtered.is_empty() {
            let empty_msg = if query.trim().is_empty() {
                "システムフォントが取得できませんでした（再読込をお試しください）"
            } else {
                "一致するフォントが見つかりません"
            };
            list = list.child(
                div()
                    .w_full()
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(tokens::SPACING_XS))
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(empty_msg),
            );
        } else {
            for (idx, font_name) in filtered
                .iter()
                .take(MAX_VISIBLE_FONT_CANDIDATES)
                .enumerate()
            {
                let is_selected = effective.is_some_and(|eff| eff.as_ref() == *font_name);
                let chosen = (*font_name).to_string();
                let row = div()
                    .id(SharedString::from(format!(
                        "settings-font-opt-{id_prefix}-{idx}"
                    )))
                    .role(Role::Button)
                    .cursor_pointer()
                    .w_full()
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(4.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(if is_selected { active_bg } else { transparent })
                    .border_1()
                    .border_color(if is_selected {
                        active_border
                    } else {
                        transparent
                    })
                    .hover(move |s| s.bg(hover_bg))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_XS))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| match kind {
                        FontSlotKind::Ui => shell.set_ui_font_family(Some(chosen.clone()), cx),
                        FontSlotKind::Mono => {
                            shell.set_mono_font_family(Some(chosen.clone()), cx);
                        }
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .font_weight(if is_selected {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(to_rgba(theme.text_primary))
                            .truncate()
                            .child(SharedString::from((*font_name).to_string())),
                    )
                    .child(apply_preview_font(
                        div()
                            .flex_shrink_0()
                            .text_size(logical_px(10.5))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child("Aa あ 01"),
                        Some(font_name),
                        is_mono,
                    ));
                list = list.child(row);
            }

            if total_matches > MAX_VISIBLE_FONT_CANDIDATES {
                let remaining = total_matches - MAX_VISIBLE_FONT_CANDIDATES;
                list = list.child(
                    div()
                        .w_full()
                        .px(logical_px(tokens::SPACING_XS))
                        .py(logical_px(4.0))
                        .text_size(logical_px(10.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(format!(
                            "他 {remaining} 件 — 検索で絞り込めます"
                        ))),
                );
            }
        }

        block = block.child(search_row).child(list);
    }

    block.into_any_element()
}

type SwitchChangeHandler = Rc<dyn Fn(&bool, &mut Window, &mut App) + 'static>;

/// Compact XS toggle switch (`24×14px`, thumb `10×10px`, inset `2px`) matching
/// `creo-ui-gpui`'s `CreoSwitch` theme colors, accessibility role, and keyboard handling.
fn render_xs_switch(
    id: impl Into<ElementId>,
    checked: bool,
    label: Option<SharedString>,
    aria_label: SharedString,
    disabled: bool,
    theme: &creo_ui_gpui::CreoTheme,
    on_change: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let (track_w, track_h, thumb_d, inset) = xs_switch_metrics();
    let focus_ring = to_rgba(theme.focus_ring_color);

    let (track_bg, track_border, thumb_bg) = if checked {
        (
            to_rgba(theme.brand_primary),
            to_rgba(theme.brand_primary),
            on_solid_fill(theme.brand_primary),
        )
    } else {
        (
            to_rgba(theme.surface_bg_emphasis),
            to_rgba(theme.surface_border),
            to_rgba(theme.text_secondary),
        )
    };

    let mut track = div()
        .flex()
        .items_center()
        .flex_shrink_0()
        .w(logical_px(track_w))
        .h(logical_px(track_h))
        .px(logical_px(inset))
        .rounded(logical_px(tokens::RADIUS_FULL))
        .bg(track_bg)
        .border_1()
        .border_color(track_border);

    track = if checked {
        track.justify_end()
    } else {
        track.justify_start()
    };

    track = track.child(
        div()
            .w(logical_px(thumb_d))
            .h(logical_px(thumb_d))
            .rounded(logical_px(tokens::RADIUS_FULL))
            .bg(thumb_bg),
    );

    let mut row = div()
        .id(id)
        .role(Role::Switch)
        .aria_label(aria_label)
        .aria_toggled(if checked {
            Toggled::True
        } else {
            Toggled::False
        })
        .flex()
        .items_center();

    if let Some(label_text) = label {
        row = row
            .w_full()
            .justify_between()
            .gap(logical_px(tokens::SPACING_S))
            .rounded(logical_px(tokens::RADIUS_XS))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_primary))
                    .child(label_text),
            );
    } else {
        row = row.rounded(logical_px(tokens::RADIUS_FULL));
    }

    row = row.child(track);

    if disabled {
        row = row.opacity(0.45).cursor(CursorStyle::Arrow);
    } else {
        let next = !checked;
        let handler: SwitchChangeHandler = Rc::new(on_change);
        let click_cb = handler.clone();
        row = row
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .focus_visible(move |s| s.border_2().border_color(focus_ring))
            .on_click(move |_ev, window, cx| {
                click_cb(&next, window, cx);
            })
            .on_key_down(move |ev, window, cx| {
                if matches!(ev.keystroke.key.as_str(), "space" | "enter") {
                    handler(&next, window, cx);
                }
            });
    }

    row.into_any_element()
}

fn matrix_usage_text(snapshot: Option<&crate::usage::UsageSnapshot>, engine: &str) -> String {
    let usage = snapshot.and_then(|s| s.engines.iter().find(|e| e.engine == engine));
    match usage.and_then(crate::usage::summary_window) {
        Some(w) => format!("{}%", w.used_pct.round() as i64),
        None if usage.is_some_and(|e| e.error.is_some()) => "取得失敗".into(),
        None => "—".into(),
    }
}

fn render_new_pane_matrix(
    matrix: &NewPaneMatrixState,
    usage: Option<&crate::usage::UsageSnapshot>,
    quick_picker_open: bool,
    quick_picker_scroll: &ScrollHandle,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let engines = matrix.ordered_engines();
    let total = engines.len();
    let (up_icon, down_icon) = matrix_reorder_icons();

    let usage_cell = |label: String| {
        div()
            .w(logical_px(68.))
            .flex_shrink_0()
            .flex()
            .justify_center()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_secondary))
            .child(SharedString::from(label))
    };
    let mut table = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .w_full()
                .min_w_0()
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
                        .gap(logical_px(MATRIX_SLOT_COL_GAP_PX))
                        .flex_shrink_0()
                        .child(usage_cell("使用率".into()))
                        .child(
                            div()
                                .w(logical_px(MATRIX_SLOT_COL_WIDTH_PX))
                                .flex()
                                .items_center()
                                .justify_center()
                                .whitespace_nowrap()
                                .text_size(logical_px(10.0))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child("Chat"),
                        )
                        .child(
                            div()
                                .w(logical_px(MATRIX_SLOT_COL_WIDTH_PX))
                                .flex()
                                .items_center()
                                .justify_center()
                                .whitespace_nowrap()
                                .text_size(logical_px(10.0))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child("Console"),
                        ),
                ),
        );

    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let focus_ring = to_rgba(theme.focus_ring_color);

    for (idx, engine) in engines.into_iter().enumerate() {
        let can_up = idx > 0;
        let can_down = idx + 1 < total;
        let label = engine_display_label(&engine).to_string();

        let up_engine = engine.clone();
        let down_engine = engine.clone();

        let mut up_btn = div()
            .id(SharedString::from(format!("np-up-{engine}")))
            .role(Role::Button)
            .aria_label(SharedString::from(format!("Move {label} up")))
            .flex_shrink_0()
            .w(logical_px(MATRIX_REORDER_BTN_W_PX))
            .h(logical_px(MATRIX_REORDER_BTN_H_PX))
            .rounded(logical_px(tokens::RADIUS_XS))
            .flex()
            .items_center()
            .justify_center()
            .child(
                CreoIcon::new(up_icon)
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
            .flex_shrink_0()
            .w(logical_px(MATRIX_REORDER_BTN_W_PX))
            .h(logical_px(MATRIX_REORDER_BTN_H_PX))
            .rounded(logical_px(tokens::RADIUS_XS))
            .flex()
            .items_center()
            .justify_center()
            .child(
                CreoIcon::new(down_icon)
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
                .min_w_0()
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
                        .gap(logical_px(MATRIX_REORDER_BTN_GAP_PX))
                        .child(up_btn)
                        .child(down_btn)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pl(logical_px(2.0))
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
                        .gap(logical_px(MATRIX_SLOT_COL_GAP_PX))
                        .flex_shrink_0()
                        .child(usage_cell(matrix_usage_text(usage, &engine)))
                        .child(chat_cell)
                        .child(console_cell),
                ),
        );
    }

    let quick_options = matrix.quick_select_options();
    let selected_quick_idx = matrix.selected_quick_option_index(&quick_options);
    let selected_quick_label = quick_options
        .get(selected_quick_idx)
        .map_or_else(|| "なし (無効)".to_string(), |(_, label)| label.clone());

    let trigger_border = if quick_picker_open {
        to_rgba(theme.brand_primary)
    } else {
        to_rgba(theme.surface_border)
    };
    let trigger_btn = div()
        .id("settings-quick-pane-select")
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "{QUICK_SHORTCUT_LABEL} ショートカット起動先: {selected_quick_label}"
        )))
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .flex_1()
        .min_w_0()
        .h(logical_px(22.0))
        .px(logical_px(6.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .bg(to_rgba(theme.surface_surface))
        .border_1()
        .border_color(trigger_border)
        .hover(move |s| s.bg(hover_bg))
        .focus_visible(move |s| s.border_2().border_color(focus_ring))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(4.0))
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.settings_panel.quick_pane_picker_open =
                !shell.settings_panel.quick_pane_picker_open;
            cx.notify();
        }))
        .on_key_down(cx.listener(|shell, ev: &gpui::KeyDownEvent, _win, cx| {
            match ev.keystroke.key.as_str() {
                "space" | "enter" => {
                    shell.settings_panel.quick_pane_picker_open =
                        !shell.settings_panel.quick_pane_picker_open;
                    cx.notify();
                }
                "escape" if shell.settings_panel.quick_pane_picker_open => {
                    shell.settings_panel.quick_pane_picker_open = false;
                    cx.notify();
                }
                _ => {}
            }
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_primary))
                .whitespace_nowrap()
                .truncate()
                .child(SharedString::from(selected_quick_label)),
        )
        .child(
            div().flex_shrink_0().child(
                CreoIcon::new(if quick_picker_open {
                    CreoIconName::ChevronUp
                } else {
                    CreoIconName::ChevronDown
                })
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_tertiary)),
            ),
        );

    let mut quick_block = div()
        .w_full()
        .min_w_0()
        .pt(logical_px(tokens::SPACING_XS))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .whitespace_nowrap()
                        .child(SharedString::from(format!("{QUICK_SHORTCUT_LABEL} 起動先"))),
                )
                .child(trigger_btn),
        );

    if quick_picker_open {
        let active_bg = to_rgba(theme.brand_primary_subtle);
        let active_border = to_rgba(theme.brand_primary);
        let active_fg = readable_brand_text(theme, theme.brand_primary_subtle);
        let transparent = to_rgba(theme.surface_surface).alpha(0.0);

        let mut list = div()
            .id("settings-quick-pane-options")
            .role(Role::List)
            .w_full()
            .min_w_0()
            .max_h(logical_px(180.0))
            .overflow_y_scroll()
            .track_scroll(quick_picker_scroll)
            .p(logical_px(tokens::LAYOUT_GAP_TIGHT))
            .rounded(logical_px(tokens::RADIUS_S))
            .bg(to_rgba(theme.surface_bg_subtle))
            .border_1()
            .border_color(to_rgba(theme.surface_border))
            .flex()
            .flex_col()
            .gap(logical_px(2.0));

        for (idx, (slot_opt, opt_label)) in quick_options.into_iter().enumerate() {
            let is_selected = idx == selected_quick_idx;
            let click_slot = slot_opt.clone();
            let key_slot = slot_opt;
            let (row_bg, row_border, row_fg, row_weight) = if is_selected {
                (
                    active_bg,
                    active_border,
                    active_fg,
                    gpui::FontWeight::SEMIBOLD,
                )
            } else {
                (
                    transparent,
                    transparent,
                    to_rgba(theme.text_primary),
                    gpui::FontWeight::NORMAL,
                )
            };

            let mut item = div()
                .id(SharedString::from(format!("settings-quick-pane-opt-{idx}")))
                .role(Role::Button)
                .aria_label(SharedString::from(opt_label.clone()))
                .focusable()
                .tab_stop(true)
                .cursor_pointer()
                .w_full()
                .min_w_0()
                .px(logical_px(tokens::SPACING_XS))
                .py(logical_px(3.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(row_bg)
                .border_1()
                .border_color(row_border)
                .hover(move |s| if is_selected { s } else { s.bg(hover_bg) })
                .focus_visible(move |s| s.border_2().border_color(focus_ring))
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.settings_panel.quick_pane_picker_open = false;
                    if let Some(cur) = current_matrix_live(shell)
                        && let Some((next_matrix, quick)) = cur.set_quick_slot(click_slot.clone())
                    {
                        let seq = shell.settings_panel.next_new_pane_seq();
                        shell.settings_panel.optimistic_new_pane = Some(next_matrix);
                        let msg = build_quick_pane_ipc(seq, quick.as_ref());
                        shell.send_sidebar_ipc(&msg);
                    }
                    cx.notify();
                }))
                .on_key_down(
                    cx.listener(move |shell, ev: &gpui::KeyDownEvent, _win, cx| {
                        match ev.keystroke.key.as_str() {
                            "space" | "enter" => {
                                shell.settings_panel.quick_pane_picker_open = false;
                                if let Some(cur) = current_matrix_live(shell)
                                    && let Some((next_matrix, quick)) =
                                        cur.set_quick_slot(key_slot.clone())
                                {
                                    let seq = shell.settings_panel.next_new_pane_seq();
                                    shell.settings_panel.optimistic_new_pane = Some(next_matrix);
                                    let msg = build_quick_pane_ipc(seq, quick.as_ref());
                                    shell.send_sidebar_ipc(&msg);
                                }
                                cx.notify();
                            }
                            "escape" => {
                                shell.settings_panel.quick_pane_picker_open = false;
                                cx.notify();
                            }
                            _ => {}
                        }
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(row_weight)
                        .text_color(row_fg)
                        .whitespace_nowrap()
                        .truncate()
                        .child(SharedString::from(opt_label)),
                );

            if is_selected {
                item = item.child(
                    div().flex_shrink_0().child(
                        CreoIcon::new(CreoIconName::Check)
                            .size(CreoIconSize::Xs)
                            .color(row_fg),
                    ),
                );
            }

            list = list.child(item);
        }

        quick_block = quick_block.child(list);
    }

    table.child(quick_block).into_any_element()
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
            .w(logical_px(MATRIX_SLOT_COL_WIDTH_PX))
            .flex()
            .items_center()
            .justify_center()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_tertiary))
            .child("—")
            .into_any_element();
    }

    let shown = matrix.is_visible(engine, mode);
    let can_toggle = matrix.can_toggle_visibility(engine, mode);
    let toggle_engine = engine.to_string();
    let aria_label = SharedString::from(format!(
        "{} {}",
        engine_display_label(engine),
        mode_display_label(mode)
    ));

    div()
        .w(logical_px(MATRIX_SLOT_COL_WIDTH_PX))
        .flex()
        .items_center()
        .justify_center()
        .child(render_xs_switch(
            SharedString::from(format!("np-sw-{engine}-{mode}")),
            shown,
            None,
            aria_label,
            !can_toggle,
            theme,
            cx.listener(move |shell, _next, _win, cx| {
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
            }),
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_center_usage_uses_unfiltered_summary() {
        let snapshot: crate::usage::UsageSnapshot = serde_json::from_value(serde_json::json!({
            "engines":[
                {"engine":"muse","windows":[{"id":"day","label":"day","used_pct":71.6},{"id":"part","label":"part","scope":"model","used_pct":99.0}]},
                {"engine":"codex","error":"unavailable"}
            ]
        })).unwrap();
        assert_eq!(matrix_usage_text(Some(&snapshot), "muse"), "72%");
        assert_eq!(matrix_usage_text(Some(&snapshot), "codex"), "取得失敗");
        assert_eq!(matrix_usage_text(Some(&snapshot), "shell"), "—");
        assert_eq!(matrix_usage_text(None, "claude"), "—");
    }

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
    fn quick_select_options_follow_ordered_engines_and_offer_shell_console_only() {
        let m = NewPaneMatrixState::from_json(&serde_json::json!({
            "order": ["agy", "claude", "shell"],
            "hidden": [],
            "quick": { "engine": "shell", "mode": "tui" },
            "slots": [
                { "engine": "claude", "mode": "gui" },
                { "engine": "claude", "mode": "tui" },
                { "engine": "agy", "mode": "gui" },
                { "engine": "agy", "mode": "tui" },
                { "engine": "shell", "mode": "tui" }
            ]
        }))
        .expect("parse matrix");

        let opts = m.quick_select_options();
        let labels: Vec<&str> = opts.iter().map(|(_, label)| label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "なし (無効)",
                "Antigravity · Chat",
                "Antigravity · Console",
                "Claude · Chat",
                "Claude · Console",
                "Shell · Console",
            ]
        );
        assert_eq!(opts[0].0, None);
        assert_eq!(
            opts[1].0,
            Some(PaneSlot {
                engine: "agy".into(),
                mode: "gui".into(),
            })
        );
        assert_eq!(
            opts[5].0,
            Some(PaneSlot {
                engine: "shell".into(),
                mode: "tui".into(),
            })
        );
        assert_eq!(m.selected_quick_option_index(&opts), 5);
    }

    #[test]
    fn quick_select_options_preserves_unknown_quick_slot_without_breaking_selection() {
        let m = NewPaneMatrixState::from_json(&serde_json::json!({
            "order": ["claude", "shell"],
            "hidden": [],
            "quick": { "engine": "muse", "mode": "gui" },
            "slots": [
                { "engine": "claude", "mode": "gui" },
                { "engine": "shell", "mode": "tui" }
            ]
        }))
        .expect("parse matrix");

        let opts = m.quick_select_options();
        assert_eq!(opts.len(), 4);
        assert_eq!(opts[3].1, "Muse · Chat (未提供)");
        assert_eq!(m.selected_quick_option_index(&opts), 3);

        // Switching away from unknown slot to None or an offered slot succeeds.
        let (cleared, quick) = m.set_quick_slot(None).expect("clear unknown quick");
        assert!(quick.is_none());
        let opts_after = cleared.quick_select_options();
        assert_eq!(opts_after.len(), 3);
        assert_eq!(cleared.selected_quick_option_index(&opts_after), 0);
    }

    #[test]
    fn matrix_set_quick_slot_switches_noops_rejects_unoffered_and_serializes_none() {
        let m = sample_matrix();
        let opts = m.quick_select_options();
        assert_eq!(m.selected_quick_option_index(&opts), 4);

        // Selecting the already active slot is a no-op (no redundant IPC).
        assert!(
            m.set_quick_slot(Some(PaneSlot {
                engine: "shell".into(),
                mode: "tui".into(),
            }))
            .is_none()
        );

        // Selecting None clears it and serializes the "none" sentinel.
        let (cleared, quick) = m.set_quick_slot(None).expect("clear quick");
        assert!(quick.is_none());
        assert_eq!(cleared.selected_quick_option_index(&opts), 0);
        assert!(cleared.set_quick_slot(None).is_none());
        let ipc: serde_json::Value =
            serde_json::from_str(&build_quick_pane_ipc(1, quick.as_ref())).unwrap();
        assert_eq!(ipc["quick_pane"], "none");

        // Selecting an offered slot sets it and serializes the slot object.
        let claude_chat = PaneSlot {
            engine: "claude".into(),
            mode: "gui".into(),
        };
        let (set, quick2) = cleared
            .set_quick_slot(Some(claude_chat.clone()))
            .expect("set claude/gui");
        assert_eq!(set.quick, Some(claude_chat));
        assert_eq!(set.selected_quick_option_index(&opts), 1);
        let ipc2: serde_json::Value =
            serde_json::from_str(&build_quick_pane_ipc(2, quick2.as_ref())).unwrap();
        assert_eq!(
            ipc2["quick_pane"],
            serde_json::json!({ "engine": "claude", "mode": "gui" })
        );

        // Unoffered slot is rejected.
        assert!(
            set.set_quick_slot(Some(PaneSlot {
                engine: "shell".into(),
                mode: "gui".into(),
            }))
            .is_none()
        );
    }

    #[test]
    fn xs_switch_metrics_and_matrix_reorder_icons_match_compact_spec() {
        let (track_w, track_h, thumb_d, inset) = xs_switch_metrics();
        assert_eq!((track_w, track_h, thumb_d, inset), (24.0, 14.0, 10.0, 2.0));
        assert!(track_w > track_h && track_h == thumb_d + inset * 2.0);
        assert_eq!(
            matrix_reorder_icons(),
            (CreoIconName::ArrowUp, CreoIconName::ArrowDown)
        );

        // At SIDEBAR_WIDTH_MIN (200px) -> ~165px inner card width, ensure >= 55px stays for engine labels.
        assert!(MATRIX_SLOT_COL_WIDTH_PX >= track_w + 8.0);
        let right_cols_w = MATRIX_SLOT_COL_WIDTH_PX * 2.0 + MATRIX_SLOT_COL_GAP_PX;
        let left_controls_w = MATRIX_REORDER_BTN_W_PX * 2.0
            + MATRIX_REORDER_BTN_GAP_PX * 2.0
            + 2.0
            + tokens::SPACING_XS;
        let remaining_engine_w = 165.0 - right_cols_w - left_controls_w;
        assert!(
            remaining_engine_w >= 55.0,
            "expected >=55px for engine label at 200px sidebar, got {remaining_engine_w}px"
        );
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

    #[test]
    fn font_status_display_handles_default_installed_and_missing_states() {
        let os_default = describe_font_status(None, None, false);
        assert_eq!(os_default.pill_text, "システム標準 (OS Default)");
        assert_eq!(os_default.variant, CreoPillVariant::Neutral);
        assert!(!os_default.show_reset);

        let eff = SharedString::from("UDEV Gothic NF");
        let installed = describe_font_status(Some("udev gothic nf"), Some(&eff), false);
        assert_eq!(installed.pill_text, "UDEV Gothic NF");
        assert_eq!(installed.variant, CreoPillVariant::Brand);
        assert!(installed.show_reset);

        let missing = describe_font_status(Some("Removed Font"), None, true);
        assert_eq!(missing.pill_text, "Removed Font (未検出・OS 標準で代替中)");
        assert_eq!(missing.variant, CreoPillVariant::Warning);
        assert!(missing.show_reset);
    }

    #[test]
    fn settings_tab_defaults_to_display_and_round_trips_index_and_labels() {
        assert_eq!(SettingsTab::default(), SettingsTab::Display);
        assert_eq!(
            SettingsTab::ALL,
            [
                SettingsTab::Display,
                SettingsTab::Workspace,
                SettingsTab::System,
            ]
        );
        assert_eq!(
            SettingsTab::ALL.map(SettingsTab::label),
            ["表示", "動作", "システム"]
        );
        assert_eq!(
            SettingsTab::ALL.map(SettingsTab::element_id),
            [
                "settings-tab-display",
                "settings-tab-workspace",
                "settings-tab-system",
            ]
        );

        for (idx, tab) in SettingsTab::ALL.iter().enumerate() {
            assert_eq!(tab.index(), idx);
            assert_eq!(SettingsTab::from_index(idx), *tab);
        }
        assert_eq!(SettingsTab::from_index(99), SettingsTab::Display);
    }

    #[test]
    fn settings_tabs_partition_all_sections_without_overlap() {
        assert_eq!(
            SettingsTab::Display.sections(),
            &[
                SettingsSection::ShortcutHints,
                SettingsSection::UserChatIcon,
                SettingsSection::Theme,
                SettingsSection::Typography,
            ]
        );
        assert_eq!(
            SettingsTab::Workspace.sections(),
            &[
                SettingsSection::DefaultRepoFolder,
                SettingsSection::DefaultLaneAgent,
                SettingsSection::NewPaneMatrix,
            ]
        );
        assert_eq!(
            SettingsTab::System.sections(),
            &[
                SettingsSection::CreoAuth,
                SettingsSection::RuntimeMaintenance,
            ]
        );

        let mut seen = HashSet::new();
        for tab in SettingsTab::ALL {
            for section in tab.sections() {
                assert!(
                    seen.insert(*section),
                    "section {section:?} appeared in more than one tab"
                );
            }
        }
        assert_eq!(seen.len(), 9);
    }

    #[test]
    fn settings_tab_switch_changes_single_active_tab() {
        let mut active = SettingsTab::default();
        assert_eq!(active, SettingsTab::Display);
        assert!(!switch_settings_tab(&mut active, SettingsTab::Display));
        assert_eq!(active, SettingsTab::Display);

        assert!(switch_settings_tab(&mut active, SettingsTab::Workspace));
        assert_eq!(active, SettingsTab::Workspace);

        assert!(switch_settings_tab(&mut active, SettingsTab::System));
        assert_eq!(active, SettingsTab::System);
        assert!(!switch_settings_tab(&mut active, SettingsTab::System));
    }

    #[test]
    fn shortcut_hints_description_follows_platform_modifier() {
        let mac = shortcut_hints_description(true);
        assert!(mac.contains("⌘K"));
        assert!(!mac.contains("Ctrl+K"));

        let other = shortcut_hints_description(false);
        assert!(other.contains("Ctrl+K"));
        assert!(!other.contains("⌘K"));
    }

    #[test]
    fn service_integration_pill_and_button_cover_all_states_without_raw_strings() {
        // in_flight takes precedence over any state (even valid)
        for state in ["", "none", "anonymous", "expired", "valid", "credentialed"] {
            assert_eq!(
                auth_status_pill(Some("hub"), "hub", state),
                ("連携手続き中…", CreoPillVariant::Info)
            );
            assert_eq!(auth_btn_label(Some("hub"), "hub", state), "キャンセル");
            assert_eq!(
                auth_btn_variant(Some("hub"), "hub", state),
                CreoButtonVariant::Secondary
            );
        }

        // Another target in_flight must not affect this target
        assert_eq!(
            auth_status_pill(Some("creo"), "hub", "valid"),
            ("連携中", CreoPillVariant::Success)
        );
        assert_eq!(auth_btn_label(Some("creo"), "hub", "valid"), "解除");

        // Connected states ("valid" | "credentialed")
        for state in ["valid", "credentialed"] {
            assert!(is_auth_state_connected(state));
            assert_eq!(
                auth_status_pill(None, "hub", state),
                ("連携中", CreoPillVariant::Success)
            );
            assert_eq!(auth_btn_label(None, "hub", state), "解除");
            assert_eq!(
                auth_btn_variant(None, "hub", state),
                CreoButtonVariant::Secondary
            );
        }

        // Expired state triggers re-link (not logout)
        assert!(!is_auth_state_connected("expired"));
        assert_eq!(
            auth_status_pill(None, "creo", "expired"),
            ("再連携が必要", CreoPillVariant::Warning)
        );
        assert_eq!(auth_btn_label(None, "creo", "expired"), "再連携");
        assert_eq!(
            auth_btn_variant(None, "creo", "expired"),
            CreoButtonVariant::Primary
        );
        let expired_ipc: serde_json::Value = serde_json::from_str(&auth_action_ipc(
            None,
            "creo",
            is_auth_state_connected("expired"),
        ))
        .unwrap();
        assert_eq!(
            expired_ipc,
            serde_json::json!({"t": "auth:login", "target": "creo"})
        );

        // Unlinked states ("none" | "anonymous")
        for state in ["none", "anonymous"] {
            assert!(!is_auth_state_connected(state));
            assert_eq!(
                auth_status_pill(None, "hub", state),
                ("未連携", CreoPillVariant::Neutral)
            );
            assert_eq!(auth_btn_label(None, "hub", state), "連携する");
            assert_eq!(
                auth_btn_variant(None, "hub", state),
                CreoButtonVariant::Primary
            );
        }

        // Empty or unknown state falls back cleanly without exposing raw string
        for state in ["", "unexpected_raw_state"] {
            assert!(!is_auth_state_connected(state));
            let (label, variant) = auth_status_pill(None, "hub", state);
            assert_eq!((label, variant), ("確認中…", CreoPillVariant::Neutral));
            assert_ne!(label, state);
            assert_eq!(auth_btn_label(None, "hub", state), "連携する");
            assert_eq!(
                auth_btn_variant(None, "hub", state),
                CreoButtonVariant::Primary
            );
        }
    }

    // Memory: mem_1Ci5DPcraNqsGro5LcckCt
    #[test]
    fn theme_card_caption_reflects_whether_window_matches_default() {
        let same = theme_card_caption(CreoThemeId::MintDark, CreoThemeId::MintDark);
        assert!(same.contains("新規ウィンドウの既定テーマ"));
        assert!(!same.contains("表示中"));

        let overridden = theme_card_caption(CreoThemeId::MintDark, CreoThemeId::SoraDark);
        assert!(overridden.contains("新規ウィンドウの既定テーマ"));
        assert!(overridden.contains("sora-dark"));
    }
}
