//! Lanes sidebar panel — 3-layer spatial model:
//! - Pin Deck (`4×2` quick jump & MIDI pin slots)
//! - ① `CURRENT` list: running repos stay in their `ordered_repos` order. Only the active repo
//!   (the one owning the Main Pane lane) switches **in place** from flat rows to a 3-level nested
//!   tree (`project > ╰─ lead > ├─ sub-lane / ╰─ sub-lane`) with a vertical panel-reveal transition.
//!   Tree guidelines are thin ground-toned rounded-elbow lines; only working branches carry a single
//!   light sweep (`lanes_tree` +
//!   `ambient_path`), and the active repo card is smooth-scrolled into a comfortable Lside position
//! - ② Other running repos render as flat 1D lane rows (clicking any lane makes its repo active)
//! - ③ Bottom-docked `PAUSED` Shelf: collapsible drawer with instant 0ms optimistic `PAUSED <-> CURRENT`
//!   transitions and automatic focus handoff on pause
//! - Full lane actions preserved: status word (`lane_status_label`), git meta, `now` line, Pin `#N`, Restart/Delete,
//!   inline `LocalUrls` probe dots & browser launch (`local_urls:request`),
//!   and expandable inline Wire Inbox (`wire:fetch` + `wire:ack`)

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoInput, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    CreoSelect, CreoSpatialExt, CreoSurface, PeekAxis, PresenceDot, PresenceState,
    SurfaceElevation, SurfacePadding, logical_px, readable_brand_text, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Role, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window,
    div,
};

use super::VpShell;
use super::ambient_path::AmbientTuning;
use super::devices_panel::{
    PIN_SLOT_COUNT, PinLaneTarget, PinSettings, resolve_assignable_lane, restore_pin_settings,
};
pub use super::devices_panel::{first_free_pin_slot, pin_number_of, pin_number_of_target};
use super::editor_host::EditorMetrics;
use super::lanes_tree::{
    FOCUS_SCROLL_DURATION, FOCUS_SCROLL_FRAME, FOCUS_SCROLL_MARGIN_PX,
    FOCUS_SCROLL_MEASURE_RETRIES, FocusLaneRole, LANE_TITLE_LINE_PX, LEAD_DOT_DIAMETER_PX,
    LEAD_ROW_PAD_LEFT_PX, PROJECT_DOT_DIAMETER_PX, PROJECT_HEADER_PAD_X_PX, PROJECT_HEADER_ROW_PX,
    SUB_DOT_DIAMETER_PX, SUB_ROW_PAD_LEFT_PX, SUB_ROW_WRAP_PAD_Y_PX, ScrollAim, TREE_L1_TRUNK_X,
    TREE_L2_TRUNK_X, TreeGuide, TreeGuideStyle, TreeGuideStyles, focus_lane_guides,
    focus_row_is_compact, focus_scroll_target, lane_row_dot_center_y, lane_row_pad_y,
    project_header_stub_top, render_tree_gutter, render_tree_stub_overlay, scroll_anim_offset,
    user_scrolled_during_anim,
};
pub use super::midi_navigation::parse_hex_rgba;
use crate::chat::model::ChatState;
use crate::daemon_wire::{LaneInfo, LaneSessionEntryWire};
use crate::generated::sidebar_ipc::LocalUrlsResult;
use crate::pane::{RepoPaneState, SidebarState};

const FALLBACK_AGENTS: &[&str] = &["claude", "codex", "agy", "grok"];

/// Optimistic `PAUSED <-> CURRENT` transitions auto-expire after 8 seconds
/// if the daemon never confirms the state change.
pub(crate) const OPTIMISTIC_TRANSITION_TIMEOUT: Duration = Duration::from_secs(8);

/// Entry tracked in `optimistic_resuming`.
///
/// When resuming a repo whose daemon state was still `"running"` (for example, resuming right
/// after an optimistic pause before `process:stop` settles), `await_non_running` stays `true`
/// until the daemon leaves `"running"` so stale `"running"` frames cannot clear the optimistic
/// guard prematurely and snap the repo back to `PAUSED` when the stop lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OptimisticResume {
    pub(crate) started_at: Instant,
    pub(crate) await_non_running: bool,
}

/// Armed spotlight-focus intent while a resumed repo is starting up or awaiting async `select_lane`
/// confirmation. Keeps the resumed repo as the active (in-place tree) repo until either its lane
/// becomes active, the user manually selects another lane, or `OPTIMISTIC_TRANSITION_TIMEOUT` elapses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingFocusOnReady {
    pub(crate) repo_path: String,
    pub(crate) started_at: Instant,
    pub(crate) select_dispatched: bool,
}

/// Pure spatial & optimistic transition state for the 3-layer Lanes panel.
pub(crate) struct LanesSpatialState {
    pub(crate) optimistic_resuming: HashMap<String, OptimisticResume>,
    pub(crate) optimistic_pausing: HashMap<String, Instant>,
    pub(crate) pending_focus_repo_on_ready: Option<PendingFocusOnReady>,
    pub(crate) has_initialized_focus: bool,
    pub(crate) last_focus_repo_path: Option<String>,
    pub(crate) focus_spotlight_gen: u64,
    /// アクティブ Repo が変わり、そのツリーカードを Lside の見やすい位置へ運ぶ要求が残っている。
    pub(crate) pending_focus_scroll: bool,
    /// スムーズスクロールの世代。新しい要求が来たら古いアニメーションタスクを止める。
    pub(crate) scroll_anim_gen: u64,
    /// 前のフレームでアクティブ Repo が `current_entries` の何番目にいたか。
    /// daemon から上側に Repo が届いて押し下げられたら、同じ Repo のままでも追従スクロールする。
    pub(crate) last_focus_entry_index: Option<usize>,
    pub(crate) collapsed_focus_trees: HashSet<String>,
    pub(crate) paused_drawer_open: bool,
    pub(crate) paused_drawer_gen: u64,
    pub(crate) paused_scroll: ScrollHandle,
}

impl Default for LanesSpatialState {
    fn default() -> Self {
        Self::new()
    }
}

impl LanesSpatialState {
    pub(crate) fn new() -> Self {
        Self {
            optimistic_resuming: HashMap::new(),
            optimistic_pausing: HashMap::new(),
            pending_focus_repo_on_ready: None,
            has_initialized_focus: false,
            last_focus_repo_path: None,
            focus_spotlight_gen: 0,
            pending_focus_scroll: false,
            scroll_anim_gen: 0,
            last_focus_entry_index: None,
            collapsed_focus_trees: HashSet::new(),
            paused_drawer_open: false,
            paused_drawer_gen: 0,
            paused_scroll: ScrollHandle::new(),
        }
    }

    /// Reconcile optimistic `resuming` / `pausing` flags against live daemon state or timeout,
    /// returning `Some((repo_path, lane_address))` when a resumed repo targeted for focus becomes ready.
    pub(crate) fn reconcile(
        &mut self,
        state: &SidebarState,
        now: Instant,
    ) -> Option<(String, String)> {
        let registered: HashMap<&str, Option<&str>> = state
            .processes
            .iter()
            .map(|p| (p.path.as_str(), p.state.as_deref()))
            .collect();

        self.optimistic_resuming.retain(|path, entry| {
            let Some(live_state) = registered.get(path.as_str()).copied() else {
                return false;
            };
            if now.saturating_duration_since(entry.started_at) >= OPTIMISTIC_TRANSITION_TIMEOUT {
                return false;
            }
            if live_state != Some("running") {
                entry.await_non_running = false;
                return true;
            }
            entry.await_non_running
        });

        self.optimistic_pausing.retain(|path, started| {
            let Some(live_state) = registered.get(path.as_str()).copied() else {
                return false;
            };
            if now.saturating_duration_since(*started) >= OPTIMISTIC_TRANSITION_TIMEOUT {
                return false;
            }
            is_repo_state_running(live_state)
        });

        self.collapsed_focus_trees
            .retain(|path| registered.contains_key(path.as_str()));

        let mut auto_select: Option<(String, String)> = None;
        if let Some(pending) = self.pending_focus_repo_on_ready.clone() {
            let pending_path = pending.repo_path;
            if now.saturating_duration_since(pending.started_at) >= OPTIMISTIC_TRANSITION_TIMEOUT {
                self.pending_focus_repo_on_ready = None;
                return None;
            }
            let Some(live_state) = registered.get(pending_path.as_str()).copied() else {
                self.pending_focus_repo_on_ready = None;
                return None;
            };
            let resume_entry = self.optimistic_resuming.get(&pending_path).copied();
            let is_resuming = resume_entry.is_some();
            let awaiting_restart_cycle = resume_entry.is_some_and(|e| e.await_non_running);
            let is_pausing = self.optimistic_pausing.contains_key(&pending_path);
            if is_pausing || (!is_resuming && !is_repo_state_running(live_state)) {
                self.pending_focus_repo_on_ready = None;
                return None;
            }
            let lanes = state
                .lanes_by_repo
                .get(&pending_path)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let active_in_pending = !state.devices_active
                && state
                    .active_lane_address
                    .as_deref()
                    .is_some_and(|addr| lanes.iter().any(|l| l.address.key() == addr));
            if !awaiting_restart_cycle && live_state == Some("running") {
                if active_in_pending {
                    self.pending_focus_repo_on_ready = None;
                } else if !pending.select_dispatched {
                    let origin = state.origin_by_repo.get(&pending_path).map(String::as_str);
                    if let Some(root) = preferred_root_lane(lanes, origin) {
                        auto_select = Some((pending_path, root.address.key()));
                        // Keep `pending_focus_repo_on_ready` armed (with `select_dispatched = true`)
                        // until `select_lane` lands on the next tick so the same frame never snaps
                        // back to the previous Focus repo or double-increments `focus_spotlight_gen`.
                        if let Some(entry) = self.pending_focus_repo_on_ready.as_mut() {
                            entry.select_dispatched = true;
                        }
                    }
                }
            }
        }
        auto_select
    }

    pub(crate) fn pending_focus_repo_path(&self) -> Option<&str> {
        self.pending_focus_repo_on_ready
            .as_ref()
            .map(|p| p.repo_path.as_str())
    }

    /// Cancel any pending focus-on-ready intent when the user manually selects another lane.
    pub(crate) fn cancel_pending_focus(&mut self) {
        self.pending_focus_repo_on_ready = None;
    }

    /// Record an optimistic resume (`PAUSED -> CURRENT`).
    /// When `focus_on_ready` is `true`, immediately makes the repo the active (in-place tree) repo
    /// and returns `true` if `focus_spotlight_gen` incremented.
    #[cfg(test)]
    pub(crate) fn mark_resuming(
        &mut self,
        repo_path: &str,
        focus_on_ready: bool,
        now: Instant,
    ) -> bool {
        self.mark_resuming_with_state(repo_path, focus_on_ready, None, now)
    }

    /// Variant of [`Self::mark_resuming`] that also observes the repo's live daemon state so an
    /// immediate pause-then-resume while daemon still reports `"running"` waits for the restart
    /// stop/start cycle before clearing the optimistic guard.
    pub(crate) fn mark_resuming_with_state(
        &mut self,
        repo_path: &str,
        focus_on_ready: bool,
        live_state: Option<&str>,
        now: Instant,
    ) -> bool {
        let was_pausing = self.optimistic_pausing.remove(repo_path).is_some();
        let await_non_running = was_pausing || live_state == Some("running");
        self.optimistic_resuming.insert(
            repo_path.to_string(),
            OptimisticResume {
                started_at: now,
                await_non_running,
            },
        );
        if focus_on_ready {
            self.pending_focus_repo_on_ready = Some(PendingFocusOnReady {
                repo_path: repo_path.to_string(),
                started_at: now,
                select_dispatched: false,
            });
            self.collapsed_focus_trees.remove(repo_path);
            return self.sync_focus_spotlight(Some(repo_path));
        }
        false
    }

    /// Record an optimistic pause (`CURRENT -> PAUSED`).
    pub(crate) fn mark_pausing(&mut self, repo_path: &str, now: Instant) {
        self.optimistic_resuming.remove(repo_path);
        self.optimistic_pausing.insert(repo_path.to_string(), now);
        if self.pending_focus_repo_path() == Some(repo_path) {
            self.pending_focus_repo_on_ready = None;
        }
    }

    /// Advance `focus_spotlight_gen` strictly when the active Focus Repo changes to a new repo.
    pub(crate) fn sync_focus_spotlight(&mut self, current_focus_path: Option<&str>) -> bool {
        if !self.has_initialized_focus {
            self.has_initialized_focus = true;
            self.last_focus_repo_path = current_focus_path.map(str::to_string);
            return false;
        }
        if self.last_focus_repo_path.as_deref() != current_focus_path {
            self.last_focus_repo_path = current_focus_path.map(str::to_string);
            if current_focus_path.is_some() {
                self.focus_spotlight_gen = self.focus_spotlight_gen.wrapping_add(1).max(1);
                self.pending_focus_scroll = true;
                return true;
            }
        }
        false
    }

    /// アクティブ Repo の位置（`current_entries` の何番目か）を記録し、初めて現れたとき・
    /// 位置が変わったとき（上側に Repo が増えて押し下げられた等）にスクロール要求を立てる。
    /// 展開アニメーション（`focus_spotlight_gen`）は Repo が変わったときだけで、ここでは進めない。
    pub(crate) fn sync_focus_entry_index(&mut self, current: Option<usize>) {
        if current.is_some() && current != self.last_focus_entry_index {
            self.pending_focus_scroll = true;
        }
        self.last_focus_entry_index = current;
    }

    /// 残っているスクロール要求を取り出す（1 回の Repo 切替につき 1 回だけ `true`）。
    pub(crate) fn take_focus_scroll_request(&mut self) -> bool {
        std::mem::take(&mut self.pending_focus_scroll)
    }

    /// 新しいスムーズスクロールを始め、その世代を返す（古い世代は無効になる）。
    pub(crate) fn begin_scroll_anim(&mut self) -> u64 {
        self.scroll_anim_gen = self.scroll_anim_gen.wrapping_add(1);
        self.scroll_anim_gen
    }

    /// `anim_gen` がまだ最新のスムーズスクロールか。
    pub(crate) fn is_scroll_anim_current(&self, anim_gen: u64) -> bool {
        self.scroll_anim_gen == anim_gen
    }

    pub(crate) fn toggle_paused_drawer(&mut self) {
        self.paused_drawer_open = !self.paused_drawer_open;
        if self.paused_drawer_open {
            self.paused_drawer_gen = self.paused_drawer_gen.wrapping_add(1).max(1);
        }
    }

    pub(crate) fn toggle_focus_tree(&mut self, repo_path: &str) {
        if !self.collapsed_focus_trees.remove(repo_path) {
            self.collapsed_focus_trees.insert(repo_path.to_string());
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct FocusRepoView {
    pub(crate) repo: RepoPaneState,
    pub(crate) root_lane: Option<LaneInfo>,
    pub(crate) sub_lanes: Vec<LaneInfo>,
    pub(crate) is_resuming: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct FlatCurrentLaneRow {
    pub(crate) repo: RepoPaneState,
    pub(crate) lane: Option<LaneInfo>,
    pub(crate) is_resuming: bool,
}

/// `CURRENT` リストの 1 Repo ぶん（= スクロールリストの 1 item）。
#[derive(Debug, Clone)]
pub(crate) enum CurrentRepoEntry {
    /// アクティブ Repo。元の並び位置のまま 3 段ツリー（`project > lead > sub-lane`）で出す。
    FocusedTree(Box<FocusRepoView>),
    /// それ以外の稼働 Repo。lane ごとのフラット行（lane が無ければ Repo の仮置き行 1 本）。
    FlatRows(Vec<FlatCurrentLaneRow>),
}

impl CurrentRepoEntry {
    #[cfg(test)]
    pub(crate) fn repo_path(&self) -> &str {
        match self {
            Self::FocusedTree(focus) => focus.repo.path.as_str(),
            Self::FlatRows(rows) => rows.first().map_or("", |r| r.repo.path.as_str()),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LanesPartition {
    /// `ordered_repos` の順を保った稼働 Repo。アクティブ Repo 1 件だけが `FocusedTree`。
    pub(crate) current_entries: Vec<CurrentRepoEntry>,
    pub(crate) paused_repos: Vec<RepoPaneState>,
}

impl LanesPartition {
    /// アクティブ Repo のツリー。
    pub(crate) fn focus(&self) -> Option<&FocusRepoView> {
        self.current_entries.iter().find_map(|e| match e {
            CurrentRepoEntry::FocusedTree(focus) => Some(focus.as_ref()),
            CurrentRepoEntry::FlatRows(_) => None,
        })
    }

    /// アクティブ Repo が `current_entries` の何番目か（= スクロールリストの item 位置の元）。
    pub(crate) fn focus_entry_index(&self) -> Option<usize> {
        self.current_entries
            .iter()
            .position(|e| matches!(e, CurrentRepoEntry::FocusedTree(_)))
    }

    /// フラット行だけを並び順に取り出す（テスト用）。
    #[cfg(test)]
    pub(crate) fn flat_rows(&self) -> Vec<&FlatCurrentLaneRow> {
        self.current_entries
            .iter()
            .filter_map(|e| match e {
                CurrentRepoEntry::FlatRows(rows) => Some(rows.iter()),
                CurrentRepoEntry::FocusedTree(_) => None,
            })
            .flatten()
            .collect()
    }
}

/// Returns `true` when the live daemon repo state is an active/running lifecycle state.
pub(crate) fn is_repo_state_running(state: Option<&str>) -> bool {
    matches!(state, Some("running" | "starting" | "restarting"))
}

/// Returns `true` when a repo belongs in the `CURRENT` layer after applying optimistic overrides.
pub(crate) fn is_repo_effectively_current(
    repo: &RepoPaneState,
    spatial: &LanesSpatialState,
) -> bool {
    spatial.optimistic_resuming.contains_key(&repo.path)
        || (is_repo_state_running(repo.state.as_deref())
            && !spatial.optimistic_pausing.contains_key(&repo.path))
}

/// Split a repo's lanes into `(primary_root_lane, child_lanes)` for the Focus tree view.
/// Prefers the `origin_lane_name` root if multiple root lanes exist; preserves all remaining
/// lanes in deterministic name order so no lane is ever dropped.
pub(crate) fn split_focus_repo_lanes<'a>(
    lanes: &'a [LaneInfo],
    origin_lane_name: Option<&str>,
) -> (Option<&'a LaneInfo>, Vec<&'a LaneInfo>) {
    let mut roots: Vec<&LaneInfo> = lanes.iter().filter(|l| !is_sub_lane(l)).collect();
    roots.sort_by(|a, b| {
        let a_origin = origin_lane_name.is_some_and(|o| o == a.address.name);
        let b_origin = origin_lane_name.is_some_and(|o| o == b.address.name);
        b_origin
            .cmp(&a_origin)
            .then_with(|| a.address.name.cmp(&b.address.name))
    });

    let primary_root = roots.first().copied();
    let primary_key = primary_root.map(|r| r.address.key());

    let mut children: Vec<&LaneInfo> = lanes
        .iter()
        .filter(|l| primary_key.as_deref() != Some(l.address.key().as_str()))
        .collect();
    children.sort_by(|a, b| {
        is_sub_lane(a)
            .cmp(&is_sub_lane(b))
            .then_with(|| a.address.name.cmp(&b.address.name))
    });

    (primary_root, children)
}

/// Select the preferred root (`lead`) lane for a repo, falling back to the first lane by name.
pub(crate) fn preferred_root_lane<'a>(
    lanes: &'a [LaneInfo],
    origin_lane_name: Option<&str>,
) -> Option<&'a LaneInfo> {
    let (root, children) = split_focus_repo_lanes(lanes, origin_lane_name);
    root.or_else(|| children.into_iter().next())
}

/// 登録 Repo と lane を、インプレースの 3 層モデルへ決定論的に投影する:
/// 1. `current_entries`: 稼働 Repo を `ordered_repos` の順のまま並べ、アクティブ Repo 1 件だけを
///    `FocusedTree`（`lead` root + 派生 `sub-lane`）、残りを `FlatRows` にする
/// 2. `paused_repos`: 停止中 / 楽観的に停止中の Repo（下部の `PAUSED` シェルフ）
///
/// アクティブ Repo の決め方: `pending_focus_repo_path` → `!devices_active` のときの
/// `active_lane_address` の所属 Repo → 先頭の稼働 Repo。
pub(crate) fn partition_repos_and_lanes(
    state: &SidebarState,
    spatial: &LanesSpatialState,
) -> LanesPartition {
    let ordered = ordered_repos(state);
    let mut current_repos: Vec<&RepoPaneState> = Vec::new();
    let mut paused_repos: Vec<RepoPaneState> = Vec::new();

    for repo in ordered {
        if is_repo_effectively_current(repo, spatial) {
            current_repos.push(repo);
        } else {
            paused_repos.push(repo.clone());
        }
    }

    if current_repos.is_empty() {
        return LanesPartition {
            current_entries: Vec::new(),
            paused_repos,
        };
    }

    let pending_idx = spatial
        .pending_focus_repo_path()
        .and_then(|pending| current_repos.iter().position(|r| r.path == pending));

    let active_idx = if !state.devices_active {
        state
            .active_lane_address
            .as_deref()
            .and_then(|active_addr| {
                current_repos.iter().position(|repo| {
                    state
                        .lanes_by_repo
                        .get(&repo.path)
                        .is_some_and(|lanes| lanes.iter().any(|l| l.address.key() == active_addr))
                })
            })
    } else {
        None
    };

    let focus_idx = pending_idx.or(active_idx).unwrap_or(0);

    let current_entries = current_repos
        .into_iter()
        .enumerate()
        .map(|(idx, repo)| {
            let is_resuming = spatial.optimistic_resuming.contains_key(&repo.path);
            let lanes = state
                .lanes_by_repo
                .get(&repo.path)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if idx == focus_idx {
                let origin = state.origin_by_repo.get(&repo.path).map(String::as_str);
                let (root_ref, sub_refs) = split_focus_repo_lanes(lanes, origin);
                return CurrentRepoEntry::FocusedTree(Box::new(FocusRepoView {
                    repo: repo.clone(),
                    root_lane: root_ref.cloned(),
                    sub_lanes: sub_refs.into_iter().cloned().collect(),
                    is_resuming,
                }));
            }
            if lanes.is_empty() {
                return CurrentRepoEntry::FlatRows(vec![FlatCurrentLaneRow {
                    repo: repo.clone(),
                    lane: None,
                    is_resuming,
                }]);
            }
            let mut sorted_lanes = lanes.to_vec();
            sorted_lanes.sort_by_key(|l| (is_sub_lane(l), l.address.name.clone()));
            CurrentRepoEntry::FlatRows(
                sorted_lanes
                    .into_iter()
                    .map(|lane| FlatCurrentLaneRow {
                        repo: repo.clone(),
                        lane: Some(lane),
                        is_resuming,
                    })
                    .collect(),
            )
        })
        .collect();

    LanesPartition {
        current_entries,
        paused_repos,
    }
}

/// 非選択のフラット行の見出し（図 = `primary`、地 = `secondary`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlatRowLabels {
    pub(crate) primary: String,
    pub(crate) secondary: String,
}

/// フラット行の見出しを決める。root（`lead`）行はプロジェクト名を主役にし、`lead` は地トーンで
/// 横に添える（どの Repo の行も `lead` から始まって見分けがつかない、を避ける）。
/// sub-lane 行は sub-lane 名が主役で、プロジェクト名を地に添える。
#[must_use]
pub(crate) fn flat_row_labels(repo_name: &str, lane: &LaneInfo) -> FlatRowLabels {
    if is_sub_lane(lane) {
        FlatRowLabels {
            primary: lane.address.name.clone(),
            secondary: repo_name.to_string(),
        }
    } else {
        FlatRowLabels {
            primary: repo_name.to_string(),
            secondary: lane.address.name.clone(),
        }
    }
}

/// Returns `true` when `repo_path` is currently the active (in-place tree) repo or owns the active lane.
pub(crate) fn is_repo_currently_focused_or_active(
    state: &SidebarState,
    spatial: &LanesSpatialState,
    repo_path: &str,
) -> bool {
    if spatial.pending_focus_repo_path() == Some(repo_path) {
        return true;
    }
    if !state.devices_active
        && let Some(active_addr) = state.active_lane_address.as_deref()
        && state
            .lanes_by_repo
            .get(repo_path)
            .is_some_and(|lanes| lanes.iter().any(|l| l.address.key() == active_addr))
    {
        return true;
    }
    partition_repos_and_lanes(state, spatial)
        .focus()
        .is_some_and(|f| f.repo.path == repo_path)
}

/// Choose the fallback `(repo_path, lane_address)` to focus immediately when the active/focus repo
/// is paused, preferring the first remaining `CURRENT` repo's root (`lead`) lane.
pub(crate) fn next_focus_lane_after_pause(
    state: &SidebarState,
    spatial: &LanesSpatialState,
    pausing_repo_path: &str,
) -> Option<(String, String)> {
    for repo in ordered_repos(state) {
        if repo.path == pausing_repo_path || !is_repo_effectively_current(repo, spatial) {
            continue;
        }
        let Some(lanes) = state.lanes_by_repo.get(&repo.path) else {
            continue;
        };
        let origin = state.origin_by_repo.get(&repo.path).map(String::as_str);
        if let Some(root) = preferred_root_lane(lanes, origin) {
            return Some((repo.path.clone(), root.address.key()));
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireInboxMessage {
    pub(crate) id: String,
    pub(crate) from: String,
    pub(crate) to: Vec<String>,
    pub(crate) kind: String,
    pub(crate) category: String,
    pub(crate) preview: String,
    pub(crate) inbound: bool,
    pub(crate) acked: bool,
}

impl WireInboxMessage {
    pub(crate) fn needs_ack(&self) -> bool {
        self.inbound && !self.acked && self.category == "command"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WireInboxSnapshot {
    pub(crate) agent: String,
    pub(crate) unread: usize,
    pub(crate) messages: Vec<WireInboxMessage>,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalUrlEntryView {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalUrlProbeView {
    pub(crate) state: String,
    pub(crate) message: Option<String>,
}

#[derive(Debug, Clone)]
enum LocalUrlReqMeta {
    Load {
        repo_path: String,
        address: String,
        load_gen: u64,
    },
    Probe {
        repo_path: String,
        address: String,
        entry_id: String,
        load_gen: u64,
    },
    Open {
        repo_path: String,
        address: String,
    },
}

pub(crate) struct LanesPanelState {
    pub(crate) add_sub_repo: Option<String>,
    pub(crate) add_sub_slug: Entity<CreoInput>,
    pub(crate) add_sub_branch: Entity<CreoInput>,
    pub(crate) add_sub_agent: String,
    pub(crate) add_sub_pending: bool,
    pub(crate) add_sub_error: Option<String>,
    pub(crate) confirm_delete_repo: Option<String>,
    pub(crate) confirm_delete_lane: Option<(String, String)>,
    pub(crate) open_wire_lane: Option<(String, String)>,
    /// Wire broker addresses (`agent@<repo>/<lane>`) are globally keyed by `address`.
    pub(crate) wire_loading: HashSet<String>,
    pub(crate) wire_histories: HashMap<String, WireInboxSnapshot>,
    pub(crate) wire_expanded_msgs: HashSet<String>,
    pub(crate) open_links_lane: Option<(String, String)>,
    pub(crate) local_urls_by_lane: HashMap<(String, String), Vec<LocalUrlEntryView>>,
    pub(crate) local_url_probes: HashMap<(String, String, String), LocalUrlProbeView>,
    pub(crate) local_url_errors: HashMap<(String, String), String>,
    pub(crate) local_url_loading: HashSet<(String, String)>,
    local_url_load_gen: HashMap<(String, String), u64>,
    pending_local_url_reqs: HashMap<String, LocalUrlReqMeta>,
    next_local_url_req: u64,
    pub(crate) spatial: RefCell<LanesSpatialState>,
}

impl LanesPanelState {
    pub(crate) fn new(cx: &mut Context<VpShell>) -> Self {
        let weak_slug = cx.weak_entity();
        let add_sub_slug = cx.new(|cx| {
            CreoInput::new("sub-lane slug（例: fix-auth）", cx).on_submit(
                move |_text, window, cx| {
                    let weak = weak_slug.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |shell, cx| {
                            submit_add_sub(shell, window, cx);
                        });
                    });
                },
            )
        });
        let weak_branch = cx.weak_entity();
        let add_sub_branch = cx.new(|cx| {
            CreoInput::new("branch（省略可）", cx).on_submit(move |_text, window, cx| {
                let weak = weak_branch.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |shell, cx| {
                        submit_add_sub(shell, window, cx);
                    });
                });
            })
        });
        Self {
            add_sub_repo: None,
            add_sub_slug,
            add_sub_branch,
            add_sub_agent: String::new(),
            add_sub_pending: false,
            add_sub_error: None,
            confirm_delete_repo: None,
            confirm_delete_lane: None,
            open_wire_lane: None,
            wire_loading: HashSet::new(),
            wire_histories: HashMap::new(),
            wire_expanded_msgs: HashSet::new(),
            open_links_lane: None,
            local_urls_by_lane: HashMap::new(),
            local_url_probes: HashMap::new(),
            local_url_errors: HashMap::new(),
            local_url_loading: HashSet::new(),
            local_url_load_gen: HashMap::new(),
            pending_local_url_reqs: HashMap::new(),
            next_local_url_req: 1,
            spatial: RefCell::new(LanesSpatialState::new()),
        }
    }

    pub(crate) fn clear_confirmations(&mut self) {
        self.confirm_delete_repo = None;
        self.confirm_delete_lane = None;
    }

    pub(crate) fn on_wire_history_result(
        &mut self,
        address: &str,
        payload: &serde_json::Value,
    ) -> Option<usize> {
        self.wire_loading.remove(address);
        let snap = parse_wire_inbox_payload(payload);
        let unread = snap.error.is_none().then_some(snap.unread);
        self.wire_histories.insert(address.to_string(), snap);
        unread
    }

    /// Handle incoming `LocalUrlsResult` and return any follow-up probe IPC JSON payloads to send.
    pub(crate) fn on_local_urls_result(&mut self, result: &LocalUrlsResult) -> Vec<String> {
        let Some(meta) = self.pending_local_url_reqs.remove(&result.req) else {
            return Vec::new();
        };
        let mut follow_ups = Vec::new();
        match meta {
            LocalUrlReqMeta::Load {
                repo_path,
                address,
                load_gen,
            } => {
                let lane_key = (repo_path.clone(), address.clone());
                let latest_gen = self.local_url_load_gen.get(&lane_key).copied().unwrap_or(0);
                if load_gen != latest_gen {
                    return follow_ups;
                }
                self.local_url_loading.remove(&lane_key);
                if let Some(err) = result.error.as_deref() {
                    self.local_url_errors.insert(lane_key, err.to_string());
                    return follow_ups;
                }
                self.local_url_errors.remove(&lane_key);
                let entries = parse_local_urls_entries(&result.payload);
                self.local_url_probes
                    .retain(|(rp, addr, _), _| rp != &repo_path || addr != &address);
                for entry in &entries {
                    let req = self.alloc_local_url_req(LocalUrlReqMeta::Probe {
                        repo_path: repo_path.clone(),
                        address: address.clone(),
                        entry_id: entry.id.clone(),
                        load_gen,
                    });
                    follow_ups.push(
                        serde_json::json!({
                            "t": "local_urls:request",
                            "req": req,
                            "path": repo_path,
                            "address": address,
                            "payload": { "action": "probe", "id": entry.id },
                        })
                        .to_string(),
                    );
                }
                self.local_urls_by_lane.insert(lane_key, entries);
            }
            LocalUrlReqMeta::Probe {
                repo_path,
                address,
                entry_id,
                load_gen,
            } => {
                let lane_key = (repo_path.clone(), address.clone());
                let latest_gen = self.local_url_load_gen.get(&lane_key).copied().unwrap_or(0);
                if load_gen != latest_gen {
                    return follow_ups;
                }
                let probe = if let Some(err) = result.error.as_deref() {
                    LocalUrlProbeView {
                        state: "failed".into(),
                        message: Some(err.to_string()),
                    }
                } else {
                    parse_local_url_probe(&result.payload)
                };
                self.local_url_probes
                    .insert((repo_path, address, entry_id), probe);
            }
            LocalUrlReqMeta::Open { repo_path, address } => {
                let lane_key = (repo_path, address);
                if let Some(err) = result.error.as_deref() {
                    self.local_url_errors.insert(lane_key, err.to_string());
                } else {
                    self.local_url_errors.remove(&lane_key);
                }
            }
        }
        follow_ups
    }

    pub(crate) fn on_sub_create_result(
        &mut self,
        repo_path: &str,
        error: Option<&str>,
        window: Option<&mut Window>,
        cx: &mut Context<VpShell>,
    ) {
        if self.add_sub_repo.as_deref() != Some(repo_path) {
            return;
        }
        self.add_sub_pending = false;
        if let Some(err) = error {
            self.add_sub_error = Some(err.to_string());
        } else {
            self.add_sub_error = None;
            self.add_sub_repo = None;
            self.add_sub_agent.clear();
            if let Some(win) = window {
                self.add_sub_slug
                    .update(cx, |input, cx| input.set_text("", win, cx));
                self.add_sub_branch
                    .update(cx, |input, cx| input.set_text("", win, cx));
            }
        }
    }

    fn alloc_local_url_req(&mut self, meta: LocalUrlReqMeta) -> String {
        let id = self.next_local_url_req;
        self.next_local_url_req = self.next_local_url_req.wrapping_add(1);
        let req = format!("gpui-lu-{id}");
        self.pending_local_url_reqs.insert(req.clone(), meta);
        req
    }
}

pub(crate) fn is_sub_lane(lane: &LaneInfo) -> bool {
    let name = lane.address.name.as_str();
    name != vp_paths::ROOT_LANE_NAME && !vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&name)
}

/// High-level instrument-deck status for each of the `#1..#8` pin deck slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinDeckSlotStatus {
    Empty,
    Offline,
    Active,
    NeedsYou,
    Working,
    Idle,
}

/// Detailed state for rendering a pin deck cell without losing independent signals
/// (e.g. an active lane can simultaneously show a `needs_you` or `working` indicator dot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinDeckSlotState {
    pub status: PinDeckSlotStatus,
    pub is_active: bool,
    pub needs_you: bool,
    pub working: bool,
}

/// Split a pinned lane target into `(lane_label, repo_label)` for Figure / Ground rendering:
/// - Figure (`lane_label`): live `lane.address.name`, else trailing `/` segment of `target.address`
///   (falling back to `vp_paths::ROOT_LANE_NAME` `"lead"` when empty).
/// - Ground (`repo_label`): matching `RepoPaneState.name`, else `lane.address.repo`, else leading `/`
///   segment of `target.address` (omitted when empty or identical to `lane_label`).
#[must_use]
pub fn pin_display_parts(state: &SidebarState, target: &PinLaneTarget) -> (String, Option<String>) {
    let found_lane = state
        .lanes_by_repo
        .get(&target.path)
        .and_then(|lanes| lanes.iter().find(|l| l.address.key() == target.address));

    let lane_label = found_lane
        .map(|lane| lane.address.name.trim())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            target
                .address
                .rsplit('/')
                .next()
                .map(str::trim)
                .filter(|seg| !seg.is_empty())
        })
        .unwrap_or(vp_paths::ROOT_LANE_NAME)
        .to_string();

    let repo_from_process = state
        .processes
        .iter()
        .find(|p| p.path == target.path)
        .map(|p| p.name.trim())
        .filter(|name| !name.is_empty());

    let repo_from_lane = found_lane
        .map(|lane| lane.address.repo.trim())
        .filter(|repo| !repo.is_empty());

    let repo_from_addr = target
        .address
        .split_once('/')
        .map(|(head, _)| head.trim())
        .filter(|head| !head.is_empty() && *head != lane_label);

    let repo_label = repo_from_process
        .or(repo_from_lane)
        .or(repo_from_addr)
        .map(str::to_string);

    (lane_label, repo_label)
}

/// Accessible / text display label for a pinned lane target (`"lead (vantage-point)"`,
/// `"gpui-font (vantage-point)"`), keeping Lane as Figure and Repo as Ground.
#[must_use]
pub fn pin_display_label(state: &SidebarState, target: &PinLaneTarget) -> String {
    let (lane_label, repo_label) = pin_display_parts(state, target);
    match repo_label {
        Some(repo) => format!("{lane_label} ({repo})"),
        None => lane_label,
    }
}

pub(crate) fn is_lane_working(lane: &LaneInfo) -> bool {
    if matches!(lane.flow_state.as_deref(), Some("working" | "in_progress")) {
        return true;
    }
    let Some(reg) = lane.sessions.as_ref() else {
        return false;
    };
    let focused_working = reg
        .sessions
        .iter()
        .find(|s| s.key == reg.focused)
        .or_else(|| reg.sessions.first())
        .and_then(|s| s.progress.as_ref())
        .is_some_and(|p| p.phase == "working");
    let root_working = reg
        .sessions
        .iter()
        .find(|s| s.key == reg.root)
        .and_then(|s| s.progress.as_ref())
        .is_some_and(|p| p.phase == "working");
    focused_working || root_working
}

pub(crate) fn is_lane_needs_you(
    state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
    lane: &LaneInfo,
) -> bool {
    let addr = lane.address.key();
    state.awaiting_input.get(&addr).copied().unwrap_or(false)
        || matches!(
            lane.flow_state.as_deref(),
            Some("awaiting_user" | "blocked")
        )
        || wire_unread_counts.get(&addr).copied().unwrap_or(0) > 0
}

pub(crate) fn lane_branch_trimmed(lane: &LaneInfo) -> Option<String> {
    lane.sub_status
        .as_ref()
        .and_then(|s| s.branch.as_deref())
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .or_else(|| {
            lane.branch
                .as_deref()
                .map(str::trim)
                .filter(|b| !b.is_empty())
        })
        .map(str::to_string)
}

/// Inspect a single pin slot (`Option<&PinLaneTarget>`) against sidebar & wire state.
#[must_use]
pub fn inspect_pin_deck_slot(
    state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
    target: Option<&PinLaneTarget>,
) -> PinDeckSlotState {
    let Some(target) = target else {
        return PinDeckSlotState {
            status: PinDeckSlotStatus::Empty,
            is_active: false,
            needs_you: false,
            working: false,
        };
    };
    let Some(lane) = super::midi_navigation::find_available_pin_lane(state, target) else {
        return PinDeckSlotState {
            status: PinDeckSlotStatus::Offline,
            is_active: false,
            needs_you: false,
            working: false,
        };
    };
    let addr = target.address.as_str();
    let is_active = !state.devices_active && state.active_lane_address.as_deref() == Some(addr);
    let needs_you = is_lane_needs_you(state, wire_unread_counts, lane);
    let working = is_lane_working(lane);
    let status = if is_active {
        PinDeckSlotStatus::Active
    } else if needs_you {
        PinDeckSlotStatus::NeedsYou
    } else if working {
        PinDeckSlotStatus::Working
    } else {
        PinDeckSlotStatus::Idle
    };
    PinDeckSlotState {
        status,
        is_active,
        needs_you,
        working,
    }
}

/// Convenience projection returning the primary [`PinDeckSlotStatus`] for a slot.
#[must_use]
pub fn pin_deck_slot_status(
    state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
    target: Option<&PinLaneTarget>,
) -> PinDeckSlotStatus {
    inspect_pin_deck_slot(state, wire_unread_counts, target).status
}

pub(crate) fn ordered_repos(state: &SidebarState) -> Vec<&RepoPaneState> {
    let Some(order) = state.currents_order.as_ref() else {
        return state.processes.iter().collect();
    };
    let mut out: Vec<&RepoPaneState> = Vec::with_capacity(state.processes.len());
    for path in order {
        if let Some(p) = state.processes.iter().find(|p| &p.path == path) {
            out.push(p);
        }
    }
    for p in &state.processes {
        if !out.iter().any(|existing| existing.path == p.path) {
            out.push(p);
        }
    }
    out
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn reorder_repo_paths(
    current: &[String],
    target_path: &str,
    delta: isize,
) -> Option<Vec<String>> {
    let idx = current.iter().position(|p| p == target_path)?;
    let next_idx = idx as isize + delta;
    if next_idx < 0 || next_idx >= current.len() as isize {
        return None;
    }
    let mut updated = current.to_vec();
    updated.swap(idx, next_idx as usize);
    Some(updated)
}

pub(crate) fn build_add_sub_payload(
    repo_path: &str,
    slug: &str,
    branch: &str,
    agent: &str,
) -> Option<String> {
    let name = slug.trim();
    if repo_path.trim().is_empty() || name.is_empty() {
        return None;
    }
    let mut obj = serde_json::Map::new();
    obj.insert("t".into(), serde_json::json!("lane:add_sub"));
    obj.insert("path".into(), serde_json::json!(repo_path));
    obj.insert("name".into(), serde_json::json!(name));
    let branch_trimmed = branch.trim();
    if !branch_trimmed.is_empty() {
        obj.insert("branch".into(), serde_json::json!(branch_trimmed));
    }
    let agent_trimmed = agent.trim();
    if !agent_trimmed.is_empty() {
        obj.insert("agent".into(), serde_json::json!(agent_trimmed));
    }
    Some(serde_json::Value::Object(obj).to_string())
}

pub(crate) fn short_wire_addr(addr: &str) -> &str {
    addr.strip_prefix("agent@").unwrap_or(addr)
}

pub(crate) fn parse_wire_inbox_payload(payload: &serde_json::Value) -> WireInboxSnapshot {
    if let Some(err) = payload.get("error").and_then(|v| v.as_str()) {
        return WireInboxSnapshot {
            error: Some(err.to_string()),
            ..Default::default()
        };
    }
    if let Some(err) = payload
        .pointer("/history/error")
        .or_else(|| payload.pointer("/unread/error"))
        .and_then(|v| v.as_str())
    {
        return WireInboxSnapshot {
            error: Some(err.to_string()),
            ..Default::default()
        };
    }

    let agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let unread = payload
        .pointer("/unread/total")
        .or_else(|| payload.get("unread_count"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;

    let mut seen_ids = HashSet::new();
    let messages = payload
        .pointer("/history/messages")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m
                        .get("id")?
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?
                        .to_string();
                    if !seen_ids.insert(id.clone()) {
                        return None;
                    }
                    let from = m
                        .get("from")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let to = m
                        .get("to")
                        .and_then(|v| v.as_array())
                        .map(|list| {
                            list.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let body = m.get("body").and_then(|v| v.as_object());
                    let kind = body
                        .and_then(|b| b.get("kind"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let category = body
                        .and_then(|b| b.get("category"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let preview = body
                        .and_then(|b| {
                            ["summary", "task_spec", "text", "message", "subject"]
                                .iter()
                                .find_map(|k| {
                                    b.get(*k)
                                        .and_then(|v| v.as_str())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_string)
                                })
                        })
                        .unwrap_or_else(|| {
                            m.get("body")
                                .map(serde_json::Value::to_string)
                                .unwrap_or_default()
                        });
                    let inbound = m.get("inbound").and_then(|v| v.as_bool()).unwrap_or(false);
                    let acked = m.get("acked").and_then(|v| v.as_bool()).unwrap_or(false);
                    Some(WireInboxMessage {
                        id,
                        from,
                        to,
                        kind,
                        category,
                        preview,
                        inbound,
                        acked,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    WireInboxSnapshot {
        agent,
        unread,
        messages,
        error: None,
    }
}

pub(crate) fn parse_local_urls_entries(payload: &serde_json::Value) -> Vec<LocalUrlEntryView> {
    let mut seen = HashSet::new();
    payload
        .get("entries")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    let id = e.get("id")?.as_str()?.to_string();
                    if !seen.insert(id.clone()) {
                        return None;
                    }
                    let url = e.get("url")?.as_str()?.to_string();
                    let label = e
                        .get("label")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&id)
                        .to_string();
                    Some(LocalUrlEntryView { id, label, url })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn parse_local_url_probe(payload: &serde_json::Value) -> LocalUrlProbeView {
    let probe = payload.get("probe");
    let state = probe
        .and_then(|p| p.get("state"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let message = probe
        .and_then(|p| p.get("message"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    LocalUrlProbeView { state, message }
}

pub(crate) fn probe_presence_state(probe: Option<&LocalUrlProbeView>) -> PresenceState {
    match probe.map(|p| p.state.as_str()) {
        Some("responding") => PresenceState::Online,
        Some("refused") => PresenceState::Grace,
        Some("failed") => PresenceState::Offline,
        _ => PresenceState::Offline,
    }
}

pub(crate) fn repo_presence(state: Option<&str>) -> PresenceState {
    match state {
        Some("running") => PresenceState::Online,
        Some("starting") => PresenceState::Reconnecting,
        Some("stopping") => PresenceState::Grace,
        _ => PresenceState::Offline,
    }
}

pub(crate) fn lane_presence(lane: &LaneInfo, awaiting_input: bool) -> PresenceState {
    if awaiting_input {
        return PresenceState::Grace;
    }
    if let Some(phase) = lane_progress_phase(lane) {
        match phase {
            "requesting" => return PresenceState::Grace,
            "working" => return PresenceState::Reconnecting,
            "waiting" => return PresenceState::Online,
            "stopped" => return PresenceState::Offline,
            _ => {}
        }
    }
    if lane.pid.is_some() || lane.state == "running" {
        PresenceState::Online
    } else {
        PresenceState::Offline
    }
}

// Embedded brand vector icons normalized to explicit numeric `width`/`height` + `fill="#000000"`
// so GPUI `usvg`/`resvg` rasterizes an opaque alpha mask tinted dynamically by `CreoIcon::color`.
// MingCute `claude-line` (Apache-2.0)
const SVG_AGENT_CLAUDE_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24"><path fill="#000000" d="m16.528 17.27l1.329 2.216c.091.176.139.296.143.497c.015.872-1.068 1.342-1.695.736l-.162-.205l-2.992-4.986l-.658 5.589c-.099.535-.542.943-1.11.876s-.904-.566-.876-1.11l.557-4.733l-3.258 4.441c-.29.346-.731.511-1.168.341c-.633-.246-.789-.983-.444-1.523l2.564-3.498l-3.244 1.946c-.176.091-.296.139-.497.143a1 1 0 0 1-.712-.281c-.488-.472-.346-1.212.181-1.576l4.693-2.816l-6.232-.328c-.54-.065-.976-.481-.946-1.052c.03-.57.507-.939 1.052-.946l6.219.328L3.9 7.3c-.413-.355-.543-.943-.2-1.4s.944-.498 1.4-.2l4.446 3.335l-2.931-5.569c-.221-.498-.087-1.085.419-1.351s1.066-.045 1.351.419l3.465 6.585l.655-6.224c.093-.536.531-.949 1.1-.89c.568.06.911.556.89 1.1l-.643 6.104l3.867-4.834c.367-.402.959-.513 1.406-.156s.467.959.156 1.406l-4.191 5.238l5.681-1.336c.747-.125 1.419.49 1.187 1.261c-.051.168-.145.32-.273.44c-.147.139-.266.187-.456.245l-3.768.887l3.713.655c.193.047.315.09.469.219c.202.17.33.416.353.679c.059.677-.533 1.142-1.17 1.072l-4.899-.865l4.224 3.621c.541.529.441 1.435-.319 1.702a1 1 0 0 1-.983-.184Z"/></svg>"##;
// MingCute `openai-line` (Apache-2.0)
const SVG_AGENT_CODEX_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24"><path fill="#000000" d="M10.447 19.825c-.708.408-1.384.802-2.214.883a4.01 4.01 0 0 1-4.373-4.636c.085-.549.308-1.032.584-1.506c-.706-.408-1.384-.797-1.869-1.474a4.01 4.01 0 0 1 1.829-6.105c.517-.201 1.047-.25 1.596-.248c0-.416-.014-.803.03-1.213c.092-.867.501-1.68 1.098-2.308c1.907-2.006 5.154-1.436 6.426.957c.707-.408 1.383-.802 2.213-.883a4.01 4.01 0 0 1 4.373 4.636c-.085.549-.308 1.031-.584 1.506c.706.408 1.384.796 1.869 1.474a4.01 4.01 0 0 1-1.828 6.105c-.518.201-1.048.25-1.597.248c0 .416.014.803-.029 1.213c-.093.867-.502 1.68-1.099 2.308c-1.907 2.006-5.153 1.436-6.425-.957m1.733-1.001c.12.228.244.431.431.612c.844.817 2.253.714 2.971-.215c.285-.368.403-.795.418-1.255v-4.4l-1.298-.779l-.068 4.06c-.03.372-.19.642-.5.849Zm.464-2.577l.025-1.513l-3.55 1.97c-.337.16-.651.157-.985-.008l-1.952-1.127c-.162.253-.287.501-.343.8a2.017 2.017 0 0 0 1.699 2.343c.461.063.89-.049 1.295-.265Zm1.389-6.193l3.482 2.089c.306.212.461.485.485.857v2.254c.301.014.577-.002.864-.103a2.02 2.02 0 0 0 1.18-2.643c-.176-.43-.487-.746-.877-.989l-3.81-2.2ZM6 8.746c-.3-.014-.577.002-.864.103a2.02 2.02 0 0 0-1.18 2.643c.176.43.487.746.877.989l3.811 2.2l1.323-.735l-3.482-2.089A1.06 1.06 0 0 1 6 11Zm5.292 2.829l-.014.826l.708.424l.722-.4l.014-.826l-.708-.424ZM8 10.434l1.298.779l.068-4.06c.03-.372.19-.642.5-.849l1.955-1.129a2.4 2.4 0 0 0-.431-.611c-.845-.817-2.254-.714-2.972.216c-.284.367-.403.794-.418 1.254Zm3.356-2.681l-.025 1.513l3.55-1.97c.337-.16.651-.157.985.008l1.952 1.127c.162-.254.287-.501.343-.8a2.017 2.017 0 0 0-1.699-2.343c-.461-.063-.89.049-1.295.265Z"/></svg>"##;
// Material Symbols `antigravity-outline` (Apache-2.0)
const SVG_AGENT_AGY_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24"><path fill="#000000" d="M12.025 2q2.025 0 3.163 1.525T17.125 7q.65 1.575 1.25 3.5t1.275 3.875q.65 1.875 1.425 3.525t1.8 2.825q.2.225.175.525t-.225.525t-.475.25t-.55-.175q-1.975-1.55-3.25-3.463t-2.575-3.337q-.85-.95-1.812-1.5T12.025 13t-2.137.55t-1.813 1.5q-1.3 1.425-2.575 3.338T2.25 21.85q-.275.2-.55.175t-.475-.25T1 21.25t.175-.525Q2.2 19.55 2.975 17.9T4.4 14.375q.675-1.95 1.275-3.875T6.925 7q.8-1.95 1.938-3.475T12.025 2M10.25 4.975Q9.6 5.95 9.1 7q-.65 1.4-1.162 3.013T6.8 13.5q.5-.525.963-.925t.962-.725q.8-.475 1.588-.663T12.025 11t1.713.188t1.587.662q.5.325.963.725t.962.925q-.625-1.875-1.137-3.487T14.95 7q-.5-1.05-1.15-2.025T12.025 4t-1.775.975M12.025 11"/></svg>"##;
// MingCute `grok-line` (Apache-2.0)
const SVG_AGENT_GROK_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24"><path fill="#000000" d="M15.373 7.072c.63.253.777.992.427 1.528l-6 8c-.355.413-.943.543-1.4.2s-.498-.944-.2-1.4l6-8c.294-.343.737-.503 1.173-.328M4.886 20.993C3.798 20.894 3.04 20.092 3 19V5c.018-.494.18-.961.513-1.333C3.897 3.239 4.431 3.021 5 3h14c.494.018.961.18 1.333.513c.428.384.646.918.667 1.487v14c-.042 1.135-.865 1.958-2 2H5Zm.12-15.987v13.988h13.988V5.006Z"/></svg>"##;
// Phosphor `meta-logo` (MIT)
const SVG_AGENT_MUSE_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="256" height="256" viewBox="0 0 256 256"><path fill="#000000" d="M240 149.31c0 16.11-3.17 29.89-9.17 39.84c-7.43 12.33-19 18.85-33.39 18.85c-27.94 0-47.78-37-68.78-76.22C111.64 100 92.35 64 74 64c-9.38 0-19.94 10-28.25 26.67A138.2 138.2 0 0 0 32 149.31c0 13.2 2.38 24.12 6.88 31.58S49.82 192 58.56 192c15.12 0 30.85-24.54 44.23-48.55a8 8 0 0 1 14 7.8C101.46 178.71 83.07 208 58.56 208c-14.41 0-26-6.52-33.39-18.85c-6-10-9.17-23.73-9.17-39.84a154.8 154.8 0 0 1 15.42-65.77C42.82 60.62 57.94 48 74 48c27.94 0 47.77 37 68.78 76.22C159.79 156 179.08 192 197.44 192c8.74 0 15.18-3.63 19.68-11.11s6.88-18.38 6.88-31.58a138.2 138.2 0 0 0-13.74-58.64C202 74 191.39 64 182 64c-8.36 0-17.68 7.48-28.51 22.88a8 8 0 1 1-13.08-9.21c9-12.74 23-29.67 41.59-29.67c16.05 0 31.17 12.62 42.57 35.54A154.8 154.8 0 0 1 240 149.31"/></svg>"##;

static SVG_AGENT_CLAUDE: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_AGENT_CLAUDE_BYTES));
static SVG_AGENT_CODEX: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_AGENT_CODEX_BYTES));
static SVG_AGENT_AGY: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_AGENT_AGY_BYTES));
static SVG_AGENT_GROK: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_AGENT_GROK_BYTES));
static SVG_AGENT_MUSE: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_AGENT_MUSE_BYTES));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneAgentIcon {
    Claude,
    Codex,
    Agy,
    Grok,
    Muse,
    Builtin(CreoIconName),
}

impl LaneAgentIcon {
    /// Engine ごとの `CreoIcon`（大きさ・色は呼び出し側で付ける）。lane 行と Chat の Agent バッジで共有する。
    pub(crate) fn into_creo_icon(self) -> CreoIcon {
        match self {
            Self::Claude => CreoIcon::from_svg_bytes(SVG_AGENT_CLAUDE.clone()),
            Self::Codex => CreoIcon::from_svg_bytes(SVG_AGENT_CODEX.clone()),
            Self::Agy => CreoIcon::from_svg_bytes(SVG_AGENT_AGY.clone()),
            Self::Grok => CreoIcon::from_svg_bytes(SVG_AGENT_GROK.clone()),
            Self::Muse => CreoIcon::from_svg_bytes(SVG_AGENT_MUSE.clone()),
            Self::Builtin(name) => CreoIcon::new(name),
        }
    }
}

#[cfg(test)]
impl LaneAgentIcon {
    pub(crate) const fn custom_svg_bytes(self) -> Option<&'static [u8]> {
        match self {
            Self::Claude => Some(SVG_AGENT_CLAUDE_BYTES),
            Self::Codex => Some(SVG_AGENT_CODEX_BYTES),
            Self::Agy => Some(SVG_AGENT_AGY_BYTES),
            Self::Grok => Some(SVG_AGENT_GROK_BYTES),
            Self::Muse => Some(SVG_AGENT_MUSE_BYTES),
            Self::Builtin(_) => None,
        }
    }
}

fn non_empty_trimmed(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

pub(crate) fn resolve_lane_agent_icon(agent: &str) -> Option<LaneAgentIcon> {
    let normalized = non_empty_trimmed(agent)?.to_ascii_lowercase();
    Some(match normalized.as_str() {
        "claude" | "hd" => LaneAgentIcon::Claude,
        "codex" => LaneAgentIcon::Codex,
        "agy" => LaneAgentIcon::Agy,
        "grok" => LaneAgentIcon::Grok,
        "muse" => LaneAgentIcon::Muse,
        "opencode" => LaneAgentIcon::Builtin(CreoIconName::Code),
        "vpcode" => LaneAgentIcon::Builtin(CreoIconName::Flask),
        "shell" => LaneAgentIcon::Builtin(CreoIconName::Terminal),
        _ => LaneAgentIcon::Builtin(CreoIconName::Robot),
    })
}

/// agent 未設定（空・空白のみ）でも必ずアイコンを返す版。Chat の Agent バッジ用で、未設定は `Robot` に倒す。
pub(crate) fn resolve_agent_icon_or_robot(agent: &str) -> LaneAgentIcon {
    resolve_lane_agent_icon(agent).unwrap_or(LaneAgentIcon::Builtin(CreoIconName::Robot))
}

/// a11y（aria label）用の Engine 表示名。表は Settings の `ENGINE_LABELS` を正本として引き、
/// ここでは表記ゆれ（前後の空白・大文字・旧名 `hd`）の正規化と、未知・未設定の `"Assistant"` だけを足す。
pub(crate) fn agent_display_label(agent: &str) -> &'static str {
    let normalized = agent.trim().to_ascii_lowercase();
    let id = match normalized.as_str() {
        "hd" => "claude",
        other => other,
    };
    crate::ui::settings_panel::known_engine_label(id).unwrap_or("Assistant")
}

/// lane 内の指定 session の agent。session の agent が空・session 一覧が未到着・該当 session が無いときは
/// lane の agent（`LaneInfo.agent`）に倒す。どちらも空なら空文字。返り値は trim 済み。
pub(crate) fn resolve_lane_session_agent(lane: &LaneInfo, session: u32) -> &str {
    lane.sessions
        .as_ref()
        .and_then(|reg| reg.sessions.iter().find(|s| s.key == session))
        .and_then(|s| non_empty_trimmed(&s.agent))
        .or_else(|| non_empty_trimmed(&lane.agent))
        .unwrap_or("")
}

pub(crate) fn render_lane_agent_icon(
    agent: &str,
    size_px: f32,
    color: gpui::Hsla,
) -> Option<AnyElement> {
    let icon = resolve_lane_agent_icon(agent)?
        .into_creo_icon()
        .size(CreoIconSize::Custom(logical_px(size_px)))
        .color(color);

    Some(
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .opacity(0.85)
            .child(icon)
            .into_any_element(),
    )
}

pub(crate) fn resolve_lane_representative_session(
    lane: &LaneInfo,
) -> (Option<&str>, Option<&LaneSessionEntryWire>) {
    let entry = lane.sessions.as_ref().and_then(|reg| {
        reg.sessions
            .iter()
            .find(|s| s.key == reg.root)
            .or_else(|| reg.sessions.iter().find(|s| s.key == reg.focused))
            .or_else(|| reg.sessions.first())
    });
    let agent = entry
        .and_then(|e| non_empty_trimmed(&e.agent))
        .or_else(|| non_empty_trimmed(&lane.agent));
    (agent, entry)
}

pub(crate) fn compact_ground_model_name(raw: &str) -> Option<String> {
    let trimmed = non_empty_trimmed(raw)?;
    let stripped_provider = trimmed.rsplit('/').next().and_then(non_empty_trimmed)?;
    let compact = match stripped_provider.rsplit_once('-') {
        Some((prefix, suffix))
            if !prefix.is_empty()
                && suffix.len() == 8
                && suffix.starts_with("20")
                && suffix.bytes().all(|b| b.is_ascii_digit()) =>
        {
            prefix
        }
        _ => stripped_provider,
    };
    if compact.is_empty() || compact.eq_ignore_ascii_case("default") {
        None
    } else {
        Some(compact.to_string())
    }
}

pub(crate) fn resolve_lane_model_label(
    lane: &LaneInfo,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
) -> Option<String> {
    let (effective_agent, entry) = resolve_lane_representative_session(lane);
    let session_key = entry
        .map(|e| e.key)
        .or_else(|| lane.sessions.as_ref().map(|r| r.root))
        .unwrap_or(1);
    let addr = lane.address.key();

    // 1. Live ChatState (header_model -> codex_config selection/model)
    if let Some(chat) = chat_models
        .get(&addr)
        .and_then(|sessions| sessions.get(&session_key))
    {
        if let Some(model) = chat
            .header_model
            .as_deref()
            .and_then(compact_ground_model_name)
        {
            return Some(model);
        }
        if let Some(cfg) = chat.codex_config.as_ref()
            && let Some(model) = cfg
                .selection
                .as_ref()
                .and_then(|s| compact_ground_model_name(&s.model))
                .or_else(|| cfg.model.as_deref().and_then(compact_ground_model_name))
        {
            return Some(model);
        }
    }

    // 2. ACP dynamic options (`id == "model"`)
    if let Some(options) = entry
        .and_then(|e| e.acp_config.as_ref())
        .and_then(|acp| acp.get("options"))
        .and_then(serde_json::Value::as_array)
        && let Some(model) = options
            .iter()
            .find(|opt| {
                opt.get("id")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| id.eq_ignore_ascii_case("model"))
            })
            .and_then(|opt| opt.get("current_value"))
            .and_then(serde_json::Value::as_str)
            .and_then(compact_ground_model_name)
    {
        return Some(model);
    }

    // 3. Persistent session.settings (`settings[agent].model` -> top-level `settings.model`)
    if let Some(settings) = entry.and_then(|e| e.settings.as_ref())
        && let Some(model) = effective_agent
            .and_then(|agent| settings.get(agent))
            .and_then(|v| v.get("model"))
            .and_then(serde_json::Value::as_str)
            .and_then(compact_ground_model_name)
            .or_else(|| {
                settings
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .and_then(compact_ground_model_name)
            })
    {
        return Some(model);
    }

    None
}

pub(crate) fn build_lane_git_meta_parts(lane: &LaneInfo, include_counters: bool) -> Vec<String> {
    let branch_str = lane
        .sub_status
        .as_ref()
        .and_then(|s| s.branch.as_deref())
        .and_then(non_empty_trimmed)
        .or_else(|| lane.branch.as_deref().and_then(non_empty_trimmed));
    let mut git_parts: Vec<String> = Vec::new();
    if let Some(b) = branch_str {
        git_parts.push(b.to_string());
    }
    if include_counters && let Some(sub) = lane.sub_status.as_ref() {
        if sub.ahead > 0 {
            git_parts.push(format!("↑{}", sub.ahead));
        }
        if sub.behind > 0 {
            git_parts.push(format!("↓{}", sub.behind));
        }
        if sub.dirty_count > 0 {
            git_parts.push(format!("dirty {}", sub.dirty_count));
        }
    }
    git_parts
}

const STATUS_LINE_TEXT_PX: f32 = 10.5;
const STATUS_LINE_HEIGHT_PX: f32 = 14.0;

fn status_tone_color(tone: LaneStatusTone, theme: &creo_ui_gpui::CreoTheme) -> gpui::Rgba {
    match tone {
        LaneStatusTone::Neutral => to_rgba(theme.text_tertiary),
        LaneStatusTone::Warning => to_rgba(theme.semantic_warning),
        LaneStatusTone::Success => to_rgba(theme.semantic_success),
    }
}

fn ground_separator(theme: &creo_ui_gpui::CreoTheme) -> gpui::Div {
    div()
        .flex_shrink_0()
        .text_size(logical_px(STATUS_LINE_TEXT_PX))
        .line_height(logical_px(STATUS_LINE_HEIGHT_PX))
        .text_color(to_rgba(theme.text_tertiary))
        .opacity(0.65)
        .child("·")
}

/// 地ワンライナーの尾（状態語 + Board 未読）。どちらも `flex_shrink_0` で見切れない。
fn lane_status_tail(line: &LaneStatusLine, theme: &creo_ui_gpui::CreoTheme) -> Vec<AnyElement> {
    let mut out = vec![
        div()
            .flex_shrink_0()
            .text_size(logical_px(STATUS_LINE_TEXT_PX))
            .line_height(logical_px(STATUS_LINE_HEIGHT_PX))
            .text_color(status_tone_color(line.status.tone, theme))
            .child(SharedString::from(line.status.text))
            .into_any_element(),
    ];
    if let Some(n) = line.board_unread {
        out.push(ground_separator(theme).into_any_element());
        out.push(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(logical_px(2.0))
                .child(
                    CreoIcon::new(CreoIconName::SidebarRight)
                        .size(CreoIconSize::Custom(logical_px(10.0)))
                        .color(to_hsla(theme.text_tertiary)),
                )
                .child(
                    div()
                        .text_size(logical_px(STATUS_LINE_TEXT_PX))
                        .line_height(logical_px(STATUS_LINE_HEIGHT_PX))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(n.to_string())),
                )
                .into_any_element(),
        );
    }
    out
}

/// 選択中 repo の Focus 行 2 行目: `now ─ 状態語 · ▣n`（now 不在時は状態語から左詰め）。
fn render_lane_status_line_row(
    line: &LaneStatusLine,
    indent_px: f32,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    let mut row = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .pl(logical_px(indent_px))
        .flex()
        .items_center()
        .gap(logical_px(4.0));
    if let Some(now) = line.now.as_ref() {
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(11.0))
                .line_height(logical_px(STATUS_LINE_HEIGHT_PX))
                .text_color(to_rgba(theme.text_secondary))
                .truncate()
                .child(SharedString::from(now.clone())),
        );
    }
    row.children(lane_status_tail(line, theme))
        .into_any_element()
}

#[derive(Debug, Clone, Copy)]
struct GroundMetaStyle {
    indent_px: f32,
    agent_icon_px: f32,
    branch_icon_px: f32,
    include_git_counters: bool,
}

/// 席の属性（agent · model · ⑂ branch）の地メタ行。`status` を渡すと（非選択の Flat 行）、
/// 同じ 1 行の後ろに `· now · 状態語 · ▣n` を凝縮する。model と branch は上限幅つきで縮み、
/// now が残りを埋めて切り詰められる。状態語と Board 未読は縮まないので見切れない。
fn render_lane_ground_meta_row(
    lane: &LaneInfo,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
    style: GroundMetaStyle,
    status: Option<&LaneStatusLine>,
    theme: &creo_ui_gpui::CreoTheme,
) -> Option<AnyElement> {
    let (agent, _entry) = resolve_lane_representative_session(lane);
    let agent_icon = agent
        .and_then(|a| render_lane_agent_icon(a, style.agent_icon_px, to_hsla(theme.text_tertiary)));
    let model_label = resolve_lane_model_label(lane, chat_models);
    let git_parts = build_lane_git_meta_parts(lane, style.include_git_counters);
    let has_git = !git_parts.is_empty();

    if agent_icon.is_none() && model_label.is_none() && !has_git && status.is_none() {
        return None;
    }
    let has_meta = agent_icon.is_some() || model_label.is_some() || has_git;

    let mut row = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .pl(logical_px(style.indent_px))
        .flex()
        .items_center()
        .gap(logical_px(4.0));

    if let Some(icon_el) = agent_icon {
        if model_label.is_none() && has_git {
            row = row.child(
                div()
                    .flex_shrink_0()
                    .mr(logical_px(2.0))
                    .flex()
                    .items_center()
                    .child(icon_el),
            );
        } else {
            row = row.child(icon_el);
        }
    }

    if let Some(model) = model_label {
        let mut model_el = div()
            .min_w_0()
            .text_size(logical_px(10.0))
            .line_height(logical_px(13.0))
            .text_color(to_rgba(theme.text_tertiary))
            .truncate()
            .child(SharedString::from(model));
        model_el = if has_git || status.is_some() {
            model_el.flex_shrink(1.0).max_w(logical_px(110.0))
        } else {
            model_el.flex_1()
        };
        row = row.child(model_el);

        if has_git {
            row = row.child(
                div()
                    .flex_shrink_0()
                    .text_size(logical_px(10.0))
                    .line_height(logical_px(13.0))
                    .text_color(to_rgba(theme.text_tertiary))
                    .opacity(0.65)
                    .child("·"),
            );
        }
    }

    if has_git {
        let git_box = div().min_w_0().overflow_hidden();
        let git_box = if status.is_some() {
            git_box.flex_shrink(1.0).max_w(logical_px(120.0))
        } else {
            git_box.flex_1()
        };
        row = row.child(
            git_box
                .flex()
                .items_center()
                .gap(logical_px(3.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .opacity(0.85)
                        .child(
                            CreoIcon::new(CreoIconName::GitBranch)
                                .size(CreoIconSize::Custom(logical_px(style.branch_icon_px)))
                                .color(to_hsla(theme.text_tertiary)),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(logical_px(10.0))
                        .line_height(logical_px(13.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .truncate()
                        .child(SharedString::from(git_parts.join(" · "))),
                ),
        );
    }

    if let Some(line) = status {
        if has_meta {
            row = row.child(ground_separator(theme));
        }
        if let Some(now) = line.now.as_ref() {
            row = row
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(logical_px(10.0))
                        .line_height(logical_px(13.0))
                        .text_color(to_rgba(theme.text_secondary))
                        .truncate()
                        .child(SharedString::from(now.clone())),
                )
                .child(ground_separator(theme));
        }
        row = row.children(lane_status_tail(line, theme));
    }

    Some(row.into_any_element())
}

pub(crate) fn lane_progress_phase(lane: &LaneInfo) -> Option<&str> {
    let reg = lane.sessions.as_ref()?;
    let focused = reg
        .sessions
        .iter()
        .find(|s| s.key == reg.focused)
        .or_else(|| reg.sessions.first())?;
    focused.progress.as_ref().map(|p| p.phase.as_str())
}

/// 状態語の文字色の段（地トーンの中で控えめに色を差す）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneStatusTone {
    Neutral,
    Warning,
    Success,
}

/// lane の状態語。PresenceDot の色だけでは意味が伝わらないので、文字でも出す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaneStatusLabel {
    pub(crate) text: &'static str,
    pub(crate) tone: LaneStatusTone,
}

impl LaneStatusLabel {
    const fn new(text: &'static str, tone: LaneStatusTone) -> Self {
        Self { text, tone }
    }
}

/// lane の状態語を一貫して導出する（calculation）。
///
/// 優先順: 人の手が要る（awaiting / stuck / asking）→ いま動いている（working）→
/// 出荷済み（ready）→ 止まっている（stopped）→ idle。flow_state は daemon の
/// `FlowState`（snake_case）で、lead は常に `None` なので session の phase と稼働状態で補う。
pub(crate) fn lane_status_label(lane: &LaneInfo, awaiting_input: bool) -> LaneStatusLabel {
    use LaneStatusTone::{Neutral, Success, Warning};
    let flow = lane.flow_state.as_deref().unwrap_or("");
    let phase = lane_progress_phase(lane);
    if awaiting_input || flow == "awaiting_user" || phase == Some("requesting") {
        return LaneStatusLabel::new("awaiting", Warning);
    }
    match flow {
        "stuck" => return LaneStatusLabel::new("stuck", Warning),
        "blocked" => return LaneStatusLabel::new("blocked", Warning),
        "hitl_pending" => return LaneStatusLabel::new("asking", Warning),
        _ => {}
    }
    if is_lane_working(lane) {
        return LaneStatusLabel::new("working", Neutral);
    }
    if matches!(flow, "completed" | "complete" | "ready") {
        return LaneStatusLabel::new("ready", Success);
    }
    let process_alive = lane.pid.is_some() || lane.state == "running";
    if phase == Some("stopped") || !process_alive {
        return LaneStatusLabel::new("stopped", Neutral);
    }
    LaneStatusLabel::new("idle", Neutral)
}

/// 左サイドバーの lane 行のタイトル（calculation）。lead を示す印は付けず lane 名だけを出す
/// （lead かどうかは木の位置（project 直下）と太字の lane 名で分かる）。
pub(crate) fn lane_title_label(lane_name: &str) -> String {
    lane_name.to_string()
}

/// 地ワンライナー（now ─ 状態語 ─ Board 未読）の中身（data）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneStatusLine {
    pub(crate) now: Option<String>,
    pub(crate) status: LaneStatusLabel,
    pub(crate) board_unread: Option<u32>,
}

/// 地ワンライナーを組み立てる（calculation）。`compact`（非選択の Flat 行）では
/// 動いている時だけ now を出し、止まった lane の古い now で行を埋めない。
pub(crate) fn build_lane_status_line(
    status: LaneStatusLabel,
    now: Option<String>,
    canvas_unread: u32,
    compact: bool,
) -> LaneStatusLine {
    let now = now
        .filter(|s| !s.trim().is_empty())
        .filter(|_| !compact || status.text == "working");
    LaneStatusLine {
        now,
        status,
        board_unread: (canvas_unread > 0).then_some(canvas_unread),
    }
}

pub(crate) fn lane_now_text(state: &SidebarState, lane: &LaneInfo) -> Option<String> {
    if let Some(reg) = lane.sessions.as_ref() {
        let focused = reg
            .sessions
            .iter()
            .find(|s| s.key == reg.focused)
            .or_else(|| reg.sessions.first());
        if let Some(now) = focused
            .and_then(|s| s.progress.as_ref())
            .and_then(|p| p.now.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            return Some(now.to_string());
        }
        if let Some(s) = focused {
            let key = format!("{}#{}", lane.address.key(), s.key);
            if let Some(title) = state.session_titles.get(&key) {
                return Some(title.clone());
            }
        }
    }
    lane.sub_status
        .as_ref()
        .map(|s| s.last_commit.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

fn open_add_sub_form(
    shell: &mut VpShell,
    repo_path: String,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) {
    if shell.lanes_panel.add_sub_repo.as_deref() == Some(repo_path.as_str()) {
        shell.lanes_panel.add_sub_repo = None;
        shell.lanes_panel.add_sub_error = None;
        shell.lanes_panel.add_sub_pending = false;
        cx.notify();
        return;
    }
    shell.lanes_panel.add_sub_repo = Some(repo_path.clone());
    shell.lanes_panel.add_sub_error = None;
    shell.lanes_panel.add_sub_pending = false;
    shell.lanes_panel.add_sub_agent.clear();
    shell
        .lanes_panel
        .add_sub_slug
        .update(cx, |input, cx| input.set_text("", window, cx));
    shell
        .lanes_panel
        .add_sub_branch
        .update(cx, |input, cx| input.set_text("", window, cx));
    let fetch_agents = serde_json::json!({ "t": "agents:fetch", "path": repo_path }).to_string();
    shell.send_sidebar_ipc(&fetch_agents);
    cx.notify();
}

fn submit_add_sub(shell: &mut VpShell, _window: &mut Window, cx: &mut Context<VpShell>) {
    if shell.lanes_panel.add_sub_pending {
        return;
    }
    let Some(repo_path) = shell.lanes_panel.add_sub_repo.clone() else {
        return;
    };
    let slug = shell.lanes_panel.add_sub_slug.read(cx).text().to_string();
    let branch = shell.lanes_panel.add_sub_branch.read(cx).text().to_string();
    let agent = shell.lanes_panel.add_sub_agent.clone();
    let Some(payload) = build_add_sub_payload(&repo_path, &slug, &branch, &agent) else {
        shell.lanes_panel.add_sub_error = Some("sub-lane 名を入力してください".into());
        cx.notify();
        return;
    };
    shell.lanes_panel.add_sub_pending = true;
    shell.lanes_panel.add_sub_error = None;
    shell.send_sidebar_ipc(&payload);
    cx.notify();
}

fn toggle_wire_inbox(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    cx: &mut Context<VpShell>,
) {
    let key = (repo_path.clone(), address.clone());
    if shell.lanes_panel.open_wire_lane.as_ref() == Some(&key) {
        shell.lanes_panel.open_wire_lane = None;
        cx.notify();
        return;
    }
    shell.lanes_panel.open_wire_lane = Some(key);
    fetch_wire_inbox(shell, repo_path, address, cx);
}

fn fetch_wire_inbox(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    cx: &mut Context<VpShell>,
) {
    if shell.lanes_panel.wire_loading.contains(&address) {
        return;
    }
    shell.lanes_panel.wire_loading.insert(address.clone());
    let msg = serde_json::json!({
        "t": "wire:fetch",
        "path": repo_path,
        "address": address,
    })
    .to_string();
    shell.send_sidebar_ipc(&msg);
    cx.notify();
}

fn ack_wire_message(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    message_id: String,
    cx: &mut Context<VpShell>,
) {
    if message_id.trim().is_empty() || shell.lanes_panel.wire_loading.contains(&address) {
        return;
    }
    shell.lanes_panel.wire_loading.insert(address.clone());
    let msg = serde_json::json!({
        "t": "wire:ack",
        "path": repo_path,
        "address": address,
        "message_id": message_id,
    })
    .to_string();
    shell.send_sidebar_ipc(&msg);
    cx.notify();
}

fn toggle_local_urls(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    cx: &mut Context<VpShell>,
) {
    let key = (repo_path.clone(), address.clone());
    if shell.lanes_panel.open_links_lane.as_ref() == Some(&key) {
        shell.lanes_panel.open_links_lane = None;
        cx.notify();
        return;
    }
    shell.lanes_panel.open_links_lane = Some(key);
    load_local_urls(shell, repo_path, address, cx);
}

fn drain_sync_local_urls_result(shell: &mut VpShell) {
    if let Some(res) = shell.ui.last_local_urls.clone() {
        let follow_ups = shell.lanes_panel.on_local_urls_result(&res);
        for ipc in follow_ups {
            shell.send_sidebar_ipc(&ipc);
        }
    }
}

fn load_local_urls(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    cx: &mut Context<VpShell>,
) {
    let lane_key = (repo_path.clone(), address.clone());
    if shell.lanes_panel.local_url_loading.contains(&lane_key) {
        return;
    }
    let gen_entry = shell
        .lanes_panel
        .local_url_load_gen
        .entry(lane_key.clone())
        .or_insert(0);
    *gen_entry = gen_entry.wrapping_add(1);
    let load_gen = *gen_entry;
    let req = shell
        .lanes_panel
        .alloc_local_url_req(LocalUrlReqMeta::Load {
            repo_path: repo_path.clone(),
            address: address.clone(),
            load_gen,
        });
    shell.lanes_panel.local_url_loading.insert(lane_key);
    let msg = serde_json::json!({
        "t": "local_urls:request",
        "req": req,
        "path": repo_path,
        "address": address,
        "payload": { "action": "load" },
    })
    .to_string();
    shell.send_sidebar_ipc(&msg);
    drain_sync_local_urls_result(shell);
    cx.notify();
}

fn open_local_url_entry(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    entry_id: String,
    cx: &mut Context<VpShell>,
) {
    let req = shell
        .lanes_panel
        .alloc_local_url_req(LocalUrlReqMeta::Open {
            repo_path: repo_path.clone(),
            address: address.clone(),
        });
    let msg = serde_json::json!({
        "t": "local_urls:request",
        "req": req,
        "path": repo_path,
        "address": address,
        "payload": { "action": "open", "id": entry_id },
    })
    .to_string();
    shell.send_sidebar_ipc(&msg);
    drain_sync_local_urls_result(shell);
    cx.notify();
}

fn schedule_optimistic_timeout_notify(cx: &mut Context<VpShell>) {
    cx.spawn(async move |this, cx| {
        cx.background_executor()
            .timer(OPTIMISTIC_TRANSITION_TIMEOUT + Duration::from_millis(50))
            .await;
        let _ = this.update(cx, |_shell, cx| cx.notify());
    })
    .detach();
}

/// Build the IPC messages for resuming a repo from the `PAUSED` shelf.
///
/// Always sends a single `process:restart` without a concurrent `process:toggle { expanded: true }`,
/// preventing a parallel `spawn_sp_start` task from racing against `restart_process`
/// (`stop_process` + `start_process`) in `handle_sidebar_ipc`.
pub(crate) fn build_resume_repo_ipc_messages(
    repo_path: &str,
    _live_state: Option<&str>,
) -> Vec<String> {
    vec![
        serde_json::json!({
            "t": "process:restart",
            "path": repo_path,
        })
        .to_string(),
    ]
}

fn resume_repo_and_focus(shell: &mut VpShell, repo_path: String, cx: &mut Context<VpShell>) {
    let live_state = shell
        .ui
        .sidebar_state
        .processes
        .iter()
        .find(|p| p.path == repo_path)
        .and_then(|p| p.state.clone());

    shell.lanes_panel.clear_confirmations();
    let _ = shell
        .lanes_panel
        .spatial
        .borrow_mut()
        .mark_resuming_with_state(&repo_path, true, live_state.as_deref(), Instant::now());

    for msg in build_resume_repo_ipc_messages(&repo_path, live_state.as_deref()) {
        shell.send_sidebar_ipc(&msg);
    }

    schedule_optimistic_timeout_notify(cx);
    cx.notify();
}

fn resume_repo_background(shell: &mut VpShell, repo_path: String, cx: &mut Context<VpShell>) {
    let live_state = shell
        .ui
        .sidebar_state
        .processes
        .iter()
        .find(|p| p.path == repo_path)
        .and_then(|p| p.state.clone());

    shell.lanes_panel.clear_confirmations();
    let _ = shell
        .lanes_panel
        .spatial
        .borrow_mut()
        .mark_resuming_with_state(&repo_path, false, live_state.as_deref(), Instant::now());

    for msg in build_resume_repo_ipc_messages(&repo_path, live_state.as_deref()) {
        shell.send_sidebar_ipc(&msg);
    }
    schedule_optimistic_timeout_notify(cx);
    cx.notify();
}

fn pause_repo(shell: &mut VpShell, repo_path: String, cx: &mut Context<VpShell>) {
    let was_focus_or_active = is_repo_currently_focused_or_active(
        &shell.ui.sidebar_state,
        &shell.lanes_panel.spatial.borrow(),
        &repo_path,
    );
    shell.lanes_panel.clear_confirmations();
    if shell.lanes_panel.add_sub_repo.as_deref() == Some(repo_path.as_str()) {
        shell.lanes_panel.add_sub_repo = None;
        shell.lanes_panel.add_sub_error = None;
        shell.lanes_panel.add_sub_pending = false;
    }

    shell
        .lanes_panel
        .spatial
        .borrow_mut()
        .mark_pausing(&repo_path, Instant::now());

    if was_focus_or_active {
        let next_target = next_focus_lane_after_pause(
            &shell.ui.sidebar_state,
            &shell.lanes_panel.spatial.borrow(),
            &repo_path,
        );
        if let Some((next_repo, next_addr)) = next_target {
            shell.select_lane(next_repo, next_addr, cx);
        }
    }

    let stop_msg = serde_json::json!({
        "t": "process:stop",
        "path": repo_path,
    })
    .to_string();
    shell.send_sidebar_ipc(&stop_msg);
    schedule_optimistic_timeout_notify(cx);
    cx.notify();
}

/// アクティブ Repo のツリーカードの、右端・下端の内側余白。
const FOCUS_CARD_PAD_END_PX: f32 = 6.0;

/// スクロールリストで、稼働 Repo の item より前に置く item の数（`CURRENT` 見出し）。
const CURRENT_LIST_LEADING_ITEMS: usize = 1;

/// アクティブ Repo のツリーカード（スクロールリストの `item_idx` 番目）を、Lside の上端から
/// [`FOCUS_SCROLL_MARGIN_PX`] の位置へ滑らかに運ぶ。
///
/// - render の時点ではまだ新しい layout が無いので、1 コマ（16ms）待ってから bounds を測る。
///   測れなければ数コマ計り直し、それでも無ければ `scroll_to_item` に任せる
/// - カードが既にビューポートに完全に収まっていれば動かさない
/// - reduced motion では即座に `set_offset`、通常は cubic ease-out で約 220ms
/// - 補間中も毎コマ bounds を測り直して目標を追い直す（カードの reveal transition が
///   相対位置でずらしている間に測った分のずれを吸収する）
/// - 新しい要求が来たら `scroll_anim_gen` が進み、古いタスクは次のコマで止まる。
///   ユーザーがホイールで動かした場合も止めて、操作を上書きしない
fn schedule_focus_scroll(
    shell: &VpShell,
    item_idx: usize,
    reduced_motion: bool,
    cx: &mut Context<VpShell>,
) {
    let anim_gen = shell.lanes_panel.spatial.borrow_mut().begin_scroll_anim();
    let handle = shell.lanes_scroll.clone();
    cx.spawn(async move |this, cx| {
        let is_current = |shell: &VpShell| {
            shell
                .lanes_panel
                .spatial
                .borrow()
                .is_scroll_anim_current(anim_gen)
        };
        let aim_at = |aim: ScrollAim| -> Option<f32> {
            let item = handle.bounds_for_item(item_idx)?;
            let viewport = handle.bounds();
            focus_scroll_target(
                aim,
                (item.top() - viewport.top()).as_f32(),
                item.size.height.as_f32(),
                viewport.size.height.as_f32(),
                handle.offset().y.as_f32(),
                handle.max_offset().y.as_f32(),
                FOCUS_SCROLL_MARGIN_PX,
            )
        };

        // 1. 新しい layout の bounds を測る（測れるまで数コマ待つ）
        let mut start: Option<(f32, f32)> = None;
        for _ in 0..FOCUS_SCROLL_MEASURE_RETRIES {
            cx.background_executor().timer(FOCUS_SCROLL_FRAME).await;
            let Ok(still_current) = this.update(cx, |shell, _cx| is_current(shell)) else {
                return;
            };
            if !still_current {
                return;
            }
            if handle.bounds_for_item(item_idx).is_some() {
                match aim_at(ScrollAim::Start) {
                    Some(to) => start = Some((handle.offset().y.as_f32(), to)),
                    None => return,
                }
                break;
            }
        }
        let Some((from, mut to)) = start else {
            // bounds が取れないまま → GPUI の最小スクロールに任せる
            handle.scroll_to_item(item_idx);
            let _ = this.update(cx, |_shell, cx| cx.notify());
            return;
        };

        // 2. 補間（reduced motion は 1 回で目標へ）
        let started = Instant::now();
        let mut last_set = from;
        loop {
            let step = this.update(cx, |shell, cx| {
                if !is_current(shell)
                    || user_scrolled_during_anim(last_set, handle.offset().y.as_f32())
                {
                    return None;
                }
                if let Some(retarget) = aim_at(ScrollAim::Retarget) {
                    to = retarget;
                }
                let (y, done) = if reduced_motion {
                    (to, true)
                } else {
                    scroll_anim_offset(from, to, started.elapsed(), FOCUS_SCROLL_DURATION)
                };
                handle.set_offset(gpui::point(gpui::px(0.0), gpui::px(y)));
                cx.notify();
                Some((y, done))
            });
            let Ok(Some((y, done))) = step else {
                return;
            };
            if done {
                return;
            }
            last_set = y;
            cx.background_executor().timer(FOCUS_SCROLL_FRAME).await;
        }
    })
    .detach();
}

fn micro_icon_btn(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    icon: CreoIconName,
    danger: bool,
    disabled: bool,
    theme: &creo_ui_gpui::CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let fg = if danger {
        to_hsla(theme.semantic_error)
    } else {
        to_hsla(theme.text_secondary)
    };
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let mut el = div()
        .id(id.into())
        .role(Role::Button)
        .aria_label(label.into())
        .flex_shrink_0()
        .w(logical_px(22.0))
        .h(logical_px(22.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .child(CreoIcon::new(icon).size(CreoIconSize::Xs).color(fg));
    if disabled {
        el = el.opacity(0.35);
    } else {
        el = el.cursor_pointer().hover(move |s| s.bg(hover_bg));
    }
    el
}

/// Ground-toned micro icon button (`opacity(0.42)` at rest, `opacity(1.0)` + emphasis on hover)
/// so secondary controls like `⏸` Pause recede into the Ground until hovered.
fn micro_ground_icon_btn(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    icon: CreoIconName,
    disabled: bool,
    theme: &creo_ui_gpui::CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let fg = to_hsla(theme.text_tertiary);
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let mut el = div()
        .id(id.into())
        .role(Role::Button)
        .aria_label(label.into())
        .flex_shrink_0()
        .w(logical_px(19.0))
        .h(logical_px(19.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .child(CreoIcon::new(icon).size(CreoIconSize::Xs).color(fg));
    if disabled {
        el = el.opacity(0.22);
    } else {
        el = el
            .opacity(0.42)
            .cursor_pointer()
            .hover(move |s| s.opacity(1.0).bg(hover_bg));
    }
    el
}

fn pin_shortcut_hint(number: usize) -> String {
    #[cfg(target_os = "macos")]
    {
        format!("⌘{number}")
    }
    #[cfg(not(target_os = "macos"))]
    {
        format!("Ctrl+{number}")
    }
}

fn render_pin_deck_cell(
    shell: &VpShell,
    pins: &PinSettings,
    slot: usize,
    has_assignable: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let number = slot + 1;
    let target = pins.slots.get(slot).and_then(Option::as_ref);
    let slot_state = inspect_pin_deck_slot(
        &shell.ui.sidebar_state,
        &shell.ui.wire_unread_counts,
        target,
    );
    let pin_hex = pins
        .colors
        .get(slot)
        .map(String::as_str)
        .unwrap_or("#3b82f6");
    let pin_solid = parse_hex_rgba(pin_hex, 1.0);
    let pin_tint = parse_hex_rgba(pin_hex, 0.18);
    let pin_border = parse_hex_rgba(pin_hex, 0.55);
    let pin_dim = parse_hex_rgba(pin_hex, 0.28);
    let hover_bg = to_rgba(theme.surface_bg_emphasis);

    match target {
        Some(target) => {
            let is_offline = slot_state.status == PinDeckSlotStatus::Offline;
            let is_active = slot_state.is_active;
            let (lane_label, repo_label) = pin_display_parts(&shell.ui.sidebar_state, target);
            let aria_label_text = pin_display_label(&shell.ui.sidebar_state, target);
            let shortcut = pin_shortcut_hint(number);

            let cell_bg = if is_active {
                pin_tint
            } else {
                to_rgba(theme.surface_surface)
            };
            let cell_border = if is_active {
                pin_border
            } else {
                to_rgba(theme.surface_border_subtle)
            };

            let mut top_row = div()
                .w_full()
                .min_w_0()
                .pr(logical_px(13.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(logical_px(2.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(logical_px(8.5))
                        .line_height(logical_px(12.0))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(if is_active {
                            pin_solid
                        } else {
                            to_rgba(theme.text_tertiary)
                        })
                        .child(SharedString::from(format!("#{number}"))),
                );

            if !is_offline && (slot_state.needs_you || slot_state.working) {
                let dot_color = if slot_state.needs_you {
                    to_rgba(theme.semantic_error)
                } else {
                    to_rgba(theme.semantic_info)
                };
                top_row = top_row.child(
                    div()
                        .w(logical_px(4.5))
                        .h(logical_px(4.5))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(dot_color),
                );
            }

            top_row = top_row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(logical_px(10.0))
                    .line_height(logical_px(12.5))
                    .font_weight(if is_active {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::MEDIUM
                    })
                    .text_color(to_rgba(if is_offline {
                        theme.text_tertiary
                    } else {
                        theme.text_primary
                    }))
                    .truncate()
                    .child(SharedString::from(lane_label)),
            );

            let mut jump_btn = div()
                .id(SharedString::from(format!("pin-deck-slot-{number}")))
                .role(Role::Button)
                .aria_label(SharedString::from(if is_offline {
                    format!("Pin #{number}: {aria_label_text} (offline)")
                } else {
                    format!("Pin #{number}: {aria_label_text} ({shortcut})")
                }))
                .flex_1()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .pl(logical_px(4.0))
                .py(logical_px(2.0))
                .flex()
                .flex_col()
                .justify_center()
                .gap(logical_px(1.0))
                .child(top_row);

            if let Some(repo) = repo_label {
                jump_btn = jump_btn.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pr(logical_px(2.0))
                        .text_size(logical_px(8.5))
                        .line_height(logical_px(10.5))
                        .font_weight(gpui::FontWeight::NORMAL)
                        .text_color(to_rgba(theme.text_tertiary))
                        .truncate()
                        .child(SharedString::from(repo)),
                );
            }

            if !is_offline {
                jump_btn = jump_btn
                    .cursor_pointer()
                    .hover(move |s| if is_active { s } else { s.bg(hover_bg) })
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell
                            .lanes_panel
                            .spatial
                            .borrow_mut()
                            .cancel_pending_focus();
                        shell.select_pin_by_number(number, cx);
                    }));
            }

            let clear_btn = div()
                .id(SharedString::from(format!("pin-deck-clear-{number}")))
                .role(Role::Button)
                .aria_label(SharedString::from(format!("Unpin #{number}")))
                .absolute()
                .top(logical_px(2.0))
                .right(logical_px(2.0))
                .w(logical_px(12.0))
                .h(logical_px(12.0))
                .rounded(logical_px(2.0))
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(logical_px(8.5))
                .line_height(logical_px(10.0))
                .text_color(to_rgba(theme.text_tertiary))
                .hover(move |s| s.bg(hover_bg).text_color(to_rgba(theme.text_primary)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    shell.set_midi_pin(slot, None, cx);
                }))
                .child("✕");

            let mut cell = div()
                .relative()
                .flex_1()
                .min_w_0()
                .h(logical_px(36.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .overflow_hidden()
                .bg(cell_bg)
                .border_1()
                .border_color(cell_border)
                .flex()
                .flex_col()
                .child(jump_btn)
                .child(
                    div()
                        .w_full()
                        .h(logical_px(2.0))
                        .flex_shrink_0()
                        .bg(if is_offline { pin_dim } else { pin_solid }),
                )
                .child(clear_btn);
            if is_offline {
                cell = cell.opacity(0.45);
            }
            cell.into_any_element()
        }
        None => {
            let mut empty_btn = div()
                .id(SharedString::from(format!("pin-deck-empty-{number}")))
                .role(Role::Button)
                .aria_label(SharedString::from(format!(
                    "Assign active lane to Pin #{number}"
                )))
                .flex_1()
                .w_full()
                .min_w_0()
                .px(logical_px(4.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_size(logical_px(10.0))
                        .line_height(logical_px(12.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .truncate()
                        .child(SharedString::from(format!("#{number} +"))),
                );
            if has_assignable {
                empty_btn = empty_btn
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.assign_active_lane_to_pin(number, cx);
                    }));
            } else {
                empty_btn = empty_btn.opacity(0.45);
            }

            div()
                .flex_1()
                .min_w_0()
                .h(logical_px(36.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .overflow_hidden()
                .bg(to_rgba(theme.surface_surface).alpha(0.0))
                .border_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .flex()
                .flex_col()
                .child(empty_btn)
                .child(
                    div()
                        .w_full()
                        .h(logical_px(2.0))
                        .flex_shrink_0()
                        .bg(pin_dim),
                )
                .into_any_element()
        }
    }
}

fn render_pin_deck(shell: &VpShell, pins: &PinSettings, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let has_assignable = resolve_assignable_lane(shell).is_some();

    let row1 = div()
        .w_full()
        .flex()
        .flex_row()
        .gap(logical_px(4.0))
        .children((0..4).map(|slot| render_pin_deck_cell(shell, pins, slot, has_assignable, cx)));
    let row2 = div()
        .w_full()
        .flex()
        .flex_row()
        .gap(logical_px(4.0))
        .children(
            (4..PIN_SLOT_COUNT)
                .map(|slot| render_pin_deck_cell(shell, pins, slot, has_assignable, cx)),
        );

    div()
        .id("lanes-pin-deck")
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(4.0))
        .child(row1)
        .child(row2)
        .into_any_element()
}

fn render_lane_pin_action(
    pins: &PinSettings,
    first_free_pin: Option<usize>,
    is_running: bool,
    lane_uid: &str,
    repo_path: &str,
    addr: &str,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let theme = cx.creo_theme();
    match pin_number_of_target(pins, repo_path, addr) {
        Some(num) => {
            let slot_idx = num - 1;
            let pin_hex = pins
                .colors
                .get(slot_idx)
                .map(String::as_str)
                .unwrap_or("#3b82f6");
            let badge_border = parse_hex_rgba(pin_hex, 0.85);
            let badge_bg = parse_hex_rgba(pin_hex, 0.16);
            let badge_hover_bg = parse_hex_rgba(pin_hex, 0.28);
            let shortcut = pin_shortcut_hint(num);
            Some(
                div()
                    .id(SharedString::from(format!("lane-pin-badge-{lane_uid}")))
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!("Unpin #{num} ({shortcut})")))
                    .flex_shrink_0()
                    .h(logical_px(18.0))
                    .px(logical_px(5.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(badge_bg)
                    .border_1()
                    .border_color(badge_border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(badge_hover_bg))
                    .text_size(logical_px(10.0))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(to_rgba(theme.text_primary))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        cx.stop_propagation();
                        shell.set_midi_pin(slot_idx, None, cx);
                    }))
                    .child(SharedString::from(format!("#{num}")))
                    .into_any_element(),
            )
        }
        None if is_running => first_free_pin.map(|free_slot| {
            let pin_repo = repo_path.to_string();
            let pin_addr = addr.to_string();
            micro_ground_icon_btn(
                format!("lane-pin-add-{lane_uid}"),
                format!("Pin to #{}", free_slot + 1),
                CreoIconName::PushPin,
                false,
                &theme,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                shell.pin_lane_to_first_free_slot(
                    PinLaneTarget {
                        path: pin_repo.clone(),
                        address: pin_addr.clone(),
                    },
                    cx,
                );
            }))
            .into_any_element()
        }),
        None => None,
    }
}

fn render_focus_add_sub_form(
    shell: &VpShell,
    repo_path: &str,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let agent_names: Vec<String> = shell
        .ui
        .last_agents_by_repo
        .get(repo_path)
        .filter(|v| !v.is_empty())
        .map(|list| list.iter().map(|a| a.name.clone()).collect())
        .unwrap_or_else(|| FALLBACK_AGENTS.iter().map(|s| (*s).to_string()).collect());
    let mut agent_options = Vec::with_capacity(agent_names.len() + 1);
    agent_options.push("(既定)".to_string());
    agent_options.extend(agent_names.iter().cloned());
    let selected_agent_idx = if shell.lanes_panel.add_sub_agent.is_empty() {
        0
    } else {
        agent_names
            .iter()
            .position(|a| a == &shell.lanes_panel.add_sub_agent)
            .map_or(0, |i| i + 1)
    };
    let options_for_cb = agent_names.clone();
    let pending = shell.lanes_panel.add_sub_pending;

    let mut form_card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| {
            d.w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_secondary))
                .child("Sub-lane を作成"),
        )
        .child(shell.lanes_panel.add_sub_slug.clone())
        .child(shell.lanes_panel.add_sub_branch.clone())
        .child(
            CreoSelect::new(
                SharedString::from(format!("add-sub-agent-{repo_path}")),
                agent_options,
                selected_agent_idx,
            )
            .label("Agent")
            .disabled(pending)
            .on_select(cx.listener(move |shell, idx: &usize, _win, cx| {
                shell.lanes_panel.add_sub_agent = if *idx == 0 {
                    String::new()
                } else {
                    options_for_cb
                        .get(idx.saturating_sub(1))
                        .cloned()
                        .unwrap_or_default()
                };
                cx.notify();
            })),
        );

    if let Some(err) = shell.lanes_panel.add_sub_error.as_deref() {
        form_card = form_card.child(
            CreoPill::new(SharedString::from(err.to_string()))
                .variant(CreoPillVariant::Error)
                .size(CreoPillSize::S),
        );
    }

    form_card
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoButton::new(
                        SharedString::from(format!("add-sub-cancel-{repo_path}")),
                        "キャンセル",
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .disabled(pending)
                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                        shell.lanes_panel.add_sub_repo = None;
                        shell.lanes_panel.add_sub_error = None;
                        cx.notify();
                    })),
                )
                .child(
                    CreoButton::new(
                        SharedString::from(format!("add-sub-submit-{repo_path}")),
                        if pending { "作成中…" } else { "作成" },
                    )
                    .variant(CreoButtonVariant::Primary)
                    .size(CreoButtonSize::S)
                    .disabled(pending)
                    .on_click(cx.listener(|shell, _ev, window, cx| {
                        submit_add_sub(shell, window, cx);
                    })),
                ),
        )
        .into_any_element()
}

struct FocusLaneRenderOpts<'a> {
    repo_path: &'a str,
    is_running: bool,
    role: FocusLaneRole,
    lane_uid: String,
    tuning: AmbientTuning,
}

fn render_focus_lane_item(
    shell: &VpShell,
    lane: &LaneInfo,
    opts: FocusLaneRenderOpts<'_>,
    pins: &PinSettings,
    first_free_pin: Option<usize>,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let active_addr = if shell.ui.sidebar_state.devices_active {
        None
    } else {
        shell.ui.sidebar_state.active_lane_address.as_deref()
    };
    let repo_path = opts.repo_path.to_string();
    let addr = lane.address.key();
    let lane_uid = opts.lane_uid;
    let lane_scope_key = (repo_path.clone(), addr.clone());
    let is_active = active_addr == Some(addr.as_str());
    let is_sub = is_sub_lane(lane);
    let is_lead = matches!(opts.role, FocusLaneRole::Lead { .. });
    let (has_subs, tree_expanded) = match opts.role {
        FocusLaneRole::Lead {
            has_subs,
            tree_expanded,
        } => (has_subs, tree_expanded),
        FocusLaneRole::Sub { .. } | FocusLaneRole::OrphanSub { .. } => (false, true),
    };
    let awaiting = shell
        .ui
        .sidebar_state
        .awaiting_input
        .get(&addr)
        .copied()
        .unwrap_or(false);
    let canvas_unread = shell
        .ui
        .sidebar_state
        .canvas_unread
        .get(&addr)
        .copied()
        .unwrap_or(0);
    let wire_unread = shell.ui.wire_unread_counts.get(&addr).copied().unwrap_or(0);
    let now_line = lane_now_text(&shell.ui.sidebar_state, lane);
    let wire_open = shell.lanes_panel.open_wire_lane.as_ref() == Some(&lane_scope_key);
    let links_open = shell.lanes_panel.open_links_lane.as_ref() == Some(&lane_scope_key);
    let confirming_lane_del =
        shell.lanes_panel.confirm_delete_lane.as_ref() == Some(&lane_scope_key);

    let row_bg = if is_active {
        to_rgba(theme.brand_primary_subtle)
    } else {
        to_rgba(theme.surface_surface).alpha(0.0)
    };
    let row_border = if is_active {
        to_rgba(theme.brand_primary)
    } else {
        to_rgba(theme.surface_border).alpha(0.0)
    };
    let name_color = if is_active {
        readable_brand_text(&theme, theme.brand_primary_subtle)
    } else {
        to_rgba(theme.text_primary)
    };

    let title_label = lane_title_label(&lane.address.name);

    let status_line = build_lane_status_line(
        lane_status_label(lane, awaiting),
        now_line.filter(|_| metrics.show_now_line),
        canvas_unread,
        false,
    );

    let click_repo = repo_path.clone();
    let click_addr = addr.clone();

    // Title row: PresenceDot（第 2 段の幹はこの dot の中心の真下）+ ツリー開閉シェブロン + lane 名
    let dot_diameter = if is_lead {
        LEAD_DOT_DIAMETER_PX
    } else {
        SUB_DOT_DIAMETER_PX
    };
    let mut title_row = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            div().flex_shrink_0().child(
                PresenceDot::new(
                    SharedString::from(format!("lane-dot-{lane_uid}")),
                    lane_presence(lane, awaiting),
                )
                .diameter(dot_diameter),
            ),
        );

    if is_lead && has_subs {
        let toggle_tree_repo = repo_path.clone();
        let chevron = if tree_expanded {
            CreoIconName::ChevronDown
        } else {
            CreoIconName::ChevronRight
        };
        title_row = title_row.child(
            div()
                .id(SharedString::from(format!("focus-tree-toggle-{lane_uid}")))
                .role(Role::Button)
                .aria_label(if tree_expanded {
                    "Collapse sub-lanes"
                } else {
                    "Expand sub-lanes"
                })
                .flex_shrink_0()
                .w(logical_px(14.0))
                .h(logical_px(14.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .opacity(0.65)
                .hover(move |s| s.opacity(1.0).bg(to_rgba(theme.surface_bg_emphasis)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    shell
                        .lanes_panel
                        .spatial
                        .borrow_mut()
                        .toggle_focus_tree(&toggle_tree_repo);
                    cx.notify();
                }))
                .child(
                    CreoIcon::new(chevron)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_tertiary)),
                ),
        );
    }

    title_row = title_row.child(
        div()
            .flex_1()
            .min_w_0()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
            .line_height(logical_px(LANE_TITLE_LINE_PX))
            .font_weight(if is_active || is_lead {
                gpui::FontWeight::SEMIBOLD
            } else {
                gpui::FontWeight::MEDIUM
            })
            .text_color(name_color)
            .truncate()
            .child(SharedString::from(title_label)),
    );

    let mut left_select = div()
        .id(SharedString::from(format!("lane-row-{lane_uid}")))
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(logical_px(2.0))
        .cursor_pointer()
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell
                .lanes_panel
                .spatial
                .borrow_mut()
                .cancel_pending_focus();
            shell.select_lane(click_repo.clone(), click_addr.clone(), cx);
        }))
        .child(title_row);

    // 2 行目（今の動き）: now ─ 状態語 · ▣n を地トーンの 1 行に
    left_select = left_select.child(render_lane_status_line_row(&status_line, 14.0, &theme));

    if metrics.show_branch_meta
        && let Some(ground_meta) = render_lane_ground_meta_row(
            lane,
            &shell.ui.chat_models,
            GroundMetaStyle {
                indent_px: 14.0,
                agent_icon_px: 11.0,
                branch_icon_px: 10.5,
                include_git_counters: true,
            },
            None,
            &theme,
        )
    {
        left_select = left_select.child(ground_meta);
    }

    // Lane action buttons (Pin badge / Quick Pin, Wire inbox, LocalUrls, Restart, Delete sub)
    let pin_action_el = render_lane_pin_action(
        pins,
        first_free_pin,
        opts.is_running,
        &lane_uid,
        &repo_path,
        &addr,
        cx,
    );

    let wire_repo = repo_path.clone();
    let wire_addr = addr.clone();
    let wire_btn: AnyElement = if wire_unread > 0 {
        div()
            .id(SharedString::from(format!("lane-wire-btn-{lane_uid}")))
            .role(Role::Button)
            .aria_label(SharedString::from(format!(
                "Open wire inbox ({wire_unread} unread)"
            )))
            .flex_shrink_0()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                toggle_wire_inbox(shell, wire_repo.clone(), wire_addr.clone(), cx);
            }))
            .child(
                CreoPill::new(SharedString::from(format!("W{wire_unread}")))
                    .variant(CreoPillVariant::Brand)
                    .size(CreoPillSize::S),
            )
            .into_any_element()
    } else {
        micro_ground_icon_btn(
            format!("lane-wire-btn-{lane_uid}"),
            "Open wire inbox",
            CreoIconName::Chat,
            false,
            &theme,
        )
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            cx.stop_propagation();
            toggle_wire_inbox(shell, wire_repo.clone(), wire_addr.clone(), cx);
        }))
        .into_any_element()
    };

    let links_repo = repo_path.clone();
    let links_addr = addr.clone();
    let links_btn = micro_ground_icon_btn(
        format!("lane-links-btn-{lane_uid}"),
        "Toggle local URLs",
        CreoIconName::ExternalLink,
        false,
        &theme,
    )
    .on_mouse_down(MouseButton::Left, |_, _, cx| {
        cx.stop_propagation();
    })
    .on_click(cx.listener(move |shell, _ev, _win, cx| {
        cx.stop_propagation();
        toggle_local_urls(shell, links_repo.clone(), links_addr.clone(), cx);
    }));

    let restart_lane_repo = repo_path.clone();
    let restart_lane_addr = addr.clone();
    let restart_lane_btn = micro_ground_icon_btn(
        format!("lane-restart-btn-{lane_uid}"),
        "Restart lane",
        CreoIconName::Refresh,
        false,
        &theme,
    )
    .on_mouse_down(MouseButton::Left, |_, _, cx| {
        cx.stop_propagation();
    })
    .on_click(cx.listener(move |shell, _ev, _win, cx| {
        cx.stop_propagation();
        let msg = serde_json::json!({
            "t": "lane:restart",
            "path": restart_lane_repo,
            "address": restart_lane_addr,
        })
        .to_string();
        shell.send_sidebar_ipc(&msg);
        cx.notify();
    }));

    let lane_actions = if is_sub && confirming_lane_del {
        let del_repo = repo_path.clone();
        let del_addr = addr.clone();
        div()
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .flex_shrink_0()
            .child(
                CreoButton::new(
                    SharedString::from(format!("lane-del-ok-{lane_uid}")),
                    "削除",
                )
                .variant(CreoButtonVariant::Danger)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.lanes_panel.confirm_delete_lane = None;
                    let msg = serde_json::json!({
                        "t": "lane:delete",
                        "path": del_repo,
                        "address": del_addr,
                    })
                    .to_string();
                    shell.send_sidebar_ipc(&msg);
                    cx.notify();
                })),
            )
            .child(
                CreoButton::new(
                    SharedString::from(format!("lane-del-cancel-{lane_uid}")),
                    "戻す",
                )
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.lanes_panel.confirm_delete_lane = None;
                    cx.notify();
                })),
            )
    } else {
        let mut actions = div()
            .flex()
            .items_center()
            .gap(logical_px(1.0))
            .flex_shrink_0()
            .children(pin_action_el)
            .child(wire_btn)
            .child(links_btn)
            .child(restart_lane_btn);
        if is_sub {
            let del_key = lane_scope_key.clone();
            actions = actions.child(
                micro_ground_icon_btn(
                    format!("lane-del-btn-{lane_uid}"),
                    "Delete sub-lane",
                    CreoIconName::Trash,
                    false,
                    &theme,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    shell.lanes_panel.confirm_delete_lane = Some(del_key.clone());
                    cx.notify();
                })),
            );
        }
        actions
    };

    // At narrow sidebar widths (200px minimum), stack actions cleanly below the title row
    // so lane names and tree branches never get crushed or overlap.
    let compact_width = focus_row_is_compact(metrics.sidebar_width) || confirming_lane_del;
    let row_pl = if is_lead {
        LEAD_ROW_PAD_LEFT_PX
    } else {
        SUB_ROW_PAD_LEFT_PX
    };
    let row_pr = (metrics.card_padding * 0.5).clamp(3.0, 6.0);
    let row_py = lane_row_pad_y(metrics.card_padding);

    let lane_row = if compact_width {
        div()
            .w_full()
            .min_w_0()
            .pl(logical_px(row_pl))
            .pr(logical_px(row_pr))
            .py(logical_px(row_py))
            .rounded(logical_px(tokens::RADIUS_S))
            .bg(row_bg)
            .border_1()
            .border_color(row_border)
            .hover(move |s| {
                if is_active {
                    s
                } else {
                    s.bg(to_rgba(theme.surface_bg_emphasis))
                }
            })
            .flex()
            .flex_col()
            .gap(logical_px(2.0))
            .child(left_select)
            .child(div().w_full().flex().justify_end().child(lane_actions))
    } else {
        div()
            .w_full()
            .min_w_0()
            .pl(logical_px(row_pl))
            .pr(logical_px(row_pr))
            .py(logical_px(row_py))
            .rounded(logical_px(tokens::RADIUS_S))
            .bg(row_bg)
            .border_1()
            .border_color(row_border)
            .hover(move |s| {
                if is_active {
                    s
                } else {
                    s.bg(to_rgba(theme.surface_bg_emphasis))
                }
            })
            .flex()
            .items_start()
            .justify_between()
            .gap(logical_px(2.0))
            .child(left_select)
            .child(lane_actions)
    };

    // 3 段ネストツリーのガター（`project > ╰─ lead > ├─ sub-lane / ╰─ sub-lane`）。
    // 幾何は `focus_lane_guides`、描画は極細の canvas 線（稼働中の枝だけシングルスイープ）。
    let guides = focus_lane_guides(opts.role, lane_row_dot_center_y(metrics.card_padding));
    let working = is_lane_working(lane);
    let base_style = TreeGuideStyle::for_branch(&theme, opts.tuning, false, false, 0.0);
    let branch_style = TreeGuideStyle::for_branch(&theme, opts.tuning, is_active, working, 0.21);
    let row_guide_count = guides.row.len();
    let row_gutters: Vec<AnyElement> = guides
        .row
        .iter()
        .enumerate()
        .map(|(idx, guide)| {
            // 行へ枝を出す最後のガターだけ、枝をこの行の状態で描く（共有の幹は地トーンのまま）
            let styles = if idx + 1 == row_guide_count {
                TreeGuideStyles {
                    trunk: base_style,
                    branch: branch_style,
                }
            } else {
                TreeGuideStyles::uniform(base_style)
            };
            render_tree_gutter(*guide, styles)
        })
        .collect();

    let mut row_body = div().relative().flex_1().min_w_0();
    if !is_lead {
        row_body = row_body.py(logical_px(SUB_ROW_WRAP_PAD_Y_PX));
    }
    row_body = row_body.child(lane_row);
    if let Some(stub_top) = guides.child_stub_top {
        // `lead` の dot の真下から第 2 段の幹を下ろす（下のカードや sub-lane の幹へ繋がる）
        row_body = row_body.child(render_tree_stub_overlay(
            0.0,
            TREE_L2_TRUNK_X,
            stub_top,
            TreeGuideStyle::for_branch(&theme, opts.tuning, false, working, 0.43),
        ));
    }

    let mut block = div().w_full().min_w_0().flex().flex_col().child(
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .items_stretch()
            .children(row_gutters)
            .child(row_body),
    );

    let mut inline_cards: Vec<AnyElement> = Vec::new();
    if wire_open {
        inline_cards.push(render_inline_wire_inbox(
            shell, &lane_uid, &repo_path, &addr, cx,
        ));
    }
    if links_open {
        inline_cards.push(render_inline_local_urls(
            shell, &lane_uid, &repo_path, &addr, cx,
        ));
    }
    for card in inline_cards {
        let card_gutters: Vec<AnyElement> = guides
            .cards
            .iter()
            .map(|guide| render_tree_gutter(*guide, TreeGuideStyles::uniform(base_style)))
            .collect();
        block = block.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_stretch()
                .children(card_gutters)
                .child(div().flex_1().min_w_0().py(logical_px(2.0)).child(card)),
        );
    }

    block.into_any_element()
}

struct FocusCardRenderOpts<'a> {
    focus_gen: u64,
    tree_expanded: bool,
    pins: &'a PinSettings,
    first_free_pin: Option<usize>,
    metrics: EditorMetrics,
    reduced_motion: bool,
}

fn render_focus_repo_card(
    shell: &VpShell,
    focus: &FocusRepoView,
    opts: FocusCardRenderOpts<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let FocusCardRenderOpts {
        focus_gen,
        tree_expanded,
        pins,
        first_free_pin,
        metrics,
        reduced_motion,
    } = opts;
    let theme = cx.creo_theme();
    let repo = &focus.repo;
    let repo_path = repo.path.clone();
    let is_running = repo.state.as_deref() == Some("running");
    let stalled = shell
        .ui
        .sidebar_state
        .lane_sub_state
        .get(&repo.path)
        .is_some_and(|s| s == "stalled");
    let confirming_delete =
        shell.lanes_panel.confirm_delete_repo.as_deref() == Some(repo.path.as_str());
    let total_lanes = usize::from(focus.root_lane.is_some()) + focus.sub_lanes.len();
    let dot_state = if focus.is_resuming {
        PresenceState::Reconnecting
    } else {
        repo_presence(repo.state.as_deref())
    };

    // Ground repo header: dot + repo.name + count on left; ground-toned ⏸ / + / ↻ / 🗑 on right。
    // ラベル行の高さを固定し、dot が常に縦中央（第 1 段の幹の生え際の基準）に来るようにする。
    let repo_label = div()
        .flex_1()
        .min_w_0()
        .h(logical_px(PROJECT_HEADER_ROW_PX))
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div().flex_shrink_0().child(
                PresenceDot::new(
                    SharedString::from(format!("focus-repo-dot-{}", repo.path)),
                    dot_state,
                )
                .diameter(PROJECT_DOT_DIAMETER_PX),
            ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .line_height(logical_px(14.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(SharedString::from(repo.name.clone())),
        )
        .child(if stalled {
            CreoPill::new("stalled")
                .variant(CreoPillVariant::Warning)
                .size(CreoPillSize::S)
                .into_any_element()
        } else {
            div()
                .flex_shrink_0()
                .px(logical_px(2.0))
                .text_size(logical_px(10.0))
                .line_height(logical_px(12.0))
                .font_weight(gpui::FontWeight::NORMAL)
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(total_lanes.to_string()))
                .into_any_element()
        });

    let pause_path = repo.path.clone();
    let add_sub_path = repo.path.clone();
    let restart_path = repo.path.clone();
    let del_path = repo.path.clone();

    let pause_btn = micro_ground_icon_btn(
        format!("focus-repo-pause-{}", repo.path),
        "Pause repo",
        CreoIconName::Pause,
        false,
        &theme,
    )
    .on_click(cx.listener(move |shell, _ev, _win, cx| {
        pause_repo(shell, pause_path.clone(), cx);
    }));

    let add_sub_btn = micro_ground_icon_btn(
        format!("focus-repo-add-sub-{}", repo.path),
        "Add sub-lane",
        CreoIconName::Plus,
        false,
        &theme,
    )
    .on_click(cx.listener(move |shell, _ev, window, cx| {
        open_add_sub_form(shell, add_sub_path.clone(), window, cx);
    }));

    let restart_btn = micro_ground_icon_btn(
        format!("focus-repo-restart-{}", repo.path),
        "Restart repo",
        CreoIconName::Refresh,
        false,
        &theme,
    )
    .on_click(cx.listener(move |shell, _ev, _win, cx| {
        let msg = serde_json::json!({
            "t": "process:restart",
            "path": restart_path,
        })
        .to_string();
        shell.send_sidebar_ipc(&msg);
        cx.notify();
    }));

    let header_row = if confirming_delete {
        let confirm_path = del_path.clone();
        let confirm_actions = div()
            .w_full()
            .flex()
            .items_center()
            .justify_end()
            .gap(logical_px(4.0))
            .child(
                CreoButton::new(
                    SharedString::from(format!("focus-repo-del-ok-{}", repo.path)),
                    "削除",
                )
                .variant(CreoButtonVariant::Danger)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.lanes_panel.confirm_delete_repo = None;
                    let msg = serde_json::json!({
                        "t": "repo:delete",
                        "path": confirm_path,
                    })
                    .to_string();
                    shell.send_sidebar_ipc(&msg);
                    cx.notify();
                })),
            )
            .child(
                CreoButton::new(
                    SharedString::from(format!("focus-repo-del-cancel-{}", repo.path)),
                    "戻す",
                )
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.lanes_panel.confirm_delete_repo = None;
                    cx.notify();
                })),
            );
        div()
            .w_full()
            .min_w_0()
            .px(logical_px(PROJECT_HEADER_PAD_X_PX))
            .flex()
            .flex_col()
            .gap(logical_px(3.0))
            .child(repo_label)
            .child(confirm_actions)
    } else {
        let actions_row = div()
            .flex()
            .items_center()
            .gap(logical_px(2.0))
            .flex_shrink_0()
            .child(pause_btn)
            .child(add_sub_btn)
            .child(restart_btn)
            .child(
                micro_ground_icon_btn(
                    format!("focus-repo-del-{}", repo.path),
                    "Remove repo",
                    CreoIconName::Trash,
                    false,
                    &theme,
                )
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.lanes_panel.confirm_delete_repo = Some(del_path.clone());
                    cx.notify();
                })),
            );
        div()
            .w_full()
            .min_w_0()
            .px(logical_px(PROJECT_HEADER_PAD_X_PX))
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(2.0))
            .child(repo_label)
            .child(actions_row)
    };

    let has_children = focus.root_lane.is_some() || !focus.sub_lanes.is_empty();
    let tuning = AmbientTuning::from_metrics(&metrics, reduced_motion);
    let trunk_style = TreeGuideStyle::for_branch(&theme, tuning, false, false, 0.0);

    // Level 0: Project ヘッダー。子がいれば dot の真下から第 1 段の幹を下ろす。
    let mut header_wrap = div()
        .relative()
        .w_full()
        .min_w_0()
        .pb(logical_px(2.0))
        .child(header_row);
    if has_children {
        header_wrap = header_wrap.child(render_tree_stub_overlay(
            0.0,
            TREE_L1_TRUNK_X,
            project_header_stub_top(),
            trunk_style,
        ));
    }

    let mut content_col = div()
        .flex_1()
        .min_w_0()
        // 行の枠（border_1 + 角丸）が右端・下端のカード枠に張り付かないよう、右と下に余白を多めに取る
        .pl(logical_px(tokens::SPACING_XS))
        .pr(logical_px(FOCUS_CARD_PAD_END_PX))
        .pt(logical_px(tokens::SPACING_XS))
        .pb(logical_px(FOCUS_CARD_PAD_END_PX))
        .flex()
        .flex_col()
        .child(header_wrap);

    if shell.lanes_panel.add_sub_repo.as_deref() == Some(repo_path.as_str()) {
        // インライン `+ Sub` フォームの横でも第 1 段の幹を途切れさせない
        let form = render_focus_add_sub_form(shell, &repo_path, cx);
        content_col = content_col.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_stretch()
                .child(render_tree_gutter(
                    TreeGuide::continuation(has_children, TREE_L1_TRUNK_X),
                    TreeGuideStyles::uniform(trunk_style),
                ))
                .child(div().flex_1().min_w_0().pb(logical_px(2.0)).child(form)),
        );
    }

    let has_subs = !focus.sub_lanes.is_empty();
    let mut tree_body = div().w_full().min_w_0().flex().flex_col();

    if !has_children {
        let empty_hint = if focus.is_resuming
            || matches!(repo.state.as_deref(), Some("starting" | "restarting"))
        {
            "起動中…"
        } else if stalled {
            "lane 接続が停滞中"
        } else {
            "Lane 待機中…"
        };
        tree_body = tree_body.child(
            div()
                .w_full()
                .min_w_0()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(tokens::SPACING_XS))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(empty_hint),
        );
    } else {
        // Level 1: `lead`（root lane）
        if let Some(root) = focus.root_lane.as_ref() {
            let root_uid = format!("focus-root-{}", root.address.key());
            tree_body = tree_body.child(render_focus_lane_item(
                shell,
                root,
                FocusLaneRenderOpts {
                    repo_path: &repo_path,
                    is_running,
                    role: FocusLaneRole::Lead {
                        has_subs,
                        tree_expanded,
                    },
                    lane_uid: root_uid,
                    tuning,
                },
                pins,
                first_free_pin,
                metrics,
                cx,
            ));
        }

        // Level 2: `sub-lane` 群（`lead` が無い異常ケースは Project 直下に吊るす）
        let orphaned = focus.root_lane.is_none();
        if has_subs && (tree_expanded || orphaned) {
            let sub_count = focus.sub_lanes.len();
            for (sub_idx, sub) in focus.sub_lanes.iter().enumerate() {
                let is_last = sub_idx + 1 == sub_count;
                let sub_uid = format!("focus-sub-{sub_idx}-{}", sub.address.key());
                let role = if orphaned {
                    FocusLaneRole::OrphanSub { is_last }
                } else {
                    FocusLaneRole::Sub { is_last }
                };
                tree_body = tree_body.child(render_focus_lane_item(
                    shell,
                    sub,
                    FocusLaneRenderOpts {
                        repo_path: &repo_path,
                        is_running,
                        role,
                        lane_uid: sub_uid,
                        tuning,
                    },
                    pins,
                    first_free_pin,
                    metrics,
                    cx,
                ));
            }
        }
    }

    content_col = content_col.child(tree_body);

    // `overflow_hidden` の flex アイテムは自動最小高さが 0 になる（taffy: Hidden は scroll
    // container 扱い）。縦スクロールリストの中では内容より低く縮められて下端の行の枠が切れるので、
    // 縮まないようにする。
    let card = div()
        .id(SharedString::from(format!(
            "lanes-focus-tree-{}",
            repo.path
        )))
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .rounded(logical_px(tokens::RADIUS_S))
        .overflow_hidden()
        .bg(to_rgba(theme.surface_surface))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_row()
        .items_stretch()
        .child(
            div()
                .w(logical_px(2.5))
                .flex_shrink_0()
                .bg(to_rgba(theme.brand_primary)),
        )
        .child(content_col);

    // フラット行 → ツリーの切替をその位置で縦に開く（reduced motion では即時）
    if focus_gen > 0 {
        card.with_panel_reveal(
            ("lanes-focus-tree-reveal", focus_gen),
            PeekAxis::Vertical,
            reduced_motion,
        )
    } else {
        card.into_any_element()
    }
}

fn render_flat_current_row(
    shell: &VpShell,
    row_idx: usize,
    row: &FlatCurrentLaneRow,
    pins: &PinSettings,
    first_free_pin: Option<usize>,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let repo = &row.repo;
    let repo_path = repo.path.clone();
    let is_running = repo.state.as_deref() == Some("running");

    let Some(lane) = row.lane.as_ref() else {
        // Starting / resuming repo with no lanes received yet: single flat placeholder row
        let pause_path = repo_path.clone();
        let placeholder_dot = if row.is_resuming {
            PresenceState::Reconnecting
        } else {
            repo_presence(repo.state.as_deref())
        };
        let pause_btn = micro_ground_icon_btn(
            format!("flat-pause-placeholder-{row_idx}-{}", repo.path),
            "Pause repo",
            CreoIconName::Pause,
            false,
            &theme,
        )
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            cx.stop_propagation();
            pause_repo(shell, pause_path.clone(), cx);
        }));

        return div()
            .id(SharedString::from(format!(
                "flat-starting-{row_idx}-{}",
                repo.path
            )))
            .w_full()
            .min_w_0()
            .px(logical_px(6.0))
            .py(logical_px(4.0))
            .rounded(logical_px(tokens::RADIUS_S))
            .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(4.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(logical_px(5.0))
                    .child(
                        div().flex_shrink_0().child(
                            PresenceDot::new(
                                SharedString::from(format!(
                                    "flat-dot-starting-{row_idx}-{}",
                                    repo.path
                                )),
                                placeholder_dot,
                            )
                            .diameter(7.5),
                        ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .line_height(logical_px(15.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(to_rgba(theme.text_secondary))
                            .truncate()
                            .child("lead (起動中…)"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(logical_px(10.5))
                            .line_height(logical_px(14.0))
                            .font_weight(gpui::FontWeight::NORMAL)
                            .text_color(to_rgba(theme.text_tertiary))
                            .truncate()
                            .child(SharedString::from(repo.name.clone())),
                    ),
            )
            .child(pause_btn)
            .into_any_element();
    };

    let addr = lane.address.key();
    let lane_uid = format!("flat-{row_idx}-{addr}");
    let lane_scope_key = (repo_path.clone(), addr.clone());
    let is_sub = is_sub_lane(lane);
    let awaiting = shell
        .ui
        .sidebar_state
        .awaiting_input
        .get(&addr)
        .copied()
        .unwrap_or(false);
    let canvas_unread = shell
        .ui
        .sidebar_state
        .canvas_unread
        .get(&addr)
        .copied()
        .unwrap_or(0);
    let wire_unread = shell.ui.wire_unread_counts.get(&addr).copied().unwrap_or(0);
    let wire_open = shell.lanes_panel.open_wire_lane.as_ref() == Some(&lane_scope_key);
    let links_open = shell.lanes_panel.open_links_lane.as_ref() == Some(&lane_scope_key);

    let click_repo = repo_path.clone();
    let click_addr = addr.clone();

    let labels = flat_row_labels(&repo.name, lane);
    let flat_dot_state = if row.is_resuming {
        PresenceState::Reconnecting
    } else {
        lane_presence(lane, awaiting)
    };
    let primary_line = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(logical_px(5.0))
        .child(
            div().flex_shrink_0().child(
                PresenceDot::new(
                    SharedString::from(format!("flat-dot-{lane_uid}")),
                    flat_dot_state,
                )
                .diameter(7.5),
            ),
        )
        .child(
            div()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .line_height(logical_px(15.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_primary))
                .truncate()
                .child(SharedString::from(labels.primary)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(10.5))
                .line_height(logical_px(14.0))
                .font_weight(gpui::FontWeight::NORMAL)
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(SharedString::from(labels.secondary)),
        );

    let mut left_select = div()
        .id(SharedString::from(format!("flat-lane-row-{lane_uid}")))
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(logical_px(2.0))
        .cursor_pointer()
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell
                .lanes_panel
                .spatial
                .borrow_mut()
                .cancel_pending_focus();
            shell.select_lane(click_repo.clone(), click_addr.clone(), cx);
        }))
        .child(primary_line);

    // 2 行目（地ワンライナー）: agent · model · ⑂ branch · (now) · 状態語 · ▣n
    let status_line = build_lane_status_line(
        lane_status_label(lane, awaiting),
        metrics
            .show_now_line
            .then(|| lane_now_text(&shell.ui.sidebar_state, lane))
            .flatten(),
        canvas_unread,
        true,
    );
    let ground_style = GroundMetaStyle {
        indent_px: 12.5,
        agent_icon_px: 10.5,
        branch_icon_px: 10.0,
        include_git_counters: false,
    };
    let ground_line = if metrics.show_branch_meta {
        render_lane_ground_meta_row(
            lane,
            &shell.ui.chat_models,
            ground_style,
            Some(&status_line),
            &theme,
        )
    } else {
        Some(render_lane_status_line_row(
            &status_line,
            ground_style.indent_px,
            &theme,
        ))
    };
    left_select = left_select.children(ground_line);

    let pin_action_el = render_lane_pin_action(
        pins,
        first_free_pin,
        is_running,
        &lane_uid,
        &repo_path,
        &addr,
        cx,
    );

    let mut right_actions = div()
        .flex()
        .items_center()
        .gap(logical_px(2.0))
        .flex_shrink_0()
        .children(pin_action_el);

    if wire_unread > 0 {
        let wire_repo = repo_path.clone();
        let wire_addr = addr.clone();
        right_actions = right_actions.child(
            div()
                .id(SharedString::from(format!("flat-wire-btn-{lane_uid}")))
                .role(Role::Button)
                .aria_label(SharedString::from(format!(
                    "Open wire inbox ({wire_unread} unread)"
                )))
                .flex_shrink_0()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    toggle_wire_inbox(shell, wire_repo.clone(), wire_addr.clone(), cx);
                }))
                .child(
                    CreoPill::new(SharedString::from(format!("W{wire_unread}")))
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                ),
        );
    }

    // Ground-toned `⏸` Pause button on root (`lead`) rows for 1-click pause from the flat list
    if !is_sub {
        let pause_path = repo_path.clone();
        right_actions = right_actions.child(
            micro_ground_icon_btn(
                format!("flat-pause-btn-{lane_uid}"),
                "Pause repo",
                CreoIconName::Pause,
                false,
                &theme,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                pause_repo(shell, pause_path.clone(), cx);
            })),
        );
    }

    let row_el = div()
        .w_full()
        .min_w_0()
        .px(logical_px(6.0))
        .py(logical_px(5.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(4.0))
        .child(left_select)
        .child(right_actions);

    // 非選択 2 段が縦に並んでも 1 lane = 1 塊に見えるよう、塊ごとに極薄のヘアラインで区切る
    // （hover の角丸は内側の row が持ち、区切り線は外側の直線で引く）
    let mut wrapper = div()
        .w_full()
        .min_w_0()
        .pb(logical_px(1.0))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle).alpha(0.6))
        .flex()
        .flex_col()
        .gap(logical_px(2.0))
        .child(row_el);
    if wire_open {
        wrapper = wrapper.child(render_inline_wire_inbox(
            shell, &lane_uid, &repo_path, &addr, cx,
        ));
    }
    if links_open {
        wrapper = wrapper.child(render_inline_local_urls(
            shell, &lane_uid, &repo_path, &addr, cx,
        ));
    }
    wrapper.into_any_element()
}

fn render_paused_shelf(
    shell: &VpShell,
    paused_repos: &[RepoPaneState],
    drawer_open: bool,
    drawer_gen: u64,
    paused_scroll: &ScrollHandle,
    reduced_motion: bool,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    if paused_repos.is_empty() {
        return None;
    }

    let theme = cx.creo_theme();
    let paused_count = paused_repos.len();
    let chevron = if drawer_open {
        CreoIconName::ChevronDown
    } else {
        CreoIconName::ChevronRight
    };

    let header_bar = div()
        .id("lanes-paused-shelf-toggle")
        .role(Role::Button)
        .aria_label(SharedString::from(if drawer_open {
            format!("Collapse paused repositories ({paused_count})")
        } else {
            format!("Expand paused repositories ({paused_count})")
        }))
        .w_full()
        .h(logical_px(28.0))
        .px(logical_px(tokens::SPACING_S))
        .flex()
        .items_center()
        .justify_between()
        .cursor_pointer()
        .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell
                .lanes_panel
                .spatial
                .borrow_mut()
                .toggle_paused_drawer();
            cx.notify();
        }))
        .child(
            div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div().flex_shrink_0().child(
                        CreoIcon::new(chevron)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.text_tertiary)),
                    ),
                )
                .child(
                    div()
                        .text_size(logical_px(10.5))
                        .line_height(logical_px(14.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_tertiary))
                        .child("PAUSED"),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(logical_px(10.0))
                        .line_height(logical_px(12.0))
                        .font_weight(gpui::FontWeight::NORMAL)
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(paused_count.to_string())),
                ),
        );

    let mut shelf = div()
        .id("lanes-paused-shelf")
        .w_full()
        .flex_shrink_0()
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .bg(to_rgba(theme.surface_bg_subtle))
        .flex()
        .flex_col()
        .child(header_bar);

    if drawer_open {
        let mut rows = div()
            .id("lanes-paused-scroll")
            .w_full()
            .max_h(logical_px(168.0))
            .overflow_y_scroll()
            .track_scroll(paused_scroll)
            .px(logical_px(tokens::SPACING_XS))
            .pb(logical_px(tokens::SPACING_XS))
            .flex()
            .flex_col()
            .gap(logical_px(2.0));

        for (idx, repo) in paused_repos.iter().enumerate() {
            let repo_path = repo.path.clone();
            let focus_resume_path = repo_path.clone();
            let bg_resume_path = repo_path.clone();
            let del_path = repo_path.clone();
            let confirming_delete =
                shell.lanes_panel.confirm_delete_repo.as_deref() == Some(repo.path.as_str());

            let row_body = div()
                .id(SharedString::from(format!(
                    "paused-repo-resume-{idx}-{}",
                    repo.path
                )))
                .role(Role::Button)
                .aria_label(SharedString::from(format!(
                    "Resume and focus {}",
                    repo.name
                )))
                .flex_1()
                .min_w_0()
                .py(logical_px(2.0))
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .cursor_pointer()
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    resume_repo_and_focus(shell, focus_resume_path.clone(), cx);
                }))
                .child(
                    div().flex_shrink_0().child(
                        PresenceDot::new(
                            SharedString::from(format!("paused-dot-{idx}-{}", repo.path)),
                            PresenceState::Offline,
                        )
                        .diameter(6.0),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .line_height(logical_px(14.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_secondary))
                        .truncate()
                        .child(SharedString::from(repo.name.clone())),
                );

            let paused_row = if confirming_delete {
                let confirm_path = del_path.clone();
                let confirm_actions = div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(logical_px(4.0))
                    .child(
                        CreoButton::new(
                            SharedString::from(format!("paused-del-ok-{idx}-{}", repo.path)),
                            "削除",
                        )
                        .variant(CreoButtonVariant::Danger)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                shell.lanes_panel.confirm_delete_repo = None;
                                let msg = serde_json::json!({
                                    "t": "repo:delete",
                                    "path": confirm_path,
                                })
                                .to_string();
                                shell.send_sidebar_ipc(&msg);
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        CreoButton::new(
                            SharedString::from(format!("paused-del-cancel-{idx}-{}", repo.path)),
                            "戻す",
                        )
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.lanes_panel.confirm_delete_repo = None;
                            cx.notify();
                        })),
                    );
                div()
                    .w_full()
                    .min_w_0()
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(2.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
                    .flex()
                    .flex_col()
                    .gap(logical_px(3.0))
                    .child(row_body)
                    .child(confirm_actions)
            } else {
                let bg_resume_btn = micro_ground_icon_btn(
                    format!("paused-resume-bg-{idx}-{}", repo.path),
                    format!("Resume {} in background", repo.name),
                    CreoIconName::Play,
                    false,
                    &theme,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    resume_repo_background(shell, bg_resume_path.clone(), cx);
                }));

                let actions = div()
                    .flex()
                    .items_center()
                    .gap(logical_px(2.0))
                    .flex_shrink_0()
                    .child(bg_resume_btn)
                    .child(
                        micro_ground_icon_btn(
                            format!("paused-del-{idx}-{}", repo.path),
                            format!("Remove {}", repo.name),
                            CreoIconName::Trash,
                            false,
                            &theme,
                        )
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                cx.stop_propagation();
                                shell.lanes_panel.confirm_delete_repo = Some(del_path.clone());
                                cx.notify();
                            },
                        )),
                    );

                div()
                    .w_full()
                    .min_w_0()
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(2.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(4.0))
                    .child(row_body)
                    .child(actions)
            };

            rows = rows.child(paused_row);
        }

        let reveal_rows = div().w_full().child(rows).with_panel_reveal(
            ("lanes-paused-drawer", drawer_gen),
            PeekAxis::Vertical,
            reduced_motion,
        );
        shelf = shelf.child(reveal_rows);
    }

    Some(shelf.into_any_element())
}

pub(crate) fn render_lanes_panel(
    shell: &VpShell,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let reduced_motion = cx.creo_reduced_motion();
    let pins = restore_pin_settings(shell.runtime.midi_pins.borrow().value(), &theme);
    let first_free_pin = first_free_pin_slot(&pins);
    let total_repo_count = shell.ui.sidebar_state.processes.len();

    let (
        auto_select,
        focus_scroll_requested,
        focus_gen,
        paused_drawer_open,
        paused_drawer_gen,
        paused_scroll,
        focus_tree_expanded,
        partition,
    ) = {
        let mut spatial = shell.lanes_panel.spatial.borrow_mut();
        let auto_select = spatial.reconcile(&shell.ui.sidebar_state, Instant::now());
        let partition = partition_repos_and_lanes(&shell.ui.sidebar_state, &spatial);
        let focus_path = partition.focus().map(|f| f.repo.path.as_str());
        spatial.sync_focus_spotlight(focus_path);
        spatial.sync_focus_entry_index(partition.focus_entry_index());
        let focus_scroll_requested = spatial.take_focus_scroll_request();
        let focus_tree_expanded =
            focus_path.is_none_or(|path| !spatial.collapsed_focus_trees.contains(path));
        (
            auto_select,
            focus_scroll_requested,
            spatial.focus_spotlight_gen,
            spatial.paused_drawer_open,
            spatial.paused_drawer_gen,
            spatial.paused_scroll.clone(),
            focus_tree_expanded,
            partition,
        )
    };

    if focus_scroll_requested && let Some(entry_idx) = partition.focus_entry_index() {
        schedule_focus_scroll(
            shell,
            CURRENT_LIST_LEADING_ITEMS + entry_idx,
            reduced_motion,
            cx,
        );
    }

    if let Some((ready_repo, ready_addr)) = auto_select {
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |shell, cx| {
                shell.select_lane(ready_repo, ready_addr, cx);
            });
        })
        .detach();
    }

    // スクロールリストの item は「CURRENT 見出し 1 つ + 稼働 Repo 1 つにつき 1 つ」に揃える。
    // これでアクティブ Repo の item 位置が `CURRENT_LIST_LEADING_ITEMS + entry_idx` に決まり、
    // `lanes_scroll.bounds_for_item` でそのツリーカードの位置を正確に測れる。
    let mut list_items: Vec<AnyElement> = Vec::new();
    if !partition.current_entries.is_empty() {
        list_items.push(
            div()
                .w_full()
                .min_w_0()
                .px(logical_px(6.0))
                .pt(logical_px(2.0))
                .text_size(logical_px(10.0))
                .line_height(logical_px(13.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                // truncate は overflow_hidden を含むので、縦リストの中で縮まないようにする
                .flex_shrink_0()
                .child("CURRENT")
                .into_any_element(),
        );
    }

    let mut flat_row_idx = 0_usize;
    for entry in &partition.current_entries {
        match entry {
            CurrentRepoEntry::FocusedTree(focus) => {
                list_items.push(render_focus_repo_card(
                    shell,
                    focus,
                    FocusCardRenderOpts {
                        focus_gen,
                        tree_expanded: focus_tree_expanded,
                        pins: &pins,
                        first_free_pin,
                        metrics,
                        reduced_motion,
                    },
                    cx,
                ));
            }
            CurrentRepoEntry::FlatRows(rows) => {
                let mut repo_rows = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(logical_px(2.0));
                for row in rows {
                    repo_rows = repo_rows.child(render_flat_current_row(
                        shell,
                        flat_row_idx,
                        row,
                        &pins,
                        first_free_pin,
                        metrics,
                        cx,
                    ));
                    flat_row_idx += 1;
                }
                list_items.push(repo_rows.into_any_element());
            }
        }
    }

    let header = div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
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
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child("Lanes"),
                )
                .child(
                    CreoPill::new(SharedString::from(format!("{total_repo_count}")))
                        .variant(CreoPillVariant::Neutral)
                        .size(CreoPillSize::S),
                ),
        )
        .child(
            CreoButton::new("lanes-add-repo", "+ Repo")
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.send_sidebar_ipc(r#"{"t":"repo:add"}"#);
                    cx.notify();
                })),
        );

    let pin_deck = render_pin_deck(shell, &pins, cx);

    let empty_text = if total_repo_count == 0 {
        "登録済み Repo がありません（+ Repo でフォルダを追加）"
    } else {
        "稼働中の Repo はありません（下の PAUSED からワンクリックで再開）"
    };

    let scroll_list = CreoScrollList::new("lanes-scroll-list")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::S)
        .aria_label("Repositories and Lanes")
        .track_scroll(&shell.lanes_scroll)
        .empty_text(empty_text)
        .children(list_items);

    let scroll_region = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        .child(scroll_list);

    // ③ Bottom-docked PAUSED Shelf (0 件のときは非表示で高さ 0px)
    let paused_shelf = render_paused_shelf(
        shell,
        &partition.paused_repos,
        paused_drawer_open,
        paused_drawer_gen,
        &paused_scroll,
        reduced_motion,
        cx,
    );

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(pin_deck)
        .child(scroll_region)
        .children(paused_shelf)
        .into_any_element()
}

fn render_inline_wire_inbox(
    shell: &VpShell,
    lane_uid: &str,
    repo_path: &str,
    address: &str,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let loading = shell.lanes_panel.wire_loading.contains(address);
    let snap = shell.lanes_panel.wire_histories.get(address);

    let refresh_repo = repo_path.to_string();
    let refresh_addr = address.to_string();

    let wire_refresh_btn = micro_icon_btn(
        format!("wire-refresh-{lane_uid}"),
        "Refresh wire inbox",
        CreoIconName::Refresh,
        false,
        loading,
        &theme,
    );
    let wire_refresh_btn = if loading {
        wire_refresh_btn
    } else {
        wire_refresh_btn.on_click(cx.listener(move |shell, _ev, _win, cx| {
            fetch_wire_inbox(shell, refresh_repo.clone(), refresh_addr.clone(), cx);
        }))
    };

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| {
            d.w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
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
                        .min_w_0()
                        .child(
                            CreoIcon::new(CreoIconName::Chat)
                                .size(CreoIconSize::Xs)
                                .color(to_hsla(theme.text_secondary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .truncate()
                                .child(SharedString::from(
                                    snap.map(|s| short_wire_addr(&s.agent))
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or(address)
                                        .to_string(),
                                )),
                        )
                        .children(snap.filter(|s| s.unread > 0).map(|s| {
                            CreoPill::new(SharedString::from(format!("{} 未読", s.unread)))
                                .variant(CreoPillVariant::Brand)
                                .size(CreoPillSize::S)
                        })),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(2.0))
                        .child(wire_refresh_btn)
                        .child(
                            micro_icon_btn(
                                format!("wire-close-{lane_uid}"),
                                "Close wire inbox",
                                CreoIconName::Close,
                                false,
                                false,
                                &theme,
                            )
                            .on_click(cx.listener(
                                |shell, _ev, _win, cx| {
                                    shell.lanes_panel.open_wire_lane = None;
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        );

    if loading {
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("Wire 履歴を取得中…"),
        );
    }

    if let Some(snap) = snap {
        if let Some(err) = snap.error.as_deref() {
            card = card.child(
                CreoPill::new(SharedString::from(err.to_string()))
                    .variant(CreoPillVariant::Warning)
                    .size(CreoPillSize::S),
            );
        } else if snap.messages.is_empty() && !loading {
            card = card.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("wire 履歴なし"),
            );
        } else {
            for (msg_idx, msg) in snap.messages.iter().rev().take(10).enumerate() {
                let is_expanded = shell.lanes_panel.wire_expanded_msgs.contains(&msg.id);
                let peer = if msg.inbound {
                    short_wire_addr(&msg.from).to_string()
                } else {
                    msg.to
                        .iter()
                        .map(|t| short_wire_addr(t))
                        .collect::<Vec<_>>()
                        .join(",")
                };
                let dir_glyph = if msg.inbound { "⬇" } else { "⬆" };
                let toggle_id = msg.id.clone();

                let mut meta_row = div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(logical_px(10.0))
                                    .text_color(to_rgba(theme.text_tertiary))
                                    .child(dir_glyph),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(10.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(to_rgba(theme.text_primary))
                                    .truncate()
                                    .child(SharedString::from(peer)),
                            )
                            .children((!msg.kind.is_empty()).then(|| {
                                CreoPill::new(SharedString::from(msg.kind.clone()))
                                    .variant(CreoPillVariant::Info)
                                    .size(CreoPillSize::S)
                            })),
                    );

                if msg.needs_ack() {
                    let ack_repo = repo_path.to_string();
                    let ack_addr = address.to_string();
                    let ack_id = msg.id.clone();
                    meta_row = meta_row.child(
                        CreoButton::new(
                            SharedString::from(format!("wire-ack-{lane_uid}-{msg_idx}-{}", msg.id)),
                            "Ack",
                        )
                        .variant(CreoButtonVariant::Primary)
                        .size(CreoButtonSize::S)
                        .disabled(loading)
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                ack_wire_message(
                                    shell,
                                    ack_repo.clone(),
                                    ack_addr.clone(),
                                    ack_id.clone(),
                                    cx,
                                );
                            },
                        )),
                    );
                } else if msg.inbound && msg.acked {
                    meta_row = meta_row.child(
                        CreoIcon::new(CreoIconName::Check)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.semantic_success)),
                    );
                }

                let preview_text = if is_expanded || msg.preview.chars().count() <= 120 {
                    msg.preview.clone()
                } else {
                    let truncated: String = msg.preview.chars().take(120).collect();
                    format!("{truncated}…")
                };

                let border_color = if msg.needs_ack() {
                    to_rgba(theme.brand_primary)
                } else {
                    to_rgba(theme.surface_border_subtle)
                };

                card = card.child(
                    div()
                        .w_full()
                        .p(logical_px(tokens::SPACING_XS))
                        .rounded(logical_px(tokens::RADIUS_XS))
                        .bg(to_rgba(theme.surface_bg_base))
                        .border_1()
                        .border_color(border_color)
                        .flex()
                        .flex_col()
                        .gap(logical_px(3.0))
                        .child(meta_row)
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "wire-body-{lane_uid}-{msg_idx}-{}",
                                    msg.id
                                )))
                                .cursor_pointer()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                    if !shell.lanes_panel.wire_expanded_msgs.remove(&toggle_id) {
                                        shell
                                            .lanes_panel
                                            .wire_expanded_msgs
                                            .insert(toggle_id.clone());
                                    }
                                    cx.notify();
                                }))
                                .child(SharedString::from(preview_text)),
                        ),
                );
            }
        }
    }

    card.into_any_element()
}

fn render_inline_local_urls(
    shell: &VpShell,
    lane_uid: &str,
    repo_path: &str,
    address: &str,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let lane_key = (repo_path.to_string(), address.to_string());
    let loading = shell.lanes_panel.local_url_loading.contains(&lane_key);
    let entries = shell
        .lanes_panel
        .local_urls_by_lane
        .get(&lane_key)
        .cloned()
        .unwrap_or_default();
    let error = shell.lanes_panel.local_url_errors.get(&lane_key).cloned();

    let reload_repo = repo_path.to_string();
    let reload_addr = address.to_string();

    let lu_refresh_btn = micro_icon_btn(
        format!("lu-refresh-{lane_uid}"),
        "Reload local URLs",
        CreoIconName::Refresh,
        false,
        loading,
        &theme,
    );
    let lu_refresh_btn = if loading {
        lu_refresh_btn
    } else {
        lu_refresh_btn.on_click(cx.listener(move |shell, _ev, _win, cx| {
            load_local_urls(shell, reload_repo.clone(), reload_addr.clone(), cx);
        }))
    };

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| {
            d.w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoIcon::new(CreoIconName::ExternalLink)
                                .size(CreoIconSize::Xs)
                                .color(to_hsla(theme.text_secondary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child("Local URLs"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(2.0))
                        .child(lu_refresh_btn)
                        .child(
                            micro_icon_btn(
                                format!("lu-close-{lane_uid}"),
                                "Close local URLs",
                                CreoIconName::Close,
                                false,
                                false,
                                &theme,
                            )
                            .on_click(cx.listener(
                                |shell, _ev, _win, cx| {
                                    shell.lanes_panel.open_links_lane = None;
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        );

    if let Some(err) = error {
        card = card.child(
            CreoPill::new(SharedString::from(err))
                .variant(CreoPillVariant::Warning)
                .size(CreoPillSize::S),
        );
    }

    if loading && entries.is_empty() {
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("URL を確認中…"),
        );
    } else if entries.is_empty() {
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("登録済み Local URL はありません"),
        );
    } else {
        for (entry_idx, entry) in entries.into_iter().enumerate() {
            let probe = shell.lanes_panel.local_url_probes.get(&(
                repo_path.to_string(),
                address.to_string(),
                entry.id.clone(),
            ));
            let dot_state = probe_presence_state(probe);
            let open_repo = repo_path.to_string();
            let open_addr = address.to_string();
            let open_id = entry.id.clone();

            card = card.child(
                div()
                    .id(SharedString::from(format!(
                        "lu-open-{lane_uid}-{entry_idx}-{}",
                        entry.id
                    )))
                    .w_full()
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(3.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .cursor_pointer()
                    .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        open_local_url_entry(
                            shell,
                            open_repo.clone(),
                            open_addr.clone(),
                            open_id.clone(),
                            cx,
                        );
                    }))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_XS))
                            .min_w_0()
                            .child(
                                PresenceDot::new(
                                    SharedString::from(format!(
                                        "lu-dot-{lane_uid}-{entry_idx}-{}",
                                        entry.id
                                    )),
                                    dot_state,
                                )
                                .diameter(7.0),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(to_rgba(theme.text_primary))
                                    .truncate()
                                    .child(SharedString::from(entry.label)),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(10.0))
                                    .text_color(to_rgba(theme.text_tertiary))
                                    .truncate()
                                    .child(SharedString::from(entry.url)),
                            ),
                    )
                    .child(
                        CreoIcon::new(CreoIconName::ExternalLink)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.text_tertiary)),
                    ),
            );
        }
    }

    card.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::RepoPaneState;

    #[test]
    fn ordered_repos_follows_currents_order_and_appends_remaining() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState::new("/a", "a"));
        state.processes.push(RepoPaneState::new("/b", "b"));
        state.processes.push(RepoPaneState::new("/c", "c"));
        state.currents_order = Some(vec!["/c".into(), "/a".into()]);
        let names: Vec<&str> = ordered_repos(&state)
            .into_iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["c", "a", "b"]);
    }

    #[test]
    fn reorder_repo_paths_swaps_adjacent_and_rejects_out_of_bounds() {
        let paths = vec!["/a".into(), "/b".into(), "/c".into()];
        assert_eq!(reorder_repo_paths(&paths, "/a", -1), None);
        assert_eq!(reorder_repo_paths(&paths, "/c", 1), None);
        assert_eq!(
            reorder_repo_paths(&paths, "/b", -1),
            Some(vec!["/b".into(), "/a".into(), "/c".into()])
        );
        assert_eq!(
            reorder_repo_paths(&paths, "/b", 1),
            Some(vec!["/a".into(), "/c".into(), "/b".into()])
        );
    }

    #[test]
    fn build_add_sub_payload_omits_blank_optionals_and_rejects_empty_slug() {
        assert_eq!(build_add_sub_payload("/repo", "   ", "", ""), None);
        assert_eq!(build_add_sub_payload("", "feat", "", ""), None);
        let minimal = build_add_sub_payload("/repo", " fix-ui ", " ", "").unwrap();
        let v: serde_json::Value = serde_json::from_str(&minimal).unwrap();
        assert_eq!(v["t"], "lane:add_sub");
        assert_eq!(v["path"], "/repo");
        assert_eq!(v["name"], "fix-ui");
        assert!(v.get("branch").is_none());
        assert!(v.get("agent").is_none());

        let full = build_add_sub_payload("/repo", "feat", "wip/feat", "claude").unwrap();
        let v: serde_json::Value = serde_json::from_str(&full).unwrap();
        assert_eq!(v["branch"], "wip/feat");
        assert_eq!(v["agent"], "claude");
    }

    #[test]
    fn parse_wire_inbox_payload_extracts_messages_and_needs_ack() {
        let raw = serde_json::json!({
            "address": "vp/lane/sub",
            "agent": "agent@vp/sub",
            "unread": { "total": 1 },
            "history": {
                "messages": [
                    {
                        "id": "m1",
                        "from": "agent@vp",
                        "to": ["agent@vp/sub"],
                        "body": { "category": "command", "kind": "task", "task_spec": "Build panels" },
                        "inbound": true,
                        "acked": false
                    },
                    {
                        "id": "",
                        "from": "agent@vp",
                        "to": ["agent@vp/sub"],
                        "body": { "category": "command", "kind": "task", "task_spec": "Invalid empty id" },
                        "inbound": true,
                        "acked": false
                    },
                    {
                        "id": "m1",
                        "from": "agent@vp",
                        "to": ["agent@vp/sub"],
                        "body": { "category": "command", "kind": "task", "task_spec": "Duplicate id" },
                        "inbound": true,
                        "acked": false
                    },
                    {
                        "id": "m2",
                        "from": "agent@vp/sub",
                        "to": ["agent@vp"],
                        "body": { "category": "event", "kind": "progress", "message": "Working" },
                        "inbound": false,
                        "acked": false
                    }
                ]
            }
        });
        let snap = parse_wire_inbox_payload(&raw);
        assert_eq!(snap.agent, "agent@vp/sub");
        assert_eq!(snap.unread, 1);
        assert_eq!(snap.messages.len(), 2);
        assert!(snap.messages[0].needs_ack());
        assert_eq!(snap.messages[0].preview, "Build panels");
        assert!(!snap.messages[1].needs_ack());
        assert_eq!(snap.messages[1].preview, "Working");
    }

    #[test]
    fn parse_local_urls_and_probe_presence_map_expected_states() {
        let entries = parse_local_urls_entries(&serde_json::json!({
            "entries": [
                { "id": "web", "label": "Dev Web", "url": "http://127.0.0.1:5173" },
                { "id": "web", "label": "Duplicate Web", "url": "http://127.0.0.1:5174" },
                { "id": "api", "label": "", "url": "http://127.0.0.1:8080" }
            ]
        }));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].label, "Dev Web");
        assert_eq!(entries[1].label, "api");

        let ok = parse_local_url_probe(&serde_json::json!({ "probe": { "state": "responding" } }));
        let refu = parse_local_url_probe(&serde_json::json!({ "probe": { "state": "refused" } }));
        assert_eq!(probe_presence_state(Some(&ok)), PresenceState::Online);
        assert_eq!(probe_presence_state(Some(&refu)), PresenceState::Grace);
        assert_eq!(probe_presence_state(None), PresenceState::Offline);
    }

    #[test]
    fn repo_presence_maps_daemon_status_strings() {
        assert_eq!(repo_presence(Some("running")), PresenceState::Online);
        assert_eq!(repo_presence(Some("starting")), PresenceState::Reconnecting);
        assert_eq!(repo_presence(Some("stopping")), PresenceState::Grace);
        assert_eq!(repo_presence(Some("stopped")), PresenceState::Offline);
        assert_eq!(repo_presence(None), PresenceState::Offline);
    }

    #[test]
    fn lane_presence_prioritizes_awaiting_input_and_progress_phase() {
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "state": "running",
            "sessions": {"root": 1, "focused": 1, "sessions": [
                {"key": 1, "agent": "claude", "mode": "gui", "progress": {"phase": "working", "now": "testing", "error": false}}
            ]}
        }))
        .unwrap();
        assert_eq!(lane_presence(&lane, false), PresenceState::Reconnecting);
        assert_eq!(lane_presence(&lane, true), PresenceState::Grace);
        assert!(!is_sub_lane(&lane));
    }

    fn status_test_lane(
        state: &str,
        pid: Option<u32>,
        flow: Option<&str>,
        phase: Option<&str>,
    ) -> LaneInfo {
        let mut v = serde_json::json!({
            "address": {"repo": "vp", "name": "feat", "key": "vp/lane/feat"},
            "state": state,
        });
        if let Some(pid) = pid {
            v["pid"] = serde_json::json!(pid);
        }
        if let Some(flow) = flow {
            v["flow_state"] = serde_json::json!(flow);
        }
        if let Some(phase) = phase {
            v["sessions"] = serde_json::json!({"root": 1, "focused": 1, "sessions": [
                {"key": 1, "agent": "claude", "mode": "gui", "progress": {"phase": phase, "error": false}}
            ]});
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn lane_status_label_derives_word_for_lead_without_flow_state() {
        // lead は flow_state が常に None — session の phase と稼働状態から語を出す
        let working = status_test_lane("running", Some(1), None, Some("working"));
        assert_eq!(lane_status_label(&working, false).text, "working");
        let idle = status_test_lane("running", Some(1), None, Some("waiting"));
        assert_eq!(lane_status_label(&idle, false).text, "idle");
        let idle_no_session = status_test_lane("running", None, None, None);
        assert_eq!(lane_status_label(&idle_no_session, false).text, "idle");
        let stopped = status_test_lane("stopped", None, None, None);
        assert_eq!(lane_status_label(&stopped, false).text, "stopped");
        let phase_stopped = status_test_lane("running", Some(1), None, Some("stopped"));
        assert_eq!(lane_status_label(&phase_stopped, false).text, "stopped");
    }

    #[test]
    fn lane_status_label_maps_daemon_flow_states_and_tones() {
        let cases = [
            ("awaiting_user", "awaiting", LaneStatusTone::Warning),
            ("hitl_pending", "asking", LaneStatusTone::Warning),
            ("stuck", "stuck", LaneStatusTone::Warning),
            ("blocked", "blocked", LaneStatusTone::Warning),
            ("completed", "ready", LaneStatusTone::Success),
            ("ready", "ready", LaneStatusTone::Success),
            ("complete", "ready", LaneStatusTone::Success),
            ("working", "working", LaneStatusTone::Neutral),
            ("in_progress", "working", LaneStatusTone::Neutral),
            ("idle", "idle", LaneStatusTone::Neutral),
        ];
        for (flow, text, tone) in cases {
            let lane = status_test_lane("running", Some(1), Some(flow), Some("waiting"));
            let label = lane_status_label(&lane, false);
            assert_eq!((label.text, label.tone), (text, tone), "flow={flow}");
        }
    }

    #[test]
    fn lane_status_label_prioritizes_attention_then_live_work_over_flow_ready() {
        // 入力待ちは何よりも先
        let lane = status_test_lane("running", Some(1), Some("completed"), Some("working"));
        assert_eq!(lane_status_label(&lane, true).text, "awaiting");
        // 権限要求（requesting）も awaiting
        let req = status_test_lane("running", Some(1), None, Some("requesting"));
        let label = lane_status_label(&req, false);
        assert_eq!(
            (label.text, label.tone),
            ("awaiting", LaneStatusTone::Warning)
        );
        // ready を出した後でも、いま動いていれば今を出す
        assert_eq!(lane_status_label(&lane, false).text, "working");
        // 止まっている lane でも、出荷済み（ready）は stopped より優先して出す
        let stale = status_test_lane("stopped", None, Some("completed"), None);
        assert_eq!(lane_status_label(&stale, false).text, "ready");
    }

    #[test]
    fn lane_title_label_is_plain_lane_name_for_origin_and_sub() {
        // origin（lead）でも sub でも、左サイドバーの lane 名に「★ 」を前置しない
        assert_eq!(lane_title_label("lead"), "lead");
        assert_eq!(
            lane_title_label("gpui-pill-and-sidebar-star"),
            "gpui-pill-and-sidebar-star"
        );
        assert!(!lane_title_label("lead").starts_with('★'));
    }

    #[test]
    fn build_lane_status_line_keeps_status_and_board_and_gates_now_in_compact_rows() {
        let working = LaneStatusLabel {
            text: "working",
            tone: LaneStatusTone::Neutral,
        };
        let idle = LaneStatusLabel {
            text: "idle",
            tone: LaneStatusTone::Neutral,
        };
        // Focus 行: now はそのまま、Board 未読 0 は出さない
        let line = build_lane_status_line(idle, Some("設計を読む".into()), 0, false);
        assert_eq!(line.now.as_deref(), Some("設計を読む"));
        assert_eq!(line.board_unread, None);
        // Flat 行（compact）: idle の now は出さない（古い now で行を埋めない）
        let line = build_lane_status_line(idle, Some("設計を読む".into()), 2, true);
        assert_eq!(line.now, None);
        assert_eq!(line.board_unread, Some(2));
        assert_eq!(line.status, idle);
        // Flat 行: working の時だけ now を出す
        let line = build_lane_status_line(working, Some("test 中".into()), 0, true);
        assert_eq!(line.now.as_deref(), Some("test 中"));
        // 空白だけの now は無いものとして扱う
        let line = build_lane_status_line(working, Some("  ".into()), 0, false);
        assert_eq!(line.now, None);
    }

    #[test]
    fn pin_display_parts_and_label_separate_lane_figure_and_repo_ground() {
        let mut state = SidebarState::default();
        state
            .processes
            .push(RepoPaneState::new("/repos/vp", "vantage-point"));
        let root_lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "state": "running"
        }))
        .unwrap();
        let sub_lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "gpui-font", "key": "vp/lane/gpui-font"},
            "state": "running"
        }))
        .unwrap();
        let unnamed_repo_root: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "fallback-repo", "name": "main", "key": "fallback-repo/lane/main"},
            "state": "running"
        }))
        .unwrap();
        state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![root_lane, sub_lane]);
        state
            .lanes_by_repo
            .insert("/repos/unnamed".into(), vec![unnamed_repo_root]);

        // Root lane with matching process -> ("lead", Some("vantage-point"))
        let root_target = PinLaneTarget {
            path: "/repos/vp".into(),
            address: "vp/lane/lead".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &root_target),
            ("lead".into(), Some("vantage-point".into()))
        );
        assert_eq!(
            pin_display_label(&state, &root_target),
            "lead (vantage-point)"
        );

        // Root lane without matching process -> ("main", Some("fallback-repo"))
        let unnamed_target = PinLaneTarget {
            path: "/repos/unnamed".into(),
            address: "fallback-repo/lane/main".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &unnamed_target),
            ("main".into(), Some("fallback-repo".into()))
        );
        assert_eq!(
            pin_display_label(&state, &unnamed_target),
            "main (fallback-repo)"
        );

        // Sub-lane -> ("gpui-font", Some("vantage-point"))
        let sub_target = PinLaneTarget {
            path: "/repos/vp".into(),
            address: "vp/lane/gpui-font".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &sub_target),
            ("gpui-font".into(), Some("vantage-point".into()))
        );
        assert_eq!(
            pin_display_label(&state, &sub_target),
            "gpui-font (vantage-point)"
        );

        // Offline sub-lane -> ("old-sub", Some("gone"))
        let offline_sub = PinLaneTarget {
            path: "/repos/gone".into(),
            address: "gone/lane/old-sub".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &offline_sub),
            ("old-sub".into(), Some("gone".into()))
        );
        assert_eq!(pin_display_label(&state, &offline_sub), "old-sub (gone)");

        // Offline root lane -> ("lead", Some("gone"))
        let offline_root = PinLaneTarget {
            path: "/repos/gone".into(),
            address: "gone/lane/lead".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &offline_root),
            ("lead".into(), Some("gone".into()))
        );
        assert_eq!(pin_display_label(&state, &offline_root), "lead (gone)");

        // Malformed single-segment address -> no duplicate repo ground
        let malformed = PinLaneTarget {
            path: "/repos/none".into(),
            address: "orphan".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &malformed),
            ("orphan".into(), None)
        );
        assert_eq!(pin_display_label(&state, &malformed), "orphan");

        // Empty address -> fallback to ROOT_LANE_NAME ("lead")
        let empty = PinLaneTarget {
            path: "/repos/none".into(),
            address: "".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &empty),
            (vp_paths::ROOT_LANE_NAME.into(), None)
        );
    }

    #[test]
    fn inspect_pin_deck_slot_classifies_empty_offline_active_needs_you_working_and_idle() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState {
            path: "/repos/vp".into(),
            name: "vp".into(),
            expanded: true,
            state: Some("running".into()),
        });
        let make_lane = |name: &str, flow_state: Option<&str>, phase: Option<&str>| -> LaneInfo {
            let sessions = phase.map(|p| {
                serde_json::json!({
                    "root": 1,
                    "focused": 1,
                    "sessions": [
                        {"key": 1, "agent": "claude", "mode": "gui", "progress": {"phase": p, "now": null, "error": false}}
                    ]
                })
            });
            serde_json::from_value(serde_json::json!({
                "address": {"repo": "vp", "name": name, "key": format!("vp/lane/{name}")},
                "state": "running",
                "flow_state": flow_state,
                "sessions": sessions,
            }))
            .unwrap()
        };
        state.lanes_by_repo.insert(
            "/repos/vp".into(),
            vec![
                make_lane("idle", None, Some("waiting")),
                make_lane("working-session", None, Some("working")),
                make_lane("working-flow", Some("in_progress"), None),
                make_lane("needs-flow", Some("awaiting_user"), Some("working")),
                make_lane("needs-blocked", Some("blocked"), None),
                make_lane("needs-awaiting", None, None),
                make_lane("needs-wire", None, None),
            ],
        );
        state
            .awaiting_input
            .insert("vp/lane/needs-awaiting".into(), true);
        let wire_unread = HashMap::from([("vp/lane/needs-wire".to_string(), 2usize)]);

        let target = |name: &str| PinLaneTarget {
            path: "/repos/vp".into(),
            address: format!("vp/lane/{name}"),
        };

        // Empty
        assert_eq!(
            pin_deck_slot_status(&state, &wire_unread, None),
            PinDeckSlotStatus::Empty
        );

        // Offline
        let offline = target("missing");
        assert_eq!(
            pin_deck_slot_status(&state, &wire_unread, Some(&offline)),
            PinDeckSlotStatus::Offline
        );

        // Idle
        let idle = target("idle");
        let idle_slot = inspect_pin_deck_slot(&state, &wire_unread, Some(&idle));
        assert_eq!(idle_slot.status, PinDeckSlotStatus::Idle);
        assert!(!idle_slot.is_active && !idle_slot.needs_you && !idle_slot.working);

        // Working via session progress
        let work_s = target("working-session");
        let work_s_slot = inspect_pin_deck_slot(&state, &wire_unread, Some(&work_s));
        assert_eq!(work_s_slot.status, PinDeckSlotStatus::Working);
        assert!(work_s_slot.working && !work_s_slot.needs_you);

        // Working via flow_state
        let work_f = target("working-flow");
        assert_eq!(
            pin_deck_slot_status(&state, &wire_unread, Some(&work_f)),
            PinDeckSlotStatus::Working
        );

        // NeedsYou via flow_state (even while working -> needs_you takes precedence)
        let needs_f = target("needs-flow");
        let needs_f_slot = inspect_pin_deck_slot(&state, &wire_unread, Some(&needs_f));
        assert_eq!(needs_f_slot.status, PinDeckSlotStatus::NeedsYou);
        assert!(needs_f_slot.needs_you && needs_f_slot.working);

        // NeedsYou via blocked, awaiting_input, wire_unread
        assert_eq!(
            pin_deck_slot_status(&state, &wire_unread, Some(&target("needs-blocked"))),
            PinDeckSlotStatus::NeedsYou
        );
        assert_eq!(
            pin_deck_slot_status(&state, &wire_unread, Some(&target("needs-awaiting"))),
            PinDeckSlotStatus::NeedsYou
        );
        assert_eq!(
            pin_deck_slot_status(&state, &wire_unread, Some(&target("needs-wire"))),
            PinDeckSlotStatus::NeedsYou
        );

        // Active (also preserves needs_you / working flags independently for dot rendering)
        state.active_lane_address = Some("vp/lane/working-session".into());
        let active_working = inspect_pin_deck_slot(&state, &wire_unread, Some(&work_s));
        assert_eq!(active_working.status, PinDeckSlotStatus::Active);
        assert!(active_working.is_active && active_working.working);

        // `devices_active == true` masks `is_active`
        state.devices_active = true;
        let masked = inspect_pin_deck_slot(&state, &wire_unread, Some(&work_s));
        assert!(!masked.is_active);
        assert_eq!(masked.status, PinDeckSlotStatus::Working);
        state.devices_active = false;

        // Multi-session: root working while focused is waiting still reports Working
        let multi_session_lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "multi", "key": "vp/lane/multi"},
            "state": "running",
            "sessions": {
                "root": 1,
                "focused": 2,
                "sessions": [
                    {"key": 1, "agent": "claude", "mode": "gui", "progress": {"phase": "working", "now": null, "error": false}},
                    {"key": 2, "agent": "shell", "mode": "tui", "progress": {"phase": "waiting", "now": null, "error": false}}
                ]
            }
        }))
        .unwrap();
        state
            .lanes_by_repo
            .get_mut("/repos/vp")
            .unwrap()
            .push(multi_session_lane);
        assert_eq!(
            pin_deck_slot_status(&state, &wire_unread, Some(&target("multi"))),
            PinDeckSlotStatus::Working
        );

        // Stopped repo in `processes` is classified as Offline consistently with MIDI feedback
        state.processes.push(RepoPaneState {
            path: "/repos/stopped".into(),
            name: "stopped".into(),
            expanded: false,
            state: Some("stopped".into()),
        });
        state.lanes_by_repo.insert(
            "/repos/stopped".into(),
            vec![make_lane("stopped-lead", None, Some("working"))],
        );
        let stopped_target = PinLaneTarget {
            path: "/repos/stopped".into(),
            address: "vp/lane/stopped-lead".into(),
        };
        assert_eq!(
            pin_deck_slot_status(&state, &wire_unread, Some(&stopped_target)),
            PinDeckSlotStatus::Offline
        );
    }

    fn test_lane(repo: &str, name: &str) -> LaneInfo {
        serde_json::from_value(serde_json::json!({
            "address": {"repo": repo, "name": name, "key": format!("{repo}/lane/{name}")},
            "state": "running"
        }))
        .unwrap()
    }

    fn test_repo(path: &str, name: &str, state: Option<&str>) -> RepoPaneState {
        RepoPaneState {
            path: path.into(),
            name: name.into(),
            expanded: true,
            state: state.map(str::to_string),
        }
    }

    #[test]
    fn partition_repos_and_lanes_splits_focus_tree_flat_current_and_paused() {
        let mut state = SidebarState::default();
        state
            .processes
            .push(test_repo("/repos/alpha", "alpha", Some("running")));
        state
            .processes
            .push(test_repo("/repos/beta", "beta", Some("running")));
        state
            .processes
            .push(test_repo("/repos/gamma", "gamma", Some("starting")));
        state
            .processes
            .push(test_repo("/repos/dormant", "dormant", Some("stopped")));
        state
            .processes
            .push(test_repo("/repos/idle-none", "idle-none", None));

        state.lanes_by_repo.insert(
            "/repos/alpha".into(),
            vec![test_lane("alpha", "lead"), test_lane("alpha", "feat-a")],
        );
        state.lanes_by_repo.insert(
            "/repos/beta".into(),
            vec![
                test_lane("beta", "sub-2"),
                test_lane("beta", "lead"),
                test_lane("beta", "sub-1"),
            ],
        );
        // gamma is starting with no lanes yet
        state.active_lane_address = Some("beta/lane/sub-1".into());

        let spatial = LanesSpatialState::new();
        let part = partition_repos_and_lanes(&state, &spatial);

        // ① Focus spotlight selects beta (owns active lane) as tree: lead root + sorted sub-lanes
        let focus = part.focus().cloned().expect("focus repo must be selected");
        assert_eq!(focus.repo.path, "/repos/beta");
        assert_eq!(
            focus.root_lane.as_ref().map(|l| l.address.name.as_str()),
            Some("lead")
        );
        let sub_names: Vec<&str> = focus
            .sub_lanes
            .iter()
            .map(|l| l.address.name.as_str())
            .collect();
        assert_eq!(sub_names, vec!["sub-1", "sub-2"]);

        // ② Other current repos flattened into 1D rows (alpha lead, alpha feat-a, gamma starting placeholder)
        assert_eq!(part.flat_rows().len(), 3);
        assert_eq!(part.flat_rows()[0].repo.name, "alpha");
        assert_eq!(
            part.flat_rows()[0]
                .lane
                .as_ref()
                .map(|l| l.address.name.as_str()),
            Some("lead")
        );
        assert_eq!(part.flat_rows()[1].repo.name, "alpha");
        assert_eq!(
            part.flat_rows()[1]
                .lane
                .as_ref()
                .map(|l| l.address.name.as_str()),
            Some("feat-a")
        );
        assert_eq!(part.flat_rows()[2].repo.name, "gamma");
        assert!(part.flat_rows()[2].lane.is_none());

        // ③ Paused repos separated cleanly
        let paused_names: Vec<&str> = part.paused_repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(paused_names, vec!["dormant", "idle-none"]);

        // インプレース: CURRENT の並び（alpha, beta, gamma）は不変で、beta はその位置でツリーになる
        let entry_repos: Vec<&str> = part.current_entries.iter().map(|e| e.repo_path()).collect();
        assert_eq!(
            entry_repos,
            vec!["/repos/alpha", "/repos/beta", "/repos/gamma"]
        );
        assert!(matches!(
            part.current_entries[0],
            CurrentRepoEntry::FlatRows(_)
        ));
        assert!(matches!(
            part.current_entries[1],
            CurrentRepoEntry::FocusedTree(_)
        ));
        assert!(matches!(
            part.current_entries[2],
            CurrentRepoEntry::FlatRows(_)
        ));
        assert_eq!(part.focus_entry_index(), Some(1));
    }

    #[test]
    fn partition_keeps_current_order_when_focus_moves_between_repos() {
        let mut state = SidebarState::default();
        for name in ["a", "b", "c"] {
            state
                .processes
                .push(test_repo(&format!("/repos/{name}"), name, Some("running")));
            state
                .lanes_by_repo
                .insert(format!("/repos/{name}"), vec![test_lane(name, "lead")]);
        }
        let spatial = LanesSpatialState::new();
        let order = |part: &LanesPartition| -> Vec<String> {
            part.current_entries
                .iter()
                .map(|e| e.repo_path().to_string())
                .collect()
        };

        // active なし → 先頭の稼働 Repo がツリー（index 0）
        let first = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(first.focus_entry_index(), Some(0));

        // 末尾の c を選んでも、c は先頭へワープせず index 2 のままツリーになる
        state.active_lane_address = Some("c/lane/lead".into());
        let last = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(order(&last), vec!["/repos/a", "/repos/b", "/repos/c"]);
        assert_eq!(last.focus_entry_index(), Some(2));
        assert_eq!(last.focus().map(|f| f.repo.path.as_str()), Some("/repos/c"));
        assert_eq!(
            last.current_entries
                .iter()
                .filter(|e| matches!(e, CurrentRepoEntry::FocusedTree(_)))
                .count(),
            1
        );

        // devices 表示中は active lane を見ず、先頭にフォールバック
        state.devices_active = true;
        let devices = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(devices.focus_entry_index(), Some(0));
    }

    #[test]
    fn focus_tree_keeps_lead_root_even_without_sub_lanes() {
        let mut state = SidebarState::default();
        state
            .processes
            .push(test_repo("/repos/vp", "vantage-point", Some("running")));
        state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![test_lane("vp", "lead")]);
        let part = partition_repos_and_lanes(&state, &LanesSpatialState::new());
        let focus = part.focus().expect("focus");
        assert_eq!(
            focus.root_lane.as_ref().map(|l| l.address.name.as_str()),
            Some("lead")
        );
        assert!(focus.sub_lanes.is_empty());
    }

    #[test]
    fn flat_row_labels_lead_with_repo_name_for_root_and_lane_name_for_sub() {
        // root（lead）行: 一次認知はプロジェクト名。lead は地トーンで横に添えるだけ
        let root = flat_row_labels("creo-memories", &test_lane("creo-memories", "lead"));
        assert_eq!(root.primary, "creo-memories");
        assert_eq!(root.secondary, "lead");

        // sub-lane 行: 主役は sub-lane 名、地にプロジェクト名
        let sub = test_lane("ladyland", "starter-set-transport");
        assert!(is_sub_lane(&sub));
        let labels = flat_row_labels("ladyland", &sub);
        assert_eq!(labels.primary, "starter-set-transport");
        assert_eq!(labels.secondary, "ladyland");
    }

    #[test]
    fn focus_scroll_request_fires_on_first_focus_and_when_focus_entry_is_pushed_down() {
        let mut spatial = LanesSpatialState::new();
        // ① 初回にアクティブ Repo が確定したとき
        spatial.sync_focus_spotlight(Some("/repos/vp"));
        spatial.sync_focus_entry_index(Some(0));
        assert!(spatial.take_focus_scroll_request());
        assert_eq!(spatial.focus_spotlight_gen, 0);

        // 同じ位置のまま（ユーザーが手で動かしているだけ）なら邪魔しない
        spatial.sync_focus_spotlight(Some("/repos/vp"));
        spatial.sync_focus_entry_index(Some(0));
        assert!(!spatial.take_focus_scroll_request());

        // ③ 同じ Repo のまま、上側に Repo が届いて 0 → 5 に押し下げられたとき
        spatial.sync_focus_spotlight(Some("/repos/vp"));
        spatial.sync_focus_entry_index(Some(5));
        assert!(spatial.take_focus_scroll_request());
        // 展開アニメーションは再発火させない
        assert_eq!(spatial.focus_spotlight_gen, 0);

        // ② Repo が変わったとき（gen も進む）
        spatial.sync_focus_spotlight(Some("/repos/other"));
        spatial.sync_focus_entry_index(Some(5));
        assert!(spatial.take_focus_scroll_request());
        assert_eq!(spatial.focus_spotlight_gen, 1);

        // アクティブ Repo が無くなったら位置も忘れ、次に現れたらまた追従する
        spatial.sync_focus_entry_index(None);
        assert!(!spatial.take_focus_scroll_request());
        spatial.sync_focus_entry_index(Some(2));
        assert!(spatial.take_focus_scroll_request());
    }

    #[test]
    fn focus_scroll_request_follows_spotlight_changes_and_anim_gen_cancels_old_tasks() {
        let mut spatial = LanesSpatialState::new();
        // 初回の観測ではスクロールしない
        spatial.sync_focus_spotlight(Some("/repos/a"));
        assert!(!spatial.take_focus_scroll_request());

        // Repo が変わったら 1 回だけ要求が立つ
        spatial.sync_focus_spotlight(Some("/repos/b"));
        assert!(spatial.take_focus_scroll_request());
        assert!(!spatial.take_focus_scroll_request());

        // PAUSED から再開（mark_resuming 経由で spotlight が変わる）も要求を立てる
        spatial.mark_resuming("/repos/c", true, Instant::now());
        assert!(spatial.take_focus_scroll_request());

        // 新しいアニメーションを始めると古い世代は無効になる
        let g1 = spatial.begin_scroll_anim();
        assert!(spatial.is_scroll_anim_current(g1));
        let g2 = spatial.begin_scroll_anim();
        assert!(!spatial.is_scroll_anim_current(g1));
        assert!(spatial.is_scroll_anim_current(g2));
    }

    #[test]
    fn optimistic_resuming_and_pausing_move_immediately_and_reconcile_on_daemon_or_timeout() {
        let mut state = SidebarState::default();
        state
            .processes
            .push(test_repo("/repos/a", "a", Some("running")));
        state
            .processes
            .push(test_repo("/repos/b", "b", Some("stopped")));
        state
            .lanes_by_repo
            .insert("/repos/a".into(), vec![test_lane("a", "lead")]);

        let t0 = Instant::now();
        let mut spatial = LanesSpatialState::new();
        // Initial projection establishes focus = /repos/a without incrementing spotlight gen
        let init_part = partition_repos_and_lanes(&state, &spatial);
        assert!(!spatial.sync_focus_spotlight(init_part.focus().map(|f| f.repo.path.as_str())));
        assert_eq!(spatial.focus_spotlight_gen, 0);

        // 0ms optimistic resume + focus on stopped repo /repos/b
        assert!(spatial.mark_resuming("/repos/b", true, t0));
        assert_eq!(spatial.focus_spotlight_gen, 1);

        let part = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(part.focus().map(|f| f.repo.path.as_str()), Some("/repos/b"));
        assert!(part.focus().unwrap().is_resuming);
        assert!(part.paused_repos.is_empty());
        assert_eq!(part.flat_rows().len(), 1);
        assert_eq!(part.flat_rows()[0].repo.path, "/repos/a");

        // 0ms optimistic pause on running repo /repos/a
        spatial.mark_pausing("/repos/a", t0);
        let part_paused = partition_repos_and_lanes(&state, &spatial);
        assert!(part_paused.flat_rows().is_empty());
        assert_eq!(part_paused.paused_repos.len(), 1);
        assert_eq!(part_paused.paused_repos[0].path, "/repos/a");

        // Daemon catches up: /repos/b becomes running with its lead lane, /repos/a becomes stopped
        state.processes[0].state = Some("stopped".into());
        state.processes[1].state = Some("running".into());
        state
            .lanes_by_repo
            .insert("/repos/b".into(), vec![test_lane("b", "lead")]);
        let auto_select = spatial.reconcile(&state, t0 + Duration::from_secs(1));
        assert_eq!(auto_select, Some(("/repos/b".into(), "b/lane/lead".into())));
        assert!(spatial.optimistic_resuming.is_empty());
        assert!(spatial.optimistic_pausing.is_empty());
        assert!(
            spatial
                .pending_focus_repo_on_ready
                .as_ref()
                .is_some_and(|p| p.repo_path == "/repos/b" && p.select_dispatched)
        );
        // Once async `select_lane` updates `active_lane_address`, pending focus clears cleanly
        state.active_lane_address = Some("b/lane/lead".into());
        assert_eq!(spatial.reconcile(&state, t0 + Duration::from_secs(1)), None);
        assert!(spatial.pending_focus_repo_on_ready.is_none());

        // Timeout fallback (8s): stalled optimistic flags auto-clear
        spatial.mark_resuming("/repos/a", true, t0);
        spatial.mark_pausing("/repos/b", t0);
        let after_timeout = spatial.reconcile(&state, t0 + OPTIMISTIC_TRANSITION_TIMEOUT);
        assert_eq!(after_timeout, None);
        assert!(spatial.optimistic_resuming.is_empty());
        assert!(spatial.optimistic_pausing.is_empty());
        assert!(spatial.pending_focus_repo_on_ready.is_none());
    }

    #[test]
    fn pending_focus_prevents_same_frame_snapback_and_double_spotlight_increment() {
        let mut state = SidebarState::default();
        state
            .processes
            .push(test_repo("/repos/a", "a", Some("running")));
        state
            .processes
            .push(test_repo("/repos/b", "b", Some("stopped")));
        state
            .lanes_by_repo
            .insert("/repos/a".into(), vec![test_lane("a", "lead")]);
        state.active_lane_address = Some("a/lane/lead".into());

        let t0 = Instant::now();
        let mut spatial = LanesSpatialState::new();
        let init = partition_repos_and_lanes(&state, &spatial);
        assert!(!spatial.sync_focus_spotlight(init.focus().map(|f| f.repo.path.as_str())));
        assert_eq!(spatial.focus_spotlight_gen, 0);

        // User resumes paused /repos/b while /repos/a stays running & active
        assert!(spatial.mark_resuming("/repos/b", true, t0));
        assert_eq!(spatial.focus_spotlight_gen, 1);

        // Daemon reports /repos/b running + lanes loaded, but async `select_lane` has not run yet
        // so `active_lane_address` still points at /repos/a on this frame.
        state.processes[1].state = Some("running".into());
        state
            .lanes_by_repo
            .insert("/repos/b".into(), vec![test_lane("b", "lead")]);

        let auto_select = spatial.reconcile(&state, t0 + Duration::from_secs(1));
        assert_eq!(auto_select, Some(("/repos/b".into(), "b/lane/lead".into())));

        // Same-frame projection must keep /repos/b as the active tree repo with NO snapback & NO gen bump
        let same_frame = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(
            same_frame.focus().map(|f| f.repo.path.as_str()),
            Some("/repos/b")
        );
        assert!(!spatial.sync_focus_spotlight(same_frame.focus().map(|f| f.repo.path.as_str())));
        assert_eq!(spatial.focus_spotlight_gen, 1);

        // A second render before `select_lane` lands must NOT dispatch duplicate `auto_select`
        assert_eq!(spatial.reconcile(&state, t0 + Duration::from_secs(1)), None);

        // Next tick: `select_lane` updates `active_lane_address` -> pending clears, gen stays 1
        state.active_lane_address = Some("b/lane/lead".into());
        assert_eq!(spatial.reconcile(&state, t0 + Duration::from_secs(1)), None);
        assert!(spatial.pending_focus_repo_on_ready.is_none());
        let after_select = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(
            after_select.focus().map(|f| f.repo.path.as_str()),
            Some("/repos/b")
        );
        assert!(!spatial.sync_focus_spotlight(after_select.focus().map(|f| f.repo.path.as_str())));
        assert_eq!(spatial.focus_spotlight_gen, 1);
    }

    #[test]
    fn pending_focus_expires_when_running_with_empty_lanes_and_cancels_on_manual_select() {
        let mut state = SidebarState::default();
        state
            .processes
            .push(test_repo("/repos/a", "a", Some("running")));
        state
            .processes
            .push(test_repo("/repos/b", "b", Some("stopped")));
        state
            .lanes_by_repo
            .insert("/repos/a".into(), vec![test_lane("a", "lead")]);
        state.active_lane_address = Some("a/lane/lead".into());

        let t0 = Instant::now();
        let mut spatial = LanesSpatialState::new();
        let _ = spatial.sync_focus_spotlight(Some("/repos/a"));

        // Resume /repos/b, daemon reaches "running" but lanes remain empty (stalled LanesLoaded)
        assert!(spatial.mark_resuming("/repos/b", true, t0));
        state.processes[1].state = Some("running".into());
        assert_eq!(spatial.reconcile(&state, t0 + Duration::from_secs(1)), None);
        assert!(spatial.optimistic_resuming.is_empty());
        assert_eq!(spatial.pending_focus_repo_path(), Some("/repos/b"));

        // After 8s timeout, pending_focus_repo_on_ready must expire even though repo is "running"
        assert_eq!(
            spatial.reconcile(&state, t0 + OPTIMISTIC_TRANSITION_TIMEOUT),
            None
        );
        assert!(spatial.pending_focus_repo_on_ready.is_none());
        let fallback = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(
            fallback.focus().map(|f| f.repo.path.as_str()),
            Some("/repos/a")
        );
        assert!(spatial.sync_focus_spotlight(fallback.focus().map(|f| f.repo.path.as_str())));

        // Manual selection while pending cancels focus override immediately
        let t1 = t0 + Duration::from_secs(10);
        assert!(spatial.mark_resuming("/repos/b", true, t1));
        assert_eq!(spatial.pending_focus_repo_path(), Some("/repos/b"));
        spatial.cancel_pending_focus();
        assert!(spatial.pending_focus_repo_on_ready.is_none());
        let manual = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(
            manual.focus().map(|f| f.repo.path.as_str()),
            Some("/repos/a")
        );
    }

    #[test]
    fn next_focus_lane_after_pause_selects_next_current_root_lane() {
        let mut state = SidebarState::default();
        state
            .processes
            .push(test_repo("/repos/a", "a", Some("running")));
        state
            .processes
            .push(test_repo("/repos/b", "b", Some("stopped")));
        state
            .processes
            .push(test_repo("/repos/c", "c", Some("running")));
        state
            .lanes_by_repo
            .insert("/repos/a".into(), vec![test_lane("a", "lead")]);
        state
            .lanes_by_repo
            .insert("/repos/b".into(), vec![test_lane("b", "lead")]);
        state.lanes_by_repo.insert(
            "/repos/c".into(),
            vec![test_lane("c", "sub-x"), test_lane("c", "lead")],
        );
        state.active_lane_address = Some("a/lane/lead".into());

        let mut spatial = LanesSpatialState::new();
        assert!(is_repo_currently_focused_or_active(
            &state, &spatial, "/repos/a"
        ));
        spatial.mark_pausing("/repos/a", Instant::now());

        // Skips stopped /repos/b and picks /repos/c's root `lead` lane
        let next = next_focus_lane_after_pause(&state, &spatial, "/repos/a");
        assert_eq!(next, Some(("/repos/c".into(), "c/lane/lead".into())));

        // When /repos/c is also pausing, no current fallback remains
        spatial.mark_pausing("/repos/c", Instant::now());
        assert_eq!(
            next_focus_lane_after_pause(&state, &spatial, "/repos/a"),
            None
        );
    }

    #[test]
    fn focus_spotlight_gen_increments_only_when_focus_repo_changes() {
        let mut spatial = LanesSpatialState::new();

        // First observation initializes without incrementing gen
        assert!(!spatial.sync_focus_spotlight(Some("/repos/a")));
        assert_eq!(spatial.focus_spotlight_gen, 0);

        // Same repo (e.g. switching between lead and sub-lane inside /repos/a) -> no increment
        assert!(!spatial.sync_focus_spotlight(Some("/repos/a")));
        assert_eq!(spatial.focus_spotlight_gen, 0);

        // Switching to a different repo -> increments gen
        assert!(spatial.sync_focus_spotlight(Some("/repos/b")));
        assert_eq!(spatial.focus_spotlight_gen, 1);

        // Staying on /repos/b -> no increment
        assert!(!spatial.sync_focus_spotlight(Some("/repos/b")));
        assert_eq!(spatial.focus_spotlight_gen, 1);

        // Clearing focus (all paused) -> does not increment
        assert!(!spatial.sync_focus_spotlight(None));
        assert_eq!(spatial.focus_spotlight_gen, 1);

        // Returning to a focus repo from empty -> increments gen
        assert!(spatial.sync_focus_spotlight(Some("/repos/a")));
        assert_eq!(spatial.focus_spotlight_gen, 2);
    }

    #[test]
    fn build_resume_repo_ipc_avoids_parallel_toggle_spawn_race_when_stopped() {
        for live in [Some("stopped"), None, Some("running")] {
            let msgs = build_resume_repo_ipc_messages("/repos/b", live);
            assert_eq!(msgs.len(), 1);
            let v: serde_json::Value = serde_json::from_str(&msgs[0]).unwrap();
            assert_eq!(v["t"], "process:restart");
            assert_eq!(v["path"], "/repos/b");
        }
    }

    #[test]
    fn immediate_pause_then_resume_waits_for_restart_cycle_without_snapping_back_to_paused() {
        let mut state = SidebarState::default();
        state
            .processes
            .push(test_repo("/repos/a", "a", Some("running")));
        state
            .lanes_by_repo
            .insert("/repos/a".into(), vec![test_lane("a", "lead")]);
        state.active_lane_address = Some("a/lane/lead".into());

        let t0 = Instant::now();
        let mut spatial = LanesSpatialState::new();
        let _ = spatial.sync_focus_spotlight(Some("/repos/a"));

        // Pause /repos/a optimistically, then immediately resume before daemon reports "stopped"
        spatial.mark_pausing("/repos/a", t0);
        let _ = spatial.mark_resuming_with_state("/repos/a", true, Some("running"), t0);

        // Stale "running" frame right after resume must NOT clear optimistic_resuming prematurely
        assert_eq!(
            spatial.reconcile(&state, t0 + Duration::from_millis(50)),
            None
        );
        assert!(spatial.optimistic_resuming.contains_key("/repos/a"));

        // Preceding stop lands ("stopping" -> "stopped"): repo must remain in CURRENT (no snapback)
        state.processes[0].state = Some("stopped".into());
        assert_eq!(
            spatial.reconcile(&state, t0 + Duration::from_millis(200)),
            None
        );
        assert!(spatial.optimistic_resuming.contains_key("/repos/a"));
        let during_stop = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(
            during_stop.focus().map(|f| f.repo.path.as_str()),
            Some("/repos/a")
        );
        assert!(during_stop.paused_repos.is_empty());

        // "starting" with cached lanes must NOT prematurely dispatch select_lane
        state.processes[0].state = Some("starting".into());
        state.active_lane_address = None;
        assert_eq!(
            spatial.reconcile(&state, t0 + Duration::from_millis(400)),
            None
        );
        assert!(spatial.optimistic_resuming.contains_key("/repos/a"));

        // Fresh "running" completes the restart cycle and dispatches auto_select
        state.processes[0].state = Some("running".into());
        let auto_select = spatial.reconcile(&state, t0 + Duration::from_millis(700));
        assert_eq!(auto_select, Some(("/repos/a".into(), "a/lane/lead".into())));
        assert!(spatial.optimistic_resuming.is_empty());
    }

    #[test]
    fn resolve_lane_agent_icon_maps_all_known_agents_and_validates_embedded_svgs() {
        assert_eq!(
            resolve_lane_agent_icon("claude"),
            Some(LaneAgentIcon::Claude)
        );
        assert_eq!(resolve_lane_agent_icon("hd"), Some(LaneAgentIcon::Claude));
        assert_eq!(
            resolve_lane_agent_icon(" Claude "),
            Some(LaneAgentIcon::Claude)
        );
        assert_eq!(resolve_lane_agent_icon("codex"), Some(LaneAgentIcon::Codex));
        assert_eq!(resolve_lane_agent_icon("agy"), Some(LaneAgentIcon::Agy));
        assert_eq!(resolve_lane_agent_icon("grok"), Some(LaneAgentIcon::Grok));
        assert_eq!(resolve_lane_agent_icon("muse"), Some(LaneAgentIcon::Muse));
        assert_eq!(
            resolve_lane_agent_icon("opencode"),
            Some(LaneAgentIcon::Builtin(CreoIconName::Code))
        );
        assert_eq!(
            resolve_lane_agent_icon("vpcode"),
            Some(LaneAgentIcon::Builtin(CreoIconName::Flask))
        );
        assert_eq!(
            resolve_lane_agent_icon("shell"),
            Some(LaneAgentIcon::Builtin(CreoIconName::Terminal))
        );
        assert_eq!(
            resolve_lane_agent_icon("custom-agent"),
            Some(LaneAgentIcon::Builtin(CreoIconName::Robot))
        );
        assert_eq!(resolve_lane_agent_icon(""), None);
        assert_eq!(resolve_lane_agent_icon("   "), None);

        for kind in [
            LaneAgentIcon::Claude,
            LaneAgentIcon::Codex,
            LaneAgentIcon::Agy,
            LaneAgentIcon::Grok,
            LaneAgentIcon::Muse,
        ] {
            let bytes = kind
                .custom_svg_bytes()
                .expect("custom brand icon must provide embedded SVG bytes");
            let xml = std::str::from_utf8(bytes).expect("embedded SVG must be valid UTF-8");
            assert!(xml.starts_with("<svg "), "{kind:?} must start with <svg");
            assert!(xml.ends_with("</svg>"), "{kind:?} must end with </svg>");
            assert!(
                xml.contains(r##"fill="#000000""##),
                "{kind:?} must normalize fill=\"#000000\" for GPUI resvg alpha tinting"
            );
            assert!(
                !xml.contains("currentColor"),
                "{kind:?} must not contain currentColor"
            );
            assert!(!xml.contains("1em"), "{kind:?} must not contain 1em");
            assert!(
                xml.contains(r#"width="24" height="24""#)
                    || xml.contains(r#"width="256" height="256""#),
                "{kind:?} must specify explicit numeric width and height"
            );
        }

        assert_eq!(
            LaneAgentIcon::Builtin(CreoIconName::Code).custom_svg_bytes(),
            None
        );
    }

    #[test]
    fn resolve_agent_icon_or_robot_falls_back_to_robot_for_blank_agents() {
        let known = [
            ("claude", LaneAgentIcon::Claude),
            (" HD ", LaneAgentIcon::Claude),
            ("Codex", LaneAgentIcon::Codex),
            ("agy", LaneAgentIcon::Agy),
            ("GROK", LaneAgentIcon::Grok),
            ("muse ", LaneAgentIcon::Muse),
            ("opencode", LaneAgentIcon::Builtin(CreoIconName::Code)),
            ("VPCode", LaneAgentIcon::Builtin(CreoIconName::Flask)),
            ("  shell", LaneAgentIcon::Builtin(CreoIconName::Terminal)),
        ];
        for (agent, expected) in known {
            assert_eq!(resolve_agent_icon_or_robot(agent), expected, "{agent:?}");
        }
        for blank_or_unknown in ["", "   ", "custom-agent"] {
            assert_eq!(
                resolve_agent_icon_or_robot(blank_or_unknown),
                LaneAgentIcon::Builtin(CreoIconName::Robot),
                "{blank_or_unknown:?}"
            );
        }
    }

    #[test]
    fn agent_display_label_names_every_known_engine_and_defaults_to_assistant() {
        let cases = [
            ("claude", "Claude"),
            (" HD ", "Claude"),
            ("Codex", "Codex"),
            ("agy", "Antigravity"),
            ("GROK", "Grok"),
            ("muse ", "Muse"),
            ("OpenCode", "OpenCode"),
            ("vpcode", "VPCode"),
            ("  Shell", "Shell"),
            ("", "Assistant"),
            ("   ", "Assistant"),
            ("custom-agent", "Assistant"),
        ];
        for (agent, label) in cases {
            assert_eq!(agent_display_label(agent), label, "{agent:?}");
        }
    }

    #[test]
    fn resolve_lane_session_agent_prefers_session_then_falls_back_to_lane_agent() {
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "agent": "claude",
            "sessions": {
                "root": 0,
                "focused": 1,
                "sessions": [
                    {"key": 0, "agent": "codex"},
                    {"key": 1, "agent": "  "}
                ]
            }
        }))
        .unwrap();
        // session の agent が優先
        assert_eq!(resolve_lane_session_agent(&lane, 0), "codex");
        // session の agent が空なら lane の agent
        assert_eq!(resolve_lane_session_agent(&lane, 1), "claude");
        // 該当 session が無いときも lane の agent
        assert_eq!(resolve_lane_session_agent(&lane, 9), "claude");

        // sessions 未到着でも lane の agent
        let no_sessions: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "agent": " grok "
        }))
        .unwrap();
        assert_eq!(resolve_lane_session_agent(&no_sessions, 0), "grok");

        // どちらも空なら空
        let blank: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"}
        }))
        .unwrap();
        assert_eq!(resolve_lane_session_agent(&blank, 0), "");
    }

    #[test]
    fn resolve_lane_representative_session_prefers_root_over_focused_and_falls_back_cleanly() {
        // Multi-session lane: #1 agy is root, #2 shell is focused -> must pick #1 agy
        let multi: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "state": "running",
            "agent": "claude",
            "sessions": {
                "root": 1,
                "focused": 2,
                "sessions": [
                    {"key": 2, "agent": "shell", "mode": "tui"},
                    {"key": 1, "agent": "agy", "mode": "gui"}
                ]
            }
        }))
        .unwrap();
        let (agent, entry) = resolve_lane_representative_session(&multi);
        assert_eq!(agent, Some("agy"));
        assert_eq!(entry.map(|e| e.key), Some(1));

        // Root missing -> falls back to focused session
        let no_root: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "sub", "key": "vp/lane/sub"},
            "state": "running",
            "agent": "claude",
            "sessions": {
                "root": 9,
                "focused": 2,
                "sessions": [
                    {"key": 3, "agent": "shell", "mode": "tui"},
                    {"key": 2, "agent": "codex", "mode": "gui"}
                ]
            }
        }))
        .unwrap();
        let (agent, entry) = resolve_lane_representative_session(&no_root);
        assert_eq!(agent, Some("codex"));
        assert_eq!(entry.map(|e| e.key), Some(2));

        // Representative session has empty agent -> falls back to lane.agent
        let empty_entry_agent: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "sub", "key": "vp/lane/sub"},
            "state": "running",
            "agent": "grok",
            "sessions": {
                "root": 1,
                "focused": 1,
                "sessions": [
                    {"key": 1, "agent": "  ", "mode": "gui"}
                ]
            }
        }))
        .unwrap();
        let (agent, entry) = resolve_lane_representative_session(&empty_entry_agent);
        assert_eq!(agent, Some("grok"));
        assert_eq!(entry.map(|e| e.key), Some(1));

        // No sessions roster -> uses lane.agent directly
        let no_sessions: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "sub", "key": "vp/lane/sub"},
            "state": "running",
            "agent": "muse"
        }))
        .unwrap();
        let (agent, entry) = resolve_lane_representative_session(&no_sessions);
        assert_eq!(agent, Some("muse"));
        assert!(entry.is_none());
    }

    #[test]
    fn compact_ground_model_name_strips_provider_and_date_suffix_and_filters_empty_default() {
        assert_eq!(
            compact_ground_model_name("claude-opus-4-6-20260514").as_deref(),
            Some("claude-opus-4-6")
        );
        assert_eq!(
            compact_ground_model_name("anthropic/claude-sonnet-4-20250514").as_deref(),
            Some("claude-sonnet-4")
        );
        assert_eq!(
            compact_ground_model_name("openai/gpt-5.4").as_deref(),
            Some("gpt-5.4")
        );
        assert_eq!(
            compact_ground_model_name("  gemini-4-carbon  ").as_deref(),
            Some("gemini-4-carbon")
        );
        assert_eq!(
            compact_ground_model_name("openrouter/x-ai/grok-4").as_deref(),
            Some("grok-4")
        );
        assert_eq!(compact_ground_model_name(""), None);
        assert_eq!(compact_ground_model_name("   "), None);
        assert_eq!(compact_ground_model_name("default"), None);
        assert_eq!(compact_ground_model_name("DEFAULT"), None);
        assert_eq!(compact_ground_model_name("anthropic/default"), None);
        assert_eq!(compact_ground_model_name("anthropic/"), None);
    }

    #[test]
    fn resolve_lane_model_label_follows_live_chat_acp_settings_priority_order() {
        let base_lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "state": "running",
            "agent": "agy",
            "sessions": {
                "root": 1,
                "focused": 2,
                "sessions": [
                    {
                        "key": 1,
                        "agent": "agy",
                        "mode": "gui",
                        "acp_config": {
                            "options": [
                                {"id": "mode", "name": "Mode", "current_value": "agent"},
                                {"id": "model", "name": "Model", "current_value": "google/gemini-4-carbon-20260601"}
                            ]
                        },
                        "settings": {
                            "agy": {"model": "gemini-3-flash"},
                            "model": "top-level-fallback"
                        }
                    },
                    {
                        "key": 2,
                        "agent": "shell",
                        "mode": "tui"
                    }
                ]
            }
        }))
        .unwrap();

        let mut chats: HashMap<String, HashMap<u32, ChatState>> = HashMap::new();

        // 1a. Live ChatState.header_model wins over everything
        let mut live_header = ChatState::new();
        live_header.header_model = Some("anthropic/claude-opus-4-6-20260514".into());
        chats.insert("vp/lane/lead".into(), HashMap::from([(1u32, live_header)]));
        assert_eq!(
            resolve_lane_model_label(&base_lane, &chats).as_deref(),
            Some("claude-opus-4-6")
        );

        // 1b. Live ChatState.codex_config (selection.model before cfg.model) wins over ACP/settings
        let mut live_codex = ChatState::new();
        live_codex.codex_config = Some(crate::chat::model::CodexConfigView {
            model: Some("openai/gpt-5.3".into()),
            selection: Some(crate::chat::model::CodexSelection {
                model: "openai/gpt-5.4".into(),
                effort: "high".into(),
            }),
            ..Default::default()
        });
        chats.insert("vp/lane/lead".into(), HashMap::from([(1u32, live_codex)]));
        assert_eq!(
            resolve_lane_model_label(&base_lane, &chats).as_deref(),
            Some("gpt-5.4")
        );

        // 1c. When selection.model is empty/default, falls back to codex_config.model
        let mut live_codex_fallback = ChatState::new();
        live_codex_fallback.codex_config = Some(crate::chat::model::CodexConfigView {
            model: Some("openai/gpt-5.3".into()),
            selection: Some(crate::chat::model::CodexSelection {
                model: "default".into(),
                effort: "high".into(),
            }),
            ..Default::default()
        });
        chats.insert(
            "vp/lane/lead".into(),
            HashMap::from([(1u32, live_codex_fallback)]),
        );
        assert_eq!(
            resolve_lane_model_label(&base_lane, &chats).as_deref(),
            Some("gpt-5.3")
        );

        // 2. Without live chat model -> ACP dynamic option (id == "model") wins over settings
        chats.clear();
        assert_eq!(
            resolve_lane_model_label(&base_lane, &chats).as_deref(),
            Some("gemini-4-carbon")
        );

        // 3a. When ACP model is "default" -> falls back to settings[agent].model
        let mut acp_default_lane = base_lane.clone();
        acp_default_lane.sessions.as_mut().unwrap().sessions[0].acp_config =
            Some(serde_json::json!({
                "options": [
                    {"id": "model", "name": "Model", "current_value": "default"}
                ]
            }));
        assert_eq!(
            resolve_lane_model_label(&acp_default_lane, &chats).as_deref(),
            Some("gemini-3-flash")
        );

        // 3b. When settings[agent].model is absent -> falls back to top-level settings.model
        let mut top_level_lane = acp_default_lane.clone();
        top_level_lane.sessions.as_mut().unwrap().sessions[0].settings = Some(serde_json::json!({
            "model": "anthropic/claude-haiku-4-5-20251001"
        }));
        assert_eq!(
            resolve_lane_model_label(&top_level_lane, &chats).as_deref(),
            Some("claude-haiku-4-5")
        );

        // 4. When all sources are empty/default -> returns None (no agent-name fallback)
        let mut empty_lane = top_level_lane;
        empty_lane.sessions.as_mut().unwrap().sessions[0].settings =
            Some(serde_json::json!({"agy": {"model": "default"}}));
        assert_eq!(resolve_lane_model_label(&empty_lane, &chats), None);
    }

    #[test]
    fn build_lane_git_meta_parts_formats_focus_counters_and_flat_branch_only() {
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "sub", "key": "vp/lane/sub"},
            "state": "running",
            "branch": "fallback-branch",
            "sub_status": {
                "branch": "wip/feat",
                "ahead": 2,
                "behind": 1,
                "dirty_count": 3
            }
        }))
        .unwrap();
        assert_eq!(
            build_lane_git_meta_parts(&lane, true),
            vec!["wip/feat", "↑2", "↓1", "dirty 3"]
        );
        assert_eq!(build_lane_git_meta_parts(&lane, false), vec!["wip/feat"]);

        // Empty sub_status.branch falls back to lane.branch
        let fallback_lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "state": "running",
            "branch": "nightly",
            "sub_status": {"branch": "  "}
        }))
        .unwrap();
        assert_eq!(
            build_lane_git_meta_parts(&fallback_lane, true),
            vec!["nightly"]
        );
    }
}
