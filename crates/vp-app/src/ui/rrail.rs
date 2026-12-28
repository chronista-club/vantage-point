//! R-Rail で選んだツールを R-Peek にレール順で積む。見出しは状態を残して折りたためる。
mod focus;
mod stack;
pub(crate) use focus::CycleDir as RrailCycleDir;
use stack::{Mode, Stack};
use std::collections::HashMap;
use std::path::PathBuf;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoInput, CreoInspectableExt, CreoListGap, CreoPill, CreoPillSize,
    CreoPillVariant, CreoScrollList, CreoSegmentOption, CreoSegmented, CreoSegmentedSize,
    CreoSurface, SurfaceElevation, SurfacePadding, logical_px, readable_brand_text, to_hsla,
    to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, CursorStyle, DispatchPhase, Entity, Focusable,
    InteractiveElement, IntoElement, MouseButton, MouseMoveEvent, MouseUpEvent, ParentElement,
    Pixels, Point, Role, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window,
    canvas, div,
};
use serde_json::Value;

use super::VpShell;
use super::agent_skills::{
    AgentSkillsSnapshot, DiscoveredPlugin, DiscoveredSkill, SkillDiscoveryContext,
    SkillsViewFilter, build_composer_skill_insertion, discover_agent_skills, filter_plugins,
    filter_skills, read_skill_preview_file, should_apply_scan_result, truncate_utf8_chars,
};
use super::buffer::{RichText, rich_text_from_highlights};
use super::code_highlight;
use super::workspace::find_active_lane_in;
use crate::chat::markdown::SelectableTextCache;
use crate::chat::model::SubagentListFilter;
use crate::file_explorer::EntryKind;

pub const RRAIL_WIDTH_PX: f32 = 36.0;
pub const RRAIL_DRAWER_WIDTH_PX: f32 = super::editor_host::DEFAULT_RRAIL_DRAWER_WIDTH_PX;
pub const RRAIL_DRAWER_WIDTH_MIN: f32 = super::editor_host::RRAIL_DRAWER_WIDTH_MIN as f32;
pub const RRAIL_DRAWER_WIDTH_MAX: f32 = super::editor_host::RRAIL_DRAWER_WIDTH_MAX as f32;
const RRAIL_RESIZE_HANDLE_PX: f32 = 6.0;
const MAX_VISIBLE_CODE_FILES: usize = 200;

/// Compute the clamped, step-4 snapped R-Peek drawer width from a left-edge drag delta.
/// Because the drawer is anchored on the right edge, dragging left (`current_x < start_x`)
/// widens it and dragging right narrows it.
#[must_use]
pub fn compute_dragged_rrail_width(start_width: f32, start_x: f32, current_x: f32) -> f32 {
    if !start_width.is_finite() || !start_x.is_finite() || !current_x.is_finite() {
        return RRAIL_DRAWER_WIDTH_PX;
    }
    let delta = start_x - current_x;
    super::editor_host::snap_rrail_drawer_width(start_width + delta)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RrailResizeDrag {
    pub start_x: f32,
    pub start_width: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RrailTab {
    #[default]
    Prs,
    Code,
    Skills,
    Subagents,
    /// 明示定義の chain と run の進み具合（design 98）。
    Chains,
    Logs,
    Inspector,
    /// R-Peek Plugin Host（`vp-rpeek` v1、`ui/rpeek_host/`）。発見した plugin が 1 つも無ければレールに出さない。
    /// 見出しの title / icon は plugin のマニフェストに従う（[`VpShell::rrail_tab_label`]）。
    Plugins,
}

impl RrailTab {
    fn icon(self) -> CreoIconName {
        match self {
            Self::Prs => CreoIconName::GitBranch,
            Self::Code => CreoIconName::FolderOpen,
            Self::Skills => CreoIconName::Sparkles,
            Self::Subagents => CreoIconName::Cpu,
            Self::Chains => CreoIconName::Link,
            Self::Logs => CreoIconName::Terminal,
            Self::Inspector => CreoIconName::Faders,
            Self::Plugins => super::rpeek_host::model::FALLBACK_PLUGIN_ICON,
        }
    }

    pub const ALL: [Self; 8] = [
        Self::Prs,
        Self::Code,
        Self::Skills,
        Self::Subagents,
        Self::Chains,
        Self::Logs,
        Self::Inspector,
        Self::Plugins,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Prs => "PRs",
            Self::Code => "Code",
            Self::Skills => "Skills",
            Self::Subagents => "Agents",
            Self::Chains => "Chains",
            Self::Logs => "Logs",
            Self::Inspector => "Inspect",
            Self::Plugins => "Plugins",
        }
    }

    #[must_use]
    pub const fn drawer_tab_id(self) -> &'static str {
        match self {
            Self::Prs => "rrail-drawer-tab-prs",
            Self::Code => "rrail-drawer-tab-code",
            Self::Skills => "rrail-drawer-tab-skills",
            Self::Subagents => "rrail-drawer-tab-subagents",
            Self::Chains => "rrail-drawer-tab-chains",
            Self::Logs => "rrail-drawer-tab-logs",
            Self::Inspector => "rrail-drawer-tab-inspector",
            Self::Plugins => "rrail-drawer-tab-plugins",
        }
    }

    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Prs => 0,
            Self::Code => 1,
            Self::Skills => 2,
            Self::Subagents => 3,
            Self::Chains => 4,
            Self::Logs => 5,
            Self::Inspector => 6,
            Self::Plugins => 7,
        }
    }

    /// このタブを開くショートカット（GPUI の keystroke 表記）。keymap（`ui::rrail_tab_keybindings`）と
    /// レールの案内はここから読む。macOS は巡回の `⌥⌘[` / `⌥⌘]` と同じ `⌥⌘`。Windows / Linux は
    /// `Alt+Shift` の P / A / L が使用済みなので `Ctrl+Alt+Shift`（Windows の AltGr を兼ねる配列では、
    /// GPUI が入力欄での文字入力を優先する）。
    #[must_use]
    pub(crate) const fn shortcut_keystroke(self, is_macos: bool) -> &'static str {
        match (self, is_macos) {
            (Self::Prs, true) => "alt-cmd-p",
            (Self::Code, true) => "alt-cmd-e",
            (Self::Skills, true) => "alt-cmd-s",
            (Self::Subagents, true) => "alt-cmd-a",
            (Self::Chains, true) => "alt-cmd-c",
            (Self::Logs, true) => "alt-cmd-l",
            (Self::Inspector, true) => "alt-cmd-i",
            (Self::Plugins, true) => "alt-cmd-u",
            (Self::Prs, false) => "ctrl-alt-shift-p",
            (Self::Code, false) => "ctrl-alt-shift-e",
            (Self::Skills, false) => "ctrl-alt-shift-s",
            (Self::Subagents, false) => "ctrl-alt-shift-a",
            (Self::Chains, false) => "ctrl-alt-shift-c",
            (Self::Logs, false) => "ctrl-alt-shift-l",
            (Self::Inspector, false) => "ctrl-alt-shift-i",
            (Self::Plugins, false) => "ctrl-alt-shift-u",
        }
    }

    #[must_use]
    pub(crate) const fn shortcut_hint(self, is_macos: bool) -> &'static str {
        match (self, is_macos) {
            (Self::Prs, true) => "⌥⌘P",
            (Self::Code, true) => "⌥⌘E",
            (Self::Skills, true) => "⌥⌘S",
            (Self::Subagents, true) => "⌥⌘A",
            (Self::Chains, true) => "⌥⌘C",
            (Self::Logs, true) => "⌥⌘L",
            (Self::Inspector, true) => "⌥⌘I",
            (Self::Plugins, true) => "⌥⌘U",
            (Self::Prs, false) => "Ctrl+Alt+Shift+P",
            (Self::Code, false) => "Ctrl+Alt+Shift+E",
            (Self::Skills, false) => "Ctrl+Alt+Shift+S",
            (Self::Subagents, false) => "Ctrl+Alt+Shift+A",
            (Self::Chains, false) => "Ctrl+Alt+Shift+C",
            (Self::Logs, false) => "Ctrl+Alt+Shift+L",
            (Self::Inspector, false) => "Ctrl+Alt+Shift+I",
            (Self::Plugins, false) => "Ctrl+Alt+Shift+U",
        }
    }

    /// アイコンの下に添える案内の行。非 macOS の全文はレール幅（36px）に入らないので 2 行にする。
    #[must_use]
    pub(crate) const fn rail_hint_lines(self, is_macos: bool) -> &'static [&'static str] {
        match (self, is_macos) {
            (Self::Prs, true) => &["⌥⌘P"],
            (Self::Code, true) => &["⌥⌘E"],
            (Self::Skills, true) => &["⌥⌘S"],
            (Self::Subagents, true) => &["⌥⌘A"],
            (Self::Chains, true) => &["⌥⌘C"],
            (Self::Logs, true) => &["⌥⌘L"],
            (Self::Inspector, true) => &["⌥⌘I"],
            (Self::Plugins, true) => &["⌥⌘U"],
            (Self::Prs, false) => &["Ctrl⇧", "Alt+P"],
            (Self::Code, false) => &["Ctrl⇧", "Alt+E"],
            (Self::Skills, false) => &["Ctrl⇧", "Alt+S"],
            (Self::Subagents, false) => &["Ctrl⇧", "Alt+A"],
            (Self::Chains, false) => &["Ctrl⇧", "Alt+C"],
            (Self::Logs, false) => &["Ctrl⇧", "Alt+L"],
            (Self::Inspector, false) => &["Ctrl⇧", "Alt+I"],
            (Self::Plugins, false) => &["Ctrl⇧", "Alt+U"],
        }
    }

    #[must_use]
    pub(crate) fn aria_label(self, is_macos: bool) -> String {
        format!("{} ({})", self.label(), self.shortcut_hint(is_macos))
    }

    /// `vp-app.kdl` の `rrail-tab-width tab=…` の値に使う安定な識別子。
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Prs => "prs",
            Self::Code => "code",
            Self::Skills => "skills",
            Self::Subagents => "subagents",
            Self::Chains => "chains",
            Self::Logs => "logs",
            Self::Inspector => "inspector",
            Self::Plugins => "plugins",
        }
    }

    /// [`Self::slug`] の逆。未知の slug は `None`。
    #[must_use]
    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tab| tab.slug() == slug)
    }

    #[must_use]
    pub const fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Prs,
            1 => Self::Code,
            2 => Self::Skills,
            3 => Self::Subagents,
            4 => Self::Chains,
            5 => Self::Logs,
            6 => Self::Inspector,
            _ => Self::Plugins,
        }
    }
}

/// タブ切替時の幅 Transition の長さ（秒）。
pub const RRAIL_WIDTH_TRANSITION_SECS: f64 = 0.24;
/// 幅 Transition の 1 コマ（~60fps）。
const RRAIL_WIDTH_TRANSITION_FRAME: std::time::Duration = std::time::Duration::from_millis(16);
/// `vp-rhythm` の Settle（減速）。`gravity_progress(u, -1.0) = 1 - (1 - u)^2.15`。
const RRAIL_WIDTH_TRANSITION_GRAVITY: f32 = -1.0;

/// タブ切替で R-Peek の幅を滑らかに変える途中の状態。`generation` が古いループを止める。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RrailWidthTransition {
    pub from_px: f32,
    pub to_px: f32,
    pub started_at: f64,
    pub generation: u64,
}

impl RrailWidthTransition {
    /// `now`（`ambient_elapsed_secs` の時刻）での幅と、終わったか。
    #[must_use]
    pub fn sample(&self, now: f64) -> (f32, bool) {
        let elapsed = now - self.started_at;
        let u = if elapsed.is_finite() {
            (elapsed / RRAIL_WIDTH_TRANSITION_SECS) as f32
        } else {
            1.0
        };
        if u >= 1.0 {
            return (self.to_px, true);
        }
        let p = super::ambient_path::gravity_progress(u, RRAIL_WIDTH_TRANSITION_GRAVITY);
        (self.from_px + (self.to_px - self.from_px) * p, false)
    }
}

/// タブ選択で幅をどう変えるか。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RrailWidthChange {
    /// 即座に `target` へ（RAF なし）。
    Snap(f32),
    /// `from` → `to` を Transition で。
    Animate { from: f32, to: f32 },
}

/// リサイズハンドルを離したあとの表示幅。
///
/// ポインタがほぼ動いていなければ（単クリックで Transition を中断したとき）、
/// 途中値を 4px グリッドへ戻す。ドラッグで幅を変えていれば、その幅を維持する。
#[must_use]
pub fn rrail_width_after_resize_release(start_width: f32, current_width: f32) -> f32 {
    let moved = start_width.is_finite()
        && current_width.is_finite()
        && (current_width - start_width).abs() >= 0.5;
    if moved {
        current_width
    } else {
        super::editor_host::snap_rrail_drawer_width(current_width)
    }
}

/// タブ選択時の幅の変え方を決める純関数。閉じていたドロワーを開く・reduced motion・ドラッグ中・
/// 差が 0.5px 未満のときは即スナップする。
#[must_use]
pub fn plan_rrail_width_change(
    was_open: bool,
    reduced_motion: bool,
    dragging: bool,
    current: f32,
    target: f32,
) -> RrailWidthChange {
    if !was_open
        || reduced_motion
        || dragging
        || !current.is_finite()
        || (target - current).abs() < 0.5
    {
        RrailWidthChange::Snap(target)
    } else {
        RrailWidthChange::Animate {
            from: current,
            to: target,
        }
    }
}

/// Identifies the active pane target for cached agent skills discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillsScanTarget {
    pub lane_addr: String,
    pub session_key: u32,
    pub agent: String,
    pub cwd: Option<PathBuf>,
    pub live_fingerprint: u64,
}

impl SkillsScanTarget {
    /// Returns `true` if both targets refer to the same lane/session/agent/cwd
    /// (ignoring `live_fingerprint` updates on the same session).
    #[must_use]
    pub fn same_pane(&self, other: &Self) -> bool {
        self.lane_addr == other.lane_addr
            && self.session_key == other.session_key
            && self.agent == other.agent
            && self.cwd == other.cwd
    }
}

struct ResolvedSkillsPane {
    target: SkillsScanTarget,
    ctx: SkillDiscoveryContext,
    is_gui_chat: bool,
}

/// UI-only transient state for the Right EdgeRail owned by `VpShell`.
pub struct RrailUiState {
    pub open: bool,
    stack: Stack,
    stack_scroll: ScrollHandle,
    levels: [f32; RrailTab::ALL.len()],
    fade_gen: u64,
    /// 専用幅の対象。各ツールの表示判定には使わない。
    pub active_tab: RrailTab,
    /// 専用幅を持たないタブが従う共通のベース幅（`session.json` の `rrail_drawer_width` と
    /// `editor_host` の `FIELD_RRAIL_DRAWER_WIDTH` に同期）。保存するのはこちら。
    pub base_drawer_width: f32,
    /// いま表示している幅（Transition 中の補間値、またはアクティブタブの目標幅）。保存しない。
    pub drawer_width: f32,
    /// タブ切替の幅 Transition（無いときは 0 RAF）。
    pub width_transition: Option<RrailWidthTransition>,
    /// Transition ループの世代。新しい Transition / スナップで進め、古いループを止める。
    pub width_transition_gen: u64,
    pub drawer_resize_drag: Option<RrailResizeDrag>,
    /// フォーカス中のツールだけを全面に出す（スタックの構成はそのまま。保存しない）。
    pub solo: bool,
    pub log_source: String,
    pub log_watching: bool,
    pub prs_scroll: ScrollHandle,
    pub code_list_scroll: ScrollHandle,
    pub code_view_scroll: ScrollHandle,
    pub skills_scroll: ScrollHandle,
    pub skills_preview_scroll: ScrollHandle,
    pub logs_scroll: ScrollHandle,
    pub subagents_scroll: ScrollHandle,
    /// Subagents タブの表示範囲（既定 Running = 稼働中のみ）
    pub subagents_filter: SubagentListFilter,
    /// ログを展開中の subagent（`call_id`）
    pub selected_subagent: Option<String>,
    /// Chains タブと Bottom Edge の地ステータスの状態。
    pub chains: super::rrail_chains::ChainsUiState,
    pub text_cache: SelectableTextCache,
    /// Code ビューアの色分け済み本文（key = `rrail-code:<lane>:<path>`）。
    /// Shell は毎フレーム描き直すので、本文が変わらない間は再トークナイズしない。
    pub code_rich_cache: Option<(String, RichText)>,
    pub code_filter: Option<Entity<CreoInput>>,
    pub skills_filter: Option<Entity<CreoInput>>,
    pub skills_view_filter: SkillsViewFilter,
    pub skills_plugin_filter: Option<String>,
    pub skills_target: Option<SkillsScanTarget>,
    pub skills_scan_gen: u64,
    pub skills_scanning: bool,
    pub skills_snapshot: Option<AgentSkillsSnapshot>,
    pub selected_skill_key: Option<String>,
    pub skill_preview_gen: u64,
    pub skill_preview_loading: bool,
    pub skill_preview_content: Option<(String, Result<String, String>)>,
    pub selected_code_path: Option<String>,
    pub last_fetched_prs_lane: Option<String>,
    pub last_fetched_code_lane: Option<String>,
}

impl RrailUiState {
    pub(crate) fn contains(&self, tab: RrailTab) -> bool {
        self.open && self.stack.mode(tab) != Mode::Hidden
    }
    pub(crate) fn expanded(&self, tab: RrailTab) -> bool {
        self.open && self.stack.mode(tab) == Mode::Full
    }

    pub fn new(initial_open: bool) -> Self {
        Self::new_with_width(initial_open, RRAIL_DRAWER_WIDTH_PX)
    }

    /// 開閉に依らず、スタックに入っているか（`contains` は閉じている間は常に false）。
    pub(crate) fn in_stack(&self, tab: RrailTab) -> bool {
        self.stack.mode(tab) != Mode::Hidden
    }

    /// 閉じている間にツールを外す（R-Peek を開きも閉じもしない）。フォーカスが外したツールなら、
    /// 残りのツール（無ければ PRs）へ移す。次の `⌘]` で外したツールが入り直さないようにするため。
    pub(crate) fn hide_while_closed(&mut self, tab: RrailTab) {
        self.stack.hide(tab);
        if self.active_tab == tab {
            self.active_tab =
                focus::focus_after_remove(&self.stack, tab, tab).unwrap_or(RrailTab::Prs);
        }
    }

    pub fn new_with_width(initial_open: bool, initial_width: f32) -> Self {
        let clamped_width = super::editor_host::snap_rrail_drawer_width(initial_width);
        let mut stack = Stack::default();
        if initial_open {
            stack.show(RrailTab::Prs);
        }
        Self {
            stack_scroll: ScrollHandle::new(),
            levels: stack.levels(initial_open),
            stack,
            fade_gen: 0,
            open: initial_open,
            active_tab: RrailTab::Prs,
            base_drawer_width: clamped_width,
            drawer_width: clamped_width,
            width_transition: None,
            width_transition_gen: 0,
            drawer_resize_drag: None,
            solo: false,
            log_source: "app".to_string(),
            log_watching: false,
            prs_scroll: ScrollHandle::new(),
            code_list_scroll: ScrollHandle::new(),
            code_view_scroll: ScrollHandle::new(),
            skills_scroll: ScrollHandle::new(),
            skills_preview_scroll: ScrollHandle::new(),
            logs_scroll: ScrollHandle::new(),
            subagents_scroll: ScrollHandle::new(),
            subagents_filter: SubagentListFilter::Running,
            selected_subagent: None,
            chains: super::rrail_chains::ChainsUiState::default(),
            text_cache: SelectableTextCache::default(),
            code_rich_cache: None,
            code_filter: None,
            skills_filter: None,
            skills_view_filter: SkillsViewFilter::All,
            skills_plugin_filter: None,
            skills_target: None,
            skills_scan_gen: 0,
            skills_scanning: false,
            skills_snapshot: None,
            selected_skill_key: None,
            skill_preview_gen: 0,
            skill_preview_loading: false,
            skill_preview_content: None,
            selected_code_path: None,
            last_fetched_prs_lane: None,
            last_fetched_code_lane: None,
        }
    }

    pub fn ensure_code_filter(&mut self, cx: &mut Context<VpShell>) -> Entity<CreoInput> {
        if let Some(existing) = self.code_filter.as_ref() {
            return existing.clone();
        }
        let entity = cx.new(|cx| CreoInput::new("ファイル名を絞り込み…", cx));
        cx.observe(&entity, |_shell, _input, cx| {
            cx.notify();
        })
        .detach();
        self.code_filter = Some(entity.clone());
        entity
    }

    pub fn ensure_skills_filter(&mut self, cx: &mut Context<VpShell>) -> Entity<CreoInput> {
        if let Some(existing) = self.skills_filter.as_ref() {
            return existing.clone();
        }
        let entity = cx.new(|cx| CreoInput::new("Plugin / Skill / 説明で絞り込み…", cx));
        cx.observe(&entity, |_shell, _input, cx| {
            cx.notify();
        })
        .detach();
        self.skills_filter = Some(entity.clone());
        entity
    }

    /// Clear any active skill preview and invalidate in-flight preview reads.
    pub fn clear_skill_preview(&mut self) {
        self.skill_preview_gen = self.skill_preview_gen.wrapping_add(1);
        self.selected_skill_key = None;
        self.skill_preview_content = None;
        self.skill_preview_loading = false;
    }
}

/// Composer 直上の Subagent チップを出すか（calculation）。
/// Rsidebar で Subagents タブを開いている間は重複するので出さない。稼働 0 件でも出さない。
#[must_use]
pub fn composer_subagent_chip_visible(expanded: bool, running_count: usize) -> bool {
    running_count > 0 && !expanded
}

/// active lane の UI の focus（Workspace が強調しているペイン）の `ChatState`。
/// その session が Console 表示（`mode == "tui"`）なら Chat は描かれないので `None`（古い ChatState を数えない）。
pub(crate) fn active_focused_chat(shell: &VpShell) -> Option<&crate::chat::model::ChatState> {
    let (_repo, lane) = find_active_lane_in(&shell.ui.sidebar_state)?;
    let focused_key = crate::ui::workspace::ui_focus_for_lane(&shell.ui_focused_session, lane);
    let is_tui_only = lane
        .sessions
        .as_ref()
        .and_then(|r| r.sessions.iter().find(|s| s.key == focused_key))
        .is_some_and(|s| s.mode == "tui");
    if is_tui_only {
        return None;
    }
    shell
        .ui
        .chat_models
        .get(&lane.address.key())
        .and_then(|sessions| sessions.get(&focused_key))
}

/// Skills の見出しに出す件数を、いま active な pane の分だけ数える。
/// `shell` session や、cache の target / snapshot が active pane と食い違う時は `0`。
#[must_use]
pub fn active_slim_skill_badge_count(
    active_target: Option<&SkillsScanTarget>,
    cached_target: Option<&SkillsScanTarget>,
    snapshot: Option<&AgentSkillsSnapshot>,
) -> usize {
    let (Some(active), Some(cached), Some(snap)) = (active_target, cached_target, snapshot) else {
        return 0;
    };
    if active.agent.eq_ignore_ascii_case("shell") || snap.is_shell {
        return 0;
    }
    if !active.same_pane(cached) || !snap.agent.eq_ignore_ascii_case(&active.agent) {
        return 0;
    }
    snap.skills.len()
}

/// Order-independent 64-bit FNV-1a fingerprint of live session slash commands & docs.
#[must_use]
pub fn compute_live_fingerprint(commands: &[String], docs: &HashMap<String, String>) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(FNV_PRIME);
    };

    let mut sorted_cmds: Vec<&str> = commands.iter().map(String::as_str).collect();
    sorted_cmds.sort_unstable();
    for cmd in sorted_cmds {
        mix(cmd.as_bytes());
    }
    mix(b"--docs--");
    let mut sorted_docs: Vec<(&str, &str)> =
        docs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    sorted_docs.sort_unstable();
    for (k, v) in sorted_docs {
        mix(k.as_bytes());
        mix(v.as_bytes());
    }
    hash
}

/// Compact badge label for a skill's scope or plugin provenance.
#[must_use]
pub fn short_scope_badge(skill: &DiscoveredSkill) -> String {
    if let Some(ref plug) = skill.plugin {
        return plug.clone();
    }
    let scope = skill.scope_label.as_str();
    if scope.starts_with("repo") {
        "repo".to_string()
    } else if scope.starts_with("user") {
        "user".to_string()
    } else if scope.starts_with("shared") {
        "shared".to_string()
    } else if scope.starts_with("system") {
        "system".to_string()
    } else if scope == "builtin" {
        "builtin".to_string()
    } else if scope == "live session" {
        "live".to_string()
    } else {
        scope.to_string()
    }
}

fn resolve_active_skills_pane(shell: &VpShell) -> Option<ResolvedSkillsPane> {
    let (repo_path, lane) = find_active_lane_in(&shell.ui.sidebar_state)?;
    let lane_addr = lane.address.key();
    let focused_key = crate::ui::workspace::ui_focus_for_lane(&shell.ui_focused_session, lane);
    let focused_entry = lane
        .sessions
        .as_ref()
        .and_then(|r| r.sessions.iter().find(|s| s.key == focused_key));

    let agent = focused_entry
        .map(|s| s.agent.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| lane.agent.trim())
        .to_string();
    let is_gui_chat = focused_entry.is_some_and(|s| s.mode == "gui");

    let cwd_str = if !lane.cwd.trim().is_empty() {
        Some(lane.cwd.trim())
    } else if !repo_path.trim().is_empty() {
        Some(repo_path.trim())
    } else {
        None
    };
    let cwd = cwd_str.map(PathBuf::from);

    let (live_slash_commands, live_command_docs) = shell
        .ui
        .chat_models
        .get(&lane_addr)
        .and_then(|sessions| sessions.get(&focused_key))
        .map(|chat| (chat.slash_commands.clone(), chat.command_docs.clone()))
        .unwrap_or_default();

    let live_fingerprint = compute_live_fingerprint(&live_slash_commands, &live_command_docs);
    let target = SkillsScanTarget {
        lane_addr,
        session_key: focused_key,
        agent: agent.clone(),
        cwd: cwd.clone(),
        live_fingerprint,
    };
    let ctx = SkillDiscoveryContext {
        agent,
        repo_cwd: cwd,
        live_slash_commands,
        live_command_docs,
    };

    Some(ResolvedSkillsPane {
        target,
        ctx,
        is_gui_chat,
    })
}

// ---------------------------------------------------------------------------
// Pure PR List Parsing & Ordering (matching `v0.104.0:pr-list.ts`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrItem {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub draft: bool,
    pub head: String,
    pub ci: String,
    pub review: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LanePrsView {
    pub available: bool,
    pub branch: Option<String>,
    pub prs: Vec<PrItem>,
    pub error: Option<String>,
}

/// Strip `branch-step` stage prefix (`spike/`, `exp/`, `wip/`, `review/`) for slug matching.
#[must_use]
pub fn branch_slug(branch: &str) -> &str {
    for prefix in ["spike/", "exp/", "wip/", "review/"] {
        if let Some(rest) = branch.strip_prefix(prefix) {
            return rest;
        }
    }
    branch
}

/// Parse daemon `lane_prs` JSON payload safely without throwing on malformed fields.
#[must_use]
pub fn parse_lane_prs(payload: &Value) -> LanePrsView {
    let Some(obj) = payload.as_object() else {
        return LanePrsView {
            available: true,
            branch: None,
            prs: Vec::new(),
            error: Some("応答の形が不正です".into()),
        };
    };
    let available = obj
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let branch = obj
        .get("branch")
        .and_then(Value::as_str)
        .map(str::to_string);
    let error = obj.get("error").and_then(Value::as_str).map(str::to_string);
    let mut prs = Vec::new();
    if let Some(arr) = obj.get("prs").and_then(Value::as_array) {
        for raw in arr {
            let Some(number) = raw.get("number").and_then(Value::as_u64) else {
                continue;
            };
            let Some(url) = raw
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let title = raw
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let draft = raw.get("draft").and_then(Value::as_bool).unwrap_or(false);
            let head = raw
                .get("head")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let ci = match raw.get("ci").and_then(Value::as_str).unwrap_or("none") {
                "pass" | "fail" | "pending" => raw["ci"].as_str().unwrap().to_string(),
                _ => "none".to_string(),
            };
            let review = match raw.get("review").and_then(Value::as_str).unwrap_or("none") {
                "approved" | "changes_requested" | "review_required" => {
                    raw["review"].as_str().unwrap().to_string()
                }
                _ => "none".to_string(),
            };
            prs.push(PrItem {
                number,
                title,
                url: url.to_string(),
                draft,
                head,
                ci,
                review,
            });
        }
    }
    LanePrsView {
        available,
        branch,
        prs,
        error,
    }
}

/// Pin the PR matching the lane's current branch slug at the top.
#[must_use]
pub fn order_prs<'a>(
    prs: &'a [PrItem],
    branch: Option<&str>,
) -> (Option<&'a PrItem>, Vec<&'a PrItem>) {
    let Some(br) = branch else {
        return (None, prs.iter().collect());
    };
    let slug = branch_slug(br);
    let pinned = prs.iter().find(|p| branch_slug(&p.head) == slug);
    let rest = match pinned {
        Some(pin) => prs.iter().filter(|p| p.number != pin.number).collect(),
        None => prs.iter().collect(),
    };
    (pinned, rest)
}

// ---------------------------------------------------------------------------
// GPUI Rendering
// ---------------------------------------------------------------------------

/// ショートカット押下で起きること。`None` はレールに出ていないタブ（plugin が無い `Plugins`）。
fn shortcut_press(
    has_plugins: bool,
    open: bool,
    stack: &stack::Stack,
    focus_tab: RrailTab,
    tab: RrailTab,
) -> Option<focus::RailClick> {
    (tab != RrailTab::Plugins || has_plugins)
        .then(|| focus::rail_click(open, stack, focus_tab, tab))
}

/// Render the collapsible Right Drawer (when open) + live-resizable Right EdgeRail.
pub(crate) fn render_rrail(
    shell: &mut VpShell,
    editor_metrics: super::editor_host::EditorMetrics,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let active_lane = shell.ui.sidebar_state.active_lane_address.clone();
    let pr_count = active_lane
        .as_deref()
        .and_then(|l| shell.ui.last_prs_by_lane.get(l))
        .map(|v| parse_lane_prs(v).prs.len())
        .unwrap_or(0);
    let active_skills_pane = resolve_active_skills_pane(shell);
    // 折りたたみ中もフォーカス先のセッションに追従する。
    if shell.rrail_ui.contains(RrailTab::Skills)
        && let Some(resolved) = &active_skills_pane
        && shell.rrail_ui.skills_target.as_ref() != Some(&resolved.target)
    {
        shell.start_skills_scan(resolved.target.clone(), resolved.ctx.clone(), false, cx);
    }
    let skill_count = active_slim_skill_badge_count(
        active_skills_pane.as_ref().map(|p| &p.target),
        shell.rrail_ui.skills_target.as_ref(),
        shell.rrail_ui.skills_snapshot.as_ref(),
    );

    let subagent_count = active_focused_chat(shell).map_or(0, |c| c.running_subagents().len());
    let repo = super::rrail_chains::active_repo_root(shell);
    let chains =
        super::rrail_chains::active_breakdown(&shell.rrail_ui.chains.runs, repo.as_deref());
    let vp_editor_mode = shell.editor_host.read(cx).mode();
    let inspector_changes = shell.inspector_view.read(cx).total_change_count(cx);
    let (inspector_badge, inspector_lit) =
        super::rrail_inspector::slim_bar_inspector_indicator(vp_editor_mode, inspector_changes);
    let drawer_width = shell.rrail_ui.drawer_width;
    let is_resizing = shell.rrail_ui.drawer_resize_drag.is_some();

    let badges = StackStatus {
        chains,
        skills_target: active_skills_pane.is_some(),
        pr_count,
        skill_count,
        subagent_count,
        inspector_badge,
        inspector_lit,
    };
    let drawer = if shell.rrail_ui.open {
        shell.rrail_ui.text_cache.begin_frame();
        let panel = render_drawer(shell, active_lane.as_deref(), &badges, cx);
        shell.rrail_ui.text_cache.end_frame();
        Some(panel)
    } else {
        None
    };

    let slim_bar = render_slim_bar(shell, cx);
    let mut container = div().h_full().flex().flex_row().flex_shrink_0();
    if let Some(panel) = drawer {
        let handle_accent = if is_resizing {
            to_rgba(theme.brand_primary)
        } else {
            to_rgba(theme.surface_border_subtle).alpha(0.0)
        };
        let handle_hover = to_rgba(theme.brand_primary).alpha(0.65);
        let resize_handle = div()
            .id("rrail-drawer-resize-handle")
            .group("rrail-resize-handle")
            .aria_label("右ドロワー幅をドラッグで変更（ダブルクリックで既定幅に戻す）")
            .absolute()
            .left_0()
            .top_0()
            .bottom_0()
            .w(logical_px(RRAIL_RESIZE_HANDLE_PX))
            .cursor(CursorStyle::ResizeLeftRight)
            .flex()
            .items_stretch()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|shell, ev: &gpui::MouseDownEvent, _win, cx| {
                    cx.stop_propagation();
                    if ev.click_count >= 2 {
                        shell.reset_rrail_drawer_width(cx);
                    } else {
                        shell.begin_rrail_resize_drag(ev.position, cx);
                    }
                }),
            )
            .child(
                div()
                    .w(logical_px(2.0))
                    .h_full()
                    .bg(handle_accent)
                    .group_hover("rrail-resize-handle", move |s| s.bg(handle_hover)),
            );

        let mut drawer_box = div()
            .relative()
            .w(logical_px(drawer_width))
            .h_full()
            .flex_shrink_0()
            .border_l_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .bg(to_rgba(theme.surface_bg_subtle))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(panel)
            .child(resize_handle);

        if is_resizing {
            let move_weak = cx.weak_entity();
            let up_weak = cx.weak_entity();
            let drag_tracker = canvas(
                |_bounds, _window, _cx| {},
                move |_bounds, (), window, _cx| {
                    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _window, cx| {
                        if phase != DispatchPhase::Capture {
                            return;
                        }
                        let position = ev.position;
                        let pressed = ev.pressed_button;
                        let _ = move_weak.update(cx, |shell, cx| {
                            shell.update_rrail_resize_drag(position, pressed, cx);
                        });
                    });
                    window.on_mouse_event(move |ev: &MouseUpEvent, phase, _window, cx| {
                        if phase != DispatchPhase::Capture || ev.button != MouseButton::Left {
                            return;
                        }
                        let _ = up_weak.update(cx, |shell, cx| {
                            shell.end_rrail_resize_drag(cx);
                        });
                    });
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full();
            drawer_box = drawer_box.child(drag_tracker);
        }

        container = container.child(drawer_box);
    }

    container
        .child(
            div()
                .w(logical_px(editor_metrics.rrail_width))
                .h_full()
                .flex_shrink_0()
                .border_l_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .bg(to_rgba(theme.surface_bg_subtle))
                .child(slim_bar)
                .controls(
                    "vp-rrail",
                    "Rrail Navigation",
                    &super::editor_host::vp_rrail_controls(),
                    window,
                    cx,
                ),
        )
        .into_any_element()
}

/// 見出しの 1 行表示とパルス判定が読む状態（レールは読まない）。引数を 1 つにまとめて clippy の上限に収める。
struct StackStatus {
    chains: super::rrail_chains::ActiveBreakdown,
    skills_target: bool,
    pr_count: usize,
    skill_count: usize,
    subagent_count: usize,
    inspector_badge: Option<usize>,
    inspector_lit: bool,
}

impl StackStatus {
    fn running(&self, tab: RrailTab) -> bool {
        match tab {
            RrailTab::Chains => self.chains.running > 0,
            RrailTab::Subagents => self.subagent_count > 0,
            _ => false,
        }
    }
}

// 文字は静止したまま、実行中の状態表示の地だけを8拍で明滅させる。
fn status_label(text: String, running: bool, shell: &VpShell, cx: &Context<VpShell>) -> AnyElement {
    use gpui::{Animation, AnimationExt};
    let theme = shell.creo_theme(cx);
    let label = div()
        .min_w_0()
        .truncate()
        .px(logical_px(6.))
        .py(logical_px(2.))
        .rounded(logical_px(4.))
        .text_size(logical_px(11.))
        .text_color(to_rgba(theme.text_secondary))
        .child(SharedString::from(text));
    if !running {
        return label.into_any_element();
    }
    let accent = to_rgba(theme.brand_primary);
    if cx.creo_reduced_motion() {
        return label.bg(accent.alpha(0.12)).into_any_element();
    }
    let bpm = super::editor_host::read_editor_metrics(&shell.editor_host, cx).rhythm_bpm;
    let period = std::time::Duration::from_secs_f32(stack::pulse_period_secs(bpm));
    label
        .with_animation(
            "status-pulse",
            Animation::new(period).repeat_synced(),
            move |label, phase| label.bg(accent.alpha(stack::pulse(phase))),
        )
        .into_any_element()
}

// レールの位置は件数に左右されない。開閉は同じ色の明度だけで表す。
fn render_slim_bar(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let is_macos = cfg!(target_os = "macos");
    let show_hints = shell.ui.settings.show_shortcut_hints_enabled();
    let mut rail = div()
        .size_full()
        .py(logical_px(tokens::SPACING_S))
        .flex()
        .flex_col()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));
    for tab in RrailTab::ALL {
        if tab == RrailTab::Plugins && !shell.rpeek_host.has_plugins() {
            continue;
        }
        let state = if shell.rrail_ui.expanded(tab) {
            "展開中"
        } else if shell.rrail_ui.contains(tab) {
            "1行"
        } else {
            "非表示"
        };
        let level = shell.rrail_ui.levels[tab.index()];
        // Plugins の見出しはマニフェスト由来。⇧⌘D を引き受ける plugin があればその鍵も併記する。
        let aria_label = if tab == RrailTab::Plugins {
            let title = shell.rrail_tab_label(tab);
            let hint = tab.shortcut_hint(is_macos);
            match shell.rpeek_host.shortcut_hint() {
                Some(devices) => format!("{title} ({hint} / {devices}) · {state}"),
                None => format!("{title} ({hint}) · {state}"),
            }
        } else {
            format!("{} · {state}", tab.aria_label(is_macos))
        };
        let button = div()
            .id(SharedString::from(format!("rrail-tab-{}", tab.slug())))
            .role(Role::Button)
            .aria_label(SharedString::from(aria_label))
            .cursor_pointer()
            .w(logical_px(28.))
            .h(logical_px(30.))
            .flex()
            .items_center()
            .justify_center()
            .opacity(level)
            .hover(move |s| s.opacity((level + 0.1).min(1.)))
            .on_click(cx.listener(move |shell, _, _, cx| shell.select_rrail_tab(tab, cx)))
            .relative()
            .child(
                CreoIcon::new(shell.rrail_tab_icon(tab))
                    .size(CreoIconSize::S)
                    .color(to_hsla(theme.text_primary)),
            )
            // R-Peek Plugin の `PaneBadge.presence`（接続中のみ）をアイコン右上に重ねる
            .children(
                (tab == RrailTab::Plugins)
                    .then(|| shell.rpeek_host.rail_badge())
                    .flatten()
                    .map(|(_, presence)| {
                        div()
                            .absolute()
                            .top(logical_px(4.))
                            .right(logical_px(4.))
                            .child(
                                creo_ui_gpui::PresenceDot::new("rrail-plugins-badge", presence)
                                    .diameter(6.0),
                            )
                    }),
            );
        rail = if show_hints {
            rail.child(
                div()
                    .w_full()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(logical_px(1.5))
                    .child(button)
                    .child(
                        div()
                            .id(SharedString::from(format!("rrail-tab-{}-hint", tab.slug())))
                            .flex()
                            .flex_col()
                            .items_center()
                            .cursor_pointer()
                            .text_size(logical_px(9.0))
                            .line_height(logical_px(10.0))
                            .whitespace_nowrap()
                            .text_color(to_rgba(theme.text_tertiary))
                            .on_click(
                                cx.listener(move |shell, _, _, cx| shell.select_rrail_tab(tab, cx)),
                            )
                            .children(tab.rail_hint_lines(is_macos).iter().copied()),
                    ),
            )
        } else {
            rail.child(button)
        };
    }
    rail.into_any_element()
}

/// 現タブの幅を固定 / 解除する地側（Ground）トグル。固定中だけ塗りの Pin と濃い文字色にする。
fn render_tab_width_pin(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let pinned = shell
        .ui
        .settings
        .rrail_tab_width(shell.rrail_ui.active_tab)
        .is_some();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let (icon, color, label) = if pinned {
        (
            CreoIconName::PushPinFill,
            theme.text_primary,
            "このタブの専用幅を解除（共通の幅に戻す）",
        )
    } else {
        (
            CreoIconName::PushPin,
            theme.text_tertiary,
            "いまの幅をこのタブ専用に固定",
        )
    };
    div()
        .id("rrail-tab-width-pin")
        .role(Role::Button)
        .aria_label(label)
        .flex_shrink_0()
        .cursor_pointer()
        .w(logical_px(20.0))
        .h(logical_px(20.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.toggle_rrail_tab_width_pin(cx);
        }))
        .child(
            CreoIcon::new(icon)
                .size(CreoIconSize::Xs)
                .color(to_hsla(color)),
        )
        .into_any_element()
}

fn summary(shell: &VpShell, tab: RrailTab, lane: Option<&str>, b: &StackStatus) -> String {
    match tab {
        RrailTab::Prs => {
            if lane.is_some_and(|l| shell.ui.last_prs_by_lane.contains_key(l)) {
                format!("{} 件", b.pr_count)
            } else {
                "—".into()
            }
        }
        RrailTab::Code => lane
            .and_then(|l| shell.ui.last_code_entries_by_lane.get(l))
            .map_or_else(
                || "—".into(),
                |(entries, more)| format!("{}{} 件", entries.len(), if *more { "+" } else { "" }),
            ),
        RrailTab::Skills => {
            if !b.skills_target {
                "—".into()
            } else if shell.rrail_ui.skills_scanning {
                "検索中".into()
            } else if shell.rrail_ui.skills_snapshot.is_none() {
                "取得失敗".into()
            } else {
                format!("{} 件", b.skill_count)
            }
        }
        RrailTab::Subagents => format!("{} 作業中", b.subagent_count),
        RrailTab::Chains => {
            let mut parts = Vec::new();
            let c = b.chains;
            if c.running > 0 {
                parts.push(format!("{} 実行中", c.running));
            }
            if c.queued > 0 {
                parts.push(format!("{} 待機中", c.queued));
            }
            if c.paused > 0 {
                parts.push(format!("{} 再開待ち", c.paused));
            }
            if parts.is_empty() {
                "待機".into()
            } else {
                parts.join(" · ")
            }
        }
        RrailTab::Logs => {
            let source = &shell.rrail_ui.log_source;
            format!(
                "{} · {} 行",
                source,
                shell
                    .ui
                    .last_debug_log
                    .get(source)
                    .map_or(0, |lines| lines.len())
            )
        }
        RrailTab::Inspector => match b.inspector_badge {
            Some(n) => format!("変更 {n} 件"),
            None if b.inspector_lit => "On".into(),
            None => "Off".into(),
        },
        RrailTab::Plugins => shell.rpeek_host.summary(),
    }
}

/// 共通ヘッダの巡回ショートカット表示（`bind_shell_keys` の割り当てと揃える）。
#[must_use]
pub(crate) const fn rrail_cycle_shortcut_hint(
    dir: focus::CycleDir,
    is_macos: bool,
) -> &'static str {
    match (dir, is_macos) {
        (focus::CycleDir::Prev, true) => "⌥⌘[",
        (focus::CycleDir::Next, true) => "⌥⌘]",
        (focus::CycleDir::Prev, false) => "Ctrl+Alt+PageUp",
        (focus::CycleDir::Next, false) => "Ctrl+Alt+PageDown",
    }
}

/// 共通ヘッダの小さな地側ボタン（単色アイコン 1 つ）。
fn ground_icon_button(
    id: impl Into<gpui::ElementId>,
    icon: CreoIconName,
    label: SharedString,
    active: bool,
    theme: &creo_ui_gpui::CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let color = if active {
        theme.text_primary
    } else {
        theme.text_tertiary
    };
    let mut button = div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .flex_shrink_0()
        .cursor_pointer()
        .w(logical_px(20.))
        .h(logical_px(20.))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(hover_bg))
        .child(
            CreoIcon::new(icon)
                .size(CreoIconSize::Xs)
                .color(to_hsla(color)),
        );
    if active {
        button = button.bg(to_rgba(theme.surface_bg_emphasis).alpha(0.6));
    }
    button
}

/// `Inspect` 見出し右隣の対象アプリチップ `[● app ▾]`。単一ターゲットは静的、複数 / 外部候補ありで picker を開く。
fn render_inspect_target_chip(
    shell: &VpShell,
    expanded: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let chip = shell
        .inspector_view
        .clone()
        .update(cx, |view, cx| view.target_chip(cx));
    let dot = if chip.live {
        theme.brand_primary
    } else {
        theme.text_tertiary
    };
    let mut el = div()
        .id("rpeek-inspect-target")
        .flex_shrink_0()
        .max_w(logical_px(140.))
        .h(logical_px(20.))
        .px(logical_px(6.))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(4.))
        .text_size(logical_px(11.))
        .text_color(to_rgba(theme.text_secondary))
        .child(
            div()
                .flex_shrink_0()
                .size(logical_px(6.))
                .rounded_full()
                .bg(to_rgba(dot)),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .child(SharedString::from(chip.label.clone())),
        );
    // 畳み中は pane が描かれず picker の開閉が見えないので、静的チップのままにする。
    if chip.clickable && expanded {
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        el = el
            .role(Role::Button)
            .aria_label(SharedString::from(format!(
                "対象アプリを選ぶ（{}）",
                chip.label
            )))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(
                CreoIcon::new(CreoIconName::ChevronDown)
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(theme.text_tertiary)),
            )
            .on_click(cx.listener(|shell, _, _, cx| {
                // 親の見出し行（reveal_tool）へ伝えない。
                cx.stop_propagation();
                shell
                    .inspector_view
                    .clone()
                    .update(cx, |view, cx| view.toggle_surface_picker(cx));
            }));
    }
    el.into_any_element()
}

/// R-Peek 最上部の常設ヘッダ（地側）。左に出しっぱなしのツール、右に巡回・Solo・幅ピン。
fn render_peek_header(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let focus_tab = focus::fill_target(&shell.rrail_ui.stack, shell.rrail_ui.active_tab)
        .unwrap_or(shell.rrail_ui.active_tab);
    let mut tools = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(logical_px(2.))
        .overflow_hidden();
    for tab in shell.rrail_ui.stack.items() {
        let focused = tab == focus_tab;
        let folded = !shell.rrail_ui.expanded(tab);
        let label = SharedString::from(format!(
            "{}{}",
            shell.rrail_tab_label(tab),
            if focused {
                "（フォーカス中）"
            } else if folded {
                "へフォーカス（展開）"
            } else {
                "へフォーカス"
            }
        ));
        tools = tools.child(
            ground_icon_button(
                ("rpeek-header-tool", tab.index()),
                shell.rrail_tab_icon(tab),
                label,
                focused,
                &theme,
            )
            .on_click(cx.listener(move |shell, _, _, cx| shell.reveal_tool(tab, cx))),
        );
    }
    let is_macos = cfg!(target_os = "macos");
    let solo = shell.rrail_ui.solo;
    let (solo_icon, solo_label) = if solo {
        (CreoIconName::List, "出しっぱなしの一覧へ戻す")
    } else {
        (
            CreoIconName::Crosshair,
            "Solo: フォーカス中のツールだけを全面に出す",
        )
    };
    div()
        .id("rpeek-header")
        .w_full()
        .h(logical_px(28.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(2.))
        .px(logical_px(6.))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .child(tools)
        .child(
            ground_icon_button(
                "rpeek-focus-prev",
                CreoIconName::ChevronUp,
                SharedString::from(format!(
                    "前のツールへ ({})",
                    rrail_cycle_shortcut_hint(focus::CycleDir::Prev, is_macos)
                )),
                false,
                &theme,
            )
            .on_click(cx.listener(|shell, _, _, cx| {
                shell.cycle_rrail_focus(focus::CycleDir::Prev, cx);
            })),
        )
        .child(
            ground_icon_button(
                "rpeek-focus-next",
                CreoIconName::ChevronDown,
                SharedString::from(format!(
                    "次のツールへ ({})",
                    rrail_cycle_shortcut_hint(focus::CycleDir::Next, is_macos)
                )),
                false,
                &theme,
            )
            .on_click(cx.listener(|shell, _, _, cx| {
                shell.cycle_rrail_focus(focus::CycleDir::Next, cx);
            })),
        )
        .child(
            ground_icon_button(
                "rpeek-solo",
                solo_icon,
                SharedString::from(solo_label),
                solo,
                &theme,
            )
            .on_click(cx.listener(|shell, _, _, cx| shell.toggle_rrail_solo(cx))),
        )
        .child(render_tab_width_pin(shell, cx))
        .into_any_element()
}

fn render_drawer(
    shell: &mut VpShell,
    active_lane: Option<&str>,
    badges: &StackStatus,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let header = render_peek_header(shell, cx);
    let mut stack = div()
        .id("rpeek-stack")
        .track_scroll(&shell.rrail_ui.stack_scroll)
        .w_full()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .overflow_y_scroll();
    let slots = focus::plan_panes(
        &shell.rrail_ui.stack,
        shell.rrail_ui.active_tab,
        shell.rrail_ui.solo,
    );
    for slot in slots {
        let tab = slot.tab;
        let focused = slot.focused;
        let full = slot.body.is_some();
        let status = summary(shell, tab, active_lane, badges);
        let arrow = if full {
            CreoIconName::ChevronDown
        } else {
            CreoIconName::ChevronRight
        };
        let title_color = if focused {
            theme.text_primary
        } else {
            theme.text_secondary
        };
        let mut header_row = div()
            .w_full()
            .h(logical_px(34.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .border_t_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .px(logical_px(6.))
            .gap(logical_px(2.));
        if focused {
            header_row = header_row.bg(to_rgba(theme.surface_bg_emphasis).alpha(0.35));
        }
        header_row = header_row
            .child(
                ground_icon_button(
                    ("rpeek-fold", tab.index()),
                    arrow,
                    SharedString::from(format!(
                        "{} を{}",
                        shell.rrail_tab_label(tab),
                        if full { "折りたたむ" } else { "展開" }
                    )),
                    false,
                    &theme,
                )
                .on_click(cx.listener(move |shell, _, _, cx| shell.fold_tool(tab, cx))),
            )
            .child(
                div()
                    .id(tab.drawer_tab_id())
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!(
                        "{} {}{}",
                        shell.rrail_tab_label(tab),
                        status,
                        if focused {
                            "（フォーカス中）"
                        } else {
                            " · フォーカス"
                        }
                    )))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(logical_px(6.))
                    .px(logical_px(2.))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .cursor_pointer()
                    .opacity(shell.rrail_ui.levels[tab.index()])
                    .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
                    .on_click(cx.listener(move |shell, _, _, cx| shell.reveal_tool(tab, cx)))
                    .child(
                        CreoIcon::new(shell.rrail_tab_icon(tab))
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(title_color)),
                    )
                    .child(
                        div()
                            .text_size(logical_px(13.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(to_rgba(title_color))
                            .child(shell.rrail_tab_label(tab)),
                    )
                    .children(
                        (tab == RrailTab::Inspector)
                            .then(|| render_inspect_target_chip(shell, full, cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .justify_end()
                            .child(status_label(status, badges.running(tab), shell, cx)),
                    ),
            )
            .child(
                ground_icon_button(
                    ("rpeek-remove", tab.index()),
                    CreoIconName::Close,
                    SharedString::from(format!("{} を外す", shell.rrail_tab_label(tab))),
                    false,
                    &theme,
                )
                .on_click(cx.listener(move |shell, _, _, cx| shell.remove_rrail_tool(tab, cx))),
            );
        stack = stack.child(header_row);
        let Some(sizing) = slot.body else {
            continue;
        };
        let body = match tab {
            RrailTab::Prs => render_prs_tab(shell, active_lane, cx),
            RrailTab::Code => render_code_tab(shell, active_lane, cx),
            RrailTab::Skills => render_skills_tab(shell, cx),
            RrailTab::Subagents => super::rrail_subagents::render_subagents_tab(shell, cx),
            RrailTab::Chains => super::rrail_chains::render_chains_tab(shell, cx),
            RrailTab::Logs => render_logs_tab(shell, cx),
            RrailTab::Inspector => shell.inspector_view.clone().into_any_element(),
            RrailTab::Plugins => super::rpeek_host::render::render_plugins_tab(shell, cx),
        };
        let wrapper = div()
            .id(("rpeek-body", tab.index()))
            .w_full()
            .flex()
            .flex_col();
        let wrapper = match sizing {
            // 残りの縦領域を全部使う。中身の flex_1 / size_full はこの確定した高さに従う。
            focus::RrailPaneSizing::Fill { min_h } => {
                wrapper.flex_1().min_h(logical_px(min_h)).overflow_hidden()
            }
            // 中身の自然高さ（親の高さが不定なので、中身の flex_1 は内容の高さに倒れる）。
            // 上限を超える分はこの枠でスクロールし、フォーカス中を画面外に押し出さない。
            focus::RrailPaneSizing::NaturalCapped { max_h } => wrapper
                .flex_none()
                .max_h(logical_px(max_h))
                .overflow_y_scroll()
                // 本文を押し終えたらその Pane へフォーカスを移す。mouse up の bubble で受けるので、
                // 中の on_click が先に走ってから配置が変わる（mouse down で変えると押した行が動き、
                // クリックが落ちる）。
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |shell, _, _, cx| shell.focus_rrail_pane(tab, cx)),
                ),
        };
        stack = stack.child(wrapper.child(body));
    }
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(stack)
        .into_any_element()
}

fn render_prs_tab(
    shell: &VpShell,
    active_lane: Option<&str>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let Some(lane) = active_lane else {
        return div()
            .flex_1()
            .p(logical_px(tokens::SPACING_M))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
            .text_color(to_rgba(theme.text_tertiary))
            .child("Lane を選択すると PR 一覧が表示されます。")
            .into_any_element();
    };

    let lane_refresh = lane.to_string();
    let view = shell.ui.last_prs_by_lane.get(lane).map(parse_lane_prs);

    let mut toolbar = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(match &view {
                    Some(v) => format!("Open PRs ({})", v.prs.len()),
                    None => "Open PRs".to_string(),
                })),
        )
        .child(
            CreoButton::new("rrail-prs-refresh", "更新")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.fetch_lane_prs(lane_refresh.clone(), cx);
                })),
        );

    let mut cards: Vec<AnyElement> = Vec::new();
    if let Some(ref v) = view {
        if let Some(err) = v.error.as_deref() {
            toolbar = toolbar.child(
                CreoPill::new(SharedString::from(err.to_string()))
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S),
            );
        }
        let (pinned, rest) = order_prs(&v.prs, v.branch.as_deref());
        for (is_pinned, pr) in pinned
            .into_iter()
            .map(|p| (true, p))
            .chain(rest.into_iter().map(|p| (false, p)))
        {
            cards.push(render_pr_card(pr, is_pinned, &theme, cx));
        }
    }

    let list = CreoScrollList::new("rrail-prs-scroll")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::S)
        .track_scroll(&shell.rrail_ui.prs_scroll)
        .empty_text(if view.is_none() {
            "PR を取得中…（「更新」で再取得できます）"
        } else {
            "open な PR はありません"
        })
        .children(cards);

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(toolbar)
        .child(list)
        .into_any_element()
}

fn render_pr_card(
    pr: &PrItem,
    pinned: bool,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let url = pr.url.clone();
    let mut meta = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            CreoPill::new(SharedString::from(format!("#{}", pr.number)))
                .variant(if pinned {
                    CreoPillVariant::Brand
                } else {
                    CreoPillVariant::Neutral
                })
                .size(CreoPillSize::S),
        );
    if pinned {
        meta = meta.child(
            CreoPill::new("この Lane")
                .variant(CreoPillVariant::Brand)
                .size(CreoPillSize::S),
        );
    }
    if pr.draft {
        meta = meta.child(
            CreoPill::new("draft")
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }
    match pr.ci.as_str() {
        "pass" => {
            meta = meta.child(
                CreoPill::new("CI ✓")
                    .variant(CreoPillVariant::Success)
                    .size(CreoPillSize::S),
            );
        }
        "fail" => {
            meta = meta.child(
                CreoPill::new("CI ✗")
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S),
            );
        }
        "pending" => {
            meta = meta.child(
                CreoPill::new("CI …")
                    .variant(CreoPillVariant::Warning)
                    .size(CreoPillSize::S),
            );
        }
        _ => {}
    }
    match pr.review.as_str() {
        "approved" => {
            meta = meta.child(
                CreoPill::new("approved")
                    .variant(CreoPillVariant::Success)
                    .size(CreoPillSize::S),
            );
        }
        "changes_requested" => {
            meta = meta.child(
                CreoPill::new("changes")
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S),
            );
        }
        "review_required" => {
            meta = meta.child(
                CreoPill::new("review待ち")
                    .variant(CreoPillVariant::Warning)
                    .size(CreoPillSize::S),
            );
        }
        _ => {}
    }

    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    div()
        .id(SharedString::from(format!("rrail-pr-{}", pr.number)))
        .cursor_pointer()
        .w_full()
        .rounded(logical_px(tokens::RADIUS_S))
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(move |shell, _ev, _win, _cx| {
            shell.open_external_url(url.clone());
        }))
        .child(
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| d.w_full().flex().flex_col().gap(logical_px(4.0)))
                .child(meta)
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(pr.title.clone())),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(SharedString::from(pr.head.clone())),
                        )
                        .child(
                            CreoIcon::new(CreoIconName::ExternalLink)
                                .size(CreoIconSize::Xs)
                                .rgb(theme.text_tertiary),
                        ),
                ),
        )
        .into_any_element()
}

fn render_code_tab(
    shell: &mut VpShell,
    active_lane: Option<&str>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let Some(lane) = active_lane.map(str::to_string) else {
        return div()
            .flex_1()
            .p(logical_px(tokens::SPACING_M))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
            .text_color(to_rgba(theme.text_tertiary))
            .child("Lane を選択するとファイル一覧が表示されます。")
            .into_any_element();
    };

    let filter_entity = shell.rrail_ui.ensure_code_filter(cx);
    let query = filter_entity.read(cx).text().trim().to_ascii_lowercase();
    let selected_path = shell.rrail_ui.selected_code_path.clone();

    let lane_refresh = lane.clone();
    let toolbar = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(div().flex_1().min_w_0().child(filter_entity))
        .child(
            CreoButton::new("rrail-code-refresh", "更新")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.fetch_code_entries(lane_refresh.clone(), cx);
                })),
        );

    let entries_info = shell.ui.last_code_entries_by_lane.get(&lane).cloned();
    let mut file_rows: Vec<AnyElement> = Vec::new();
    if let Some((entries, truncated)) = entries_info {
        let mut shown = 0;
        for entry in entries {
            if entry.kind != EntryKind::File {
                continue;
            }
            if !query.is_empty() && !entry.rel_path.to_ascii_lowercase().contains(&query) {
                continue;
            }
            if shown >= MAX_VISIBLE_CODE_FILES {
                break;
            }
            shown += 1;
            let is_selected = selected_path.as_deref() == Some(entry.rel_path.as_str());
            let rel = entry.rel_path.clone();
            let lane_click = lane.clone();
            let bg = if is_selected {
                to_rgba(theme.brand_primary_subtle)
            } else {
                to_rgba(theme.surface_surface).alpha(0.0)
            };
            let fg = if is_selected {
                readable_brand_text(&theme, theme.brand_primary_subtle)
            } else {
                to_rgba(theme.text_primary)
            };
            let hover_bg = to_rgba(theme.surface_bg_emphasis);
            file_rows.push(
                div()
                    .id(SharedString::from(format!("rrail-file-{shown}")))
                    .cursor_pointer()
                    .w_full()
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(4.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(bg)
                    .hover(move |s| s.bg(hover_bg))
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.open_code_file(lane_click.clone(), rel.clone(), cx);
                    }))
                    .child(
                        CreoIcon::new(CreoIconName::File)
                            .size(CreoIconSize::Xs)
                            .color(fg),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(fg)
                            .child(SharedString::from(entry.rel_path)),
                    )
                    .into_any_element(),
            );
        }
        if truncated {
            file_rows.push(
                CreoPill::new("ファイル数が上限に達したため一部省略")
                    .variant(CreoPillVariant::Neutral)
                    .size(CreoPillSize::S)
                    .into_any_element(),
            );
        }
    }

    let list = CreoScrollList::new("rrail-code-list")
        .gap(CreoListGap::Xs)
        .padding(SurfacePadding::Xs)
        .track_scroll(&shell.rrail_ui.code_list_scroll)
        .empty_text("ファイル一覧を取得中…")
        .children(file_rows);

    let mut panel = div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(toolbar)
        .child(div().flex_1().min_h_0().flex().flex_col().child(list));

    // File Content Viewer (`CreoSelectableText`, monospace)
    if let Some((file_lane, rel_path, payload)) = shell.ui.last_code_file.clone()
        && file_lane == lane
    {
        let (content_el, copy_text) =
            if let Some(text) = payload.get("text").and_then(Value::as_str) {
                let key = format!("rrail-code:{lane}:{rel_path}");
                // 拡張子から言語を判定して `CreoTheme` 連動で色分けする（未知の拡張子は無着色）。
                let cache_hit = shell
                    .rrail_ui
                    .code_rich_cache
                    .as_ref()
                    .is_some_and(|(k, r)| *k == key && r.text == text);
                if !cache_hit {
                    let lang = code_highlight::detect_lang(&rel_path);
                    let highlights = code_highlight::highlight_document(lang, text);
                    shell.rrail_ui.code_rich_cache =
                        Some((key.clone(), rich_text_from_highlights(text, &highlights)));
                }
                let rich = &shell
                    .rrail_ui
                    .code_rich_cache
                    .as_ref()
                    .expect("cache は直前に設定済み")
                    .1;
                let entity = shell.rrail_ui.text_cache.get_or_sync_rich(
                    &key,
                    rich,
                    tokens::TYPOGRAPHY_SIZE_XS,
                    true,
                    false,
                    gpui::TextAlign::Left,
                    None,
                    None,
                    cx,
                );
                (entity.into_any_element(), Some(text.to_string()))
            } else {
                let err = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("読み込みできませんでした");
                (
                    CreoPill::new(SharedString::from(err.to_string()))
                        .variant(CreoPillVariant::Error)
                        .size(CreoPillSize::S)
                        .into_any_element(),
                    None,
                )
            };

        let mut viewer_header = div()
            .w_full()
            .px(logical_px(tokens::SPACING_S))
            .py(logical_px(4.0))
            .bg(to_rgba(theme.surface_bg_emphasis))
            .border_t_1()
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(rel_path.clone())),
            );

        // 未知拡張子のテキストは `unknown (.ext)` を控えめなバッジで残す（本文はプレーン表示）。
        if copy_text.is_some()
            && let Some(label) = payload.get("label").and_then(Value::as_str)
        {
            viewer_header = viewer_header
                .child(CreoPill::new(SharedString::from(label.to_string())).size(CreoPillSize::S));
        }

        // `.drawio` 系は図版への導線（Board に貼る / 外部の draw.io で開く）を Copy の隣に出す。
        if copy_text.is_some()
            && crate::drawio::is_drawio_path(&rel_path)
            && let Some(cwd) =
                crate::app::lane_view::lookup_lane_cwd_by_address(&shell.ui.sidebar_state, &lane)
        {
            let full_path = cwd.join(&rel_path);
            let pin_path = full_path.clone();
            viewer_header = viewer_header
                .child(
                    CreoButton::new("rrail-code-drawio-board", "Board")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.pin_drawio_file_to_board(pin_path.clone(), cx);
                        })),
                )
                .child(
                    CreoButton::new("rrail-code-drawio-open", "draw.io")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, _cx| {
                            shell.open_in_drawio_app(full_path.clone());
                        })),
                );
        }

        if let Some(txt) = copy_text {
            viewer_header = viewer_header.child(
                CreoButton::new("rrail-code-copy", "Copy")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |_shell, _ev, _win, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(txt.clone()));
                    })),
            );
        }

        let viewer_scroll = CreoScrollList::new("rrail-code-viewer")
            .gap(CreoListGap::Xs)
            .padding(SurfacePadding::S)
            .track_scroll(&shell.rrail_ui.code_view_scroll)
            .child(content_el);

        panel = panel.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(to_rgba(theme.surface_surface))
                .child(viewer_header)
                .child(viewer_scroll),
        );
    }

    panel.into_any_element()
}

fn render_skills_tab(shell: &mut VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let Some(resolved) = resolve_active_skills_pane(shell) else {
        return div()
            .flex_1()
            .p(logical_px(tokens::SPACING_M))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
            .text_color(to_rgba(theme.text_tertiary))
            .child("Lane を選択すると Agent の Plugins / Skills が表示されます。")
            .into_any_element();
    };

    let scanning = shell.rrail_ui.skills_scanning;
    let agent_label = if resolved.target.agent.is_empty() {
        "agent".to_string()
    } else {
        resolved.target.agent.clone()
    };
    let is_shell = agent_label.eq_ignore_ascii_case("shell");
    let snapshot = shell.rrail_ui.skills_snapshot.clone();
    let plugin_count = snapshot.as_ref().map_or(0, |s| s.plugins.len());
    let skill_count = snapshot.as_ref().map_or(0, |s| s.skills.len());
    let scanned_at = snapshot
        .as_ref()
        .map(|s| s.scanned_at_label.clone())
        .unwrap_or_default();

    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let reload_fg = if scanning {
        to_rgba(theme.text_tertiary)
    } else {
        to_rgba(theme.text_secondary)
    };
    let mut reload_btn = div()
        .id("rrail-skills-reload")
        .role(Role::Button)
        .aria_label("Reload Plugins and Skills")
        .flex_shrink_0()
        .px(logical_px(6.0))
        .py(logical_px(4.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .bg(to_rgba(theme.surface_surface))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .line_height(logical_px(14.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(reload_fg)
        .child(
            CreoIcon::new(CreoIconName::ArrowsClockwise)
                .size(CreoIconSize::Xs)
                .color(reload_fg),
        )
        .child(if scanning { "読込中…" } else { "Reload" });
    if !scanning {
        reload_btn = reload_btn
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.reload_agent_skills(cx);
            }));
    }

    let summary_text = if is_shell {
        "AI Agent 非対象".to_string()
    } else if scanning && snapshot.is_none() {
        "スキャン中…".to_string()
    } else if !scanned_at.is_empty() {
        format!("Plugins {plugin_count} · Skills {skill_count} · {scanned_at}")
    } else {
        format!("Plugins {plugin_count} · Skills {skill_count}")
    };

    let header_bar = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(logical_px(2.0))
                .child(
                    div().flex().items_center().gap(logical_px(4.0)).child(
                        CreoPill::new(SharedString::from(format!(
                            "#{} · {agent_label}",
                            resolved.target.session_key
                        )))
                        .variant(if is_shell {
                            CreoPillVariant::Neutral
                        } else {
                            CreoPillVariant::Brand
                        })
                        .size(CreoPillSize::S),
                    ),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(summary_text)),
                ),
        )
        .child(reload_btn);

    if is_shell {
        return div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header_bar)
            .child(
                div().p(logical_px(tokens::SPACING_M)).child(
                    CreoSurface::new()
                        .elevation(SurfaceElevation::Card)
                        .padding(SurfacePadding::M)
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .text_color(to_rgba(theme.text_secondary))
                                .child("Shell セッションです（AI Agent セッションに切り替えると Plugins / Skills を表示します）"),
                        ),
                ),
            )
            .into_any_element();
    }

    let filter_entity = shell.rrail_ui.ensure_skills_filter(cx);
    let query = filter_entity.read(cx).text().trim().to_string();
    let view_filter = shell.rrail_ui.skills_view_filter;
    let active_plugin_filter = shell.rrail_ui.skills_plugin_filter.clone();
    let selected_skill_key = shell.rrail_ui.selected_skill_key.clone();
    let transparent = to_rgba(theme.surface_surface).alpha(0.0);

    let mut sub_strip = div()
        .w_full()
        .p(logical_px(2.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(to_rgba(theme.surface_surface))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_row()
        .items_center()
        .gap(logical_px(2.0));
    for vf in SkillsViewFilter::ALL {
        let selected = vf == view_filter;
        let (bg, fg, weight) = if selected {
            (
                to_rgba(theme.brand_primary_subtle),
                readable_brand_text(&theme, theme.brand_primary_subtle),
                gpui::FontWeight::SEMIBOLD,
            )
        } else {
            (
                transparent,
                to_rgba(theme.text_secondary),
                gpui::FontWeight::MEDIUM,
            )
        };
        sub_strip = sub_strip.child(
            div()
                .id(vf.element_id())
                .role(Role::Tab)
                .aria_label(vf.label())
                .cursor_pointer()
                .flex_1()
                .min_w_0()
                .py(logical_px(3.0))
                .px(logical_px(4.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(bg)
                .flex()
                .items_center()
                .justify_center()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .line_height(logical_px(14.0))
                .font_weight(weight)
                .text_color(fg)
                .hover(move |s| if selected { s } else { s.bg(hover_bg) })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.rrail_ui.skills_view_filter = vf;
                    cx.notify();
                }))
                .child(vf.label()),
        );
    }

    let mut controls = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(div().w_full().min_w_0().child(filter_entity))
        .child(sub_strip);

    if let Some(ref plug_filter) = active_plugin_filter {
        controls = controls.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoPill::new(SharedString::from(format!("plugin: {plug_filter}")))
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                )
                .child(
                    CreoButton::new("rrail-skills-clear-plugin-filter", "解除 ✕")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.rrail_ui.skills_plugin_filter = None;
                            cx.notify();
                        })),
                ),
        );
    }

    let mut items: Vec<AnyElement> = Vec::new();
    let mut selected_skill: Option<DiscoveredSkill> = None;

    if let Some(ref snap) = snapshot {
        if let Some(ref sel_key) = selected_skill_key {
            selected_skill = snap
                .skills
                .iter()
                .find(|s| &s.selection_key() == sel_key)
                .cloned();
        }

        let show_plugins = matches!(
            view_filter,
            SkillsViewFilter::All | SkillsViewFilter::Plugins
        );
        let show_skills = matches!(
            view_filter,
            SkillsViewFilter::All | SkillsViewFilter::Skills
        );

        if show_plugins {
            let filtered_plugins = filter_plugins(&snap.plugins, &query);
            if !filtered_plugins.is_empty() {
                items.push(render_skills_section_heading(
                    format!("Plugins ({})", filtered_plugins.len()),
                    &theme,
                ));
                for (idx, plugin) in filtered_plugins.into_iter().enumerate() {
                    let is_filtered = active_plugin_filter.as_deref() == Some(plugin.name.as_str());
                    items.push(render_plugin_card(plugin, idx, is_filtered, &theme, cx));
                }
            }
        }

        if show_skills {
            let filtered_skills =
                filter_skills(&snap.skills, &query, active_plugin_filter.as_deref());
            if !filtered_skills.is_empty() {
                items.push(render_skills_section_heading(
                    format!("Skills ({})", filtered_skills.len()),
                    &theme,
                ));
                for (idx, skill) in filtered_skills.into_iter().enumerate() {
                    let key = skill.selection_key();
                    let is_selected = selected_skill_key.as_deref() == Some(key.as_str());
                    items.push(render_skill_row(skill, idx, is_selected, &theme, cx));
                }
            }
        }
    }

    let empty_text = if scanning && snapshot.is_none() {
        "Plugins / Skills をスキャン中…"
    } else if !query.is_empty() || active_plugin_filter.is_some() {
        "条件に一致する Plugin / Skill はありません"
    } else {
        "検出された Plugin / Skill はありません"
    };

    let list = CreoScrollList::new("rrail-skills-list")
        .gap(CreoListGap::Xs)
        .padding(SurfacePadding::S)
        .track_scroll(&shell.rrail_ui.skills_scroll)
        .empty_text(empty_text)
        .children(items);

    let mut panel = div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(header_bar)
        .child(controls)
        .child(div().flex_1().min_h_0().flex().flex_col().child(list));

    if let Some(skill) = selected_skill {
        panel = panel.child(render_skill_preview_pane(
            shell,
            &skill,
            resolved.is_gui_chat,
            cx,
        ));
    }

    panel.into_any_element()
}

fn render_skills_section_heading(title: String, theme: &creo_ui_gpui::CreoTheme) -> AnyElement {
    div()
        .w_full()
        .pt(logical_px(4.0))
        .pb(logical_px(2.0))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(to_rgba(theme.text_tertiary))
        .child(SharedString::from(title))
        .into_any_element()
}

fn render_plugin_card(
    plugin: &DiscoveredPlugin,
    idx: usize,
    is_filtered: bool,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let border_col = if is_filtered {
        to_rgba(theme.brand_primary)
    } else {
        to_rgba(theme.surface_border_subtle)
    };
    let bg_col = if is_filtered {
        to_rgba(theme.brand_primary_subtle)
    } else {
        to_rgba(theme.surface_surface)
    };
    let name_fg = if is_filtered {
        readable_brand_text(theme, theme.brand_primary_subtle)
    } else {
        to_rgba(theme.text_primary)
    };
    let plugin_name = plugin.name.clone();

    let mut top_row = div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            div()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(name_fg)
                .child(SharedString::from(plugin.name.clone())),
        );

    if let Some(ref ver) = plugin.version {
        let ver_label = if ver.starts_with('v') {
            ver.clone()
        } else {
            format!("v{ver}")
        };
        top_row = top_row.child(
            CreoPill::new(SharedString::from(ver_label))
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }

    top_row = top_row.child(
        CreoPill::new(SharedString::from(format!(
            "{} skills",
            plugin.skill_names.len()
        )))
        .variant(if is_filtered {
            CreoPillVariant::Brand
        } else {
            CreoPillVariant::Info
        })
        .size(CreoPillSize::S),
    );

    let mut card = div()
        .id(SharedString::from(format!("rrail-plugin-{idx}")))
        .cursor_pointer()
        .w_full()
        .p(logical_px(tokens::SPACING_XS))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(bg_col)
        .border_1()
        .border_color(border_col)
        .hover(move |s| if is_filtered { s } else { s.bg(hover_bg) })
        .flex()
        .flex_col()
        .gap(logical_px(3.0))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            if shell.rrail_ui.skills_plugin_filter.as_deref() == Some(plugin_name.as_str()) {
                shell.rrail_ui.skills_plugin_filter = None;
            } else {
                shell.rrail_ui.skills_plugin_filter = Some(plugin_name.clone());
                if shell.rrail_ui.skills_view_filter == SkillsViewFilter::Plugins {
                    shell.rrail_ui.skills_view_filter = SkillsViewFilter::All;
                }
            }
            cx.notify();
        }))
        .child(top_row)
        .child(
            div()
                .text_size(logical_px(10.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(plugin.source_label.clone())),
        );

    if let Some(ref desc) = plugin.description {
        let summary = truncate_utf8_chars(desc, 110);
        if !summary.is_empty() {
            card = card.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(SharedString::from(summary)),
            );
        }
    }

    card.into_any_element()
}

fn render_skill_row(
    skill: &DiscoveredSkill,
    idx: usize,
    is_selected: bool,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let bg = if is_selected {
        to_rgba(theme.brand_primary_subtle)
    } else {
        to_rgba(theme.surface_surface)
    };
    let border = if is_selected {
        to_rgba(theme.brand_primary)
    } else {
        to_rgba(theme.surface_border_subtle)
    };
    let title_fg = if is_selected {
        readable_brand_text(theme, theme.brand_primary_subtle)
    } else {
        to_rgba(theme.text_primary)
    };
    let badge_label = short_scope_badge(skill);
    let badge_variant = if skill.plugin.is_some() {
        CreoPillVariant::Brand
    } else if skill.scope_label == "live session" {
        CreoPillVariant::Success
    } else if skill.scope_label.starts_with("repo") {
        CreoPillVariant::Info
    } else {
        CreoPillVariant::Neutral
    };

    let skill_clone = skill.clone();
    let mut row = div()
        .id(SharedString::from(format!("rrail-skill-{idx}")))
        .cursor_pointer()
        .w_full()
        .p(logical_px(tokens::SPACING_XS))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(bg)
        .border_1()
        .border_color(border)
        .hover(move |s| if is_selected { s } else { s.bg(hover_bg) })
        .flex()
        .flex_col()
        .gap(logical_px(3.0))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell.select_agent_skill(&skill_clone, cx);
        }))
        .child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(logical_px(4.0))
                .child(
                    div()
                        .min_w_0()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(title_fg)
                        .child(SharedString::from(skill.name.clone())),
                )
                .child(
                    CreoPill::new(SharedString::from(badge_label))
                        .variant(badge_variant)
                        .size(CreoPillSize::S),
                ),
        );

    if let Some(ref desc) = skill.description {
        let summary = truncate_utf8_chars(desc, 100);
        if !summary.is_empty() {
            row = row.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(SharedString::from(summary)),
            );
        }
    }

    row.into_any_element()
}

fn render_skill_preview_pane(
    shell: &mut VpShell,
    skill: &DiscoveredSkill,
    is_gui_chat: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let slash_name = format!("/{}", skill.name);
    let copy_slash = slash_name.clone();
    let insert_name = skill.name.clone();
    let copy_path = skill
        .skill_md_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());

    let header = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(4.0))
        .bg(to_rgba(theme.surface_bg_emphasis))
        .border_t_1()
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(format!(
                    "{slash_name} · {}",
                    skill.scope_label
                ))),
        )
        .child(
            CreoButton::new("rrail-skill-preview-close", "✕")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.rrail_ui.clear_skill_preview();
                    cx.notify();
                })),
        );

    let mut actions_row = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(4.0))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            CreoButton::new("rrail-skill-copy-name", "Copy /name")
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |_shell, _ev, _win, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_slash.clone()));
                })),
        );

    if is_gui_chat {
        actions_row = actions_row.child(
            CreoButton::new("rrail-skill-insert-chat", "Chat に入力")
                .variant(CreoButtonVariant::Primary)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, window, cx| {
                    shell.insert_skill_into_chat_composer(&insert_name, window, cx);
                })),
        );
    }

    if let Some(path_str) = copy_path {
        actions_row = actions_row.child(
            CreoButton::new("rrail-skill-copy-path", "Path")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |_shell, _ev, _win, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(path_str.clone()));
                })),
        );
    }

    let sel_key = skill.selection_key();
    let preview_body: AnyElement = if skill.skill_md_path.is_some() {
        if shell.rrail_ui.skill_preview_loading {
            div()
                .p(logical_px(tokens::SPACING_S))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("SKILL.md を読み込み中…")
                .into_any_element()
        } else if let Some((ref key, ref res)) = shell.rrail_ui.skill_preview_content
            && key == &sel_key
        {
            match res {
                Ok(text) => {
                    let cache_key = format!("rrail-skill-md:{sel_key}");
                    let entity = shell.rrail_ui.text_cache.get_or_sync(
                        &cache_key,
                        text,
                        tokens::TYPOGRAPHY_SIZE_XS,
                        true,
                        None,
                        cx,
                    );
                    CreoScrollList::new("rrail-skill-preview-scroll")
                        .gap(CreoListGap::Xs)
                        .padding(SurfacePadding::S)
                        .track_scroll(&shell.rrail_ui.skills_preview_scroll)
                        .child(entity.into_any_element())
                        .into_any_element()
                }
                Err(err) => div()
                    .p(logical_px(tokens::SPACING_S))
                    .child(
                        CreoPill::new(SharedString::from(err.clone()))
                            .variant(CreoPillVariant::Error)
                            .size(CreoPillSize::S),
                    )
                    .into_any_element(),
            }
        } else {
            div()
                .p(logical_px(tokens::SPACING_S))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("SKILL.md を読み込み中…")
                .into_any_element()
        }
    } else {
        let info = skill
            .description
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("セッションから報告されたコマンドです（ローカル SKILL.md なし）");
        div()
            .p(logical_px(tokens::SPACING_S))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_secondary))
            .child(SharedString::from(info.to_string()))
            .into_any_element()
    };

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .bg(to_rgba(theme.surface_surface))
        .child(header)
        .child(actions_row)
        .child(preview_body)
        .into_any_element()
}

fn render_logs_tab(shell: &mut VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let source = shell.rrail_ui.log_source.clone();
    let active_idx = if source == "daemon" { 1 } else { 0 };
    let weak = cx.weak_entity();

    let lines = shell
        .ui
        .last_debug_log
        .get(&source)
        .cloned()
        .unwrap_or_default();
    let joined = lines.join("\n");
    let copy_joined = joined.clone();

    let toolbar = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoSegmented::new(
                "rrail-log-source",
                [
                    CreoSegmentOption::new("app"),
                    CreoSegmentOption::new("daemon"),
                ],
                active_idx,
            )
            .size(CreoSegmentedSize::S)
            .on_select(move |idx, _win, cx| {
                let next = if *idx == 1 { "daemon" } else { "app" };
                let _ = weak.update(cx, |shell, cx| {
                    shell.set_rrail_log_source(next.to_string(), cx);
                });
            }),
        )
        .child(
            CreoButton::new("rrail-logs-copy", "Copy")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .disabled(copy_joined.is_empty())
                .on_click(cx.listener(move |_shell, _ev, _win, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_joined.clone()));
                })),
        );

    let children: Vec<AnyElement> = if joined.is_empty() {
        Vec::new()
    } else {
        let key = format!("rrail-log:{source}");
        let entity = shell.rrail_ui.text_cache.get_or_sync(
            &key,
            &joined,
            tokens::TYPOGRAPHY_SIZE_XS,
            true,
            Some(to_hsla(theme.text_secondary)),
            cx,
        );
        vec![entity.into_any_element()]
    };

    let list = CreoScrollList::new("rrail-logs-scroll")
        .gap(CreoListGap::Xs)
        .padding(SurfacePadding::S)
        .track_scroll(&shell.rrail_ui.logs_scroll)
        .empty_text("ログ待機中…")
        .children(children);

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(toolbar)
        .child(list)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// VpShell Rrail Actions (co-located to keep `ui/mod.rs` edits minimal)
// ---------------------------------------------------------------------------

impl VpShell {
    /// レール・見出しに出すタブ名。`Plugins` は発見した plugin のマニフェストの title。
    pub(crate) fn rrail_tab_label(&self, tab: RrailTab) -> SharedString {
        match tab {
            RrailTab::Plugins => SharedString::from(self.rpeek_host.tab_presentation().0),
            other => SharedString::from(other.label()),
        }
    }

    /// レール・見出しのアイコン。`Plugins` はマニフェストの `icon`（creo-ui に無ければ既定）。
    pub(crate) fn rrail_tab_icon(&self, tab: RrailTab) -> CreoIconName {
        match tab {
            RrailTab::Plugins => self.rpeek_host.tab_presentation().1,
            other => other.icon(),
        }
    }

    // Cmd+] は並びを保持したままペイン全体を隠す。最後のツールを外した場合のみ空になる。
    pub(crate) fn toggle_rrail(&mut self, cx: &mut Context<Self>) {
        let was_open = self.rrail_ui.open;
        if !was_open {
            // 起動後に現れた / 消えた R-Peek Plugin をレールに反映する（数個の KDL を読むだけ）
            self.rediscover_rpeek_plugins(cx);
        }
        if !was_open && self.rrail_ui.stack.items().next().is_none() {
            self.rrail_ui.stack.show(self.rrail_ui.active_tab);
        }
        self.rrail_ui.open = !was_open;
        self.finish_stack_change(was_open, None, cx);
    }

    /// R-Rail のアイコン。出しっぱなしが前提で、外すのはフォーカス中・展開中をもう一度押した時だけ。
    pub(crate) fn select_rrail_tab(&mut self, tab: RrailTab, cx: &mut Context<Self>) {
        match focus::rail_click(
            self.rrail_ui.open,
            &self.rrail_ui.stack,
            self.rrail_ui.active_tab,
            tab,
        ) {
            focus::RailClick::Focus => self.reveal_tool(tab, cx),
            focus::RailClick::Remove => self.remove_rrail_tool(tab, cx),
        }
    }

    /// タブのショートカット。レールのクリックと同じ経路で、レールに出ていないタブは何もしない。
    pub(crate) fn press_rrail_tab_shortcut(&mut self, tab: RrailTab, cx: &mut Context<Self>) {
        if shortcut_press(
            self.rpeek_host.has_plugins(),
            self.rrail_ui.open,
            &self.rrail_ui.stack,
            self.rrail_ui.active_tab,
            tab,
        )
        .is_some()
        {
            self.select_rrail_tab(tab, cx);
        }
    }

    /// スタックから外す（見出しの × とフォーカス中アイコンの再押下）。空になれば R-Peek を閉じる。
    pub(crate) fn remove_rrail_tool(&mut self, tab: RrailTab, cx: &mut Context<Self>) {
        let was_open = self.rrail_ui.open;
        self.rrail_ui.stack.hide(tab);
        match focus::focus_after_remove(&self.rrail_ui.stack, self.rrail_ui.active_tab, tab) {
            Some(next) => self.rrail_ui.active_tab = next,
            None => self.rrail_ui.open = false,
        }
        let focus = self.rrail_ui.active_tab;
        self.finish_stack_change(was_open, Some(focus), cx);
    }

    /// スタックに入れて展開し、フォーカスを移す（Solo 中なら全面表示も新フォーカスへ）。
    pub(crate) fn reveal_tool(&mut self, tab: RrailTab, cx: &mut Context<Self>) {
        let was_open = self.rrail_ui.open;
        self.rrail_ui.stack.show(tab);
        self.rrail_ui.open = true;
        self.rrail_ui.active_tab = tab;
        self.finish_stack_change(was_open, Some(tab), cx);
    }

    /// 展開中の Pane の本文に触れた時。フォーカス（と専用幅）だけを移し、スクロール位置や
    /// 「表示された」時の再読込には触れない（押している内容を跳ねさせない）。
    fn focus_rrail_pane(&mut self, tab: RrailTab, cx: &mut Context<Self>) {
        if self.rrail_ui.active_tab == tab || !self.rrail_ui.expanded(tab) {
            return;
        }
        self.rrail_ui.active_tab = tab;
        self.apply_rrail_tab_width(true, cx);
        cx.notify();
    }

    /// 出しっぱなしのツールをレール順でループ巡回する（畳んでいれば展開）。
    pub(crate) fn cycle_rrail_focus(&mut self, dir: RrailCycleDir, cx: &mut Context<Self>) {
        if !self.rrail_ui.open {
            return;
        }
        if let Some(next) = focus::cycle_focus(&self.rrail_ui.stack, self.rrail_ui.active_tab, dir)
        {
            self.reveal_tool(next, cx);
        }
    }

    /// フォーカス中のツールだけを全面に出す ⇄ 出しっぱなしの一覧へ戻す。構成は保持する。
    pub(crate) fn toggle_rrail_solo(&mut self, cx: &mut Context<Self>) {
        if !self.rrail_ui.open {
            return;
        }
        self.rrail_ui.solo = !self.rrail_ui.solo;
        let focus = self.rrail_ui.active_tab;
        if self.rrail_ui.solo {
            self.rrail_ui.stack.show(focus);
        }
        self.finish_stack_change(true, Some(focus), cx);
    }

    /// 見出し左端のシェブロン。フォーカス中を畳んだら、残りの展開中へフォーカスを譲る。
    fn fold_tool(&mut self, tab: RrailTab, cx: &mut Context<Self>) {
        if !self.rrail_ui.contains(tab) {
            return;
        }
        self.rrail_ui.stack.fold(tab);
        self.rrail_ui.active_tab =
            focus::focus_after_fold(&self.rrail_ui.stack, self.rrail_ui.active_tab, tab);
        self.finish_stack_change(true, Some(tab), cx);
    }

    fn finish_stack_change(
        &mut self,
        was_open: bool,
        changed: Option<RrailTab>,
        cx: &mut Context<Self>,
    ) {
        // 展開中が 1 つも無くなれば Solo を外す（開閉どちらの経路でも。ボタンだけ ON で残さない）
        self.rrail_ui.solo = focus::keep_solo(
            &self.rrail_ui.stack,
            self.rrail_ui.active_tab,
            self.rrail_ui.solo,
        );
        if !self.rrail_ui.open {
            self.rrail_ui.drawer_resize_drag = None;
            self.cancel_rrail_width_transition();
        } else {
            // フォーカスの正本は 1 つ。描画（Fill・見出しの強調）が使う `fill_target` に
            // `active_tab` を揃え、巡回・R-Rail の押下・幅ピンが見えているツールを基準にする。
            if let Some(shown) = focus::fill_target(&self.rrail_ui.stack, self.rrail_ui.active_tab)
            {
                self.rrail_ui.active_tab = shown;
            }
            if let Some(tab) = changed
                && !self.rrail_ui.solo
                && self.rrail_ui.expanded(tab)
            {
                self.rrail_ui
                    .stack_scroll
                    .scroll_to_top_of_item(self.rrail_ui.stack.header_index(tab));
            }
            self.apply_rrail_tab_width(was_open, cx);
            let shown = |tab| (!was_open || changed == Some(tab)) && self.rrail_ui.expanded(tab);
            let inspect = shown(RrailTab::Inspector);
            let chains = shown(RrailTab::Chains);
            let plugins = shown(RrailTab::Plugins);
            if inspect {
                self.on_inspector_tab_shown(cx);
            }
            if chains {
                self.on_chains_tab_shown(cx);
            }
            if plugins {
                self.on_plugins_tab_shown(cx);
            }
        }
        // 見えていない Plugin の接続は畳む（PaneChanged ごとにルートを再描画させない。0 Idle CPU）
        self.sync_rpeek_visibility();
        self.persist_rrail_layout();
        self.sync_rrail_subscriptions();
        self.fade_tools(cx);
        cx.notify();
    }

    // 実行中の補間を起点にして、連打でも明度が飛ばないようにする。
    fn fade_tools(&mut self, cx: &mut Context<Self>) {
        let metrics = super::editor_host::read_editor_metrics(&self.editor_host, cx);
        let duration = 30.0 / super::ambient_path::safe_bpm(metrics.rhythm_bpm);
        let gravity = metrics.rhythm_gravity;
        let from = self.rrail_ui.levels;
        let to = self.rrail_ui.stack.levels(self.rrail_ui.open);
        self.rrail_ui.fade_gen = self.rrail_ui.fade_gen.wrapping_add(1);
        let generation = self.rrail_ui.fade_gen;
        if cx.creo_reduced_motion() || from == to {
            self.rrail_ui.levels = to;
            return;
        }
        let start = std::time::Instant::now();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(RRAIL_WIDTH_TRANSITION_FRAME)
                    .await;
                let more = this
                    .update(cx, |shell, cx| {
                        if shell.rrail_ui.fade_gen != generation {
                            return false;
                        }
                        let u = if cx.creo_reduced_motion() {
                            1.0
                        } else {
                            (start.elapsed().as_secs_f32() / duration).min(1.0)
                        };
                        let t = super::ambient_path::gravity_progress(u, gravity);
                        shell.rrail_ui.levels = if u >= 1.0 {
                            to
                        } else {
                            std::array::from_fn(|i| from[i] + (to[i] - from[i]) * t)
                        };
                        cx.notify();
                        u < 1.0
                    })
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        })
        .detach();
    }

    /// タブの目標幅: 専用幅があればそれ、無ければベース幅。
    pub(crate) fn rrail_target_width(&self, tab: RrailTab) -> f32 {
        self.ui
            .settings
            .rrail_tab_width(tab)
            .unwrap_or(self.rrail_ui.base_drawer_width)
    }

    /// 進行中の Transition を止める（世代を進めて古いループも止める）。
    pub(crate) fn cancel_rrail_width_transition(&mut self) {
        self.rrail_ui.width_transition = None;
        self.rrail_ui.width_transition_gen = self.rrail_ui.width_transition_gen.wrapping_add(1);
    }

    /// 表示幅を即座に `target` へ（RAF なし）。
    fn snap_rrail_drawer_width(&mut self, target: f32) {
        self.cancel_rrail_width_transition();
        self.rrail_ui.drawer_width = target;
    }

    /// ユーザーのタブ選択を起点に、アクティブタブの目標幅へ寄せる。バックグラウンド更新からは呼ばない。
    pub(crate) fn apply_rrail_tab_width(&mut self, was_open: bool, cx: &mut Context<Self>) {
        let target = self.rrail_target_width(self.rrail_ui.active_tab);
        self.transition_rrail_width_to(target, was_open, cx);
    }

    fn transition_rrail_width_to(&mut self, target: f32, was_open: bool, cx: &mut Context<Self>) {
        let plan = plan_rrail_width_change(
            was_open,
            cx.creo_reduced_motion(),
            self.rrail_ui.drawer_resize_drag.is_some(),
            self.rrail_ui.drawer_width,
            target,
        );
        match plan {
            RrailWidthChange::Snap(w) => self.snap_rrail_drawer_width(w),
            RrailWidthChange::Animate { from, to } => {
                self.start_rrail_width_transition(from, to, cx);
            }
        }
    }

    /// 幅 Transition を始め、終わるまで ~16ms ごとに進めるループを回す。終われば loop を抜けて 0 RAF。
    fn start_rrail_width_transition(&mut self, from: f32, to: f32, cx: &mut Context<Self>) {
        self.rrail_ui.width_transition_gen = self.rrail_ui.width_transition_gen.wrapping_add(1);
        let generation = self.rrail_ui.width_transition_gen;
        self.rrail_ui.width_transition = Some(RrailWidthTransition {
            from_px: from,
            to_px: to,
            started_at: super::ambient_path::ambient_elapsed_secs(),
            generation,
        });
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(RRAIL_WIDTH_TRANSITION_FRAME)
                    .await;
                let keep_going = this
                    .update(cx, |shell, cx| {
                        shell.step_rrail_width_transition(generation, cx)
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Transition を 1 コマ進める。続けるなら `true`。世代違い・終了済みなら `false`。
    fn step_rrail_width_transition(&mut self, generation: u64, cx: &mut Context<Self>) -> bool {
        let Some(tr) = self.rrail_ui.width_transition else {
            return false;
        };
        if tr.generation != generation || self.rrail_ui.width_transition_gen != generation {
            return false;
        }
        let (width, done) = tr.sample(super::ambient_path::ambient_elapsed_secs());
        self.rrail_ui.drawer_width = width;
        if done {
            self.rrail_ui.width_transition = None;
        }
        cx.notify();
        !done
    }

    /// 現タブの幅を固定 / 解除する（R-Peek ヘッダの Pin トグル）。
    pub(crate) fn toggle_rrail_tab_width_pin(&mut self, cx: &mut Context<Self>) {
        let tab = self.rrail_ui.active_tab;
        if self.ui.settings.rrail_tab_width(tab).is_some() {
            self.ui.settings.clear_rrail_tab_width(tab);
            self.save_settings_logged();
            let base = self.rrail_ui.base_drawer_width;
            self.transition_rrail_width_to(base, self.rrail_ui.open, cx);
        } else {
            // Transition 中なら行き先を固定する（中間値を保存しない）
            let width = self
                .rrail_ui
                .width_transition
                .map_or(self.rrail_ui.drawer_width, |tr| tr.to_px);
            self.ui.settings.set_rrail_tab_width(tab, width);
            self.save_settings_logged();
            if let Some(pinned) = self.ui.settings.rrail_tab_width(tab) {
                self.snap_rrail_drawer_width(pinned);
            }
        }
        cx.notify();
    }

    fn save_settings_logged(&self) {
        if let Err(err) = self.ui.settings.save() {
            tracing::warn!("R-Peek のタブ幅を vp-app.kdl に保存できなかった: {err}");
        }
    }

    pub(crate) fn on_inspector_tab_shown(&mut self, cx: &mut Context<Self>) {
        let active_lane = self.ui.sidebar_state.active_lane_address.clone();
        let vp_mode = self.editor_host.read(cx).mode();
        let should_auto_enable = self.inspector_view.update(cx, |view, cx| {
            view.sync_shell_active_lane(active_lane.as_deref(), cx);
            view.on_open_inspector_tab(vp_mode, cx)
        });
        self.sync_inspector_external_targets(true, cx);
        if should_auto_enable {
            self.editor_host.update(cx, |host, cx| {
                host.set_mode(creo_ui_gpui::EditorMode::On, cx);
            });
            self.sync_midi_feedback(cx);
        }
    }

    pub(crate) fn begin_rrail_resize_drag(
        &mut self,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        // ドラッグは Transition より優先（いまの表示幅から掴む）
        self.cancel_rrail_width_transition();
        self.rrail_ui.drawer_resize_drag = Some(RrailResizeDrag {
            start_x: f32::from(position.x),
            start_width: self.rrail_ui.drawer_width,
        });
        cx.notify();
    }

    pub(crate) fn update_rrail_resize_drag(
        &mut self,
        position: Point<Pixels>,
        pressed: Option<MouseButton>,
        cx: &mut Context<Self>,
    ) {
        if pressed != Some(MouseButton::Left) {
            self.end_rrail_resize_drag(cx);
            return;
        }
        let Some(drag) = self.rrail_ui.drawer_resize_drag else {
            return;
        };
        let next_width =
            compute_dragged_rrail_width(drag.start_width, drag.start_x, f32::from(position.x));
        if (next_width - self.rrail_ui.drawer_width).abs() < 0.5 {
            return;
        }
        let tab = self.rrail_ui.active_tab;
        if self.ui.settings.rrail_tab_width(tab).is_some() {
            // 固定済みのタブはタブ専用幅だけを動かす（保存はドラッグ終了時）
            self.ui.settings.set_rrail_tab_width(tab, next_width);
            self.rrail_ui.drawer_width = next_width;
            cx.notify();
            return;
        }
        let coerced = self
            .editor_host
            .update(cx, |host, cx| {
                host.set_value(
                    super::editor_host::FIELD_RRAIL_DRAWER_WIDTH,
                    serde_json::json!(f64::from(next_width)),
                    cx,
                )
            })
            .ok()
            .and_then(|v| v.as_f64())
            .map_or(next_width, |w| w as f32);
        self.rrail_ui.base_drawer_width = coerced;
        self.rrail_ui.drawer_width = coerced;
        cx.notify();
    }

    pub(crate) fn end_rrail_resize_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.rrail_ui.drawer_resize_drag.take() else {
            return;
        };
        // 動かさず離したら、Transition の途中値を 4px グリッドへ戻す。
        let snapped =
            rrail_width_after_resize_release(drag.start_width, self.rrail_ui.drawer_width);
        self.rrail_ui.drawer_width = snapped;
        if self
            .ui
            .settings
            .rrail_tab_width(self.rrail_ui.active_tab)
            .is_some()
        {
            self.save_settings_logged();
        } else {
            self.persist_rrail_layout();
        }
        cx.notify();
    }

    /// リサイズハンドルのダブルクリック。現タブに専用幅があれば解除してベース幅へ戻す。
    /// 無ければ従来通りベース幅を既定値に戻す。
    pub(crate) fn reset_rrail_drawer_width(&mut self, cx: &mut Context<Self>) {
        self.rrail_ui.drawer_resize_drag = None;
        let tab = self.rrail_ui.active_tab;
        if self.ui.settings.rrail_tab_width(tab).is_some() {
            self.ui.settings.clear_rrail_tab_width(tab);
            self.save_settings_logged();
            let base = self.rrail_ui.base_drawer_width;
            self.transition_rrail_width_to(base, self.rrail_ui.open, cx);
            cx.notify();
            return;
        }
        self.rrail_ui.base_drawer_width = RRAIL_DRAWER_WIDTH_PX;
        self.snap_rrail_drawer_width(RRAIL_DRAWER_WIDTH_PX);
        self.editor_host.update(cx, |host, cx| {
            let _ = host.set_value(
                super::editor_host::FIELD_RRAIL_DRAWER_WIDTH,
                serde_json::json!(f64::from(RRAIL_DRAWER_WIDTH_PX)),
                cx,
            );
        });
        self.persist_rrail_layout();
        cx.notify();
    }

    pub(crate) fn set_rrail_log_source(&mut self, source: String, cx: &mut Context<Self>) {
        if self.rrail_ui.log_source == source {
            return;
        }
        self.rrail_ui.log_source = source.clone();
        if self.rrail_ui.contains(RrailTab::Logs) {
            self.rrail_ui.log_watching = true;
            crate::app::dispatch_window_event(
                crate::events::AppEvent::DebugLogWatch { source },
                &mut self.ui,
                &self.runtime,
            );
        }
        cx.notify();
    }

    pub(crate) fn fetch_lane_prs(&mut self, lane: String, cx: &mut Context<Self>) {
        self.rrail_ui.last_fetched_prs_lane = Some(lane.clone());
        crate::app::dispatch_window_event(
            crate::events::AppEvent::LanePrsFetch { lane },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn fetch_code_entries(&mut self, lane: String, cx: &mut Context<Self>) {
        self.rrail_ui.last_fetched_code_lane = Some(lane.clone());
        crate::app::dispatch_window_event(
            crate::events::AppEvent::CodeList { lane },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn open_code_file(
        &mut self,
        lane: String,
        rel_path: String,
        cx: &mut Context<Self>,
    ) {
        self.rrail_ui.selected_code_path = Some(rel_path.clone());
        crate::app::dispatch_window_event(
            crate::events::AppEvent::CodeRead { lane, rel_path },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn sync_rrail_subscriptions(&mut self) {
        let want_log = self.rrail_ui.contains(RrailTab::Logs);
        if want_log != self.rrail_ui.log_watching {
            self.rrail_ui.log_watching = want_log;
            let ev = if want_log {
                crate::events::AppEvent::DebugLogWatch {
                    source: self.rrail_ui.log_source.clone(),
                }
            } else {
                crate::events::AppEvent::DebugLogUnwatch
            };
            crate::app::dispatch_window_event(ev, &mut self.ui, &self.runtime);
        }
        if !self.rrail_ui.open {
            return;
        }
        let Some(lane) = self.ui.sidebar_state.active_lane_address.clone() else {
            return;
        };
        if self.rrail_ui.contains(RrailTab::Prs)
            && self.rrail_ui.last_fetched_prs_lane.as_deref() != Some(lane.as_str())
        {
            self.rrail_ui.last_fetched_prs_lane = Some(lane.clone());
            crate::app::dispatch_window_event(
                crate::events::AppEvent::LanePrsFetch { lane: lane.clone() },
                &mut self.ui,
                &self.runtime,
            );
        }
        if self.rrail_ui.contains(RrailTab::Code)
            && self.rrail_ui.last_fetched_code_lane.as_deref() != Some(lane.as_str())
        {
            self.rrail_ui.last_fetched_code_lane = Some(lane.clone());
            crate::app::dispatch_window_event(
                crate::events::AppEvent::CodeList { lane },
                &mut self.ui,
                &self.runtime,
            );
        }
    }

    pub(crate) fn start_skills_scan(
        &mut self,
        target: SkillsScanTarget,
        ctx: SkillDiscoveryContext,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if !force && self.rrail_ui.skills_target.as_ref() == Some(&target) {
            return;
        }
        let pane_changed = self
            .rrail_ui
            .skills_target
            .as_ref()
            .is_none_or(|prev| !prev.same_pane(&target));
        self.rrail_ui.skills_scan_gen = self.rrail_ui.skills_scan_gen.wrapping_add(1);
        let scan_gen = self.rrail_ui.skills_scan_gen;
        self.rrail_ui.skills_target = Some(target);
        self.rrail_ui.skills_scanning = true;
        if pane_changed {
            self.rrail_ui.skills_snapshot = None;
            self.rrail_ui.skills_plugin_filter = None;
            self.rrail_ui.clear_skill_preview();
        }

        let rt = self.runtime.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let join = rt.spawn_blocking(move || discover_agent_skills(&ctx));
            match join.await {
                Ok(snapshot) => {
                    let _ = this.update(cx, |shell, cx| {
                        if !should_apply_scan_result(shell.rrail_ui.skills_scan_gen, scan_gen) {
                            return;
                        }
                        shell.rrail_ui.skills_scanning = false;
                        if let Some(ref pf) = shell.rrail_ui.skills_plugin_filter
                            && !snapshot.plugins.iter().any(|p| &p.name == pf)
                        {
                            shell.rrail_ui.skills_plugin_filter = None;
                        }
                        if let Some(ref sel) = shell.rrail_ui.selected_skill_key
                            && !snapshot.skills.iter().any(|s| &s.selection_key() == sel)
                        {
                            shell.rrail_ui.clear_skill_preview();
                        }
                        let selected_for_refresh = if force {
                            shell.rrail_ui.selected_skill_key.as_ref().and_then(|sel| {
                                snapshot
                                    .skills
                                    .iter()
                                    .find(|s| &s.selection_key() == sel)
                                    .cloned()
                            })
                        } else {
                            None
                        };
                        shell.rrail_ui.skills_snapshot = Some(snapshot);
                        if let Some(skill) = selected_for_refresh {
                            shell.load_skill_preview(&skill, cx);
                        }
                        cx.notify();
                    });
                }
                Err(_) => {
                    let _ = this.update(cx, |shell, cx| {
                        if should_apply_scan_result(shell.rrail_ui.skills_scan_gen, scan_gen) {
                            shell.rrail_ui.skills_scanning = false;
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn reload_agent_skills(&mut self, cx: &mut Context<Self>) {
        let Some(resolved) = resolve_active_skills_pane(self) else {
            return;
        };
        self.start_skills_scan(resolved.target, resolved.ctx, true, cx);
        cx.notify();
    }

    pub(crate) fn select_agent_skill(&mut self, skill: &DiscoveredSkill, cx: &mut Context<Self>) {
        let key = skill.selection_key();
        if self.rrail_ui.selected_skill_key.as_deref() == Some(key.as_str()) {
            self.rrail_ui.clear_skill_preview();
            cx.notify();
            return;
        }
        self.rrail_ui.selected_skill_key = Some(key);
        self.load_skill_preview(skill, cx);
        cx.notify();
    }

    fn load_skill_preview(&mut self, skill: &DiscoveredSkill, cx: &mut Context<Self>) {
        self.rrail_ui.skill_preview_gen = self.rrail_ui.skill_preview_gen.wrapping_add(1);
        let preview_gen = self.rrail_ui.skill_preview_gen;
        let key = skill.selection_key();
        let Some(path) = skill.skill_md_path.clone() else {
            self.rrail_ui.skill_preview_loading = false;
            self.rrail_ui.skill_preview_content = None;
            return;
        };
        self.rrail_ui.skill_preview_loading = true;
        self.rrail_ui.skill_preview_content = None;

        let rt = self.runtime.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let join = rt.spawn_blocking(move || read_skill_preview_file(&path));
            let result = match join.await {
                Ok(res) => res,
                Err(err) => Err(format!("読み込みタスクが中断されました: {err}")),
            };
            let _ = this.update(cx, |shell, cx| {
                if !should_apply_scan_result(shell.rrail_ui.skill_preview_gen, preview_gen) {
                    return;
                }
                shell.rrail_ui.skill_preview_loading = false;
                shell.rrail_ui.skill_preview_content = Some((key, result));
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn insert_skill_into_chat_composer(
        &mut self,
        skill_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 並列表示でも差し込み先は focused の Chat ペイン
        let Some((lane, session)) = self.active_lane_and_session() else {
            return;
        };
        let input = self.chat_input_for(&lane, session, cx);
        let existing = input.read(cx).text().to_string();
        let next = build_composer_skill_insertion(&existing, skill_name);
        input.update(cx, |textarea, cx| {
            textarea.set_text(next, window, cx);
        });
        let focus_handle = input.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    pub(crate) fn persist_rrail_layout(&mut self) {
        let width = self.ui.persist.session.shell_layout().map_or(
            f64::from(super::editor_host::DEFAULT_SIDEBAR_WIDTH_PX),
            |l| l.sidebar_width,
        );
        let right_pct = self
            .ui
            .persist
            .session
            .shell_layout()
            .and_then(|l| l.right_sidebar_pct);
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ShellLayout {
                sidebar_width: width,
                sidebar_form: if self.sidebar_open {
                    "full".into()
                } else {
                    "slim".into()
                },
                right_sidebar_open: self.rrail_ui.open,
                right_sidebar_pct: right_pct,
                // 保存するのはベース幅（タブ専用幅や Transition 中の値で共通幅を汚さない）
                rrail_drawer_width: Some(f64::from(self.rrail_ui.base_drawer_width)),
            },
            &mut self.ui,
            &self.runtime,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rrail_tab_slug_round_trips_for_every_tab_and_rejects_unknown() {
        let slugs: Vec<&str> = RrailTab::ALL.iter().map(|t| t.slug()).collect();
        assert_eq!(
            slugs,
            [
                "prs",
                "code",
                "skills",
                "subagents",
                "chains",
                "logs",
                "inspector",
                "plugins",
            ]
        );
        for tab in RrailTab::ALL {
            assert_eq!(RrailTab::from_slug(tab.slug()), Some(tab));
        }
        assert_eq!(RrailTab::from_slug("board"), None);
        assert_eq!(RrailTab::from_slug(""), None);
        assert_eq!(RrailTab::from_slug("PRS"), None);
    }

    #[test]
    fn plan_rrail_width_change_snaps_unless_switching_within_an_open_drawer() {
        // 開いたまま別タブへ: Transition
        assert_eq!(
            plan_rrail_width_change(true, false, false, 380.0, 520.0),
            RrailWidthChange::Animate {
                from: 380.0,
                to: 520.0
            }
        );
        // 閉じていたドロワーを開く / reduced motion / ドラッグ中 / 差が 0.5px 未満: 即スナップ
        assert_eq!(
            plan_rrail_width_change(false, false, false, 380.0, 520.0),
            RrailWidthChange::Snap(520.0)
        );
        assert_eq!(
            plan_rrail_width_change(true, true, false, 380.0, 520.0),
            RrailWidthChange::Snap(520.0)
        );
        assert_eq!(
            plan_rrail_width_change(true, false, true, 380.0, 520.0),
            RrailWidthChange::Snap(520.0)
        );
        assert_eq!(
            plan_rrail_width_change(true, false, false, 380.0, 380.4),
            RrailWidthChange::Snap(380.4)
        );
        assert_eq!(
            plan_rrail_width_change(true, false, false, f32::NAN, 380.0),
            RrailWidthChange::Snap(380.0)
        );
    }

    #[test]
    fn rrail_width_transition_settles_with_deceleration_and_finishes_exactly() {
        let tr = RrailWidthTransition {
            from_px: 380.0,
            to_px: 520.0,
            started_at: 10.0,
            generation: 1,
        };
        let (w0, done0) = tr.sample(10.0);
        assert!((w0 - 380.0).abs() < 1e-3);
        assert!(!done0);

        // Settle（減速）: 半分の時間で半分より先に進んでいる
        let (w_half, done_half) = tr.sample(10.0 + RRAIL_WIDTH_TRANSITION_SECS / 2.0);
        assert!(!done_half);
        assert!(w_half > 450.0 && w_half < 520.0, "w_half = {w_half}");

        // 単調に増える
        let mut prev = w0;
        for i in 1..24 {
            let (w, _) = tr.sample(10.0 + RRAIL_WIDTH_TRANSITION_SECS * f64::from(i) / 24.0);
            assert!(w >= prev, "frame {i}: {w} < {prev}");
            prev = w;
        }

        // 終端はぴったり to_px で終わり、done（= ループ停止、0 RAF）
        assert_eq!(tr.sample(10.0 + RRAIL_WIDTH_TRANSITION_SECS), (520.0, true));
        assert_eq!(tr.sample(99.0), (520.0, true));
        // 時計が非有限でも終端に倒れる
        assert_eq!(tr.sample(f64::NAN), (520.0, true));

        // 狭める向きも同様
        let shrink = RrailWidthTransition {
            from_px: 520.0,
            to_px: 380.0,
            started_at: 0.0,
            generation: 2,
        };
        let (w, _) = shrink.sample(RRAIL_WIDTH_TRANSITION_SECS / 2.0);
        assert!(w < 450.0 && w > 380.0, "w = {w}");
    }

    #[test]
    fn rrail_ui_state_keeps_base_and_display_width_in_sync_at_start() {
        let state = RrailUiState::new_with_width(true, 441.0);
        assert_eq!(state.base_drawer_width, 440.0);
        assert_eq!(state.drawer_width, 440.0);
        assert!(state.width_transition.is_none());
    }

    #[test]
    fn branch_slug_strips_branch_step_stage_prefixes() {
        assert_eq!(branch_slug("wip/gpui-chat-core"), "gpui-chat-core");
        assert_eq!(branch_slug("review/gpui-chat-core"), "gpui-chat-core");
        assert_eq!(branch_slug("spike/test"), "test");
        assert_eq!(branch_slug("exp/proto"), "proto");
        assert_eq!(branch_slug("nightly"), "nightly");
    }

    #[test]
    fn parse_and_order_prs_pins_matching_lane_branch_slug() {
        let payload = json!({
            "available": true,
            "branch": "wip/gpui-chat-core",
            "prs": [
                {"number": 100, "title": "Other PR", "url": "https://example.com/100", "draft": false, "head": "review/other", "ci": "pass", "review": "approved"},
                {"number": 101, "title": "Wave 2-A", "url": "https://example.com/101", "draft": true, "head": "review/gpui-chat-core", "ci": "pending", "review": "unknown_value"}
            ]
        });
        let view = parse_lane_prs(&payload);
        assert!(view.available);
        assert_eq!(view.prs.len(), 2);
        assert_eq!(view.prs[1].review, "none");

        let (pinned, rest) = order_prs(&view.prs, view.branch.as_deref());
        assert_eq!(pinned.map(|p| p.number), Some(101));
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].number, 100);
    }

    #[test]
    fn hide_while_closed_drops_tool_without_reopening_and_moves_focus() {
        // Plugins だけを出したまま閉じ、閉じている間に plugin が消えた
        let mut ui = RrailUiState::new(false);
        ui.stack.show(RrailTab::Plugins);
        ui.active_tab = RrailTab::Plugins;
        assert!(
            !ui.contains(RrailTab::Plugins),
            "閉じている間 contains は false"
        );
        assert!(ui.in_stack(RrailTab::Plugins));
        ui.hide_while_closed(RrailTab::Plugins);
        assert!(!ui.open);
        assert!(!ui.in_stack(RrailTab::Plugins));
        // 次の ⌘] が `stack.show(active_tab)` で入れ直すのは Plugins ではない
        assert_eq!(ui.active_tab, RrailTab::Prs);

        // 他のツールが残っていればそちらへ
        let mut ui = RrailUiState::new(false);
        ui.stack.show(RrailTab::Code);
        ui.stack.show(RrailTab::Plugins);
        ui.active_tab = RrailTab::Plugins;
        ui.hide_while_closed(RrailTab::Plugins);
        assert_eq!(ui.active_tab, RrailTab::Code);
        assert!(ui.in_stack(RrailTab::Code));
    }

    #[test]
    fn tab_shortcuts_are_unique_and_match_hints_per_platform() {
        let mac: Vec<(&str, &str)> = RrailTab::ALL
            .iter()
            .map(|t| (t.shortcut_keystroke(true), t.shortcut_hint(true)))
            .collect();
        assert_eq!(
            mac,
            [
                ("alt-cmd-p", "⌥⌘P"),
                ("alt-cmd-e", "⌥⌘E"),
                ("alt-cmd-s", "⌥⌘S"),
                ("alt-cmd-a", "⌥⌘A"),
                ("alt-cmd-c", "⌥⌘C"),
                ("alt-cmd-l", "⌥⌘L"),
                ("alt-cmd-i", "⌥⌘I"),
                ("alt-cmd-u", "⌥⌘U"),
            ]
        );
        for (tab, letter) in RrailTab::ALL.iter().zip("PESACLIU".chars()) {
            let lower = letter.to_ascii_lowercase();
            assert_eq!(
                tab.shortcut_keystroke(false),
                format!("ctrl-alt-shift-{lower}")
            );
            assert_eq!(tab.shortcut_hint(false), format!("Ctrl+Alt+Shift+{letter}"));
            // レールは細いので非 macOS は 2 行に分ける（合わせると同じ打鍵になる）
            assert_eq!(
                tab.rail_hint_lines(false).join(""),
                format!("Ctrl⇧Alt+{letter}")
            );
            assert_eq!(tab.rail_hint_lines(true), [tab.shortcut_hint(true)]);
        }
        assert_eq!(RrailTab::Prs.aria_label(true), "PRs (⌥⌘P)");
        assert_eq!(RrailTab::Prs.aria_label(false), "PRs (Ctrl+Alt+Shift+P)");
    }

    #[test]
    fn shortcut_press_opens_switches_and_skips_missing_plugins() {
        use focus::RailClick;
        let mut ui = RrailUiState::new_with_width(false, RRAIL_DRAWER_WIDTH_PX);
        ui.stack.show(RrailTab::Prs);
        let press = |ui: &RrailUiState, open, has_plugins, tab| {
            shortcut_press(has_plugins, open, &ui.stack, RrailTab::Prs, tab)
        };
        // 閉じている → 開いて選択
        assert_eq!(
            press(&ui, false, false, RrailTab::Prs),
            Some(RailClick::Focus)
        );
        // 別タブ → 切替
        assert_eq!(
            press(&ui, true, false, RrailTab::Code),
            Some(RailClick::Focus)
        );
        // 表示中の同じタブ → スリムバーのクリックと同じく外す
        assert_eq!(
            press(&ui, true, false, RrailTab::Prs),
            Some(RailClick::Remove)
        );
        // plugin が 0 件なら何もしない
        assert_eq!(press(&ui, false, false, RrailTab::Plugins), None);
        assert_eq!(
            press(&ui, true, true, RrailTab::Plugins),
            Some(RailClick::Focus)
        );
    }

    #[test]
    fn rrail_tab_roundtrip_and_compact_labels() {
        assert_eq!(RrailTab::ALL.len(), 8);
        let labels: Vec<&str> = RrailTab::ALL.iter().map(|t| t.label()).collect();
        assert_eq!(
            labels,
            vec![
                "PRs", "Code", "Skills", "Agents", "Chains", "Logs", "Inspect", "Plugins"
            ]
        );
        assert_eq!(RrailTab::Chains.slug(), "chains");
        assert_eq!(RrailTab::Chains.drawer_tab_id(), "rrail-drawer-tab-chains");
        for tab in RrailTab::ALL {
            assert_eq!(RrailTab::from_index(tab.index()), tab);
        }
        assert_eq!(
            RrailTab::Subagents.drawer_tab_id(),
            "rrail-drawer-tab-subagents"
        );
        assert_eq!(
            RrailTab::Inspector.drawer_tab_id(),
            "rrail-drawer-tab-inspector"
        );
        assert_eq!(
            RrailTab::Plugins.drawer_tab_id(),
            "rrail-drawer-tab-plugins"
        );
    }

    #[test]
    fn resize_release_without_movement_snaps_mid_transition_width_onto_step_4() {
        let tr = RrailWidthTransition {
            from_px: 380.0,
            to_px: 520.0,
            started_at: 0.0,
            generation: 1,
        };
        let (mid, done) = tr.sample(RRAIL_WIDTH_TRANSITION_SECS / 2.0);
        assert!(!done);
        // 途中値を動かさず離すと、最寄りの 4px グリッドへ戻る
        let on_grid = rrail_width_after_resize_release(mid, mid);
        let snapped_px = on_grid.round() as i32;
        assert_eq!((snapped_px - 320) % 4, 0);
        assert!((320..=560).contains(&snapped_px));
        assert!(
            (mid - on_grid).abs() <= 2.0,
            "mid = {mid}, snapped = {on_grid}"
        );
        // 0.5px 未満の揺れも移動なし
        assert_eq!(rrail_width_after_resize_release(mid, mid + 0.4), on_grid);
        // ドラッグで幅を変えていれば、その幅を維持する
        assert_eq!(rrail_width_after_resize_release(mid, 440.0), 440.0);
        // すでにグリッド上なら同じ値
        assert_eq!(rrail_width_after_resize_release(380.0, 380.0), 380.0);
        // 明示的な途中値
        assert_eq!(rrail_width_after_resize_release(401.3, 401.3), 400.0);
    }

    #[test]
    fn rrail_drawer_drag_resize_clamps_snaps_to_step_4_and_handles_non_finite() {
        assert_eq!(RRAIL_DRAWER_WIDTH_PX, 412.0);
        assert_eq!(RRAIL_DRAWER_WIDTH_MIN, 320.0);
        assert_eq!(RRAIL_DRAWER_WIDTH_MAX, 560.0);
        // Dragging left widens right-anchored drawer; dragging right narrows it (step = 4px).
        assert_eq!(compute_dragged_rrail_width(380.0, 500.0, 440.0), 440.0);
        assert_eq!(compute_dragged_rrail_width(380.0, 500.0, 540.0), 340.0);
        // Off-grid drags snap to multiples of 4px matching FIELD_RRAIL_DRAWER_WIDTH step=4.0.
        assert_eq!(compute_dragged_rrail_width(380.0, 500.0, 498.0), 384.0);
        assert_eq!(compute_dragged_rrail_width(380.0, 500.0, 499.0), 380.0);
        assert_eq!(compute_dragged_rrail_width(380.0, 500.0, 502.0), 380.0);
        assert_eq!(compute_dragged_rrail_width(380.0, 500.0, 503.0), 376.0);
        // Clamped to [320.0, 560.0].
        assert_eq!(compute_dragged_rrail_width(380.0, 500.0, 100.0), 560.0);
        assert_eq!(compute_dragged_rrail_width(380.0, 500.0, 900.0), 320.0);
        // Non-finite falls back to default.
        assert_eq!(compute_dragged_rrail_width(f32::NAN, 500.0, 450.0), 412.0);
        assert_eq!(
            compute_dragged_rrail_width(380.0, 500.0, f32::INFINITY),
            412.0
        );
    }

    #[test]
    fn composer_subagent_chip_hides_while_drawer_shows_subagents_tab() {
        assert!(!composer_subagent_chip_visible(false, 0));
        assert!(!composer_subagent_chip_visible(true, 0));
        assert!(composer_subagent_chip_visible(false, 1));
        assert!(!composer_subagent_chip_visible(true, 1));
    }

    #[test]
    fn rrail_ui_state_defaults_subagents_filter_to_running() {
        let state = RrailUiState::new(false);
        assert_eq!(
            state.subagents_filter,
            crate::chat::model::SubagentListFilter::Running
        );
        assert!(state.selected_subagent.is_none());
    }

    #[test]
    fn compute_live_fingerprint_is_order_independent_and_change_sensitive() {
        let cmds_a = vec!["/compact".to_string(), "/codeflow".to_string()];
        let cmds_b = vec!["/codeflow".to_string(), "/compact".to_string()];
        let docs_a = HashMap::from([
            ("a".to_string(), "doc a".to_string()),
            ("b".to_string(), "doc b".to_string()),
        ]);
        let docs_b = HashMap::from([
            ("b".to_string(), "doc b".to_string()),
            ("a".to_string(), "doc a".to_string()),
        ]);
        assert_eq!(
            compute_live_fingerprint(&cmds_a, &docs_a),
            compute_live_fingerprint(&cmds_b, &docs_b)
        );
        let cmds_c = vec!["/compact".to_string(), "/spark".to_string()];
        assert_ne!(
            compute_live_fingerprint(&cmds_a, &docs_a),
            compute_live_fingerprint(&cmds_c, &docs_a)
        );
    }

    #[test]
    fn short_scope_badge_formats_plugin_and_scopes_compactly() {
        let mk = |plugin: Option<&str>, scope: &str| DiscoveredSkill {
            name: "x".into(),
            plugin: plugin.map(str::to_string),
            scope_label: scope.into(),
            description: None,
            skill_md_path: None,
        };
        assert_eq!(
            short_scope_badge(&mk(Some("chronista-style"), "plugin:chronista-style")),
            "chronista-style"
        );
        assert_eq!(short_scope_badge(&mk(None, "repo (.claude)")), "repo");
        assert_eq!(short_scope_badge(&mk(None, "shared (.agents)")), "shared");
        assert_eq!(short_scope_badge(&mk(None, "builtin")), "builtin");
        assert_eq!(short_scope_badge(&mk(None, "live session")), "live");
    }

    #[test]
    fn slim_skill_badge_and_pane_identity_prevent_stale_session_or_shell_counts() {
        let claude_s1 = SkillsScanTarget {
            lane_addr: "vp/lane/a".into(),
            session_key: 1,
            agent: "claude".into(),
            cwd: Some(PathBuf::from("/tmp/repo")),
            live_fingerprint: 10,
        };
        let claude_s1_live_updated = SkillsScanTarget {
            live_fingerprint: 20,
            ..claude_s1.clone()
        };
        let shell_s2 = SkillsScanTarget {
            session_key: 2,
            agent: "shell".into(),
            ..claude_s1.clone()
        };
        let codex_s2 = SkillsScanTarget {
            session_key: 2,
            agent: "codex".into(),
            ..claude_s1.clone()
        };
        assert!(claude_s1.same_pane(&claude_s1_live_updated));
        assert!(!claude_s1.same_pane(&shell_s2));
        assert!(!claude_s1.same_pane(&codex_s2));

        let snap = AgentSkillsSnapshot {
            agent: "claude".into(),
            is_shell: false,
            plugins: Vec::new(),
            skills: vec![DiscoveredSkill {
                name: "codeflow".into(),
                plugin: None,
                scope_label: "user".into(),
                description: None,
                skill_md_path: None,
            }],
            scanned_at_label: "14:00:00".into(),
        };

        assert_eq!(
            active_slim_skill_badge_count(Some(&claude_s1), Some(&claude_s1), Some(&snap)),
            1
        );
        assert_eq!(
            active_slim_skill_badge_count(
                Some(&claude_s1_live_updated),
                Some(&claude_s1),
                Some(&snap)
            ),
            1
        );
        // Switching to shell or another session on the same lane must NOT leak claude's badge count
        assert_eq!(
            active_slim_skill_badge_count(Some(&shell_s2), Some(&claude_s1), Some(&snap)),
            0
        );
        assert_eq!(
            active_slim_skill_badge_count(Some(&codex_s2), Some(&claude_s1), Some(&snap)),
            0
        );
        assert_eq!(
            active_slim_skill_badge_count(None, Some(&claude_s1), Some(&snap)),
            0
        );
    }

    #[test]
    fn clear_skill_preview_bumps_generation_to_invalidate_inflight_reads() {
        let mut state = RrailUiState::new(true);
        state.selected_skill_key = Some("user||codeflow".into());
        state.skill_preview_loading = true;
        state.skill_preview_gen = 3;

        state.clear_skill_preview();
        assert_eq!(state.selected_skill_key, None);
        assert!(!state.skill_preview_loading);
        assert!(state.skill_preview_content.is_none());
        assert!(!should_apply_scan_result(state.skill_preview_gen, 3));
    }
}
