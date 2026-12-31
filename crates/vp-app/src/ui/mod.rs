//! Native GPUI root shell (`VpShell`) and modular Wave 2-ready panel views.

pub mod actions_panel;
mod activity;
pub mod agent_skills;
pub mod ambient_path;
pub mod board_kanban;
pub mod board_pane;
pub mod bokka_bot;
pub mod bokka_chat;
pub mod bokka_companion;
pub mod bokka_lab;
pub mod bokka_models;
pub mod bokka_recall;
pub mod buffer;
pub mod code_highlight;
pub mod devices_panel;
pub mod editor_host;
mod engine_profiles_card;
pub mod lane_hud;
pub mod lane_rack;
pub mod lane_switcher;
pub mod lanes_atlases;
pub mod lanes_layers;
pub mod lanes_panel;
pub mod lanes_search;
pub mod lanes_tree;
pub mod lrail;
pub mod midi_navigation;
pub mod observation;
pub mod repo_icon;
pub mod repo_icon_luau;
pub(crate) mod rpeek_host;
pub mod rrail;
pub mod rrail_chains;
pub mod rrail_inspector;
pub mod rrail_subagents;
pub mod session_title_edit;
pub mod settings_panel;
pub mod status_strip;
pub mod titlebar;
pub mod workspace;
pub mod workspace_panes;
pub mod world_center;
pub mod world_panel;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoEdgeShell, CreoInspectableExt, CreoPill, CreoPillSize, CreoPillVariant,
    CreoSpatialExt, CreoSurface, CreoTextarea, CreoThemeGlobal, CreoWindowThemeExt, DeckDirection,
    PeekAxis, SurfaceElevation, SurfacePadding, TextareaSubmitMode, deck_direction, logical_px,
    to_rgba, tokens,
};
use gpui::{
    AnyElement, App, AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyBinding, Menu, MenuItem, ParentElement, Render,
    ScrollHandle, SharedString, Styled, Window, WindowBounds, actions, div,
};

use crate::app::boot::WindowRuntime;
use crate::app::midi_target::MidiTarget;
use crate::app::persist::WindowMetrics;
use crate::app::state::UiState;
use crate::app::{DispatchOutcome, dispatch_routed_event, dispatch_window_event, on_window};
use crate::event_proxy::{RoutedEvent, WindowId};
use crate::events::AppEvent;
use crate::session_state::SidebarForm;

/// セッション／Lane タイトルを描く全サーフェス共通の太さ。
/// 日本語タイトルは SEMIBOLD / BOLD だと字面が重くなるため、レギュラーで統一する。
/// 階層差（セクション見出し・Selected カード / PAUSED 行の Repo 見出し・Atlas グループ名・`#n` バッジ）は
/// 別の太さで保つので、ここには含めない。
pub(crate) const SESSION_TITLE_FONT_WEIGHT: gpui::FontWeight = gpui::FontWeight::NORMAL;

static NEXT_CHAT_REQ_ID: AtomicU64 = AtomicU64::new(1);

const DEFAULT_SIDEBAR_WIDTH_PX: f32 = editor_host::DEFAULT_SIDEBAR_WIDTH_PX;

actions!(
    vp_shell,
    [
        Quit,
        ToggleSidebar,
        ToggleRrail,
        FocusPrevRrailTool,
        FocusNextRrailTool,
        ToggleRrailPrs,
        ToggleRrailCode,
        ToggleRrailSkills,
        ToggleRrailSubagents,
        ToggleRrailChains,
        ToggleRrailLogs,
        ToggleRrailInspector,
        ToggleRrailPlugins,
        ToggleBoard,
        OpenInTerminal,
        ToggleLaneSummary,
        QuickNewPane,
        PromoteFocusedSessionToLead,
        ToggleLaneSwitcher,
        OpenSectionLanes,
        OpenSectionWorld,
        OpenSectionActions,
        OpenSectionDevices,
        OpenSectionSettings,
        SwitcherUp,
        SwitcherDown,
        SwitcherConfirm,
        SwitcherCancel,
        SelectPin1,
        SelectPin2,
        SelectPin3,
        SelectPin4,
        SelectPin5,
        SelectPin6,
        SelectPin7,
        SelectPin8,
        AssignPin1,
        AssignPin2,
        AssignPin3,
        AssignPin4,
        AssignPin5,
        AssignPin6,
        AssignPin7,
        AssignPin8,
    ]
);

const SHELL_KEY_CONTEXT: &str = "VpShell";
const NOT_TERMINAL_PANE_CONTEXT: &str = "!TerminalPane";
const NOT_LANE_SWITCHER_CONTEXT: &str = "!LaneSwitcher";

#[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
fn is_jis_keyboard_layout(layout_id: &str, layout_name: &str) -> bool {
    let matches_jis = |s: &str| {
        let lower = s.to_ascii_lowercase();
        lower.contains("jis")
            || lower.contains("japanese")
            || lower.contains("kotoeri")
            || lower.contains("atok")
            || lower.contains("kana")
            || s.contains("日本語")
    };
    matches_jis(layout_id) || matches_jis(layout_name)
}

#[cfg(test)]
const MAC_ALL_SHIFTED_DIGIT_KEYS: [&str; 11] = [
    "cmd-!", "cmd-@", "cmd-\"", "cmd-#", "cmd-$", "cmd-%", "cmd-^", "cmd-&", "cmd-'", "cmd-*",
    "cmd-(",
];

#[cfg(test)]
fn mac_shifted_assign_keys(layout_id: &str, layout_name: &str) -> [&'static str; 8] {
    if is_jis_keyboard_layout(layout_id, layout_name) {
        [
            "cmd-!", "cmd-\"", "cmd-#", "cmd-$", "cmd-%", "cmd-&", "cmd-'", "cmd-(",
        ]
    } else {
        [
            "cmd-!", "cmd-@", "cmd-#", "cmd-$", "cmd-%", "cmd-^", "cmd-&", "cmd-*",
        ]
    }
}

#[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
const LINUX_ALL_SHIFTED_DIGIT_KEYS: [&str; 11] = [
    "ctrl-!", "ctrl-@", "ctrl-\"", "ctrl-#", "ctrl-$", "ctrl-%", "ctrl-^", "ctrl-&", "ctrl-'",
    "ctrl-*", "ctrl-(",
];

#[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
fn linux_shifted_assign_keys(layout_id: &str, layout_name: &str) -> [&'static str; 8] {
    if is_jis_keyboard_layout(layout_id, layout_name) {
        [
            "ctrl-!", "ctrl-\"", "ctrl-#", "ctrl-$", "ctrl-%", "ctrl-&", "ctrl-'", "ctrl-(",
        ]
    } else {
        [
            "ctrl-!", "ctrl-@", "ctrl-#", "ctrl-$", "ctrl-%", "ctrl-^", "ctrl-&", "ctrl-*",
        ]
    }
}

/// Build the sequence of `KeyBinding`s that cleanly replaces any previous US/JIS shifted-digit
/// bindings: first disables all 11 candidate shifted symbols with `gpui::NoAction` (suppressing
/// stale bindings from the previous layout under GPUI's descending-index resolution), then binds
/// the 8 symbols for the active layout to `AssignPin1..8`.
#[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
fn shifted_pin_rebind_bindings(
    all_keys: &[&'static str; 11],
    active_keys: [&'static str; 8],
) -> Vec<KeyBinding> {
    let mut bindings = Vec::with_capacity(all_keys.len() + active_keys.len());
    for &key in all_keys {
        bindings.push(KeyBinding::new(key, gpui::NoAction, None));
    }
    bindings.extend([
        KeyBinding::new(active_keys[0], AssignPin1, None),
        KeyBinding::new(active_keys[1], AssignPin2, None),
        KeyBinding::new(active_keys[2], AssignPin3, None),
        KeyBinding::new(active_keys[3], AssignPin4, None),
        KeyBinding::new(active_keys[4], AssignPin5, None),
        KeyBinding::new(active_keys[5], AssignPin6, None),
        KeyBinding::new(active_keys[6], AssignPin7, None),
        KeyBinding::new(active_keys[7], AssignPin8, None),
    ]);
    bindings
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn rebind_shifted_pin_keys(cx: &mut App, is_jis: bool) {
    let active = if is_jis {
        linux_shifted_assign_keys("jis", "")
    } else {
        linux_shifted_assign_keys("us", "")
    };
    cx.bind_keys(shifted_pin_rebind_bindings(
        &LINUX_ALL_SHIFTED_DIGIT_KEYS,
        active,
    ));
}

/// `⌘K` の overlay（`"LaneSwitcher"`）と、Lanes サイドバーのインライン検索欄（`"LanesSearch"`）のキー割り当て。
/// `cx.init_creo_ui()` の後に登録する。`"enter"` は context 自身と `"<context> > CreoInput"` の両方に
/// 割り当て、`CreoInput` の深さでも `SwitcherConfirm` が `creo_input::Submit` より先に当たるようにする
/// （確定は 1 経路だけで、文字の編集と変換中のガードはそのまま）。
fn switcher_context_keybindings() -> Vec<KeyBinding> {
    [
        (
            lane_switcher::LANE_SWITCHER_KEY_CONTEXT,
            "LaneSwitcher > CreoInput",
        ),
        (
            lanes_search::LANES_SEARCH_KEY_CONTEXT,
            "LanesSearch > CreoInput",
        ),
    ]
    .into_iter()
    .flat_map(|(ctx, input_ctx)| {
        [
            KeyBinding::new("up", SwitcherUp, Some(ctx)),
            KeyBinding::new("ctrl-p", SwitcherUp, Some(ctx)),
            KeyBinding::new("down", SwitcherDown, Some(ctx)),
            KeyBinding::new("ctrl-n", SwitcherDown, Some(ctx)),
            KeyBinding::new("enter", SwitcherConfirm, Some(ctx)),
            KeyBinding::new("enter", SwitcherConfirm, Some(input_ctx)),
            KeyBinding::new("escape", SwitcherCancel, Some(ctx)),
        ]
    })
    .collect()
}

fn section_keybindings(is_macos: bool) -> Vec<KeyBinding> {
    let settings_ctx = if is_macos {
        None
    } else {
        Some(NOT_TERMINAL_PANE_CONTEXT)
    };
    let mut bindings = vec![
        KeyBinding::new(
            lrail::section_shortcut_keystroke(NavSection::Lanes, is_macos),
            OpenSectionLanes,
            None,
        ),
        KeyBinding::new(
            lrail::section_shortcut_keystroke(NavSection::World, is_macos),
            OpenSectionWorld,
            None,
        ),
        KeyBinding::new(
            lrail::section_shortcut_keystroke(NavSection::Actions, is_macos),
            OpenSectionActions,
            None,
        ),
        KeyBinding::new(
            lrail::section_shortcut_keystroke(NavSection::Devices, is_macos),
            OpenSectionDevices,
            None,
        ),
        KeyBinding::new(
            lrail::section_shortcut_keystroke(NavSection::Settings, is_macos),
            OpenSectionSettings,
            settings_ctx,
        ),
    ];
    if !is_macos {
        // GPUI's Windows/Linux backends convert shifted punctuation (`Shift+,` -> `<` on US/JIS)
        // and clear `modifiers.shift`, so bind both `ctrl-shift-,` and the emitted `ctrl-<`.
        bindings.push(KeyBinding::new("ctrl-shift-,", OpenSectionSettings, None));
        bindings.push(KeyBinding::new("ctrl-<", OpenSectionSettings, None));
    }
    bindings
}

/// R-Peek の出しっぱなしツール間のフォーカス巡回。表示は `rrail::rrail_cycle_shortcut_hint`。
/// macOS は `⌥⌘[` / `⌥⌘]`（`⌘[` / `⌘]` の Sidebar / R-Peek 開閉の隣）。Windows / Linux は
/// `Ctrl+Alt+PageUp` / `Ctrl+Alt+PageDown` で、Terminal には渡す（`Ctrl+Alt` は AltGr を兼ねる配列があり、
/// `[` / `]` だと AltGr での文字入力を奪うため、文字を生まないキーにする）。
fn rrail_focus_keybindings(is_macos: bool) -> Vec<KeyBinding> {
    if is_macos {
        vec![
            KeyBinding::new("alt-cmd-[", FocusPrevRrailTool, None),
            KeyBinding::new("alt-cmd-]", FocusNextRrailTool, None),
        ]
    } else {
        vec![
            KeyBinding::new(
                "ctrl-alt-pageup",
                FocusPrevRrailTool,
                Some(NOT_TERMINAL_PANE_CONTEXT),
            ),
            KeyBinding::new(
                "ctrl-alt-pagedown",
                FocusNextRrailTool,
                Some(NOT_TERMINAL_PANE_CONTEXT),
            ),
        ]
    }
}

/// R-Peek の各タブのショートカット。鍵は `RrailTab::shortcut_keystroke` が正本。
/// Windows / Linux は Terminal に渡す。
fn rrail_tab_keybindings(is_macos: bool) -> Vec<KeyBinding> {
    use rrail::RrailTab;
    let ctx = (!is_macos).then_some(NOT_TERMINAL_PANE_CONTEXT);
    RrailTab::ALL
        .into_iter()
        .map(|tab| {
            let key = tab.shortcut_keystroke(is_macos);
            match tab {
                RrailTab::Prs => KeyBinding::new(key, ToggleRrailPrs, ctx),
                RrailTab::Code => KeyBinding::new(key, ToggleRrailCode, ctx),
                RrailTab::Skills => KeyBinding::new(key, ToggleRrailSkills, ctx),
                RrailTab::Subagents => KeyBinding::new(key, ToggleRrailSubagents, ctx),
                RrailTab::Chains => KeyBinding::new(key, ToggleRrailChains, ctx),
                RrailTab::Logs => KeyBinding::new(key, ToggleRrailLogs, ctx),
                RrailTab::Inspector => KeyBinding::new(key, ToggleRrailInspector, ctx),
                RrailTab::Plugins => KeyBinding::new(key, ToggleRrailPlugins, ctx),
            }
        })
        .collect()
}

/// Center 右上ヘッダの Board / Open in Terminal / Lane Summary のショートカット。
/// 鍵と案内の文字は `workspace::HeaderShortcut` が正本（ヘッダの表示とずれない）。
/// 非 macOS の新設 2 つは TerminalPane 内では奪わない（`ctrl-shift-b` は既存どおりどこでも効く）。
fn header_shortcut_keybindings(is_macos: bool) -> Vec<KeyBinding> {
    use workspace::HeaderShortcut;
    let new_ctx = if is_macos {
        None
    } else {
        Some(NOT_TERMINAL_PANE_CONTEXT)
    };
    vec![
        KeyBinding::new(HeaderShortcut::Board.keystroke(is_macos), ToggleBoard, None),
        KeyBinding::new(
            HeaderShortcut::Terminal.keystroke(is_macos),
            OpenInTerminal,
            new_ctx,
        ),
        KeyBinding::new(
            HeaderShortcut::LaneSummary.keystroke(is_macos),
            ToggleLaneSummary,
            new_ctx,
        ),
    ]
}

fn promote_lead_keybindings(is_macos: bool) -> Vec<KeyBinding> {
    vec![KeyBinding::new(
        workspace::promote_lead_shortcut_keystroke(is_macos),
        PromoteFocusedSessionToLead,
        Some(NOT_LANE_SWITCHER_CONTEXT),
    )]
}

/// Register top-level GPUI keyboard shortcuts (`Cmd+Q`, `Cmd+[`, `Cmd+]`, `Cmd+Shift+B/T/O`, `Cmd+D`,
/// `Cmd+Shift+P`, `Cmd+K` / `Cmd+S`, `Option+Cmd+P/E/S/A/C/L/I/U`, `Cmd+Shift+L/M/A/D`, `Cmd+,`, `Cmd+1..8`, `Ctrl+Cmd+1..8`)
/// and native macOS menus.
pub fn bind_shell_keys(cx: &mut App) {
    #[cfg(target_os = "macos")]
    {
        // Use `ctrl-cmd-1..8` on macOS to avoid collisions with system/app `⇧⌘` shortcuts
        // (and eliminate US/JIS shifted-digit character translation).
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-[", ToggleSidebar, None),
            KeyBinding::new("cmd-]", ToggleRrail, None),
            KeyBinding::new("cmd-d", QuickNewPane, None),
            KeyBinding::new("cmd-k", ToggleLaneSwitcher, None),
            KeyBinding::new("cmd-s", ToggleLaneSwitcher, None),
            KeyBinding::new("cmd-1", SelectPin1, None),
            KeyBinding::new("cmd-2", SelectPin2, None),
            KeyBinding::new("cmd-3", SelectPin3, None),
            KeyBinding::new("cmd-4", SelectPin4, None),
            KeyBinding::new("cmd-5", SelectPin5, None),
            KeyBinding::new("cmd-6", SelectPin6, None),
            KeyBinding::new("cmd-7", SelectPin7, None),
            KeyBinding::new("cmd-8", SelectPin8, None),
            KeyBinding::new("ctrl-cmd-1", AssignPin1, None),
            KeyBinding::new("ctrl-cmd-2", AssignPin2, None),
            KeyBinding::new("ctrl-cmd-3", AssignPin3, None),
            KeyBinding::new("ctrl-cmd-4", AssignPin4, None),
            KeyBinding::new("ctrl-cmd-5", AssignPin5, None),
            KeyBinding::new("ctrl-cmd-6", AssignPin6, None),
            KeyBinding::new("ctrl-cmd-7", AssignPin7, None),
            KeyBinding::new("ctrl-cmd-8", AssignPin8, None),
        ]);
    }
    // On Windows, `KeyBinding::load(..., cx)` runs `WindowsKeyboardMapper::map_key_equivalent`,
    // automatically mapping `ctrl-shift-1..8` to the active layout's shifted digit symbols while
    // preserving display modifiers and preventing `Ctrl+Shift+2/6` from leaking to `TerminalPane`.
    #[cfg(target_os = "windows")]
    {
        let load_pin = |key: &str, action: Box<dyn gpui::Action>| {
            KeyBinding::load(key, action, None, false, None, cx)
                .expect("valid Windows pin keybinding")
        };
        let bindings = vec![
            KeyBinding::new("ctrl-q", Quit, Some(NOT_TERMINAL_PANE_CONTEXT)),
            KeyBinding::new("ctrl-[", ToggleSidebar, Some(NOT_TERMINAL_PANE_CONTEXT)),
            KeyBinding::new("ctrl-]", ToggleRrail, Some(NOT_TERMINAL_PANE_CONTEXT)),
            KeyBinding::new("ctrl-d", QuickNewPane, Some(NOT_TERMINAL_PANE_CONTEXT)),
            KeyBinding::new("ctrl-shift-d", QuickNewPane, None),
            KeyBinding::new(
                "ctrl-k",
                ToggleLaneSwitcher,
                Some(NOT_TERMINAL_PANE_CONTEXT),
            ),
            KeyBinding::new("ctrl-shift-k", ToggleLaneSwitcher, None),
            KeyBinding::new(
                "ctrl-s",
                ToggleLaneSwitcher,
                Some(NOT_TERMINAL_PANE_CONTEXT),
            ),
            KeyBinding::new("ctrl-shift-s", ToggleLaneSwitcher, None),
            load_pin("ctrl-1", Box::new(SelectPin1)),
            load_pin("ctrl-2", Box::new(SelectPin2)),
            load_pin("ctrl-3", Box::new(SelectPin3)),
            load_pin("ctrl-4", Box::new(SelectPin4)),
            load_pin("ctrl-5", Box::new(SelectPin5)),
            load_pin("ctrl-6", Box::new(SelectPin6)),
            load_pin("ctrl-7", Box::new(SelectPin7)),
            load_pin("ctrl-8", Box::new(SelectPin8)),
            load_pin("ctrl-shift-1", Box::new(AssignPin1)),
            load_pin("ctrl-shift-2", Box::new(AssignPin2)),
            load_pin("ctrl-shift-3", Box::new(AssignPin3)),
            load_pin("ctrl-shift-4", Box::new(AssignPin4)),
            load_pin("ctrl-shift-5", Box::new(AssignPin5)),
            load_pin("ctrl-shift-6", Box::new(AssignPin6)),
            load_pin("ctrl-shift-7", Box::new(AssignPin7)),
            load_pin("ctrl-shift-8", Box::new(AssignPin8)),
            load_pin("ctrl-shift-,", Box::new(OpenSectionSettings)),
        ];
        cx.bind_keys(bindings);
    }
    // On Linux / other Unix, bind both `ctrl-shift-1..8` and the layout-resolved shifted symbols
    // emitted by GPUI's Linux backend for shifted digit keys, refreshing on layout switches.
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        cx.bind_keys([
            KeyBinding::new("ctrl-q", Quit, Some(NOT_TERMINAL_PANE_CONTEXT)),
            KeyBinding::new("ctrl-[", ToggleSidebar, Some(NOT_TERMINAL_PANE_CONTEXT)),
            KeyBinding::new("ctrl-]", ToggleRrail, Some(NOT_TERMINAL_PANE_CONTEXT)),
            KeyBinding::new("ctrl-d", QuickNewPane, Some(NOT_TERMINAL_PANE_CONTEXT)),
            KeyBinding::new("ctrl-shift-d", QuickNewPane, None),
            KeyBinding::new(
                "ctrl-k",
                ToggleLaneSwitcher,
                Some(NOT_TERMINAL_PANE_CONTEXT),
            ),
            KeyBinding::new("ctrl-shift-k", ToggleLaneSwitcher, None),
            KeyBinding::new(
                "ctrl-s",
                ToggleLaneSwitcher,
                Some(NOT_TERMINAL_PANE_CONTEXT),
            ),
            KeyBinding::new("ctrl-shift-s", ToggleLaneSwitcher, None),
            KeyBinding::new("ctrl-1", SelectPin1, None),
            KeyBinding::new("ctrl-2", SelectPin2, None),
            KeyBinding::new("ctrl-3", SelectPin3, None),
            KeyBinding::new("ctrl-4", SelectPin4, None),
            KeyBinding::new("ctrl-5", SelectPin5, None),
            KeyBinding::new("ctrl-6", SelectPin6, None),
            KeyBinding::new("ctrl-7", SelectPin7, None),
            KeyBinding::new("ctrl-8", SelectPin8, None),
            KeyBinding::new("ctrl-shift-1", AssignPin1, None),
            KeyBinding::new("ctrl-shift-2", AssignPin2, None),
            KeyBinding::new("ctrl-shift-3", AssignPin3, None),
            KeyBinding::new("ctrl-shift-4", AssignPin4, None),
            KeyBinding::new("ctrl-shift-5", AssignPin5, None),
            KeyBinding::new("ctrl-shift-6", AssignPin6, None),
            KeyBinding::new("ctrl-shift-7", AssignPin7, None),
            KeyBinding::new("ctrl-shift-8", AssignPin8, None),
        ]);
        let initial_is_jis = {
            let layout = cx.keyboard_layout();
            is_jis_keyboard_layout(layout.id(), layout.name())
        };
        rebind_shifted_pin_keys(cx, initial_is_jis);
        let last_is_jis = std::cell::Cell::new(initial_is_jis);
        cx.on_keyboard_layout_change(move |cx| {
            let next_is_jis = {
                let layout = cx.keyboard_layout();
                is_jis_keyboard_layout(layout.id(), layout.name())
            };
            if last_is_jis.get() != next_is_jis {
                last_is_jis.set(next_is_jis);
                rebind_shifted_pin_keys(cx, next_is_jis);
            }
        })
        .detach();
    }

    cx.bind_keys(header_shortcut_keybindings(cfg!(target_os = "macos")));
    cx.bind_keys(section_keybindings(cfg!(target_os = "macos")));
    cx.bind_keys(promote_lead_keybindings(cfg!(target_os = "macos")));
    cx.bind_keys(rrail_focus_keybindings(cfg!(target_os = "macos")));
    cx.bind_keys(rrail_tab_keybindings(cfg!(target_os = "macos")));
    cx.bind_keys(switcher_context_keybindings());
    buffer::bind_rich_text_keys(cx);

    cx.set_menus(vec![
        Menu {
            name: "Vantage Point".into(),
            items: vec![
                MenuItem::action("Settings…", OpenSectionSettings),
                MenuItem::separator(),
                MenuItem::action("Quit Vantage Point", Quit),
            ],
            disabled: false,
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Toggle Sidebar", ToggleSidebar),
                MenuItem::action("Toggle Right Panel", ToggleRrail),
                MenuItem::action("Focus Previous Right Panel Tool", FocusPrevRrailTool),
                MenuItem::action("Focus Next Right Panel Tool", FocusNextRrailTool),
                MenuItem::action("Toggle Board", ToggleBoard),
                MenuItem::action("Open in Terminal", OpenInTerminal),
                MenuItem::action("Toggle Lane Summary", ToggleLaneSummary),
                MenuItem::action("New Quick Session", QuickNewPane),
                MenuItem::separator(),
                MenuItem::action("Open Lanes", OpenSectionLanes),
                MenuItem::action("Open Machine", OpenSectionWorld),
                MenuItem::action("Open Actions", OpenSectionActions),
                MenuItem::action("Open Devices", OpenSectionDevices),
            ],
            disabled: false,
        },
        Menu {
            name: "Lanes".into(),
            items: vec![
                MenuItem::action("Switch Lane…", ToggleLaneSwitcher),
                MenuItem::action("Promote Session to Lead", PromoteFocusedSessionToLead),
                MenuItem::separator(),
                MenuItem::action("Select Pin #1", SelectPin1),
                MenuItem::action("Select Pin #2", SelectPin2),
                MenuItem::action("Select Pin #3", SelectPin3),
                MenuItem::action("Select Pin #4", SelectPin4),
                MenuItem::action("Select Pin #5", SelectPin5),
                MenuItem::action("Select Pin #6", SelectPin6),
                MenuItem::action("Select Pin #7", SelectPin7),
                MenuItem::action("Select Pin #8", SelectPin8),
                MenuItem::separator(),
                MenuItem::action("Pin Current Lane to #1", AssignPin1),
                MenuItem::action("Pin Current Lane to #2", AssignPin2),
                MenuItem::action("Pin Current Lane to #3", AssignPin3),
                MenuItem::action("Pin Current Lane to #4", AssignPin4),
                MenuItem::action("Pin Current Lane to #5", AssignPin5),
                MenuItem::action("Pin Current Lane to #6", AssignPin6),
                MenuItem::action("Pin Current Lane to #7", AssignPin7),
                MenuItem::action("Pin Current Lane to #8", AssignPin8),
            ],
            disabled: false,
        },
    ]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NavSection {
    #[default]
    Lanes,
    World,
    Actions,
    Devices,
    Settings,
}

impl NavSection {
    #[must_use]
    pub(crate) const fn order(self) -> usize {
        match self {
            Self::Lanes => 0,
            Self::World => 1,
            Self::Actions => 2,
            Self::Devices => 3,
            Self::Settings => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SidebarMotionState {
    pub(crate) deck_direction: Option<DeckDirection>,
    pub(crate) deck_generation: u64,
    pub(crate) reveal_generation: u64,
}

impl SidebarMotionState {
    pub(crate) fn on_section_change(&mut self, prev: NavSection, next: NavSection) {
        if let Some(dir) = deck_direction(Some(prev.order()), next.order()) {
            self.deck_direction = Some(dir);
            self.deck_generation = self.deck_generation.wrapping_add(1);
        }
    }

    pub(crate) fn on_sidebar_visibility_change(&mut self, was_open: bool, now_open: bool) {
        if !now_open {
            self.deck_direction = None;
        } else if !was_open {
            self.deck_direction = None;
            self.reveal_generation = self.reveal_generation.wrapping_add(1);
        }
    }

    #[must_use]
    pub(crate) const fn should_animate_reveal(&self, reduced_motion: bool) -> bool {
        !reduced_motion && self.reveal_generation > 0
    }
}

pub struct VpShell {
    pub(crate) gpui_window_id: gpui::WindowId,
    pub(crate) runtime: WindowRuntime,
    pub(crate) ui: UiState,
    midi_target: MidiTarget<WindowId>,
    pub(crate) midi_nav: midi_navigation::MidiNavigationState,
    pub(crate) active_section: NavSection,
    pub(crate) sidebar_open: bool,
    pub(crate) sidebar_motion: SidebarMotionState,
    /// Chat ペイン（`(lane, session)`）ごとの timeline の ScrollHandle。並列表示で衝突させない。
    pub(crate) chat_scrolls: HashMap<crate::chat::view::ChatPaneKey, ScrollHandle>,
    /// Chat ペインごとの composer 入力欄。送信先は作成時に束縛した `(lane, session)`。
    pub(crate) chat_inputs: HashMap<crate::chat::view::ChatPaneKey, Entity<CreoTextarea>>,
    pub(crate) chat_ui: crate::chat::view::ChatUiState,
    /// Workspace の並列ペインのスプリッタをドラッグ中なら、その状態。
    pub(crate) pane_drag: Option<workspace_panes::PaneDragState>,
    /// lane ごとの UI の focus（表示中の pane の中でどれを強調・操作対象にするか）。クライアントが正本で、
    /// daemon へは片方向で伝える（daemon の snapshot で上書きしない）。
    pub(crate) ui_focused_session: HashMap<String, u32>,
    /// session 名のインライン編集中の状態（無ければ通常表示）。
    pub(crate) session_title_edit: Option<session_title_edit::SessionTitleEdit>,
    /// 並列ペイン領域の実寸（直前フレームの prepaint で測る）。ドラッグ量の正規化に使う。
    pub(crate) pane_area_bounds: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    pub(crate) terminal_views:
        HashMap<(String, u32), Entity<crate::terminal::view::TerminalSessionView>>,
    pub(crate) board_ui: board_pane::BoardUiState,
    pub(crate) observation_ui: observation::ObservationUi,
    pub(crate) rrail_ui: rrail::RrailUiState,
    pub(crate) editor_host: Entity<creo_ui_gpui::CreoEditorHost>,
    pub(crate) inspector_view: Entity<rrail_inspector::RrailInspectorView>,
    pub(crate) gear_shutdown_slot: rrail_inspector::SharedGearShutdownSlot,
    pub(crate) lanes_panel: lanes_panel::LanesPanelState,
    /// repo ごとの `.vp.kdl`（表示名・アイコン）のスロットル付きキャッシュ。描画（`&self`）から引くので RefCell。
    pub(crate) repo_icons: std::cell::RefCell<repo_icon::RepoIconCache>,
    pub(crate) lane_switcher: lane_switcher::LaneSwitcherState,
    pub(crate) lane_hud: lane_hud::LaneSwitchHudState,
    pub(crate) actions_panel: actions_panel::ActionsPanelState,
    pub(crate) devices_panel: devices_panel::DevicesPanelState,
    /// R-Peek Plugin Host（`vp-rpeek` v1）の発見結果・接続・開閉状態。
    pub(crate) rpeek_host: rpeek_host::RpeekHostState,
    pub(crate) settings_panel: settings_panel::SettingsPanelState,
    pub(crate) world_panel: world_panel::WorldPanelState,
    pub(crate) world_center: world_center::WorldCenterState,
    pub(crate) bokka_chat: bokka_chat::BokkaChatState,
    pub(crate) bokka_companions: bokka_companion::BokkaCompanionsState,
    pub(crate) bokka_lab: bokka_lab::BokkaLabState,
    pub(crate) bokka_models: bokka_models::BokkaModelsState,
    pub(crate) installed_fonts: Vec<String>,
    pub(crate) focus_handle: FocusHandle,
}

impl VpShell {
    pub(crate) fn new(
        runtime: WindowRuntime,
        ui: UiState,
        event_rx: async_channel::Receiver<RoutedEvent<AppEvent>>,
        gear_shutdown_slot: rrail_inspector::SharedGearShutdownSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let gpui_window_id = window.window_handle().window_id();
        let initial_window_theme = ui.persist.session.effective_theme_id(&ui.settings);
        window.set_creo_theme_id(initial_window_theme, cx);
        if window.is_window_active() || cx.windows().len() <= 1 {
            sync_focused_window_theme_fallback(gpui_window_id, cx);
        }

        let mut midi_target = MidiTarget::new();
        midi_target.focus(runtime.window_id);

        let sidebar_open = ui
            .persist
            .session
            .shell_layout()
            .is_none_or(|layout| layout.sidebar_form != SidebarForm::Slim);

        let right_open = ui
            .persist
            .session
            .shell_layout()
            .is_some_and(|layout| layout.right_sidebar_open);

        let initial_rrail_width = ui
            .persist
            .session
            .shell_layout()
            .and_then(|layout| layout.rrail_drawer_width)
            .map_or(rrail::RRAIL_DRAWER_WIDTH_PX, |w| w as f32);
        let mut initial_rrail_ui =
            rrail::RrailUiState::new_with_width(right_open, initial_rrail_width);
        // 起動時のアクティブタブに専用幅があれば、表示幅はそれから始める（ベース幅はそのまま）
        if let Some(w) = ui.settings.rrail_tab_width(initial_rrail_ui.active_tab) {
            initial_rrail_ui.drawer_width = w;
        }

        // GPUI 版には左サイドバーのドラッグリサイズが無い。旧 WebView 時代の session.json の
        // sidebar_width を読むと既定値が効かなくなるため、常に既定幅で初期化する。
        let editor_host =
            editor_host::init_vp_editor_host(DEFAULT_SIDEBAR_WIDTH_PX, initial_rrail_width, cx);
        let initial_active_lane = ui.sidebar_state.active_lane_address.clone();
        let inspector_slot = gear_shutdown_slot.clone();
        let inspector_rt = runtime.rt_handle.clone();
        let inspector_view = cx.new(move |_cx| {
            rrail_inspector::RrailInspectorView::new(
                inspector_slot,
                initial_active_lane.as_deref(),
                Some(inspector_rt),
            )
        });
        cx.observe(&inspector_view, |_shell, _, cx| {
            cx.notify();
        })
        .detach();
        cx.observe(&editor_host, |shell, host, cx| {
            let mode = host.read(cx).mode();
            let metrics = editor_host::metrics_from_core(host.read(cx).core());
            // Live Editor の値はベース幅（共通幅）。表示幅と比べるとタブ専用幅で上書きしてしまう。
            if shell.rrail_ui.drawer_resize_drag.is_none()
                && (metrics.rrail_drawer_width - shell.rrail_ui.base_drawer_width).abs() >= 0.5
            {
                shell.rrail_ui.base_drawer_width = metrics.rrail_drawer_width;
                // 専用幅の無いタブを表示中で、Transition 中でもないときだけ表示幅も追従させる
                let follows_base = shell
                    .ui
                    .settings
                    .rrail_tab_width(shell.rrail_ui.active_tab)
                    .is_none();
                if follows_base && shell.rrail_ui.width_transition.is_none() {
                    shell.rrail_ui.drawer_width = metrics.rrail_drawer_width;
                }
                shell.persist_rrail_layout();
            }
            if mode == creo_ui_gpui::EditorMode::On {
                let open = shell.rrail_ui.open;
                let tab = shell.rrail_ui.active_tab;
                let just_started = shell
                    .inspector_view
                    .update(cx, |view, cx| view.sync_lazy_hub(open, tab, mode, cx));
                shell.sync_inspector_external_targets(just_started, cx);
            }
            shell.sync_midi_feedback(cx);
            cx.notify();
        })
        .detach();
        let lanes_panel = lanes_panel::LanesPanelState::new(cx);
        let lane_switcher = lane_switcher::LaneSwitcherState::new(cx);
        cx.observe(&lane_switcher.query_input, |shell, input, cx| {
            let next_query = input.read(cx).text().to_string();
            if shell.lane_switcher.last_query != next_query {
                shell.lane_switcher.last_query = next_query;
                shell.lane_switcher.selected_index = 0;
                shell.lane_switcher.scroll.scroll_to_item(0);
                cx.notify();
            }
        })
        .detach();
        let actions_panel = actions_panel::ActionsPanelState::new(cx);
        cx.observe(&actions_panel.capture_input, |_, _, cx| cx.notify())
            .detach();
        let settings_panel = settings_panel::SettingsPanelState::new(cx);
        let bokka_chat = bokka_chat::BokkaChatState::new(cx);
        let bokka_companions = bokka_companion::BokkaCompanionsState::new(cx);
        let bokka_lab = bokka_lab::BokkaLabState::new(cx);
        let bokka_models = bokka_models::BokkaModelsState::new(cx);

        let focus_handle = cx.focus_handle();
        // Focus `VpShell` immediately on startup so top-level `on_action` handlers (`⌘1..8`,
        // `⌘Shift+1..8`, menu actions, etc.) receive dispatches from frame 1.
        window.focus(&focus_handle, cx);
        // Whenever a focused child (e.g. `+ Sub` `CreoInput` or a switched-away `TerminalSessionView`)
        // unmounts or blurs so the window's focus path becomes empty, restore focus to the closest
        // rendered ancestor (`VpShell` root) so shell shortcuts never fall back to `DispatchNodeId(0)`.
        cx.on_focus_lost(window, |shell, window, cx| {
            let target = window
                .focus_lost_restore_target(cx)
                .unwrap_or_else(|| shell.focus_handle.clone());
            window.focus(&target, cx);
        })
        .detach();

        // Persist logical window bounds (throttled inside `Persist`) on resize / move.
        cx.observe_window_bounds(window, |shell, window, _cx| {
            let metrics = capture_window_metrics(window);
            on_window::bounds_changed(&mut shell.ui, metrics);
        })
        .detach();

        // Sync OS window focus state for daemon active-lane, MIDI target ownership,
        // and global fallback theme used by panels without `&Window`.
        cx.observe_window_activation(window, |shell, window, cx| {
            let active = window.is_window_active();
            if active {
                sync_focused_window_theme_fallback(shell.gpui_window_id, cx);
                shell.midi_target.focus(shell.runtime.window_id);
                shell.midi_nav.invalidate_feedback();
                shell.sync_midi_feedback(cx);
                cx.notify();
            } else {
                shell.midi_nav.clear_held();
                shell.end_rrail_resize_drag(cx);
            }
            on_window::focused(&mut shell.ui, &shell.runtime, active);
        })
        .detach();

        // Save geometry + open=false and tear down any lazy child WebView when user closes the window.
        let close_weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            let metrics = capture_window_metrics(window);
            let _ = close_weak.update(cx, |shell, cx| {
                shell.shutdown_inspector_hardware(cx);
                shell.chat_ui.clear_media_assets(cx);
                shell.board_ui.clear_image_viewer(cx);
                shell.board_ui.teardown();
                shell.midi_target.close(shell.runtime.window_id);
                shell.midi_nav.clear_held();
                on_window::close_requested(&mut shell.ui, &shell.runtime, metrics);
            });
            true
        });

        // 0ms reactive event consumer: directly awaits `async_channel::Receiver` with zero polling.
        cx.spawn(async move |this, cx| {
            while let Ok(first) = event_rx.recv().await {
                let mut batch = vec![first];
                while let Ok(next) = event_rx.try_recv() {
                    batch.push(next);
                }
                let keep_going = this
                    .update(cx, |shell, cx| {
                        shell.handle_event_batch(batch, cx);
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        let mut board_ui = board_pane::BoardUiState::new(runtime.rt_handle.clone());
        board_ui.set_event_proxy(runtime.proxy.clone());
        let installed_fonts =
            crate::settings::sanitize_system_font_names(window.text_system().all_font_names());
        let (initial_ui_font, _) = crate::settings::resolve_effective_font(
            ui.settings.ui_font_family.as_deref(),
            &installed_fonts,
        );
        let (initial_mono_font, _) = crate::settings::resolve_effective_font(
            ui.settings.mono_font_family.as_deref(),
            &installed_fonts,
        );
        cx.set_creo_font_families(initial_ui_font, initial_mono_font);

        Self {
            gpui_window_id,
            runtime,
            ui,
            midi_target,
            midi_nav: midi_navigation::MidiNavigationState::default(),
            active_section: NavSection::Lanes,
            sidebar_open,
            sidebar_motion: SidebarMotionState::default(),
            chat_scrolls: HashMap::new(),
            chat_inputs: HashMap::new(),
            chat_ui: crate::chat::view::ChatUiState::default(),
            pane_drag: None,
            ui_focused_session: HashMap::new(),
            session_title_edit: None,
            pane_area_bounds: std::rc::Rc::new(std::cell::Cell::new(None)),
            terminal_views: HashMap::new(),
            board_ui,
            observation_ui: observation::ObservationUi::default(),
            rrail_ui: initial_rrail_ui,
            editor_host,
            inspector_view,
            gear_shutdown_slot,
            lanes_panel,
            repo_icons: std::cell::RefCell::default(),
            lane_switcher,
            lane_hud: lane_hud::LaneSwitchHudState::default(),
            actions_panel,
            devices_panel: devices_panel::DevicesPanelState::default(),
            // マニフェストは数個の小さな KDL なので起動時に同期で読む（接続は Plugins タブを開くまで始めない）
            rpeek_host: rpeek_host::RpeekHostState::new(rpeek_host::discovery::scan_default()),
            settings_panel,
            world_panel: world_panel::WorldPanelState::default(),
            world_center: world_center::WorldCenterState::default(),
            bokka_chat,
            bokka_companions,
            bokka_lab,
            bokka_models,
            installed_fonts,
            focus_handle,
        }
    }

    fn handle_event_batch(&mut self, batch: Vec<RoutedEvent<AppEvent>>, cx: &mut Context<Self>) {
        let mut should_quit = false;
        let mut follow_up_ipc: Vec<String> = Vec::new();
        let mut wire_unread_updates: Vec<(String, usize)> = Vec::new();
        // needs_you の「発生」を熱イベントにするため、batch の前の集合と、知っている lane を覚えておく
        let needs_you_before = crate::app::on_lanes::needs_you_lanes(
            &self.ui.sidebar_state,
            &self.ui.wire_unread_counts,
        );
        let known_lanes_before = crate::app::on_lanes::known_lane_addrs(&self.ui.sidebar_state);
        let mut saw_settings_fetched = false;
        let mut saw_activity_update = false;
        let mut saw_local_urls = false;
        let mut saw_lanes_changed = false;
        let mut saw_gears_event = false;
        let mut midi_device_events: Vec<serde_json::Value> = Vec::new();
        let mut touched_terminals: Vec<(String, u32)> = Vec::new();
        for routed in batch {
            match &routed.event {
                AppEvent::TerminalOutput { lane, session, .. } => {
                    let key = (lane.clone(), *session);
                    if !touched_terminals.contains(&key) {
                        touched_terminals.push(key);
                    }
                }
                AppEvent::MidiUseResult { payload } => {
                    self.devices_panel.on_midi_use_result(payload);
                }
                AppEvent::CanvasMessage { repo_path, message } => {
                    // 本文・並び・cursor が変わらない更新（Creo の参照・同期状態だけ）では、選択も
                    // 通知も残す（同期の失敗通知が、その失敗を記録した broadcast で消えないように）。
                    // dispatch は後なので、ここで見える snapshot は前回のもの。
                    if message.get("type").and_then(|v| v.as_str()) == Some("board_updated") {
                        let prev = board_pane::board_snapshot_for_message(
                            &self.ui.board_snapshots,
                            repo_path,
                            message,
                        );
                        if board_pane::board_update_changes_view(prev, message) {
                            self.board_ui.selected_item_by_lane.clear();
                            self.board_ui.notice = None;
                        }
                    }
                }
                AppEvent::BoardMutateFailed {
                    method,
                    item_id,
                    error,
                } => {
                    if let Some(id) = item_id {
                        board_pane::settle_creo_pending(
                            &mut self.board_ui.creo_pending,
                            method,
                            id,
                        );
                    }
                    self.board_ui.notice = Some(board_pane::board_failure_notice(method, error));
                }
                AppEvent::BoardMutateDone {
                    method,
                    item_id: Some(id),
                } => {
                    board_pane::settle_creo_pending(&mut self.board_ui.creo_pending, method, id);
                }
                AppEvent::BoardBrowserNavigated {
                    item_id,
                    epoch,
                    url,
                } => {
                    self.on_board_browser_navigated(item_id, *epoch, url);
                }
                AppEvent::BoardReadResult { .. } => {
                    self.board_ui.selected_item_by_lane.clear();
                }
                AppEvent::MidiPinsChanged(value) => {
                    // LED と再描画は batch の終わりの `sync_midi_feedback` / `cx.notify` が反映する
                    if self
                        .runtime
                        .midi_pins
                        .borrow_mut()
                        .apply_external(value.clone())
                    {
                        self.lanes_panel
                            .spatial
                            .borrow_mut()
                            .refresh_processings_order();
                    }
                }
                AppEvent::DeviceEvent { payload } => {
                    let kind = payload.get("kind").and_then(|v| v.as_str());
                    if kind == Some("gears") {
                        saw_gears_event = true;
                    }
                    if (routed.window_id.is_none() || self.runtime.proxy.accepts(routed.scope))
                        && matches!(
                            kind,
                            Some("script_action" | "control_event" | "device_disconnected")
                        )
                    {
                        midi_device_events.push(payload.clone());
                    }
                }
                AppEvent::WireHistoryResult { address, payload } => {
                    if let Some(unread) = self.lanes_panel.on_wire_history_result(address, payload)
                    {
                        wire_unread_updates.push((address.clone(), unread));
                    }
                }
                AppEvent::LocalUrlsResult(result) => {
                    follow_up_ipc.extend(self.lanes_panel.on_local_urls_result(result));
                    saw_local_urls = true;
                }
                AppEvent::ReposLoaded(_) => {
                    saw_lanes_changed = true;
                }
                AppEvent::LanesLoaded {
                    repo_path, lanes, ..
                } => {
                    saw_lanes_changed = true;
                    // dispatch の後では、消えた lane が一覧から引けない
                    for addr in crate::app::on_lanes::removed_lane_addrs(
                        &self.ui.sidebar_state,
                        repo_path,
                        lanes,
                    ) {
                        self.forget_chat_scroll(&addr);
                    }
                }
                AppEvent::SubCreateResult {
                    repo_path, error, ..
                } => {
                    self.lanes_panel
                        .on_sub_create_result(repo_path, error.as_deref(), None, cx);
                }
                AppEvent::UpdateCheckResult(_) => {
                    self.settings_panel.on_update_check_result();
                }
                AppEvent::SettingsDaemonFetched { .. } => {
                    saw_settings_fetched = true;
                }
                AppEvent::ActivityUpdate { .. } => {
                    saw_activity_update = true;
                }
                _ => {}
            }
            if dispatch_routed_event(routed, &mut self.ui, &self.runtime, &mut self.midi_target)
                == DispatchOutcome::Quit
            {
                should_quit = true;
            }
        }
        for (addr, unread) in wire_unread_updates {
            self.ui.wire_unread_counts.insert(addr, unread);
        }
        let needs_you_after = crate::app::on_lanes::needs_you_lanes(
            &self.ui.sidebar_state,
            &self.ui.wire_unread_counts,
        );
        for lane in crate::app::on_lanes::needs_you_onsets(
            &needs_you_before,
            &needs_you_after,
            &known_lanes_before,
        ) {
            crate::app::on_lanes::note_lane_heat(
                &mut self.ui,
                &lane,
                lanes_layers::HeatKind::NeedsYou,
            );
        }
        if saw_settings_fetched {
            let confirmed =
                crate::app::on_sidebar::confirmed_daemon_seq(self.ui.last_daemon_settings.as_ref());
            self.settings_panel.on_daemon_settings_fetched(confirmed);
        }
        if saw_activity_update {
            // Chains: 既存の 5 秒 tick に相乗りして runs dir の mtime だけを見る（design 98）
            self.chains_ground_check(cx);
            self.actions_panel.sync_from_daemon(
                &self.ui.sidebar_state.activity.actions_scope,
                self.ui.sidebar_state.activity.actions_rev,
                &self.ui.sidebar_state.activity.actions,
            );
        }
        for ipc_msg in follow_up_ipc {
            self.send_sidebar_ipc(&ipc_msg);
            if let Some(res) = self.ui.last_local_urls.clone() {
                let _ = self.lanes_panel.on_local_urls_result(&res);
            }
        }
        self.sync_inspector_review_targets(cx);
        if saw_local_urls || saw_lanes_changed {
            // Local URLs 変更の合図（`saw_local_urls`）または稼働中 lane 一覧の変化時は、`lane-local-urls.json`（単一 SSOT）を再同期する
            if saw_local_urls {
                let target_lane = self.lanes_panel.open_links_lane.clone();
                self.sync_inspector_external_targets_for_lane(
                    target_lane.is_none(),
                    target_lane.as_ref(),
                    cx,
                );
            } else {
                self.sync_inspector_external_targets(false, cx);
            }
        }
        if should_quit {
            self.shutdown_inspector_hardware(cx);
            self.chat_ui.clear_media_assets(cx);
            self.board_ui.clear_image_viewer(cx);
            self.board_ui.teardown();
            self.ui.persist.save();
            cx.quit();
            return;
        }
        // Dispatch MIDI navigation actions after `dispatch_routed_event` so `sidebar_state` is up to date.
        for payload in midi_device_events {
            self.handle_midi_device_event(&payload, cx);
        }
        // Drain OSC 52 clipboard writes queued by live terminal output.
        for clip_text in self.ui.pending_clipboard_writes.drain(..) {
            cx.write_to_clipboard(ClipboardItem::new_string(clip_text));
        }
        // Prune GPUI terminal entities whose underlying emulator was removed or replaced.
        self.terminal_views.retain(|k, view| {
            self.ui
                .terminal_emulators
                .get(k)
                .is_some_and(|emu| view.read(cx).shares_emulator(emu))
        });
        for key in touched_terminals {
            if let Some(view) = self.terminal_views.get(&key) {
                view.update(cx, |_, cx| cx.notify());
            }
        }
        if saw_lanes_changed || saw_activity_update {
            self.reconcile_section_lanes_after_load(cx);
        }
        self.flush_pending_followups();
        self.sync_rrail_subscriptions();
        self.sync_inspector_active_lane(cx);
        self.ensure_active_board_loaded();
        self.reconcile_lane_rack_fold();
        self.sync_midi_feedback(cx);
        // HostSlot `vp.midi_navigation`（R-Peek Plugins）も Devices と同じ LNX snapshot を描くので取り直す
        if saw_gears_event
            && (self.active_section == NavSection::Devices
                || self.rrail_ui.expanded(rrail::RrailTab::Plugins))
            && !self.devices_panel.pending_request
        {
            self.refresh_midi_devices(cx);
            return;
        }
        cx.notify();
    }

    fn prepare_section_switch(
        &mut self,
        prev: NavSection,
        next: NavSection,
        cx: &mut Context<Self>,
    ) {
        self.active_section = next;
        self.ui.viewing_lanes_section = next == NavSection::Lanes;
        if next != NavSection::Lanes {
            self.board_ui.clear_image_viewer(cx);
            self.board_ui.teardown_browser();
            self.board_ui.hide_webview();
            self.lane_hud.dismiss_now();
        }
        self.lanes_panel.clear_confirmations();
        self.actions_panel.scoped_repo_notice = None;
        self.settings_panel.confirm_daemon_restart = false;
        self.bokka_models.core.cancel_rm();
        if next == NavSection::World {
            self.sync_companions(cx);
        }
        if prev == NavSection::Devices && next != NavSection::Devices {
            self.devices_panel.pending_takeover = None;
            self.send_sidebar_ipc(r#"{"t":"devices:close"}"#);
        }
        if !self.sidebar_open {
            self.sidebar_open = true;
            self.lane_hud.dismiss_now();
            self.sidebar_motion
                .on_sidebar_visibility_change(false, true);
        } else if prev != next {
            self.sidebar_motion.on_section_change(prev, next);
        }
    }

    fn apply_world_transition(
        &mut self,
        plan: world_center::WorldTransitionPlan,
        cx: &mut Context<Self>,
    ) {
        if let Some(save) = plan.save_last_repo_lane {
            self.devices_panel.last_active_lane = Some(save);
        }
        if let Some(corrected) = plan.corrected_selection {
            self.world_panel.selection = corrected;
        }
        if let Some(target) = plan.select_lane {
            let msg = serde_json::json!({
                "t": "lane:select",
                "path": target.path,
                "address": target.address,
            })
            .to_string();
            self.send_sidebar_ipc(&msg);
            self.sync_rrail_subscriptions();
            self.sync_inspector_active_lane(cx);
        } else if plan.clear_active_lane {
            self.ui.sidebar_state.active_lane_address = None;
            crate::app::lane_view::sync_conversation_view(
                &self.ui.sidebar_state,
                &self.ui.sessions.conversation_sessions,
            );
            self.sync_rrail_subscriptions();
            self.sync_inspector_active_lane(cx);
        }
        if plan.refresh_chains {
            self.refresh_chain_runs(cx);
        }
    }

    fn reconcile_section_lanes_after_load(&mut self, cx: &mut Context<Self>) {
        let plan = world_center::reconcile_lanes_after_load(
            self.active_section,
            &self.ui.sidebar_state,
            &self.world_panel.selection,
            self.devices_panel.last_active_lane.as_ref(),
        );
        self.apply_world_transition(plan, cx);
    }

    pub(crate) fn select_section(&mut self, section: NavSection, cx: &mut Context<Self>) {
        let prev = self.active_section;
        self.prepare_section_switch(prev, section, cx);
        if section == NavSection::Devices && prev != NavSection::Devices {
            // Lane Rack の折りたたみの手動指定は Devices を表示している間だけ。開き直したら自動に戻す
            // （表示していない間の抜き差しは LNX snapshot が更新されず、種別の変化を拾えないため）
            self.devices_panel.lane_rack_fold_override = None;
            self.remember_active_lane_for_devices();
            self.send_sidebar_ipc(r#"{"t":"devices:select"}"#);
            self.sync_inspector_active_lane(cx);
            self.refresh_midi_devices(cx);
        }
        let world_plan = world_center::plan_world_section_transition(
            prev,
            section,
            &self.ui.sidebar_state,
            &self.world_panel.selection,
            self.devices_panel.last_active_lane.as_ref(),
        );
        self.apply_world_transition(world_plan, cx);
        if section == NavSection::Lanes && self.board_ui.open {
            if let Some(addr) = self.ui.sidebar_state.active_lane_address.clone() {
                self.ui.sidebar_state.canvas_unread.remove(&addr);
            }
            self.ensure_active_board_loaded();
        }
        self.sync_midi_feedback(cx);
        cx.notify();
    }

    pub(crate) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        let was_open = self.sidebar_open;
        self.sidebar_open = !self.sidebar_open;
        if self.sidebar_open {
            self.lane_hud.dismiss_now();
        }
        self.sidebar_motion
            .on_sidebar_visibility_change(was_open, self.sidebar_open);
        let width =
            f64::from(editor_host::read_editor_metrics(&self.editor_host, cx).sidebar_width);
        let right_open = self
            .ui
            .persist
            .session
            .shell_layout()
            .is_some_and(|l| l.right_sidebar_open);
        let right_pct = self
            .ui
            .persist
            .session
            .shell_layout()
            .and_then(|l| l.right_sidebar_pct);
        dispatch_window_event(
            AppEvent::ShellLayout {
                sidebar_width: width,
                sidebar_form: if self.sidebar_open {
                    "full".into()
                } else {
                    "slim".into()
                },
                right_sidebar_open: right_open,
                right_sidebar_pct: right_pct,
                // 保存するのはベース幅（タブ専用幅で共通幅を汚さない）
                rrail_drawer_width: Some(f64::from(self.rrail_ui.base_drawer_width)),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn toggle_repo(
        &mut self,
        repo_path: String,
        expanded: bool,
        cx: &mut Context<Self>,
    ) {
        if !expanded {
            self.lanes_panel.clear_confirmations();
        }
        let msg = serde_json::json!({
            "t": "process:toggle",
            "path": repo_path,
            "expanded": expanded,
        })
        .to_string();
        self.send_sidebar_ipc(&msg);
        self.sync_rrail_subscriptions();
        self.sync_inspector_active_lane(cx);
        self.ensure_active_board_loaded();
        cx.notify();
    }

    pub(crate) fn select_lane(
        &mut self,
        repo_path: String,
        address: String,
        cx: &mut Context<Self>,
    ) {
        if self.lane_switcher.open {
            self.lane_switcher.open = false;
            self.lane_switcher.selected_index = 0;
            self.lane_switcher.last_query.clear();
        }
        if world_center::is_world_lane_in(&self.ui.sidebar_state, &repo_path, &address) {
            let is_root = world_panel::resolve_world_root_lane(&self.ui.sidebar_state)
                .is_some_and(|(_, root)| root.address.key() == address);
            let sel = if is_root {
                world_center::WorldSelection::WorldAgent
            } else {
                world_center::WorldSelection::WorldSubLane(address)
            };
            self.select_world_target(sel, cx);
            return;
        }
        let was_same_active = !self.ui.sidebar_state.devices_active
            && self.ui.sidebar_state.active_lane_address.as_deref() == Some(address.as_str());
        let prev = self.active_section;
        self.active_section = NavSection::Lanes;
        if self.sidebar_open {
            self.sidebar_motion
                .on_section_change(prev, NavSection::Lanes);
        }
        self.ui.viewing_lanes_section = true;
        self.lanes_panel.clear_confirmations();
        self.actions_panel.scoped_repo_notice = None;
        self.board_ui.confirm_clear = false;
        self.devices_panel.pending_takeover = None;
        self.bokka_models.core.cancel_rm();
        self.devices_panel.last_active_lane = Some(devices_panel::PinLaneTarget {
            path: repo_path.clone(),
            address: address.clone(),
        });
        let msg = serde_json::json!({
            "t": "lane:select",
            "path": repo_path,
            "address": address,
        })
        .to_string();
        self.send_sidebar_ipc(&msg);
        self.sync_rrail_subscriptions();
        self.sync_inspector_active_lane(cx);
        self.ensure_active_board_loaded();
        self.sync_midi_feedback(cx);
        if lane_hud::should_trigger_lane_switch_hud(
            self.sidebar_open,
            was_same_active,
            self.ui.sidebar_state.devices_active,
            self.ui.sidebar_state.active_lane_address.as_deref(),
            &address,
        ) {
            self.maybe_trigger_lane_switch_hud(&repo_path, &address, cx);
        }
        cx.notify();
    }

    /// `NavSection::World` を維持したまま World Center の選択対象を切り替える。
    /// Repo 側の最後選択（`devices_panel.last_active_lane`）や `NavSection::Lanes` を汚さない。
    pub(crate) fn select_world_target(
        &mut self,
        selection: world_center::WorldSelection,
        cx: &mut Context<Self>,
    ) {
        let prev = self.active_section;
        if selection != world_center::WorldSelection::BokkaBase {
            self.bokka_models.core.cancel_rm();
        }
        self.world_panel.selection = selection;
        self.prepare_section_switch(prev, NavSection::World, cx);
        let plan = world_center::plan_world_section_transition(
            prev,
            NavSection::World,
            &self.ui.sidebar_state,
            &self.world_panel.selection,
            self.devices_panel.last_active_lane.as_ref(),
        );
        self.apply_world_transition(plan, cx);
        if prev == NavSection::World {
            let rec = world_center::reconcile_lanes_after_load(
                NavSection::World,
                &self.ui.sidebar_state,
                &self.world_panel.selection,
                self.devices_panel.last_active_lane.as_ref(),
            );
            self.apply_world_transition(rec, cx);
            if matches!(
                self.world_panel.selection,
                world_center::WorldSelection::BokkaBase
                    | world_center::WorldSelection::BokkaRole(_)
            ) {
                self.refresh_chain_runs(cx);
            }
        }
        self.sync_midi_feedback(cx);
        cx.notify();
    }

    pub(crate) fn select_session(&mut self, lane: String, session: u32, cx: &mut Context<Self>) {
        dispatch_window_event(
            AppEvent::ConversationSessionFocus { lane, session },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn promote_session_to_lead(
        &mut self,
        lane: String,
        session: u32,
        cx: &mut Context<Self>,
    ) {
        let Some(prev_root) = workspace::apply_optimistic_promote_session_root(
            &mut self.ui.sidebar_state,
            &lane,
            session,
        ) else {
            return;
        };
        dispatch_window_event(
            AppEvent::ConsoleSwitchRoot {
                lane,
                session: u64::from(session),
                prev_root: Some(prev_root),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    /// session 名を変える（GUI のダブルクリック編集・chat の `/rename` の共通入口）。
    /// `session` 省略時は UI で今見ている session。`title` が None / 空なら既定名に戻す。
    pub(crate) fn set_session_title(
        &mut self,
        lane: String,
        session: Option<u32>,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let title = workspace::preview_session_title(title.as_deref());
        let Some(session) = session.or_else(|| {
            self.ui
                .sidebar_state
                .lanes_by_repo
                .values()
                .flatten()
                .find(|l| l.address.key() == lane)
                .map(|l| workspace::ui_focus_for_lane(&self.ui_focused_session, l))
        }) else {
            return;
        };
        let Some(prev_title) = workspace::apply_optimistic_session_title(
            &mut self.ui.sidebar_state,
            &lane,
            session,
            title.clone(),
        ) else {
            return;
        };
        dispatch_window_event(
            AppEvent::SessionSetTitle {
                lane,
                session,
                title,
                prev_title,
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    /// 現在 Center にアクティブな lane の Workspace が見えているか。
    #[must_use]
    pub(crate) fn is_workspace_lane_visible(&self) -> bool {
        match self.active_section {
            NavSection::Lanes | NavSection::Actions => {
                !self.ui.sidebar_state.devices_active
                    && workspace::find_active_lane_in(&self.ui.sidebar_state).is_some_and(
                        |(repo_path, lane)| {
                            !world_center::is_world_lane_in(
                                &self.ui.sidebar_state,
                                repo_path,
                                &lane.address.key(),
                            )
                        },
                    )
            }
            NavSection::World => world_center::world_center_matches_active_lane(
                &self.ui.sidebar_state,
                &self.world_panel.selection,
            ),
            NavSection::Devices | NavSection::Settings => false,
        }
    }

    pub(crate) fn promote_active_focused_session_to_lead(&mut self, cx: &mut Context<Self>) {
        if !self.is_workspace_lane_visible() {
            return;
        }
        let Some((addr, focused_key)) = workspace::resolve_active_focused_promote_target(
            &self.ui.sidebar_state,
            &self.ui_focused_session,
            self.lane_switcher.open,
            self.active_section == NavSection::Devices,
        ) else {
            return;
        };
        self.promote_session_to_lead(addr, focused_key, cx);
    }

    pub(crate) fn resolved_font_settings(
        &self,
    ) -> ((Option<SharedString>, bool), (Option<SharedString>, bool)) {
        let ui = crate::settings::resolve_effective_font(
            self.ui.settings.ui_font_family.as_deref(),
            &self.installed_fonts,
        );
        let mono = crate::settings::resolve_effective_font(
            self.ui.settings.mono_font_family.as_deref(),
            &self.installed_fonts,
        );
        (ui, mono)
    }

    pub(crate) fn sync_font_families(&mut self, cx: &mut Context<Self>) {
        let ((effective_ui, _), (effective_mono, _)) = self.resolved_font_settings();
        cx.set_creo_font_families(effective_ui, effective_mono.clone());
        for view in self.terminal_views.values() {
            view.update(cx, |v, cx| {
                if v.set_font_family(effective_mono.clone()) {
                    cx.notify();
                }
            });
        }
    }

    pub(crate) fn reload_system_fonts(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.installed_fonts =
            crate::settings::sanitize_system_font_names(window.text_system().all_font_names());
        self.sync_font_families(cx);
        cx.notify();
    }

    pub(crate) fn set_ui_font_family(&mut self, next: Option<String>, cx: &mut Context<Self>) {
        let normalized = crate::settings::normalized_font_name(next.as_deref());
        if self.ui.settings.ui_font_family == normalized {
            return;
        }
        self.ui.settings.ui_font_family = normalized;
        if let Err(err) = self.ui.settings.save() {
            tracing::warn!(error = %err, "failed to save ui_font_family to vp-app.kdl");
            self.ui.last_error = Some(format!("フォント設定の保存に失敗しました: {err}"));
        }
        self.sync_font_families(cx);
        cx.notify();
    }

    pub(crate) fn set_mono_font_family(&mut self, next: Option<String>, cx: &mut Context<Self>) {
        let normalized = crate::settings::normalized_font_name(next.as_deref());
        if self.ui.settings.mono_font_family == normalized {
            return;
        }
        self.ui.settings.mono_font_family = normalized;
        if let Err(err) = self.ui.settings.save() {
            tracing::warn!(error = %err, "failed to save mono_font_family to vp-app.kdl");
            self.ui.last_error = Some(format!("フォント設定の保存に失敗しました: {err}"));
        }
        self.sync_font_families(cx);
        cx.notify();
    }

    pub(crate) fn set_show_shortcut_hints(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.ui.settings.show_shortcut_hints == Some(enabled) {
            return;
        }
        self.ui.settings.show_shortcut_hints = Some(enabled);
        if let Err(err) = self.ui.settings.save() {
            tracing::warn!(error = %err, "failed to save show_shortcut_hints to vp-app.kdl");
            self.ui.last_error = Some(format!("表示設定の保存に失敗しました: {err}"));
        }
        cx.notify();
    }

    /// Chat のユーザーアイコンを切り替えて `vp-app.kdl` に保存する。
    pub(crate) fn set_user_chat_icon(
        &mut self,
        icon: crate::chat::user_icon::UserChatIcon,
        cx: &mut Context<Self>,
    ) {
        if self.ui.settings.user_chat_icon.as_deref() == Some(icon.slug()) {
            return;
        }
        self.ui.settings.user_chat_icon = Some(icon.slug().to_string());
        if let Err(err) = self.ui.settings.save() {
            tracing::warn!(error = %err, "failed to save user_chat_icon to vp-app.kdl");
            self.ui.last_error = Some(format!("表示設定の保存に失敗しました: {err}"));
        }
        cx.notify();
    }

    /// この Window の現在の実効 `CreoTheme`（Window 個別テーマ → `App` 既定テーマ）。
    #[must_use]
    pub(crate) fn creo_theme(&self, cx: &App) -> creo_ui_gpui::CreoTheme {
        cx.creo_theme_for_window_id(self.gpui_window_id)
    }

    /// GPUI `WindowThemeOverride`（Inspector Latent 切替を含む）を反映した現在の実効 `CreoThemeId`。
    #[must_use]
    pub(crate) fn effective_window_theme_id(&self, cx: &App) -> creo_ui_gpui::CreoThemeId {
        cx.creo_theme_id_for_window_id(self.gpui_window_id)
    }

    /// この Window 個別のテーマを上書きして `session.<N>.json` に保存する。
    pub(crate) fn set_window_theme(
        &mut self,
        id: creo_ui_gpui::CreoThemeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ui.persist.save_theme(id);
        window.set_creo_theme_id(id, cx);
        if window.is_window_active() || cx.windows().len() <= 1 {
            sync_focused_window_theme_fallback(self.gpui_window_id, cx);
        }
        cx.notify();
    }

    /// この Window のテーマを次のプリセットへ順送りし、`session.<N>.json` に保存する。
    pub(crate) fn cycle_window_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = window.creo_theme_id(cx).next();
        self.set_window_theme(next, window, cx);
    }

    /// ユーザ既定テーマを `vp-app.kdl` に保存し、この Window の個別上書きをクリアして既定に揃える。
    pub(crate) fn set_default_theme(
        &mut self,
        id: creo_ui_gpui::CreoThemeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ui.settings.theme.as_deref() != Some(id.as_str()) {
            self.ui.settings.theme = Some(id.as_str().to_string());
            if let Err(err) = self.ui.settings.save() {
                tracing::warn!(error = %err, "failed to save theme to vp-app.kdl");
                self.ui.last_error = Some(format!("表示設定の保存に失敗しました: {err}"));
            }
        }
        self.ui.persist.clear_theme();
        window.set_creo_theme_id(id, cx);
        if window.is_window_active() || cx.windows().len() <= 1 {
            sync_focused_window_theme_fallback(self.gpui_window_id, cx);
        }
        cx.notify();
    }

    pub(crate) fn ensure_terminal_view(
        &mut self,
        lane: &str,
        session: u32,
        font_size_px: f32,
        cx: &mut Context<Self>,
    ) -> Entity<crate::terminal::view::TerminalSessionView> {
        let key = (lane.to_string(), session);
        let emulator = self.ui.ensure_terminal_emulator(lane, session);
        let (_, (effective_mono, _)) = self.resolved_font_settings();
        if let Some(existing) = self.terminal_views.get(&key) {
            if existing.read(cx).shares_emulator(&emulator) {
                existing.update(cx, |view, cx| {
                    let size_changed = view.set_font_size(font_size_px);
                    let family_changed = view.set_font_family(effective_mono.clone());
                    if size_changed || family_changed {
                        cx.notify();
                    }
                });
                return existing.clone();
            }
            self.terminal_views.remove(&key);
        }
        let lane_owned = lane.to_string();
        let proxy = self.runtime.proxy.clone();
        let rt_handle = self.runtime.rt_handle.clone();
        let entity = cx.new(|cx| {
            let mut view = crate::terminal::view::TerminalSessionView::new(
                lane_owned, session, emulator, proxy, rt_handle, cx,
            );
            view.set_font_size(font_size_px);
            view.set_font_family(effective_mono);
            view
        });
        cx.observe(&entity, |_, _, cx| cx.notify()).detach();
        self.terminal_views.insert(key, entity.clone());
        entity
    }

    pub(crate) fn open_lane_in_terminal(&self, cwd: String) {
        if cwd.trim().is_empty() {
            return;
        }
        self.runtime.rt_handle.spawn_blocking(move || {
            if let Err(err) = launch_external_terminal(&cwd) {
                tracing::warn!(cwd = %cwd, error = %err, "failed to launch external terminal");
            }
        });
    }

    pub(crate) fn next_chat_request_id(&self, prefix: &str) -> String {
        let req_seq = NEXT_CHAT_REQ_ID.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{req_seq}")
    }

    /// `(lane, session)` の composer 入力欄。無ければ作る（送信先はこの `(lane, session)` に固定）。
    pub(crate) fn chat_input_for(
        &mut self,
        lane: &str,
        session: u32,
        cx: &mut Context<Self>,
    ) -> Entity<CreoTextarea> {
        let key = (lane.to_string(), session);
        if let Some(existing) = self.chat_inputs.get(&key) {
            return existing.clone();
        }
        let weak = cx.weak_entity();
        let submit_lane = lane.to_string();
        let input = cx.new(|cx| {
            CreoTextarea::new(
                "このセッションへメッセージを送信（Enter 送信 / Shift+Enter 改行）…",
                cx,
            )
            .with_submit_mode(TextareaSubmitMode::EnterSubmits)
            // 1 行から始める。上限（window 高さの約 50%）は描画時に `sync_composer_max_rows` が掛け直す
            .with_rows(1, Some(crate::chat::composer_input::COMPOSER_MIN_MAX_ROWS))
            .on_submit(move |text, window, cx| {
                let prompt = text.to_string();
                let weak = weak.clone();
                let lane = submit_lane.clone();
                // Defer past `CreoTextarea::emit_submit`'s exclusive entity lease so
                // `submit_chat_prompt_for` can safely clear the textarea without re-entrant panic.
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |shell, cx| {
                        shell.submit_chat_prompt_for(
                            &lane,
                            session,
                            prompt,
                            crate::chat::model::SubmitIntent::Primary,
                            window,
                            cx,
                        );
                    });
                });
            })
        });

        let mut last_send_gate = (true, false);
        // Slash 補完の絞り込み語。打鍵ごとに変わるので、送信可否とは別に観測して再描画する。
        let mut last_slash_query: Option<String> = None;
        let mut had_at = false;
        let observe_lane = lane.to_string();
        cx.observe(&input, move |shell, textarea, cx| {
            let ta = textarea.read(cx);
            let next_gate = (ta.text().trim().is_empty(), ta.is_composing());
            let next_query = crate::chat::slash::slash_query(ta.text()).map(str::to_owned);
            shell
                .chat_ui
                .at_mentions
                .entry((observe_lane.clone(), session))
                .or_default()
                .observe_text(ta.text());
            // `@` 補完は caret の移動でも語が変わる（語の抽出は描画時に行う）。
            // 消した直後にも 1 回描き直し、閉じたことを反映する。
            let has_at = ta.text().contains('@');
            let mut dirty = std::mem::replace(&mut had_at, has_at) || has_at;
            if next_gate != last_send_gate {
                last_send_gate = next_gate;
                dirty = true;
            }
            if next_query != last_slash_query {
                shell.on_chat_slash_query_changed(
                    &observe_lane,
                    session,
                    next_query.as_deref(),
                    cx,
                );
                last_slash_query = next_query;
                dirty = true;
            }
            if dirty {
                cx.notify();
            }
        })
        .detach();
        self.chat_inputs.insert(key, input.clone());
        input
    }

    /// `(lane, session)` の composer の現在の文字列（入力欄がまだ無ければ空）。
    pub(crate) fn chat_input_text(&self, lane: &str, session: u32, cx: &App) -> String {
        self.chat_inputs
            .get(&(lane.to_string(), session))
            .map(|input| input.read(cx).text().to_string())
            .unwrap_or_default()
    }

    /// `(lane, session)` の timeline の ScrollHandle（無ければ作る。clone は同じ handle を指す）。
    pub(crate) fn chat_scroll_for(&mut self, lane: &str, session: u32) -> ScrollHandle {
        self.chat_scrolls
            .entry((lane.to_string(), session))
            .or_default()
            .clone()
    }

    /// `lane` の消えた session の composer・スクロール・添付の状態を捨てる。
    pub(crate) fn prune_chat_pane_state(&mut self, lane: &str, live_keys: &[u32]) {
        let keep = |(l, s): &crate::chat::view::ChatPaneKey| l != lane || live_keys.contains(s);
        self.chat_inputs.retain(|k, _| keep(k));
        self.chat_scrolls.retain(|k, _| keep(k));
        self.chat_ui.scrolls.retain_sessions(lane, live_keys);
        self.chat_ui.retain_sessions(lane, live_keys);
    }

    /// 消えた lane の読み位置だけを捨てる。残すと、同名で作り直した lane が前の lane の位置で開く。
    /// 書きかけの入力と添付は、一覧から一時的に消えただけの lane のために残す。
    fn forget_chat_scroll(&mut self, lane: &str) {
        self.chat_scrolls.retain(|(l, _), _| l != lane);
        self.chat_ui.scrolls.retain_sessions(lane, &[]);
    }

    pub(crate) fn request_chat_scroll_to_bottom(&mut self, lane: &str, session: u32) {
        self.chat_ui.scrolls.request_scroll_to_bottom(lane, session);
        if let Some(handle) = self.chat_scrolls.get(&(lane.to_string(), session)) {
            handle.scroll_to_bottom();
        }
    }

    pub(crate) fn scroll_chat_to_bottom(
        &mut self,
        lane: &str,
        session: u32,
        cx: &mut Context<Self>,
    ) {
        self.request_chat_scroll_to_bottom(lane, session);
        cx.notify();
    }

    pub(crate) fn fetch_daemon_settings(&mut self, cx: &mut Context<Self>) {
        self.send_sidebar_ipc(r#"{"t":"settings:fetch"}"#);
        cx.notify();
    }

    pub(crate) fn dismiss_error(&mut self, cx: &mut Context<Self>) {
        self.ui.last_error = None;
        cx.notify();
    }

    pub(crate) fn total_unread_lanes(&self) -> usize {
        count_unread_lanes(
            &self.ui.sidebar_state.awaiting_input,
            &self.ui.sidebar_state.canvas_unread,
            &self.ui.wire_unread_counts,
        )
    }

    pub(crate) fn send_sidebar_ipc(&mut self, json_msg: &str) {
        dispatch_window_event(
            AppEvent::SidebarIpc(json_msg.to_string()),
            &mut self.ui,
            &self.runtime,
        );
    }

    /// 稼働中 lane 一覧を Inspector の外部ターゲットへ同期し、必要なら `lane-local-urls.json` を probe する。
    pub(crate) fn sync_inspector_external_targets(
        &mut self,
        force_probe: bool,
        cx: &mut Context<Self>,
    ) {
        self.sync_inspector_external_targets_for_lane(force_probe, None, cx);
    }

    pub(crate) fn sync_inspector_external_targets_for_lane(
        &mut self,
        force_all: bool,
        force_lane: Option<&(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let live_lanes = collect_live_lane_targets(&self.ui.sidebar_state);
        self.inspector_view.update(cx, |view, cx| {
            view.sync_live_lane_targets(live_lanes, force_all, force_lane, cx);
        });
    }

    /// 全 Repo / lane 一覧を Inspector の Review 送信先ピッカーへ同期する（変化時のみ pane が再描画）。
    pub(crate) fn sync_inspector_review_targets(&mut self, cx: &mut Context<Self>) {
        let targets =
            rrail_inspector::build_review_targets(&self.ui.sidebar_state, &self.ui_focused_session);
        self.inspector_view.update(cx, |view, cx| {
            view.sync_review_targets(targets, cx);
        });
    }

    pub(crate) fn sync_inspector_active_lane(&mut self, cx: &mut Context<Self>) {
        let active_lane = self.ui.sidebar_state.active_lane_address.clone();
        self.inspector_view.update(cx, |view, cx| {
            view.sync_shell_active_lane(active_lane.as_deref(), cx);
        });
        self.sync_inspector_review_targets(cx);
    }

    pub(crate) fn shutdown_inspector_hardware(&mut self, cx: &mut Context<Self>) {
        self.inspector_view.update(cx, |view, cx| {
            view.shutdown_hardware_blocking(cx);
        });
        rrail_inspector::shutdown_gear_slot_blocking(&self.gear_shutdown_slot);
    }

    fn on_quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        self.shutdown_inspector_hardware(cx);
        self.chat_ui.clear_media_assets(cx);
        self.board_ui.clear_image_viewer(cx);
        self.board_ui.teardown();
        let metrics = capture_window_metrics(window);
        self.ui.persist.save_on_quit(metrics);
        cx.quit();
    }

    fn on_toggle_sidebar(
        &mut self,
        _: &ToggleSidebar,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_sidebar(cx);
    }

    fn on_toggle_rrail(&mut self, _: &ToggleRrail, _window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_rrail(cx);
    }

    fn on_focus_prev_rrail_tool(
        &mut self,
        _: &FocusPrevRrailTool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_rrail_focus(rrail::RrailCycleDir::Prev, cx);
    }

    fn on_focus_next_rrail_tool(
        &mut self,
        _: &FocusNextRrailTool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_rrail_focus(rrail::RrailCycleDir::Next, cx);
    }

    fn on_toggle_board(&mut self, _: &ToggleBoard, _window: &mut Window, cx: &mut Context<Self>) {
        if self.active_section != NavSection::Lanes || !self.is_workspace_lane_visible() {
            return;
        }
        self.toggle_board(cx);
    }

    fn on_open_in_terminal(
        &mut self,
        _: &OpenInTerminal,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if !self.is_workspace_lane_visible() {
            return;
        }
        // ヘッダの Terminal アイコンと同じ — アクティブ lane の作業ディレクトリを外部 Terminal で開く
        if let Some((_, lane)) = workspace::find_active_lane_in(&self.ui.sidebar_state) {
            self.open_lane_in_terminal(lane.cwd.clone());
        }
    }

    fn on_toggle_lane_summary(
        &mut self,
        _: &ToggleLaneSummary,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_workspace_lane_visible() {
            return;
        }
        observation::toggle(self, cx);
    }

    fn on_quick_new_pane(
        &mut self,
        _: &QuickNewPane,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_workspace_lane_visible() {
            return;
        }
        self.quick_new_pane(cx);
    }
}

impl Focusable for VpShell {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for VpShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if window.focused(cx).is_none() {
            window.focus(&self.focus_handle, cx);
        }
        self.drain_voice_result(window, cx);
        self.sync_font_families(cx);
        let active_window_id = if window.is_window_active() || cx.windows().len() <= 1 {
            Some(self.gpui_window_id)
        } else {
            cx.active_window().map(|h| h.window_id())
        };
        if active_window_id == Some(self.gpui_window_id) {
            sync_focused_window_theme_fallback(self.gpui_window_id, cx);
        }
        let theme = cx.creo_theme_for_window(window);
        self.ui.terminal_palette =
            crate::terminal::emulator::TerminalPalette::from_creo_theme(&theme);
        let editor_metrics = editor_host::read_editor_metrics(&self.editor_host, cx);
        self.sync_midi_feedback(cx);
        let lrail_width = editor_metrics.lrail_width;
        let sidebar_width = editor_metrics.sidebar_width;

        let titlebar = titlebar::render_titlebar(self, cx);
        let lrail = lrail::render_lrail(self, editor_metrics, cx);
        let render_wid = self.gpui_window_id;
        let sidebar_panel = self.sidebar_open.then(|| {
            with_window_theme_fallback_scope(render_wid, active_window_id, cx, |cx| {
                match self.active_section {
                    NavSection::Lanes => lanes_panel::render_lanes_panel(self, editor_metrics, cx),
                    NavSection::World => world_panel::render_world_panel(self, cx),
                    NavSection::Actions => actions_panel::render_actions_panel(self, cx),
                    NavSection::Devices => devices_panel::render_devices_panel(self, cx),
                    NavSection::Settings => unreachable!("設定は中央のオーバーレイで開く"),
                }
            })
        });
        let main_area = if self.active_section == NavSection::World {
            world_center::render_world_center(self, window, cx)
        } else {
            workspace::render_workspace(self, window, cx)
        };
        let rrail = rrail::render_rrail(self, editor_metrics, window, cx);
        let status_strip = status_strip::render_status_strip(self, editor_metrics, window, cx);

        let mut left_edge = div().h_full().flex().flex_row().child(
            div()
                .w(logical_px(lrail_width))
                .h_full()
                .flex_shrink_0()
                .child(lrail)
                .controls(
                    "vp-lrail",
                    "Lrail Navigation",
                    &editor_host::vp_lrail_controls(),
                    window,
                    cx,
                ),
        );

        if let Some(panel) = sidebar_panel {
            let reduced_motion = cx.creo_reduced_motion();
            let deck_panel = div()
                .size_full()
                .flex()
                .flex_col()
                .min_h_0()
                .child(panel)
                .with_deck_enter(
                    ("vp-sidebar-deck", self.sidebar_motion.deck_generation),
                    self.sidebar_motion.deck_direction,
                    reduced_motion,
                );
            let reveal_surface = div()
                .size_full()
                .border_r_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .bg(to_rgba(theme.surface_bg_subtle))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(deck_panel)
                .with_panel_reveal(
                    ("vp-sidebar-reveal", self.sidebar_motion.reveal_generation),
                    PeekAxis::Horizontal,
                    !self.sidebar_motion.should_animate_reveal(reduced_motion),
                );
            left_edge = left_edge.child(
                div()
                    .w(logical_px(sidebar_width))
                    .h_full()
                    .flex_shrink_0()
                    .overflow_hidden()
                    .child(reveal_surface)
                    .controls(
                        "vp-sidebar",
                        "Sidebar Panel",
                        &editor_host::vp_sidebar_controls(),
                        window,
                        cx,
                    ),
            );
        }

        let error_banner = self.ui.last_error.clone().map(|err_msg| {
            CreoSurface::new()
                .elevation(SurfaceElevation::Emphasis)
                .padding(SurfacePadding::Xs)
                .bordered(false)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(logical_px(tokens::SPACING_S))
                })
                .child(
                    CreoPill::new(SharedString::from(err_msg))
                        .variant(CreoPillVariant::Error)
                        .size(CreoPillSize::S),
                )
                .child(
                    creo_ui_gpui::CreoButton::new("dismiss-error", "✕")
                        .variant(creo_ui_gpui::CreoButtonVariant::Ghost)
                        .size(creo_ui_gpui::CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.dismiss_error(cx);
                        })),
                )
                .into_any_element()
        });

        let edge_shell = compose_edge_shell(
            titlebar,
            left_edge.into_any_element(),
            error_banner,
            main_area,
            rrail,
            status_strip,
        );

        if self.settings_panel.is_open() {
            // 設定を開いている間は作業面のショートカットを登録しない。
            let overlay = settings_panel::render_settings_overlay(self, window, cx);
            let root = div()
                .id("vp-shell-root")
                .relative()
                .size_full()
                .on_action(cx.listener(Self::on_quit))
                .on_action(cx.listener(|shell, _: &OpenSectionSettings, win, cx| {
                    shell.close_settings(win, cx)
                }))
                .child(edge_shell)
                .child(overlay);
            return creo_ui_gpui::apply_creo_ui_font(root, window, cx);
        }

        let hud_overlay = lane_hud::render_lane_switch_hud_overlay(self, lrail_width, cx);
        let switcher_overlay = lane_switcher::render_lane_switcher_overlay(self, cx);
        for old in self.chat_ui.original_images.drain_evicted() {
            old.remove_asset(cx);
        }
        let lightbox_overlay = crate::chat::media_view::render_media_lightbox(self, cx);

        let mut root = div()
            .id("vp-shell-root")
            .relative()
            .key_context(SHELL_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            // GPUI 側の押下で Board 子 WKWebView から firstResponder を取り戻す
            // （WKWebView 内のクリックは AppKit hitTest で直接 WKWebView に入るので、ここは発火しない）
            .capture_any_mouse_down(cx.listener(|shell, _ev, _win, _cx| {
                shell.board_ui.focus_parent();
            }))
            .on_action(cx.listener(Self::on_quit))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_toggle_rrail))
            .on_action(cx.listener(Self::on_focus_prev_rrail_tool))
            .on_action(cx.listener(Self::on_focus_next_rrail_tool))
            .on_action(cx.listener(|shell, _: &ToggleRrailPrs, _win, cx| {
                shell.press_rrail_tab_shortcut(rrail::RrailTab::Prs, cx);
            }))
            .on_action(cx.listener(|shell, _: &ToggleRrailCode, _win, cx| {
                shell.press_rrail_tab_shortcut(rrail::RrailTab::Code, cx);
            }))
            .on_action(cx.listener(|shell, _: &ToggleRrailSkills, _win, cx| {
                shell.press_rrail_tab_shortcut(rrail::RrailTab::Skills, cx);
            }))
            .on_action(cx.listener(|shell, _: &ToggleRrailSubagents, _win, cx| {
                shell.press_rrail_tab_shortcut(rrail::RrailTab::Subagents, cx);
            }))
            .on_action(cx.listener(|shell, _: &ToggleRrailChains, _win, cx| {
                shell.press_rrail_tab_shortcut(rrail::RrailTab::Chains, cx);
            }))
            .on_action(cx.listener(|shell, _: &ToggleRrailLogs, _win, cx| {
                shell.press_rrail_tab_shortcut(rrail::RrailTab::Logs, cx);
            }))
            .on_action(cx.listener(|shell, _: &ToggleRrailInspector, _win, cx| {
                shell.press_rrail_tab_shortcut(rrail::RrailTab::Inspector, cx);
            }))
            .on_action(cx.listener(|shell, _: &ToggleRrailPlugins, _win, cx| {
                shell.press_rrail_tab_shortcut(rrail::RrailTab::Plugins, cx);
            }))
            .on_action(cx.listener(Self::on_toggle_board))
            .on_action(cx.listener(Self::on_open_in_terminal))
            .on_action(cx.listener(Self::on_toggle_lane_summary))
            .on_action(cx.listener(Self::on_quick_new_pane))
            .on_action(
                cx.listener(|shell, _: &PromoteFocusedSessionToLead, _win, cx| {
                    shell.promote_active_focused_session_to_lead(cx);
                }),
            )
            .on_action(cx.listener(|shell, _: &ToggleLaneSwitcher, win, cx| {
                shell.toggle_lane_switcher(win, cx);
            }))
            .on_action(cx.listener(|shell, _: &OpenSectionLanes, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_section(NavSection::Lanes, cx);
            }))
            .on_action(cx.listener(|shell, _: &OpenSectionWorld, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_section(NavSection::World, cx);
            }))
            .on_action(cx.listener(|shell, _: &OpenSectionActions, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_section(NavSection::Actions, cx);
            }))
            .on_action(cx.listener(|shell, _: &OpenSectionDevices, win, cx| {
                shell.close_lane_switcher(win, cx);
                // ⇧⌘D を名乗る R-Peek Plugin（Lnx）があればそちらを開く。無ければ従来どおり L-Rail Devices
                if !shell.open_devices_shortcut_plugin(cx) {
                    shell.select_section(NavSection::Devices, cx);
                }
            }))
            .on_action(cx.listener(|shell, _: &OpenSectionSettings, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.open_settings(win, cx);
            }))
            .on_action(cx.listener(|shell, _: &SelectPin1, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_pin_by_number(1, cx);
            }))
            .on_action(cx.listener(|shell, _: &SelectPin2, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_pin_by_number(2, cx);
            }))
            .on_action(cx.listener(|shell, _: &SelectPin3, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_pin_by_number(3, cx);
            }))
            .on_action(cx.listener(|shell, _: &SelectPin4, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_pin_by_number(4, cx);
            }))
            .on_action(cx.listener(|shell, _: &SelectPin5, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_pin_by_number(5, cx);
            }))
            .on_action(cx.listener(|shell, _: &SelectPin6, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_pin_by_number(6, cx);
            }))
            .on_action(cx.listener(|shell, _: &SelectPin7, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_pin_by_number(7, cx);
            }))
            .on_action(cx.listener(|shell, _: &SelectPin8, win, cx| {
                shell.close_lane_switcher(win, cx);
                shell.select_pin_by_number(8, cx);
            }))
            .on_action(cx.listener(|shell, _: &AssignPin1, _win, cx| {
                shell.assign_active_lane_to_pin(1, cx);
            }))
            .on_action(cx.listener(|shell, _: &AssignPin2, _win, cx| {
                shell.assign_active_lane_to_pin(2, cx);
            }))
            .on_action(cx.listener(|shell, _: &AssignPin3, _win, cx| {
                shell.assign_active_lane_to_pin(3, cx);
            }))
            .on_action(cx.listener(|shell, _: &AssignPin4, _win, cx| {
                shell.assign_active_lane_to_pin(4, cx);
            }))
            .on_action(cx.listener(|shell, _: &AssignPin5, _win, cx| {
                shell.assign_active_lane_to_pin(5, cx);
            }))
            .on_action(cx.listener(|shell, _: &AssignPin6, _win, cx| {
                shell.assign_active_lane_to_pin(6, cx);
            }))
            .on_action(cx.listener(|shell, _: &AssignPin7, _win, cx| {
                shell.assign_active_lane_to_pin(7, cx);
            }))
            .on_action(cx.listener(|shell, _: &AssignPin8, _win, cx| {
                shell.assign_active_lane_to_pin(8, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .child(edge_shell);

        if let Some(hud) = hud_overlay {
            root = root.child(hud);
        }
        if let Some(switcher) = switcher_overlay {
            root = root.child(switcher);
        }
        if let Some(lightbox) = lightbox_overlay {
            root = root.child(lightbox);
        }

        creo_ui_gpui::apply_creo_ui_font(root, window, cx)
    }
}

impl VpShell {
    /// Markdown 内のリンククリックを処理する。
    ///
    /// - `https://` / `http://`: 既存の [`Self::open_external_url`]（`webbrowser::open`）
    /// - `file://`（パーセントデコード・`#L..` 除去・UNC / NUL / 遠隔 host の拒否は
    ///   [`buffer::classify_markdown_link`]）:
    ///   - 画像（png / jpg / jpeg / webp / svg）→ 実在すれば VP 内のライトボックスで拡大
    ///     （Code ビューアは画像を描けない）
    ///   - アクティブ lane の workdir 配下 → `.drawio` は Board、それ以外は R-Rail の Code
    ///   - workdir の外（scratch のスクショ等）→ 実在する draw.io は Board、HTML は既定アプリ。
    ///     それ以外の種類は 1 クリックで実行させないために開かない
    pub(crate) fn open_markdown_link(
        &mut self,
        preferred_lane: Option<&str>,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::chat::media::{LocalFileKind, classify_local_file_kind};
        match buffer::classify_markdown_link(url) {
            buffer::MarkdownLinkTarget::ExternalUrl(target) => {
                self.open_external_url(target);
            }
            buffer::MarkdownLinkTarget::FilePath { path, line } => {
                let kind = classify_local_file_kind(&path);
                if kind == LocalFileKind::Image {
                    if path.is_absolute() && path.is_file() {
                        self.open_media_lightbox(path, window, cx);
                    } else {
                        tracing::debug!(path = %path.display(), "markdown file:// image is not a regular file (ignored)");
                    }
                    return;
                }
                if let Some((lane_addr, rel_path)) =
                    self.resolve_file_link_in_active_lane(preferred_lane, &path)
                {
                    match crate::drawio::file_link_action(&path, line) {
                        // `.drawio` で行指定なし → 図版として Board に貼る
                        crate::drawio::FileLinkAction::PinDrawioToBoard => {
                            if let Some(cwd) = crate::app::lane_view::lookup_lane_cwd_by_address(
                                &self.ui.sidebar_state,
                                &lane_addr,
                            ) {
                                self.pin_drawio_file_to_board(cwd.join(&rel_path), cx);
                            }
                        }
                        crate::drawio::FileLinkAction::OpenCode => {
                            self.reveal_tool(rrail::RrailTab::Code, cx);
                            self.open_code_file(lane_addr, rel_path, cx);
                        }
                    }
                } else if kind.is_media() && path.is_absolute() && path.is_file() {
                    if kind == LocalFileKind::Drawio && line.is_none() {
                        self.pin_drawio_file_to_board(path, cx);
                    } else {
                        self.open_local_file_externally(path);
                    }
                } else {
                    tracing::debug!(
                        path = %path.display(),
                        "markdown file:// link is outside active lane workdir and not an openable media file (ignored)"
                    );
                }
            }
            buffer::MarkdownLinkTarget::Unsupported => {
                tracing::debug!(url = %url, "unsupported markdown link scheme (ignored)");
            }
        }
    }

    /// `rrail.rs` の Code ビューアは `active_lane_address` と一致する `last_code_file` のみ
    /// 表示するため、現在アクティブなレーンの workdir 配下に限定して解決する。
    fn resolve_file_link_in_active_lane(
        &self,
        preferred_lane: Option<&str>,
        target: &std::path::Path,
    ) -> Option<(String, String)> {
        let active_lane = self.ui.sidebar_state.active_lane_address.as_deref()?;
        if let Some(preferred) = preferred_lane
            && preferred != active_lane
        {
            return None;
        }
        let cwd =
            crate::app::lane_view::lookup_lane_cwd_by_address(&self.ui.sidebar_state, active_lane)?;
        let rel = buffer::resolve_path_within_workdir(&cwd, target)?;
        Some((active_lane.to_string(), rel))
    }

    /// [`buffer::BufferRenderContext::with_on_link`] へ渡すリンククリックハンドラを生成する。
    pub(crate) fn markdown_link_handler(
        preferred_lane: Option<String>,
        cx: &Context<Self>,
    ) -> buffer::LinkClickHandler {
        let weak = cx.weak_entity();
        std::rc::Rc::new(move |url: &str, window: &mut Window, cx: &mut App| {
            let url_owned = url.to_string();
            let lane_owned = preferred_lane.clone();
            let _ = weak.update(cx, |shell, cx| {
                shell.open_markdown_link(lane_owned.as_deref(), &url_owned, window, cx);
            });
        })
    }
}

pub(crate) fn compose_edge_shell(
    up_edge: AnyElement,
    left_edge: AnyElement,
    error_banner: Option<AnyElement>,
    main_area: AnyElement,
    right_edge: AnyElement,
    down_edge: AnyElement,
) -> CreoEdgeShell {
    let mut shell = CreoEdgeShell::new()
        .id("vp-edge-shell")
        .up_edge(up_edge)
        .left_edge(left_edge)
        .right_edge(right_edge)
        .down_edge(down_edge);
    if let Some(banner) = error_banner {
        shell = shell.child(banner);
    }
    shell.child(main_area)
}

fn capture_window_metrics(window: &Window) -> WindowMetrics {
    let wb = window.window_bounds();
    let (bounds, is_fullscreen) = match wb {
        WindowBounds::Windowed(b) | WindowBounds::Maximized(b) => (b, false),
        WindowBounds::Fullscreen(b) => (b, true),
    };
    WindowMetrics {
        width: f64::from(f32::from(bounds.size.width)),
        height: f64::from(f32::from(bounds.size.height)),
        x: f64::from(f32::from(bounds.origin.x)),
        y: f64::from(f32::from(bounds.origin.y)),
        is_fullscreen,
        monitor: None,
    }
}

fn launch_external_terminal(cwd: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-a", "Terminal", cwd])
            .spawn()?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        std::process::Command::new("cmd")
            .arg("/K")
            .current_dir(cwd)
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn()?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::process::Command::new("x-terminal-emulator")
            .current_dir(cwd)
            .spawn()?;
        Ok(())
    }
}

pub(crate) fn count_unread_lanes(
    awaiting_input: &std::collections::HashMap<String, bool>,
    canvas_unread: &std::collections::HashMap<String, u32>,
    wire_unread: &std::collections::HashMap<String, usize>,
) -> usize {
    let awaiting = awaiting_input.values().filter(|&&v| v).count();
    let canvas = canvas_unread.values().filter(|&&c| c > 0).count();
    let wire = wire_unread.values().filter(|&&c| c > 0).count();
    awaiting + canvas + wire
}

/// 稼働中（`state == "running"` または `processes` 未確定）の repo に属する全 lane を列挙する（calculation）。
#[must_use]
pub(crate) fn collect_live_lane_targets(
    state: &crate::pane::SidebarState,
) -> Vec<rrail_inspector::LiveLaneTarget> {
    let mut out = Vec::new();
    for (repo_path, lanes) in &state.lanes_by_repo {
        let is_running = state
            .processes
            .iter()
            .find(|p| &p.path == repo_path)
            .is_none_or(|p| matches!(p.state.as_deref(), Some("running") | None));
        if !is_running {
            continue;
        }
        for lane in lanes {
            out.push(rrail_inspector::LiveLaneTarget {
                repo_path: repo_path.clone(),
                address: lane.address.key(),
                lane_name: lane.address.name.clone(),
            });
        }
    }
    out.sort();
    out.dedup();
    out
}

/// `&Window` を受け取らないパネル（`lanes_panel` / `actions_panel` / `world_panel`）が読む
/// `CreoThemeGlobal` の既定テーマを、フォーカス中 `window_id` の実効テーマに同期する（calculation）。
/// 他 Window は `window_themes[other_id]` の個別オーバーライドを保持するため影響を受けない。
pub(crate) fn sync_global_fallback_to_window_in(
    global: &mut CreoThemeGlobal,
    window_id: gpui::WindowId,
) -> bool {
    let resolved_theme = global.resolve_theme_for_window_id(window_id);
    let resolved_id = global.resolve_theme_id_for_window_id(window_id);
    if global.theme == resolved_theme && global.theme_id == resolved_id {
        return false;
    }
    global.theme = resolved_theme;
    global.theme_id = resolved_id;
    true
}

/// Window クローズ時に `window_themes[closed_id]` を掃除し、残存アクティブ Window があれば
/// `CreoThemeGlobal` のフォールバックテーマをその Window へ引き継ぐ（calculation）。
pub(crate) fn on_gpui_window_closed_theme_cleanup(
    global: &mut CreoThemeGlobal,
    closed_id: gpui::WindowId,
    remaining_active_window: Option<gpui::WindowId>,
) -> bool {
    let mut changed = global.clear_window_theme(closed_id);
    if let Some(rem) = remaining_active_window {
        changed |= sync_global_fallback_to_window_in(global, rem);
    }
    changed
}

/// `VpShell::render` で `&Window` を受け取らないパネル（`lanes_panel` / `actions_panel` / `world_panel`）を
/// 同期構築する間だけ `CreoThemeGlobal` のフォールバックを `render_window_id` の実効テーマに合わせ、
/// 構築直後にフォーカス中 `active_window_id`（または全 Window 非フォーカス時は直前の値）へ戻す（calculation）。
/// これにより複数 Window 同時表示で非フォーカス背景 Window が再描画されても、サイドバーの文字色・背景色が混線しない。
fn begin_render_window_theme_fallback_in(
    global: &mut CreoThemeGlobal,
    render_window_id: gpui::WindowId,
) -> (creo_ui_gpui::CreoTheme, creo_ui_gpui::CreoThemeId) {
    let saved = (global.theme, global.theme_id);
    sync_global_fallback_to_window_in(global, render_window_id);
    saved
}

fn restore_render_window_theme_fallback_in(
    global: &mut CreoThemeGlobal,
    render_window_id: gpui::WindowId,
    active_window_id: Option<gpui::WindowId>,
    saved: (creo_ui_gpui::CreoTheme, creo_ui_gpui::CreoThemeId),
) {
    match active_window_id {
        Some(active_id) if active_id != render_window_id => {
            sync_global_fallback_to_window_in(global, active_id);
        }
        None => {
            global.theme = saved.0;
            global.theme_id = saved.1;
        }
        Some(_) => {}
    }
}

#[cfg(test)]
pub(crate) fn with_render_window_theme_fallback_in<R>(
    global: &mut CreoThemeGlobal,
    render_window_id: gpui::WindowId,
    active_window_id: Option<gpui::WindowId>,
    f: impl FnOnce(&CreoThemeGlobal) -> R,
) -> R {
    let saved = begin_render_window_theme_fallback_in(global, render_window_id);
    let out = f(global);
    restore_render_window_theme_fallback_in(global, render_window_id, active_window_id, saved);
    out
}

fn with_window_theme_fallback_scope<R>(
    render_window_id: gpui::WindowId,
    active_window_id: Option<gpui::WindowId>,
    cx: &mut Context<VpShell>,
    f: impl FnOnce(&mut Context<VpShell>) -> R,
) -> R {
    let prev = cx.has_global::<CreoThemeGlobal>().then(|| {
        begin_render_window_theme_fallback_in(cx.global_mut::<CreoThemeGlobal>(), render_window_id)
    });
    let out = f(cx);
    if let Some(saved) = prev
        && cx.has_global::<CreoThemeGlobal>()
    {
        restore_render_window_theme_fallback_in(
            cx.global_mut::<CreoThemeGlobal>(),
            render_window_id,
            active_window_id,
            saved,
        );
    }
    out
}

fn sync_focused_window_theme_fallback(window_id: gpui::WindowId, cx: &mut App) {
    if cx.has_global::<CreoThemeGlobal>() {
        sync_global_fallback_to_window_in(cx.global_mut::<CreoThemeGlobal>(), window_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn session_title_weight_is_regular() {
        // 日本語タイトルが太く見えないよう、全サーフェスの共通値はレギュラーに固定する
        assert_eq!(SESSION_TITLE_FONT_WEIGHT, gpui::FontWeight::NORMAL);
    }

    #[test]
    fn count_unread_lanes_aggregates_awaiting_canvas_and_wire() {
        let awaiting = HashMap::from([("vp/lane/a".into(), true), ("vp/lane/b".into(), false)]);
        let canvas = HashMap::from([("vp/lane/a".into(), 2), ("vp/lane/c".into(), 0)]);
        let wire = HashMap::from([("vp/lane/d".into(), 3)]);
        assert_eq!(count_unread_lanes(&awaiting, &canvas, &wire), 3);
        assert_eq!(
            count_unread_lanes(&HashMap::new(), &HashMap::new(), &HashMap::new()),
            0
        );
    }

    #[test]
    fn compose_edge_shell_populates_all_four_perimeter_edges() {
        let shell = compose_edge_shell(
            div().into_any_element(),
            div().into_any_element(),
            Some(div().into_any_element()),
            div().into_any_element(),
            div().into_any_element(),
            div().into_any_element(),
        );
        for &edge in creo_ui_gpui::EdgeRegion::ALL {
            assert!(
                shell.has_edge(edge),
                "VpShell must populate {} in CreoEdgeShell",
                edge.as_str()
            );
        }

        let shell_without_error = compose_edge_shell(
            div().into_any_element(),
            div().into_any_element(),
            None,
            div().into_any_element(),
            div().into_any_element(),
            div().into_any_element(),
        );
        for &edge in creo_ui_gpui::EdgeRegion::ALL {
            assert!(shell_without_error.has_edge(edge));
        }
    }

    #[test]
    fn nav_section_defaults_to_lanes() {
        assert_eq!(NavSection::default(), NavSection::Lanes);
        assert_eq!(NavSection::Lanes.order(), 0);
        assert_eq!(NavSection::World.order(), 1);
        assert_eq!(NavSection::Actions.order(), 2);
        assert_eq!(NavSection::Devices.order(), 3);
        assert_eq!(NavSection::Settings.order(), 4);
    }

    #[test]
    fn sidebar_motion_tracks_deck_direction_and_edge_peek_reopen_cleanly() {
        let mut motion = SidebarMotionState::default();
        assert_eq!(motion.deck_direction, None);
        assert!(!motion.should_animate_reveal(false));

        // Downward navigation increments deck generation with DeckDirection::Down.
        motion.on_section_change(NavSection::Lanes, NavSection::Settings);
        assert_eq!(motion.deck_direction, Some(DeckDirection::Down));
        assert_eq!(motion.deck_generation, 1);

        // Re-selecting the same section does not re-trigger animation.
        motion.on_section_change(NavSection::Settings, NavSection::Settings);
        assert_eq!(motion.deck_generation, 1);

        // Upward navigation switches direction to DeckDirection::Up.
        motion.on_section_change(NavSection::Settings, NavSection::World);
        assert_eq!(motion.deck_direction, Some(DeckDirection::Up));
        assert_eq!(motion.deck_generation, 2);

        // Collapsing clears stale deck direction; reopening bumps reveal generation only.
        motion.on_sidebar_visibility_change(true, false);
        assert_eq!(motion.deck_direction, None);
        assert_eq!(motion.reveal_generation, 0);

        motion.on_sidebar_visibility_change(false, true);
        assert_eq!(motion.deck_direction, None);
        assert_eq!(motion.reveal_generation, 1);
        assert!(motion.should_animate_reveal(false));
        assert!(!motion.should_animate_reveal(true));
    }

    #[test]
    fn not_terminal_pane_key_context_blocks_shell_ctrl_bindings_inside_terminal() {
        let pred = gpui::KeyBindingContextPredicate::parse(NOT_TERMINAL_PANE_CONTEXT)
            .expect("valid !TerminalPane predicate");
        let shell_ctx = gpui::KeyContext::parse(SHELL_KEY_CONTEXT).expect("VpShell ctx");
        let term_ctx =
            gpui::KeyContext::parse(crate::terminal::TERMINAL_PANE_KEY_CONTEXT).expect("term ctx");

        assert!(
            pred.eval(std::slice::from_ref(&shell_ctx)),
            "shell bindings must match outside TerminalPane"
        );
        assert!(
            !pred.eval(&[shell_ctx, term_ctx]),
            "shell Ctrl+D / Ctrl+[ / Ctrl+] bindings must NOT intercept keys inside TerminalPane"
        );
    }

    #[test]
    fn pin_shortcut_keystrokes_match_platform_emitted_shifted_digits() {
        // Verify unshifted select bindings
        for (mac, non_mac, digit) in [
            ("cmd-1", "ctrl-1", "1"),
            ("cmd-2", "ctrl-2", "2"),
            ("cmd-3", "ctrl-3", "3"),
            ("cmd-4", "ctrl-4", "4"),
            ("cmd-5", "ctrl-5", "5"),
            ("cmd-6", "ctrl-6", "6"),
            ("cmd-7", "ctrl-7", "7"),
            ("cmd-8", "ctrl-8", "8"),
        ] {
            let mac_target = gpui::KeybindingKeystroke::from_keystroke(
                gpui::Keystroke::parse(mac).expect("valid mac select key"),
            );
            let mac_runtime = gpui::Keystroke {
                modifiers: gpui::Modifiers::command(),
                key: digit.to_string(),
                key_char: None,
            };
            assert!(mac_runtime.should_match(&mac_target));

            let ctrl_target = gpui::KeybindingKeystroke::from_keystroke(
                gpui::Keystroke::parse(non_mac).expect("valid ctrl select key"),
            );
            let ctrl_runtime = gpui::Keystroke {
                modifiers: gpui::Modifiers::control(),
                key: digit.to_string(),
                key_char: None,
            };
            assert!(ctrl_runtime.should_match(&ctrl_target));
        }

        // Verify shifted digit bindings match runtime keystrokes where GPUI clears `shift`
        // and sets `key` to the shifted symbol (both US and JIS layouts).
        let us_symbols = ["!", "@", "#", "$", "%", "^", "&", "*"];
        let jis_symbols = ["!", "\"", "#", "$", "%", "&", "'", "("];

        for (layout_id, layout_name, expected_symbols) in [
            ("com.apple.keylayout.US", "U.S.", us_symbols),
            (
                "com.apple.inputmethod.Kotoeri.RomajiTyping.Japanese",
                "Japanese",
                jis_symbols,
            ),
        ] {
            let mac_keys = mac_shifted_assign_keys(layout_id, layout_name);
            let linux_keys = linux_shifted_assign_keys(layout_id, layout_name);
            for (idx, sym) in expected_symbols.iter().enumerate() {
                let mac_target = gpui::KeybindingKeystroke::from_keystroke(
                    gpui::Keystroke::parse(mac_keys[idx]).expect("valid mac shifted key"),
                );
                let mac_runtime = gpui::Keystroke {
                    modifiers: gpui::Modifiers::command(),
                    key: (*sym).to_string(),
                    key_char: None,
                };
                assert!(
                    mac_runtime.should_match(&mac_target),
                    "macOS runtime Cmd+Shift+{} ({sym}) must match {}",
                    idx + 1,
                    mac_keys[idx]
                );

                let linux_target = gpui::KeybindingKeystroke::from_keystroke(
                    gpui::Keystroke::parse(linux_keys[idx]).expect("valid linux shifted key"),
                );
                let linux_runtime = gpui::Keystroke {
                    modifiers: gpui::Modifiers::control(),
                    key: (*sym).to_string(),
                    key_char: None,
                };
                assert!(
                    linux_runtime.should_match(&linux_target),
                    "Linux runtime Ctrl+Shift+{} ({sym}) must match {}",
                    idx + 1,
                    linux_keys[idx]
                );
            }
        }
    }

    #[test]
    fn keymap_rebinding_switches_between_us_and_jis_without_stale_collisions() {
        let mut keymap = gpui::Keymap::default();
        // Keep `cmd-shift-1..8` first (matching `bind_shell_keys`) for NSMenu display.
        keymap.add_bindings([
            KeyBinding::new("cmd-shift-1", AssignPin1, None),
            KeyBinding::new("cmd-shift-2", AssignPin2, None),
            KeyBinding::new("cmd-shift-3", AssignPin3, None),
            KeyBinding::new("cmd-shift-4", AssignPin4, None),
            KeyBinding::new("cmd-shift-5", AssignPin5, None),
            KeyBinding::new("cmd-shift-6", AssignPin6, None),
            KeyBinding::new("cmd-shift-7", AssignPin7, None),
            KeyBinding::new("cmd-shift-8", AssignPin8, None),
        ]);
        let shell_ctx = gpui::KeyContext::parse(SHELL_KEY_CONTEXT).expect("VpShell ctx");
        let cmd_key = |sym: &str| gpui::Keystroke {
            modifiers: gpui::Modifiers::command(),
            key: sym.to_string(),
            key_char: None,
        };
        let resolve = |km: &gpui::Keymap, sym: &str| -> Vec<&'static str> {
            let (matched, _) =
                km.bindings_for_input(&[cmd_key(sym)], std::slice::from_ref(&shell_ctx));
            matched.iter().map(|b| b.action().name()).collect()
        };

        // 1. Start on US layout (`ABC`)
        keymap.add_bindings(shifted_pin_rebind_bindings(
            &MAC_ALL_SHIFTED_DIGIT_KEYS,
            mac_shifted_assign_keys("com.apple.keylayout.ABC", "ABC"),
        ));
        assert_eq!(resolve(&keymap, "@"), vec![gpui::Action::name(&AssignPin2)]);
        assert_eq!(resolve(&keymap, "^"), vec![gpui::Action::name(&AssignPin6)]);
        assert_eq!(resolve(&keymap, "&"), vec![gpui::Action::name(&AssignPin7)]);
        assert_eq!(resolve(&keymap, "*"), vec![gpui::Action::name(&AssignPin8)]);
        assert!(resolve(&keymap, "\"").is_empty());
        assert!(resolve(&keymap, "'").is_empty());
        assert!(resolve(&keymap, "(").is_empty());

        // 2. Switch live to Japanese JIS layout -> `&` moves from #7 to #6; US-only symbols disabled
        keymap.add_bindings(shifted_pin_rebind_bindings(
            &MAC_ALL_SHIFTED_DIGIT_KEYS,
            mac_shifted_assign_keys(
                "com.apple.inputmethod.Kotoeri.RomajiTyping.Japanese",
                "Japanese",
            ),
        ));
        assert_eq!(
            resolve(&keymap, "\""),
            vec![gpui::Action::name(&AssignPin2)]
        );
        assert_eq!(resolve(&keymap, "&"), vec![gpui::Action::name(&AssignPin6)]);
        assert_eq!(resolve(&keymap, "'"), vec![gpui::Action::name(&AssignPin7)]);
        assert_eq!(resolve(&keymap, "("), vec![gpui::Action::name(&AssignPin8)]);
        assert!(resolve(&keymap, "@").is_empty());
        assert!(resolve(&keymap, "^").is_empty());
        assert!(resolve(&keymap, "*").is_empty());

        // 3. Switch live back to US layout -> `&` moves back to #7; JIS-only symbols disabled
        keymap.add_bindings(shifted_pin_rebind_bindings(
            &MAC_ALL_SHIFTED_DIGIT_KEYS,
            mac_shifted_assign_keys("com.apple.keylayout.US", "U.S."),
        ));
        assert_eq!(resolve(&keymap, "@"), vec![gpui::Action::name(&AssignPin2)]);
        assert_eq!(resolve(&keymap, "^"), vec![gpui::Action::name(&AssignPin6)]);
        assert_eq!(resolve(&keymap, "&"), vec![gpui::Action::name(&AssignPin7)]);
        assert_eq!(resolve(&keymap, "*"), vec![gpui::Action::name(&AssignPin8)]);
        assert!(resolve(&keymap, "\"").is_empty());
        assert!(resolve(&keymap, "'").is_empty());
        assert!(resolve(&keymap, "(").is_empty());

        // NSMenu display binding remains `cmd-shift-1` (first binding for `AssignPin1`).
        let first_display = keymap
            .bindings_for_action(&AssignPin1)
            .next()
            .expect("AssignPin1 binding")
            .keystrokes()[0]
            .inner()
            .unparse(gpui::OperatingSystem::Mac);
        assert_eq!(first_display, "cmd-shift-1");

        // Also verify Linux `ctrl-` shifted-digit US <-> JIS rebinding cleanly replaces `&`.
        let mut linux_keymap = gpui::Keymap::default();
        let ctrl_key = |sym: &str| gpui::Keystroke {
            modifiers: gpui::Modifiers::control(),
            key: sym.to_string(),
            key_char: None,
        };
        let resolve_linux = |km: &gpui::Keymap, sym: &str| -> Vec<&'static str> {
            let (matched, _) =
                km.bindings_for_input(&[ctrl_key(sym)], std::slice::from_ref(&shell_ctx));
            matched.iter().map(|b| b.action().name()).collect()
        };
        linux_keymap.add_bindings(shifted_pin_rebind_bindings(
            &LINUX_ALL_SHIFTED_DIGIT_KEYS,
            linux_shifted_assign_keys("us", "English (US)"),
        ));
        assert_eq!(
            resolve_linux(&linux_keymap, "&"),
            vec![gpui::Action::name(&AssignPin7)]
        );
        linux_keymap.add_bindings(shifted_pin_rebind_bindings(
            &LINUX_ALL_SHIFTED_DIGIT_KEYS,
            linux_shifted_assign_keys("jp", "Japanese"),
        ));
        assert_eq!(
            resolve_linux(&linux_keymap, "&"),
            vec![gpui::Action::name(&AssignPin6)]
        );
        assert!(resolve_linux(&linux_keymap, "^").is_empty());
    }

    #[test]
    fn lane_switcher_keybindings_take_precedence_while_preserving_creo_input_editing() {
        use creo_ui_gpui::primitives::input::{
            Backspace as CreoInputBackspace, CREO_INPUT_KEY_CONTEXT, Submit as CreoInputSubmit,
        };

        let mut keymap = gpui::Keymap::default();
        // Register CreoInput's `enter` & `backspace` first (mirroring `cx.init_creo_ui()` before
        // `bind_shell_keys(cx)`), then register `switcher_context_keybindings()`.
        keymap.add_bindings([
            KeyBinding::new("enter", CreoInputSubmit, Some(CREO_INPUT_KEY_CONTEXT)),
            KeyBinding::new(
                "backspace",
                CreoInputBackspace,
                Some(CREO_INPUT_KEY_CONTEXT),
            ),
        ]);
        keymap.add_bindings(switcher_context_keybindings());

        let shell_ctx = gpui::KeyContext::parse(SHELL_KEY_CONTEXT).expect("VpShell ctx");
        let input_ctx = gpui::KeyContext::parse(CREO_INPUT_KEY_CONTEXT).expect("CreoInput");

        let first_action = |key: &'static str, ctx: &[gpui::KeyContext]| -> Option<&'static str> {
            let ks = gpui::Keystroke::parse(key).expect("valid keystroke");
            let (matched, _) = keymap.bindings_for_input(&[ks], ctx);
            matched.first().map(|b| b.action().name())
        };

        // `⌘K` と、Lanes サイドバーのインライン検索は同じキーで動く
        for ctx in [
            lane_switcher::LANE_SWITCHER_KEY_CONTEXT,
            lanes_search::LANES_SEARCH_KEY_CONTEXT,
        ] {
            let search_ctx = gpui::KeyContext::parse(ctx).expect("search ctx");
            let stack = [shell_ctx.clone(), search_ctx, input_ctx.clone()];
            assert_eq!(
                first_action("up", &stack),
                Some(gpui::Action::name(&SwitcherUp))
            );
            assert_eq!(
                first_action("ctrl-p", &stack),
                Some(gpui::Action::name(&SwitcherUp))
            );
            assert_eq!(
                first_action("down", &stack),
                Some(gpui::Action::name(&SwitcherDown))
            );
            assert_eq!(
                first_action("ctrl-n", &stack),
                Some(gpui::Action::name(&SwitcherDown))
            );
            assert_eq!(
                first_action("enter", &stack),
                Some(gpui::Action::name(&SwitcherConfirm))
            );
            assert_eq!(
                first_action("escape", &stack),
                Some(gpui::Action::name(&SwitcherCancel))
            );
            assert_eq!(
                first_action("backspace", &stack),
                Some(gpui::Action::name(&CreoInputBackspace))
            );
        }

        // どちらの context の外でも、`CreoInput` の Enter は通常の `Submit` のまま。
        let outside_stack = [shell_ctx, input_ctx];
        assert_eq!(
            first_action("enter", &outside_stack),
            Some(gpui::Action::name(&CreoInputSubmit))
        );
    }

    #[test]
    fn non_macos_switcher_ctrl_keys_respect_terminal_pane_while_ctrl_shift_works_everywhere() {
        let mut keymap = gpui::Keymap::default();
        keymap.add_bindings([
            KeyBinding::new(
                "ctrl-k",
                ToggleLaneSwitcher,
                Some(NOT_TERMINAL_PANE_CONTEXT),
            ),
            KeyBinding::new("ctrl-shift-k", ToggleLaneSwitcher, None),
            KeyBinding::new(
                "ctrl-s",
                ToggleLaneSwitcher,
                Some(NOT_TERMINAL_PANE_CONTEXT),
            ),
            KeyBinding::new("ctrl-shift-s", ToggleLaneSwitcher, None),
        ]);
        let shell_ctx = gpui::KeyContext::parse(SHELL_KEY_CONTEXT).expect("VpShell ctx");
        let term_ctx =
            gpui::KeyContext::parse(crate::terminal::TERMINAL_PANE_KEY_CONTEXT).expect("term ctx");

        let resolves = |key: &'static str, ctx: &[gpui::KeyContext]| -> bool {
            let ks = gpui::Keystroke::parse(key).expect("valid keystroke");
            let (matched, _) = keymap.bindings_for_input(&[ks], ctx);
            matched
                .iter()
                .any(|b| b.action().name() == gpui::Action::name(&ToggleLaneSwitcher))
        };

        assert!(resolves("ctrl-k", std::slice::from_ref(&shell_ctx)));
        assert!(resolves("ctrl-s", std::slice::from_ref(&shell_ctx)));
        assert!(!resolves("ctrl-k", &[shell_ctx.clone(), term_ctx.clone()]));
        assert!(!resolves("ctrl-s", &[shell_ctx.clone(), term_ctx.clone()]));
        assert!(resolves(
            "ctrl-shift-k",
            &[shell_ctx.clone(), term_ctx.clone()]
        ));
        assert!(resolves("ctrl-shift-s", &[shell_ctx, term_ctx]));
    }

    #[test]
    fn lrail_section_keybindings_match_section_hints_and_resolve_cleanly() {
        let shell_ctx = gpui::KeyContext::parse(SHELL_KEY_CONTEXT).expect("VpShell ctx");
        let term_ctx =
            gpui::KeyContext::parse(crate::terminal::TERMINAL_PANE_KEY_CONTEXT).expect("term ctx");

        let expected: [(NavSection, &'static str); 5] = [
            (NavSection::Lanes, gpui::Action::name(&OpenSectionLanes)),
            (NavSection::World, gpui::Action::name(&OpenSectionWorld)),
            (NavSection::Actions, gpui::Action::name(&OpenSectionActions)),
            (NavSection::Devices, gpui::Action::name(&OpenSectionDevices)),
            (
                NavSection::Settings,
                gpui::Action::name(&OpenSectionSettings),
            ),
        ];

        // macOS bindings resolve everywhere and match lrail::section_shortcut_keystroke(_, true).
        let mut mac_keymap = gpui::Keymap::default();
        mac_keymap.add_bindings(section_keybindings(true));
        for (section, action_name) in expected {
            let key = lrail::section_shortcut_keystroke(section, true);
            let ks = gpui::Keystroke::parse(key).expect("valid macOS keystroke");
            let (matched, _) =
                mac_keymap.bindings_for_input(&[ks], &[shell_ctx.clone(), term_ctx.clone()]);
            assert!(
                matched.iter().any(|b| b.action().name() == action_name),
                "macOS key {key} should dispatch {action_name}"
            );
        }

        // Non-macOS bindings match lrail::section_shortcut_keystroke(_, false);
        // `ctrl-,` respects `!TerminalPane`, while `ctrl-shift-,` works inside TerminalPane too.
        let mut non_mac_keymap = gpui::Keymap::default();
        non_mac_keymap.add_bindings(section_keybindings(false));
        for (section, action_name) in expected {
            let key = lrail::section_shortcut_keystroke(section, false);
            let ks = gpui::Keystroke::parse(key).expect("valid non-macOS keystroke");
            let (matched_shell, _) = non_mac_keymap
                .bindings_for_input(std::slice::from_ref(&ks), std::slice::from_ref(&shell_ctx));
            assert!(
                matched_shell
                    .iter()
                    .any(|b| b.action().name() == action_name),
                "non-macOS key {key} should dispatch {action_name} outside TerminalPane"
            );

            let (matched_term, _) =
                non_mac_keymap.bindings_for_input(&[ks], &[shell_ctx.clone(), term_ctx.clone()]);
            if section == NavSection::Settings {
                assert!(
                    !matched_term
                        .iter()
                        .any(|b| b.action().name() == action_name),
                    "ctrl-, must not steal input inside TerminalPane"
                );
            } else {
                assert!(
                    matched_term
                        .iter()
                        .any(|b| b.action().name() == action_name),
                    "alt-shift section key {key} should also work inside TerminalPane"
                );
            }
        }

        // Verify both literal `ctrl-shift-,` and the shifted punctuation keystroke GPUI emits
        // at runtime on Windows/Linux (`modifiers: control, shift: false, key: "<"` on US/JIS).
        let fallback_literal = gpui::Keystroke::parse("ctrl-shift-,").expect("valid ctrl-shift-,");
        let (matched_literal, _) = non_mac_keymap.bindings_for_input(
            std::slice::from_ref(&fallback_literal),
            &[shell_ctx.clone(), term_ctx.clone()],
        );
        assert!(
            matched_literal
                .iter()
                .any(|b| b.action().name() == gpui::Action::name(&OpenSectionSettings)),
            "ctrl-shift-, should dispatch OpenSectionSettings inside TerminalPane"
        );

        let fallback_emitted = gpui::Keystroke {
            modifiers: gpui::Modifiers::control(),
            key: "<".into(),
            key_char: None,
        };
        let (matched_emitted, _) =
            non_mac_keymap.bindings_for_input(&[fallback_emitted], &[shell_ctx, term_ctx]);
        assert!(
            matched_emitted
                .iter()
                .any(|b| b.action().name() == gpui::Action::name(&OpenSectionSettings)),
            "runtime-emitted ctrl-< (Ctrl+Shift+,) should dispatch OpenSectionSettings inside TerminalPane"
        );
    }

    /// `bind_shell_keys` の platform 別ブロックにある基本の shell 鍵（テスト用の写し）。
    /// ヘッダ（`header_shortcut_keybindings`）と section / promote / switcher は別関数から足す。
    fn base_shell_bindings_for_test(is_macos: bool) -> Vec<KeyBinding> {
        if is_macos {
            vec![
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("cmd-[", ToggleSidebar, None),
                KeyBinding::new("cmd-]", ToggleRrail, None),
                KeyBinding::new("cmd-d", QuickNewPane, None),
                KeyBinding::new("cmd-k", ToggleLaneSwitcher, None),
                KeyBinding::new("cmd-s", ToggleLaneSwitcher, None),
                KeyBinding::new("cmd-1", SelectPin1, None),
                KeyBinding::new("cmd-2", SelectPin2, None),
                KeyBinding::new("cmd-3", SelectPin3, None),
                KeyBinding::new("cmd-4", SelectPin4, None),
                KeyBinding::new("cmd-5", SelectPin5, None),
                KeyBinding::new("cmd-6", SelectPin6, None),
                KeyBinding::new("cmd-7", SelectPin7, None),
                KeyBinding::new("cmd-8", SelectPin8, None),
                KeyBinding::new("ctrl-cmd-1", AssignPin1, None),
                KeyBinding::new("ctrl-cmd-2", AssignPin2, None),
                KeyBinding::new("ctrl-cmd-3", AssignPin3, None),
                KeyBinding::new("ctrl-cmd-4", AssignPin4, None),
                KeyBinding::new("ctrl-cmd-5", AssignPin5, None),
                KeyBinding::new("ctrl-cmd-6", AssignPin6, None),
                KeyBinding::new("ctrl-cmd-7", AssignPin7, None),
                KeyBinding::new("ctrl-cmd-8", AssignPin8, None),
            ]
        } else {
            vec![
                KeyBinding::new("ctrl-q", Quit, Some(NOT_TERMINAL_PANE_CONTEXT)),
                KeyBinding::new("ctrl-[", ToggleSidebar, Some(NOT_TERMINAL_PANE_CONTEXT)),
                KeyBinding::new("ctrl-]", ToggleRrail, Some(NOT_TERMINAL_PANE_CONTEXT)),
                KeyBinding::new("ctrl-d", QuickNewPane, Some(NOT_TERMINAL_PANE_CONTEXT)),
                KeyBinding::new("ctrl-shift-d", QuickNewPane, None),
                KeyBinding::new(
                    "ctrl-k",
                    ToggleLaneSwitcher,
                    Some(NOT_TERMINAL_PANE_CONTEXT),
                ),
                KeyBinding::new("ctrl-shift-k", ToggleLaneSwitcher, None),
                KeyBinding::new(
                    "ctrl-s",
                    ToggleLaneSwitcher,
                    Some(NOT_TERMINAL_PANE_CONTEXT),
                ),
                KeyBinding::new("ctrl-shift-s", ToggleLaneSwitcher, None),
                KeyBinding::new("ctrl-1", SelectPin1, None),
                KeyBinding::new("ctrl-2", SelectPin2, None),
                KeyBinding::new("ctrl-3", SelectPin3, None),
                KeyBinding::new("ctrl-4", SelectPin4, None),
                KeyBinding::new("ctrl-5", SelectPin5, None),
                KeyBinding::new("ctrl-6", SelectPin6, None),
                KeyBinding::new("ctrl-7", SelectPin7, None),
                KeyBinding::new("ctrl-8", SelectPin8, None),
                KeyBinding::new("ctrl-shift-1", AssignPin1, None),
                KeyBinding::new("ctrl-shift-2", AssignPin2, None),
                KeyBinding::new("ctrl-shift-3", AssignPin3, None),
                KeyBinding::new("ctrl-shift-4", AssignPin4, None),
                KeyBinding::new("ctrl-shift-5", AssignPin5, None),
                KeyBinding::new("ctrl-shift-6", AssignPin6, None),
                KeyBinding::new("ctrl-shift-7", AssignPin7, None),
                KeyBinding::new("ctrl-shift-8", AssignPin8, None),
            ]
        }
    }

    #[test]
    fn rrail_focus_keybindings_resolve_uniquely_and_keep_toggle_rrail() {
        let shell_ctx = gpui::KeyContext::parse(SHELL_KEY_CONTEXT).expect("VpShell ctx");
        let term_ctx =
            gpui::KeyContext::parse(crate::terminal::TERMINAL_PANE_KEY_CONTEXT).expect("term ctx");
        for is_macos in [true, false] {
            let mut keymap = gpui::Keymap::default();
            if is_macos {
                keymap.add_bindings([
                    KeyBinding::new("cmd-[", ToggleSidebar, None),
                    KeyBinding::new("cmd-]", ToggleRrail, None),
                    KeyBinding::new("cmd-shift-b", ToggleBoard, None),
                ]);
            } else {
                keymap.add_bindings([
                    KeyBinding::new("ctrl-[", ToggleSidebar, Some(NOT_TERMINAL_PANE_CONTEXT)),
                    KeyBinding::new("ctrl-]", ToggleRrail, Some(NOT_TERMINAL_PANE_CONTEXT)),
                ]);
            }
            keymap.add_bindings(section_keybindings(is_macos));
            keymap.add_bindings(promote_lead_keybindings(is_macos));
            keymap.add_bindings(switcher_context_keybindings());
            keymap.add_bindings(rrail_focus_keybindings(is_macos));

            let resolve = |key: &'static str, ctx: &[gpui::KeyContext]| -> Vec<String> {
                let ks = gpui::Keystroke::parse(key).expect("valid keystroke");
                let (matched, _) = keymap.bindings_for_input(std::slice::from_ref(&ks), ctx);
                matched
                    .iter()
                    .map(|b| b.action().name().to_string())
                    .collect()
            };
            let (prev, next, toggle) = if is_macos {
                ("alt-cmd-[", "alt-cmd-]", "cmd-]")
            } else {
                ("ctrl-alt-pageup", "ctrl-alt-pagedown", "ctrl-]")
            };
            let ctx = [shell_ctx.clone()];
            assert_eq!(
                resolve(prev, &ctx),
                vec![gpui::Action::name(&FocusPrevRrailTool).to_string()]
            );
            assert_eq!(
                resolve(next, &ctx),
                vec![gpui::Action::name(&FocusNextRrailTool).to_string()]
            );
            // 既存の R-Peek 開閉は奪わない
            assert_eq!(
                resolve(toggle, &ctx),
                vec![gpui::Action::name(&ToggleRrail).to_string()]
            );
            // 表示ヒントと実際の割り当てを揃える
            let hint = |dir| rrail::rrail_cycle_shortcut_hint(dir, is_macos);
            if is_macos {
                assert_eq!(hint(rrail::RrailCycleDir::Prev), "⌥⌘[");
                assert_eq!(hint(rrail::RrailCycleDir::Next), "⌥⌘]");
                // macOS は Terminal の中でも効く
                let in_term = [shell_ctx.clone(), term_ctx.clone()];
                assert_eq!(
                    resolve(next, &in_term),
                    vec![gpui::Action::name(&FocusNextRrailTool).to_string()]
                );
            } else {
                assert_eq!(hint(rrail::RrailCycleDir::Prev), "Ctrl+Alt+PageUp");
                assert_eq!(hint(rrail::RrailCycleDir::Next), "Ctrl+Alt+PageDown");
                // AltGr（= Ctrl+Alt）で打つ `[` / `]` は奪わない
                for key in ["ctrl-alt-[", "ctrl-alt-]"] {
                    assert!(resolve(key, &ctx).is_empty(), "{key} は文字入力に残す");
                }
                // Windows / Linux は Terminal に渡す
                let in_term = [shell_ctx.clone(), term_ctx.clone()];
                assert!(resolve(next, &in_term).is_empty());
            }
        }
    }

    #[test]
    fn promote_lead_keybindings_resolve_cleanly_without_collisions() {
        let shell_ctx = gpui::KeyContext::parse(SHELL_KEY_CONTEXT).expect("VpShell ctx");
        let term_ctx =
            gpui::KeyContext::parse(crate::terminal::TERMINAL_PANE_KEY_CONTEXT).expect("term ctx");
        let switcher_ctx =
            gpui::KeyContext::parse(lane_switcher::LANE_SWITCHER_KEY_CONTEXT).expect("switcher");
        let input_ctx =
            gpui::KeyContext::parse(creo_ui_gpui::primitives::input::CREO_INPUT_KEY_CONTEXT)
                .expect("CreoInput");
        let promote_action_name = gpui::Action::name(&PromoteFocusedSessionToLead);

        // macOS keymap with all shell + section + promote + switcher bindings
        let mut mac_keymap = gpui::Keymap::default();
        mac_keymap.add_bindings(base_shell_bindings_for_test(true));
        mac_keymap.add_bindings(header_shortcut_keybindings(true));
        mac_keymap.add_bindings(section_keybindings(true));
        mac_keymap.add_bindings(promote_lead_keybindings(true));
        mac_keymap.add_bindings(switcher_context_keybindings());

        let mac_ks = gpui::Keystroke::parse(workspace::promote_lead_shortcut_keystroke(true))
            .expect("valid cmd-shift-p keystroke");
        for ctx in [
            vec![shell_ctx.clone()],
            vec![shell_ctx.clone(), term_ctx.clone()],
        ] {
            let (matched, _) = mac_keymap.bindings_for_input(std::slice::from_ref(&mac_ks), &ctx);
            let names: Vec<&str> = matched.iter().map(|b| b.action().name()).collect();
            assert_eq!(
                names,
                vec![promote_action_name],
                "macOS cmd-shift-p must resolve uniquely to PromoteFocusedSessionToLead"
            );
        }
        for occluded_ctx in [
            vec![shell_ctx.clone(), switcher_ctx.clone()],
            vec![shell_ctx.clone(), switcher_ctx.clone(), input_ctx.clone()],
        ] {
            let (matched, _) =
                mac_keymap.bindings_for_input(std::slice::from_ref(&mac_ks), &occluded_ctx);
            assert!(
                matched.is_empty(),
                "macOS cmd-shift-p must NOT fire while LaneSwitcher overlay is open"
            );
        }
        assert!(
            mac_keymap
                .bindings_for_action(&PromoteFocusedSessionToLead)
                .next()
                .is_some(),
            "NSMenu display binding for PromoteFocusedSessionToLead must be registered"
        );

        // Non-macOS (Windows / Linux) keymap with all shell + section + promote + switcher bindings
        let mut non_mac_keymap = gpui::Keymap::default();
        non_mac_keymap.add_bindings(base_shell_bindings_for_test(false));
        non_mac_keymap.add_bindings(header_shortcut_keybindings(false));
        non_mac_keymap.add_bindings(section_keybindings(false));
        non_mac_keymap.add_bindings(promote_lead_keybindings(false));
        non_mac_keymap.add_bindings(switcher_context_keybindings());

        let non_mac_ks = gpui::Keystroke::parse(workspace::promote_lead_shortcut_keystroke(false))
            .expect("valid alt-shift-p keystroke");
        for ctx in [
            vec![shell_ctx.clone()],
            vec![shell_ctx.clone(), term_ctx.clone()],
        ] {
            let (matched, _) =
                non_mac_keymap.bindings_for_input(std::slice::from_ref(&non_mac_ks), &ctx);
            let names: Vec<&str> = matched.iter().map(|b| b.action().name()).collect();
            assert_eq!(
                names,
                vec![promote_action_name],
                "non-macOS alt-shift-p must resolve uniquely to PromoteFocusedSessionToLead"
            );
        }
        for occluded_ctx in [
            vec![shell_ctx.clone(), switcher_ctx.clone()],
            vec![shell_ctx.clone(), switcher_ctx, input_ctx],
        ] {
            let (matched, _) =
                non_mac_keymap.bindings_for_input(std::slice::from_ref(&non_mac_ks), &occluded_ctx);
            assert!(
                matched.is_empty(),
                "non-macOS alt-shift-p must NOT fire while LaneSwitcher overlay is open"
            );
        }

        // Ctrl+Shift+P must NOT be hijacked on non-macOS (leaves terminal/editor shortcuts intact).
        let ctrl_shift_p = gpui::Keystroke::parse("ctrl-shift-p").expect("valid ctrl-shift-p");
        let (ctrl_matched, _) =
            non_mac_keymap.bindings_for_input(&[ctrl_shift_p], &[shell_ctx, term_ctx]);
        assert!(
            ctrl_matched.is_empty(),
            "ctrl-shift-p must remain unbound on non-macOS"
        );
    }

    #[test]
    fn rrail_tab_keybindings_resolve_uniquely_against_all_shell_keys() {
        let shell_ctx = gpui::KeyContext::parse(SHELL_KEY_CONTEXT).expect("VpShell ctx");
        let term_ctx =
            gpui::KeyContext::parse(crate::terminal::TERMINAL_PANE_KEY_CONTEXT).expect("term ctx");

        let action_name = |tab: rrail::RrailTab| {
            use rrail::RrailTab;
            match tab {
                RrailTab::Prs => gpui::Action::name(&ToggleRrailPrs),
                RrailTab::Code => gpui::Action::name(&ToggleRrailCode),
                RrailTab::Skills => gpui::Action::name(&ToggleRrailSkills),
                RrailTab::Subagents => gpui::Action::name(&ToggleRrailSubagents),
                RrailTab::Chains => gpui::Action::name(&ToggleRrailChains),
                RrailTab::Logs => gpui::Action::name(&ToggleRrailLogs),
                RrailTab::Inspector => gpui::Action::name(&ToggleRrailInspector),
                RrailTab::Plugins => gpui::Action::name(&ToggleRrailPlugins),
            }
        };

        for is_macos in [true, false] {
            let mut keymap = gpui::Keymap::default();
            keymap.add_bindings(base_shell_bindings_for_test(is_macos));
            keymap.add_bindings(header_shortcut_keybindings(is_macos));
            keymap.add_bindings(section_keybindings(is_macos));
            keymap.add_bindings(promote_lead_keybindings(is_macos));
            keymap.add_bindings(rrail_focus_keybindings(is_macos));
            keymap.add_bindings(switcher_context_keybindings());
            keymap.add_bindings(rrail_tab_keybindings(is_macos));

            for tab in rrail::RrailTab::ALL {
                let key = tab.shortcut_keystroke(is_macos);
                let ks = gpui::Keystroke::parse(key).expect("valid rail keystroke");
                let resolve = |ctx: &[gpui::KeyContext]| -> Vec<&'static str> {
                    let (matched, _) = keymap.bindings_for_input(std::slice::from_ref(&ks), ctx);
                    matched.iter().map(|b| b.action().name()).collect()
                };
                assert_eq!(
                    resolve(std::slice::from_ref(&shell_ctx)),
                    vec![action_name(tab)],
                    "{key} must resolve uniquely (macos={is_macos})"
                );
                // macOS は Terminal 内でも効き、Windows / Linux は Terminal に渡す
                let in_term = resolve(&[shell_ctx.clone(), term_ctx.clone()]);
                assert_eq!(
                    !in_term.is_empty(),
                    is_macos,
                    "{key} inside TerminalPane (macos={is_macos})"
                );
            }
        }
    }

    #[test]
    fn header_shortcut_keybindings_resolve_uniquely_and_respect_terminal_pane() {
        use workspace::HeaderShortcut;
        let shell_ctx = gpui::KeyContext::parse(SHELL_KEY_CONTEXT).expect("VpShell ctx");
        let term_ctx =
            gpui::KeyContext::parse(crate::terminal::TERMINAL_PANE_KEY_CONTEXT).expect("term ctx");
        let action_name = |shortcut: HeaderShortcut| match shortcut {
            HeaderShortcut::Board => gpui::Action::name(&ToggleBoard),
            HeaderShortcut::Terminal => gpui::Action::name(&OpenInTerminal),
            HeaderShortcut::LaneSummary => gpui::Action::name(&ToggleLaneSummary),
        };

        for is_macos in [true, false] {
            // 基本の shell 鍵・section / promote / switcher と一緒に積んでも衝突しない
            let mut keymap = gpui::Keymap::default();
            keymap.add_bindings(base_shell_bindings_for_test(is_macos));
            keymap.add_bindings(header_shortcut_keybindings(is_macos));
            keymap.add_bindings(section_keybindings(is_macos));
            keymap.add_bindings(promote_lead_keybindings(is_macos));
            keymap.add_bindings(switcher_context_keybindings());

            for shortcut in HeaderShortcut::ALL {
                let ks = gpui::Keystroke::parse(shortcut.keystroke(is_macos))
                    .expect("valid header keystroke");
                let (matched, _) = keymap.bindings_for_input(
                    std::slice::from_ref(&ks),
                    std::slice::from_ref(&shell_ctx),
                );
                let names: Vec<&str> = matched.iter().map(|b| b.action().name()).collect();
                assert_eq!(
                    names,
                    vec![action_name(shortcut)],
                    "{} must resolve uniquely (macos={is_macos})",
                    shortcut.keystroke(is_macos)
                );

                let (in_term, _) = keymap.bindings_for_input(
                    std::slice::from_ref(&ks),
                    &[shell_ctx.clone(), term_ctx.clone()],
                );
                // macOS の Cmd 鍵は terminal に届かないのでどこでも効く。非 macOS は Board（既存）以外を奪わない
                let expect_in_term = is_macos || shortcut == HeaderShortcut::Board;
                assert_eq!(
                    in_term
                        .iter()
                        .any(|b| b.action().name() == action_name(shortcut)),
                    expect_in_term,
                    "{} inside TerminalPane (macos={is_macos})",
                    shortcut.keystroke(is_macos)
                );
            }

            // NSMenu の表示用に、各 action に binding がある
            assert!(keymap.bindings_for_action(&OpenInTerminal).next().is_some());
            assert!(
                keymap
                    .bindings_for_action(&ToggleLaneSummary)
                    .next()
                    .is_some()
            );
        }
    }

    // mem_1Ci62hwDbuorcAr2GULnyS: 複数 Window 別テーマ同時解決 + フォーカス Window フォールバック同期 + クローズ掃除
    #[test]
    fn per_window_themes_stay_isolated_while_focused_fallback_and_close_cleanup_sync() {
        use creo_ui_gpui::{CreoTheme, CreoThemeId, tokens::Rgb};

        let mut global = CreoThemeGlobal::default();
        let win_a = gpui::WindowId::from(1);
        let win_b = gpui::WindowId::from(2);

        // Window A = MintDark, Window B = SoraLight
        assert!(global.set_window_theme_id(win_a, CreoThemeId::MintDark));
        assert!(global.set_window_theme_id(win_b, CreoThemeId::SoraLight));

        // Focusing Window B syncs global fallback (`cx.creo_theme()` for forbidden panels) to SoraLight,
        // while Window A's `resolve_theme_for_window_id(win_a)` stays MintDark!
        assert!(sync_global_fallback_to_window_in(&mut global, win_b));
        assert!(!sync_global_fallback_to_window_in(&mut global, win_b)); // idempotent
        assert_eq!(global.theme, CreoTheme::SORA_LIGHT);
        assert_eq!(global.theme_id, CreoThemeId::SoraLight);
        assert_eq!(
            global.resolve_theme_for_window_id(win_a),
            CreoTheme::MINT_DARK
        );
        assert_eq!(
            global.resolve_theme_id_for_window_id(win_a),
            CreoThemeId::MintDark
        );
        assert_eq!(
            global.resolve_theme_for_window_id(win_b),
            CreoTheme::SORA_LIGHT
        );

        // Theme Studio Live Preview custom theme on focused Window B syncs to fallback without touching Window A.
        let mut preview = CreoTheme::SORA_LIGHT;
        preview.id = "studio-live";
        preview.brand_primary = Rgb::new(240, 90, 40);
        global.set_window_custom_theme(win_b, preview);
        assert!(sync_global_fallback_to_window_in(&mut global, win_b));
        assert_eq!(global.theme, preview);
        assert_eq!(
            global.resolve_theme_for_window_id(win_a),
            CreoTheme::MINT_DARK
        );

        // Closing focused Window B removes `window_themes[win_b]` and restores fallback to remaining Window A.
        assert!(on_gpui_window_closed_theme_cleanup(
            &mut global,
            win_b,
            Some(win_a),
        ));
        assert!(global.window_theme_override(win_b).is_none());
        assert_eq!(global.theme, CreoTheme::MINT_DARK);
        assert_eq!(global.theme_id, CreoThemeId::MintDark);

        // Closing last window cleans up idempotently.
        assert!(on_gpui_window_closed_theme_cleanup(
            &mut global,
            win_a,
            None
        ));
        assert!(!on_gpui_window_closed_theme_cleanup(
            &mut global,
            win_a,
            None
        ));
        assert!(global.window_themes.is_empty());
    }

    #[test]
    fn unfocused_window_render_scopes_global_fallback_without_bleeding_focused_theme() {
        use creo_ui_gpui::{CreoTheme, CreoThemeId, tokens::Rgb};

        let mut global = CreoThemeGlobal::default();
        let win_a = gpui::WindowId::from(10);
        let win_b = gpui::WindowId::from(20);

        global.set_window_theme_id(win_a, CreoThemeId::MintDark);
        let mut preview_b = CreoTheme::SORA_LIGHT;
        preview_b.id = "studio-b";
        preview_b.brand_primary = Rgb::new(220, 80, 30);
        global.set_window_theme_id(win_b, CreoThemeId::SoraLight);
        global.set_window_custom_theme(win_b, preview_b);

        // Window B is focused -> global fallback holds Window B's custom SoraLight preview.
        assert!(sync_global_fallback_to_window_in(&mut global, win_b));
        assert_eq!(global.theme, preview_b);

        // Unfocused Window A re-renders its sidebar (`lanes_panel` / `actions_panel` / `world_panel` read `global.theme`).
        let sampled_during_unfocused_a =
            with_render_window_theme_fallback_in(&mut global, win_a, Some(win_b), |g| g.theme);
        assert_eq!(
            sampled_during_unfocused_a,
            CreoTheme::MINT_DARK,
            "unfocused Window A sidebar must read Window A's MintDark theme, not focused Window B's SoraLight"
        );
        assert_eq!(
            global.theme, preview_b,
            "focused Window B's custom preview fallback must be restored immediately after unfocused render"
        );

        // Closing unfocused Window A while Window B stays focused removes win_a and keeps win_b's fallback intact.
        assert!(on_gpui_window_closed_theme_cleanup(
            &mut global,
            win_a,
            Some(win_b)
        ));
        assert!(global.window_theme_override(win_a).is_none());
        assert_eq!(global.theme, preview_b);
    }

    #[test]
    fn collect_live_lane_targets_includes_running_repos_and_skips_stopped_ones() {
        use crate::daemon_wire::LaneInfo;
        use crate::lane_address::LaneAddressWire;
        use crate::pane::{RepoPaneState, SidebarState};

        let mk_lane = |repo: &str, name: &str| LaneInfo {
            address: LaneAddressWire {
                repo: repo.into(),
                name: name.into(),
                key: format!("{repo}/lane/{name}"),
            },
            state: "running".into(),
            agent: "claude".into(),
            created_at: String::new(),
            pid: None,
            cwd: String::new(),
            sub_status: None,
            branch: None,
            engine_session_id: None,
            agent_name: None,
            sessions: None,
            flow_state: None,
        };

        let mut running = RepoPaneState::new("/repos/vp", "vp");
        running.state = Some("running".into());
        let mut stopped = RepoPaneState::new("/repos/old", "old");
        stopped.state = Some("stopped".into());

        let mut state = SidebarState {
            processes: vec![running, stopped],
            ..SidebarState::default()
        };
        state.lanes_by_repo.insert(
            "/repos/vp".into(),
            vec![mk_lane("vp", "docs"), mk_lane("vp", "lead")],
        );
        state
            .lanes_by_repo
            .insert("/repos/old".into(), vec![mk_lane("old", "lead")]);

        let targets = collect_live_lane_targets(&state);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].address, "vp/lane/docs");
        assert_eq!(targets[0].lane_name, "docs");
        assert_eq!(targets[1].address, "vp/lane/lead");
    }
}
