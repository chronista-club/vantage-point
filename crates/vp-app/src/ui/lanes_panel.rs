//! Lanes サイドバー（design 97）。今動いている lane の状況確認と、素早い移動のための 2 層:
//! - ① 稼働リスト: 起動中の全 Repo を 1 本の縦スクロールに並べる。sub-lane が見えている Repo は
//!   見出し行の下に Lead → sub-lane をツリーで並べる。並びは `#1–#8` を番号順に固定し、未ピンは
//!   `Need you` → `稼働中` → `Idle` → 熱量 → 登録順
//! - ② `Paused` 引き出し（既定は閉）: 停止中の全 Repo
//!
//! 詳細を開くのは選択中の 1 lane だけ。ほかは枠なしの 1 行で、右端に状態語だけを出す。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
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
use super::ambient_path::{AmbientFlowActivity, AmbientTuning};
use super::devices_panel::{PinLaneTarget, PinSettings, restore_pin_settings};
pub use super::devices_panel::{first_free_pin_slot, pin_number_of, pin_number_of_target};
use super::editor_host::EditorMetrics;
use super::lanes_layers::{
    DOT_SELECTION_RING_OUTSET_PX, FLIP_FRAME, FlipTrack, LiveBand, LiveSortKey, MeasuredRow,
    NeonState, VSpan, apply_frozen_order, center_scroll_offset, compute_flip_starts,
    display_repo_name, dot_ring_stub_drop, dot_selection_ring_diameter, lane_neon,
    order_live_repos, pin_monogram, reveal_scroll_offset, session_chips, sub_status_tokens,
};
use super::lanes_tree::{
    BranchFlags, DOT_TITLE_GAP_PX, LANE_ROW_HEIGHT_PX, LANE_ROW_PAD_LEFT_PX, LEAD_DOT_DIAMETER_PX,
    LiveTreeLayout, PIN_SLOT_WIDTH_PX, SUB_DOT_DIAMETER_PX, SUBAGENT_BRANCH_Y_PX, SizedTreeGuide,
    TreeGuideStyle, TreeGuideStyles, compact_figure_repo_icon_px, render_sized_tree_gutter,
    render_tree_stub_overlay, sub_dot_center_x, sub_subagent_connector, sub_text_x,
};
pub use super::midi_navigation::parse_hex_rgba;
use super::repo_icon::{RepoIconCtx, icon_state_from_activity, repo_icon_element};
use super::repo_icon_luau::{IconRhythm, IconState};
use crate::chat::model::ChatState;
use crate::daemon_wire::{LaneInfo, LaneSessionEntryWire};
use crate::generated::sidebar_ipc::LocalUrlsResult;
use crate::pane::{RepoPaneState, SidebarState};

const FALLBACK_AGENTS: &[&str] = &["claude", "codex", "agy", "grok"];

/// Optimistic pause / resume transitions auto-expire after 8 seconds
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
/// confirmation. Stays armed until either its lane becomes active, the user manually selects another lane, or `OPTIMISTIC_TRANSITION_TIMEOUT` elapses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingFocusOnReady {
    pub(crate) repo_path: String,
    pub(crate) started_at: Instant,
    pub(crate) select_dispatched: bool,
    /// 選択が届いたら行を中央へ寄せる（検索から起こした時）。
    pub(crate) center: bool,
}

/// 選択中の行の寄せ方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RevealAlign {
    /// 視界外の時だけ、近い端へ寄せる（通常の選択移動）。
    Edge,
    /// 常に縦中央へ置く（検索からの選択）。
    Center,
}

impl RevealAlign {
    /// この寄せ方でのスクロール量（calculation）。動かさなくてよければ `None`。
    fn scroll_offset(
        self,
        viewport: VSpan,
        item: VSpan,
        offset_y: f32,
        max_offset_y: f32,
    ) -> Option<f32> {
        match self {
            Self::Edge => reveal_scroll_offset(viewport, item, offset_y, max_offset_y),
            Self::Center => center_scroll_offset(viewport, item, offset_y, max_offset_y),
        }
    }
}

/// 選択が移った先の行へ寄せる予約。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingReveal {
    pub(crate) address: String,
    pub(crate) align: RevealAlign,
}

/// Lanes パネルの空間状態（スクロール・並びの凍結・席替え）と、楽観的な起動 / 停止の状態。
/// `processings_*` は稼働リストの状態。
pub(crate) struct LanesSpatialState {
    pub(crate) optimistic_resuming: HashMap<String, OptimisticResume>,
    pub(crate) optimistic_pausing: HashMap<String, Instant>,
    pub(crate) pending_focus_repo_on_ready: Option<PendingFocusOnReady>,
    /// sub-lane を手で畳んだ Repo。
    pub(crate) collapsed_focus_trees: HashSet<String>,
    pub(crate) paused_drawer_open: bool,
    pub(crate) paused_drawer_gen: u64,
    pub(crate) paused_scroll: ScrollHandle,
    pub(crate) processings_scroll: ScrollHandle,
    /// 選択中の lane を一度でも見たか（初回の検知用）。
    pub(crate) processings_selected_seen: bool,
    /// 前のコマで選択中だった lane の address。
    pub(crate) processings_last_selected: Option<String>,
    /// 選択が移った先の行へ寄せる予約。
    pub(crate) processings_pending_reveal: Option<PendingReveal>,
    /// 検索から選んだ lane の address。選択中になったら中央へ寄せる（選択の反映は後のコマになりうる）。
    pub(crate) processings_center_target: Option<String>,
    /// 予約した reveal を試したコマ数（測れないまま居座らないための上限に使う）。
    pub(crate) processings_reveal_attempts: u8,
    /// 稼働リストにカーソルが乗っている。
    pub(crate) processings_hovered: bool,
    /// ホバー中に凍結した並び（カーソルが外れるか、ピン / `⏸` 操作で解く）。
    pub(crate) processings_frozen: Option<Vec<String>>,
    /// 前のコマで描いた稼働リストの並び（FLIP の旧位置の元。スクロールの子の index と一致する）。
    pub(crate) processings_last_order: Vec<String>,
    /// 前のコマの、各 Repo の塊の高さの署名。違うコマは席替えを滑らせない。
    last_shapes: std::collections::BTreeMap<String, BlockShape>,
    /// 走っている席替え（repo path → 動き始めのずれ）。
    pub(crate) flip_tracks: HashMap<String, FlipTrack>,
    /// 席替えの描画ループの世代（新しいループが来たら古いループは止まる）。
    pub(crate) flip_anim_gen: u64,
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
            collapsed_focus_trees: HashSet::new(),
            paused_drawer_open: false,
            paused_drawer_gen: 0,
            paused_scroll: ScrollHandle::new(),
            processings_scroll: ScrollHandle::new(),
            processings_selected_seen: false,
            processings_last_selected: None,
            processings_pending_reveal: None,
            processings_center_target: None,
            processings_reveal_attempts: 0,
            processings_hovered: false,
            processings_frozen: None,
            processings_last_order: Vec::new(),
            last_shapes: std::collections::BTreeMap::new(),
            flip_tracks: HashMap::new(),
            flip_anim_gen: 0,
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
                    if pending.center {
                        self.processings_center_target
                            .clone_from(&state.active_lane_address);
                    }
                } else if !pending.select_dispatched {
                    let origin = state.origin_by_repo.get(&pending_path).map(String::as_str);
                    if let Some(root) = preferred_root_lane(lanes, origin) {
                        auto_select = Some((pending_path, root.address.key()));
                        // Keep `pending_focus_repo_on_ready` armed (with `select_dispatched = true`)
                        // until `select_lane` lands on the next tick so later frames never dispatch
                        // a second `select_lane`.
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
        self.processings_center_target = None;
    }

    /// 検索から選んだ lane が選択中になったら、中央へ寄せるよう予約する。
    pub(crate) fn center_when_selected(&mut self, address: &str) {
        self.processings_center_target = Some(address.to_string());
    }

    /// 起動待ちの Repo（[`Self::focus_when_ready`]）を、選択が届いたら中央へ寄せるようにする。
    pub(crate) fn center_pending_focus(&mut self) {
        if let Some(pending) = self.pending_focus_repo_on_ready.as_mut() {
            pending.center = true;
        }
    }

    /// Record an optimistic resume (`Paused` -> live list).
    /// When `focus_on_ready` is `true`, the repo's lead lane is selected as soon as it is ready.
    #[cfg(test)]
    pub(crate) fn mark_resuming(&mut self, repo_path: &str, focus_on_ready: bool, now: Instant) {
        self.mark_resuming_with_state(repo_path, focus_on_ready, None, now);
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
    ) {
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
            self.focus_when_ready(repo_path, now);
        }
    }

    /// lane が届き次第、その Repo の Lead を選ぶよう予約する。
    pub(crate) fn focus_when_ready(&mut self, repo_path: &str, now: Instant) {
        self.pending_focus_repo_on_ready = Some(PendingFocusOnReady {
            repo_path: repo_path.to_string(),
            started_at: now,
            select_dispatched: false,
            center: false,
        });
    }

    /// Record an optimistic pause (live list -> `Paused`).
    pub(crate) fn mark_pausing(&mut self, repo_path: &str, now: Instant) {
        self.optimistic_resuming.remove(repo_path);
        self.optimistic_pausing.insert(repo_path.to_string(), now);
        if self.pending_focus_repo_path() == Some(repo_path) {
            self.pending_focus_repo_on_ready = None;
        }
    }

    /// `Paused` 引き出しを開閉する。
    pub(crate) fn toggle_paused_drawer(&mut self) {
        self.paused_drawer_open = !self.paused_drawer_open;
        if self.paused_drawer_open {
            self.paused_drawer_gen = self.paused_drawer_gen.wrapping_add(1).max(1);
        }
    }

    /// 選択中の lane を記録し、前のコマから変わっていれば `true`（最初の選択も `true`）。
    /// 変わったコマは詳細を開く行が入れ替わって高さが変わるので、FLIP の旧位置（古い高さ）を使わない。
    /// `None` だけの起動直後コマでは `processings_selected_seen` を立てない。
    pub(crate) fn observe_processings_selected(&mut self, selected: Option<&str>) -> bool {
        let first = !self.processings_selected_seen && selected.is_some();
        if selected.is_some() {
            self.processings_selected_seen = true;
        }
        let changed = first || self.processings_last_selected.as_deref() != selected;
        if changed {
            self.processings_last_selected = selected.map(str::to_string);
        }
        changed
    }

    /// [`Self::observe_processings_selected`] に加えて、別の lane へ切り替わったら視界外 reveal を予約する。
    /// 最初の選択の描画では予約しない（起動直後にスクロール位置を動かさない）。選択が消えたら予約も消す。
    /// 検索から選んだ lane（[`Self::center_when_selected`]）なら、選択が変わらなくても中央へ寄せる。
    pub(crate) fn observe_processings_selected_and_arm_reveal(
        &mut self,
        selected: Option<&str>,
    ) -> bool {
        let first = !self.processings_selected_seen && selected.is_some();
        let changed = self.observe_processings_selected(selected);
        let center = selected.is_some() && self.processings_center_target.as_deref() == selected;
        // 予約した lane に着いたか、別の lane へ移ったら、中央寄せの予約は役目を終える
        if center || (changed && selected.is_some()) {
            self.processings_center_target = None;
        }
        if changed || center {
            self.processings_reveal_attempts = 0;
            self.processings_pending_reveal =
                selected
                    .filter(|_| center || !first)
                    .map(|address| PendingReveal {
                        address: address.to_string(),
                        align: if center {
                            RevealAlign::Center
                        } else {
                            RevealAlign::Edge
                        },
                    });
        }
        changed
    }

    /// 稼働リストへのホバーの出入り。外れたら次の描画で凍結が解ける。
    pub(crate) fn set_processings_hovered(&mut self, hovered: bool) {
        self.processings_hovered = hovered;
    }

    /// ピン / `⏸` の操作をしたら、ホバー中でも最新の並びへ反映する。
    pub(crate) fn refresh_processings_order(&mut self) {
        self.processings_frozen = None;
    }

    /// 描く並びを決める。ホバー中と、行に貼り付くポップオーバーを開いている間（`hold`）は凍結した並び。
    pub(crate) fn resolve_processings_order(
        &mut self,
        latest: &[String],
        hold: bool,
    ) -> Vec<String> {
        if !self.processings_hovered && !hold {
            self.processings_frozen = None;
            return latest.to_vec();
        }
        let frozen = self
            .processings_frozen
            .get_or_insert_with(|| latest.to_vec());
        let resolved = apply_frozen_order(frozen, latest);
        frozen.clone_from(&resolved);
        resolved
    }

    /// 描く並びを記録し、前のコマから並びが変わっていれば席替えを始める（長さはライブの `bpm` の半拍）。
    /// 席替えの描画ループを回す必要があれば `true`。
    pub(crate) fn observe_processings_order(
        &mut self,
        order: &[String],
        measured: &HashMap<String, MeasuredRow>,
        gap: f32,
        animate: bool,
        now: Instant,
        bpm: f32,
    ) -> bool {
        let changed = self.processings_last_order.as_slice() != order;
        if !animate {
            self.flip_tracks.clear();
        } else if changed && !self.processings_last_order.is_empty() {
            // 走っている途中のずれ（反転の途中）も旧位置に含めて、見えている位置から滑り直す
            let offsets: HashMap<String, f32> = self
                .flip_tracks
                .iter()
                .filter_map(|(k, t)| t.offset_at(now).map(|dy| (k.clone(), dy)))
                .collect();
            let starts =
                compute_flip_starts(&self.processings_last_order, measured, &offsets, order, gap);
            self.flip_tracks = starts
                .into_iter()
                .map(|(key, from_dy)| (key, FlipTrack::with_bpm(from_dy, now, bpm)))
                .collect();
        }
        self.flip_tracks
            .retain(|_, track| track.offset_at(now).is_some());
        if changed {
            self.processings_last_order = order.to_vec();
        }
        changed && !self.flip_tracks.is_empty()
    }

    /// `key` の要素の、いまの縦ずれ（席替えしていなければ 0）。
    pub(crate) fn flip_offset(&self, key: &str, now: Instant) -> f32 {
        self.flip_tracks
            .get(key)
            .and_then(|t| t.offset_at(now))
            .unwrap_or(0.0)
    }

    /// 走っている席替えがあるか。
    pub(crate) fn has_running_flip(&self, now: Instant) -> bool {
        self.flip_tracks
            .values()
            .any(|t| t.offset_at(now).is_some())
    }

    /// 新しい席替えの描画ループを始め、その世代を返す。
    pub(crate) fn begin_flip_anim(&mut self) -> u64 {
        self.flip_anim_gen = self.flip_anim_gen.wrapping_add(1);
        self.flip_anim_gen
    }

    pub(crate) fn toggle_focus_tree(&mut self, repo_path: &str) {
        if !self.collapsed_focus_trees.remove(repo_path) {
            self.collapsed_focus_trees.insert(repo_path.to_string());
        }
    }
}

/// 稼働リストの 1 Repo ぶん（= 並び替えの単位）。Lead と、同じ塊に並べる sub-lane。
#[derive(Debug, Clone)]
pub(crate) struct LiveRepoGroup {
    pub(crate) repo: RepoPaneState,
    /// 代表の root lane。起動直後でまだ lane が届いていない（または異常で root が無い）なら `None`。
    pub(crate) lead: Option<LaneInfo>,
    /// Lead 以外の lane（sub-lane、名前順）。
    pub(crate) subs: Vec<LaneInfo>,
    pub(crate) is_resuming: bool,
}

impl LiveRepoGroup {
    /// Lead → sub-lane の順の全 lane。
    pub(crate) fn lanes(&self) -> impl Iterator<Item = &LaneInfo> {
        self.lead.iter().chain(self.subs.iter())
    }

    #[must_use]
    pub(crate) fn has_lane(&self, address: Option<&str>) -> bool {
        address.is_some_and(|addr| self.lanes().any(|l| l.address.key() == addr))
    }
}

/// 全 Repo を 2 層（稼働リスト / `Paused` 引き出し）に分けた結果。どちらも `ordered_repos` の順。
#[derive(Debug, Clone)]
pub(crate) struct LanesPartition {
    pub(crate) live: Vec<LiveRepoGroup>,
    pub(crate) paused_repos: Vec<RepoPaneState>,
}

/// Returns `true` when the live daemon repo state is an active/running lifecycle state.
pub(crate) fn is_repo_state_running(state: Option<&str>) -> bool {
    matches!(state, Some("running" | "starting" | "restarting"))
}

/// Returns `true` when a repo belongs in the live list after applying optimistic overrides.
pub(crate) fn is_repo_effectively_current(
    repo: &RepoPaneState,
    spatial: &LanesSpatialState,
) -> bool {
    spatial.optimistic_resuming.contains_key(&repo.path)
        || (is_repo_state_running(repo.state.as_deref())
            && !spatial.optimistic_pausing.contains_key(&repo.path))
}

/// Split a repo's lanes into `(primary_root_lane, child_lanes)` for the tree view.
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

/// World の Repo か。World は専用の Peek が持つので、Lanes には出さない。
pub(crate) fn is_world_repo(state: &SidebarState, repo_path: &str) -> bool {
    state
        .activity
        .world_path
        .as_deref()
        .is_some_and(|world| !world.is_empty() && world == repo_path)
}

/// 登録 Repo と lane を 2 層へ決定論的に投影する（calculation）。並べ替えは [`order_live_groups`] が行う。
/// 停止中の Repo は、Atlas の所属に関係なくすべて `paused_repos` へ入る。
pub(crate) fn partition_repos_and_lanes(
    state: &SidebarState,
    spatial: &LanesSpatialState,
) -> LanesPartition {
    let mut live: Vec<LiveRepoGroup> = Vec::new();
    let mut paused_repos: Vec<RepoPaneState> = Vec::new();
    for repo in ordered_repos(state) {
        if is_world_repo(state, &repo.path) {
            continue;
        }
        if !is_repo_effectively_current(repo, spatial) {
            paused_repos.push(repo.clone());
            continue;
        }
        let lanes = state
            .lanes_by_repo
            .get(&repo.path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let origin = state.origin_by_repo.get(&repo.path).map(String::as_str);
        let (lead, subs) = split_focus_repo_lanes(lanes, origin);
        live.push(LiveRepoGroup {
            repo: repo.clone(),
            lead: lead.cloned(),
            subs: subs.into_iter().cloned().collect(),
            is_resuming: spatial.optimistic_resuming.contains_key(&repo.path),
        });
    }
    LanesPartition { live, paused_repos }
}

/// 稼働リストの並べ替えに要る外部の入力（data）。
pub(crate) struct LiveOrderInputs<'a> {
    pub(crate) state: &'a SidebarState,
    pub(crate) wire_unread_counts: &'a HashMap<String, usize>,
    pub(crate) chat_models: &'a HashMap<String, HashMap<u32, ChatState>>,
    pub(crate) pins: &'a PinSettings,
    pub(crate) warmth:
        &'a std::collections::BTreeMap<String, crate::session_state::RepoWarmthEntry>,
    pub(crate) now_ms: u64,
}

/// lane の process が生きているか。engine を持たない軽量 worktree は `spawning` で pid が無いので `false`。
fn is_lane_process_alive(lane: &LaneInfo) -> bool {
    lane.pid.is_some() || lane.state == "running"
}

/// Repo を稼働リストのどの帯に置くか（calculation）。Lead・sub-lane のどれか 1 本でも該当すれば、
/// Repo ごとその帯へ入る（親子を引き離さない）。
#[must_use]
pub(crate) fn live_band_of(
    group: &LiveRepoGroup,
    state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
) -> LiveBand {
    let needs_you = group
        .lanes()
        .any(|l| is_lane_needs_you(state, wire_unread_counts, l));
    let working = group.lanes().any(|l| {
        is_lane_working(l)
            || matches!(
                l.flow_state.as_deref(),
                Some("completed" | "complete" | "ready")
            )
            || !running_subagents_of_lane(l, chat_models).is_empty()
    }) || group.subs.iter().any(is_lane_process_alive);
    LiveBand::resolve(needs_you, working)
}

/// 稼働リストの Repo を並べ替える（calculation）。`#1–#8` → 帯 → 熱量 → 登録順（[`order_live_repos`]）。
pub(crate) fn order_live_groups(
    groups: Vec<LiveRepoGroup>,
    inputs: &LiveOrderInputs<'_>,
) -> Vec<LiveRepoGroup> {
    let keys: Vec<LiveSortKey> = groups
        .iter()
        .map(|g| LiveSortKey {
            path: g.repo.path.clone(),
            band: live_band_of(
                g,
                inputs.state,
                inputs.wire_unread_counts,
                inputs.chat_models,
            ),
            // 実在する lane のピンだけを見る（消えた sub-lane に残ったピンでは上がらない）
            min_pin_slot: g
                .lanes()
                .filter_map(|l| pin_number_of_target(inputs.pins, &g.repo.path, &l.address.key()))
                .min(),
            warmth: inputs
                .warmth
                .get(&g.repo.path)
                .map_or(0.0, |w| w.warmth_at(inputs.now_ms)),
        })
        .collect();
    reorder_groups(groups, &order_live_repos(&keys))
}

/// `order`（Repo path 列）の順に並べ直す。`order` に無い Repo は落とす。
fn reorder_groups(groups: Vec<LiveRepoGroup>, order: &[String]) -> Vec<LiveRepoGroup> {
    let mut by_path: HashMap<String, LiveRepoGroup> = groups
        .into_iter()
        .map(|g| (g.repo.path.clone(), g))
        .collect();
    order.iter().filter_map(|p| by_path.remove(p)).collect()
}

/// Repo の sub-lane の見せ方（calculation の結果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubsView {
    /// 手で畳んでいる。
    Collapsed,
    /// 展開中（既定）。シェブロンで畳める。
    Expanded,
    /// 見失わないよう必ず開く。畳めないのでシェブロンも出さない。
    ForcedOpen,
}

impl SubsView {
    #[must_use]
    pub(crate) fn is_visible(self) -> bool {
        self != Self::Collapsed
    }

    #[must_use]
    pub(crate) fn is_toggleable(self) -> bool {
        self != Self::ForcedOpen
    }
}

/// sub-lane の行を出すか、畳めるか（calculation）。既定は展開。sub-lane が選択中か `needs_you` の間と、
/// Lead が無い（シェブロンを置く行が無い）間は、手で畳んでいても必ず開く。
#[must_use]
pub(crate) fn subs_view(
    group: &LiveRepoGroup,
    collapsed_by_user: bool,
    active_address: Option<&str>,
    state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
) -> SubsView {
    let forced = group.lead.is_none()
        || group.subs.iter().any(|l| {
            active_address == Some(l.address.key().as_str())
                || is_lane_needs_you(state, wire_unread_counts, l)
        });
    if forced {
        SubsView::ForcedOpen
    } else if collapsed_by_user {
        SubsView::Collapsed
    } else {
        SubsView::Expanded
    }
}

/// 控えめな行の右端に出す状態語（data）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuietSignal {
    pub(crate) text: SharedString,
    pub(crate) tone: QuietTone,
}

/// 状態語の色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuietTone {
    /// 人の手を待っている（警告色）。
    Attention,
    /// 出荷待ち（成功色）。
    Done,
    /// 動いている（控えめな情報色）。
    Running,
}

/// 控えめな行の右端の状態語を決める（calculation）。待機中・停止中は何も出さない。
///
/// 応答待ち `you` → 未読 wire `W{n}` → 行き詰まり（`stuck` / `asking`）→ `run` → `ready` の順。
#[must_use]
pub(crate) fn quiet_signal(
    status: LaneStatusLabel,
    needs_you: bool,
    wire_unread: usize,
    working: bool,
) -> Option<QuietSignal> {
    let signal = |text: SharedString, tone| Some(QuietSignal { text, tone });
    match status.text {
        "you" | "blocked" => return signal("you".into(), QuietTone::Attention),
        _ if wire_unread > 0 => {
            return signal(format!("W{wire_unread}").into(), QuietTone::Attention);
        }
        _ if needs_you => return signal("you".into(), QuietTone::Attention),
        text if status.tone == LaneStatusTone::Warning => {
            return signal(text.into(), QuietTone::Attention);
        }
        _ => {}
    }
    if working {
        signal("run".into(), QuietTone::Running)
    } else if status.text == "ready" {
        signal("ready".into(), QuietTone::Done)
    } else {
        None
    }
}

/// 選択中の lane の詳細が何行で構成されるか（data）。描画（`render_lane_detail`）で行を増減する条件を
/// 足したら、ここにも足す。行の中身の文字だけが変わっても等しい。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DetailShape {
    pub(crate) has_ground_meta: bool,
    pub(crate) has_tokens: bool,
    /// session チップの数（折り返しで行が増える）。
    pub(crate) chips: usize,
    /// 削除のメニューを開いているか、確認ボタンに替わっているか。
    pub(crate) delete_menu: (bool, bool),
    /// 稼働中 Subagent ごとの、集計行を持つか。
    pub(crate) subagents: Vec<bool>,
    /// 開いている Wire inbox: (読み込み中, message の数, 展開中の message の数, エラー表示)。
    pub(crate) wire: Option<(bool, usize, usize, bool)>,
    /// 開いている Local URLs: (読み込み中, URL の数, エラー表示)。
    pub(crate) links: Option<(bool, usize, bool)>,
}

/// Repo の塊の高さを決める要素（data）。前のコマと違えば、測った高さが古いので、そのコマだけ席替えの
/// グライドを抑止する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockShape {
    rows: usize,
    /// この塊の中で選択中の lane の address と、その詳細。
    active: Option<(String, DetailShape)>,
    /// 開いている `+ Sub` フォームの、エラー表示の有無。
    add_sub: Option<bool>,
}

/// Repo の見出し行を立て、Lead を子枝の先頭へ下ろすか（calculation）。sub-lane が見えている間だけ。
/// `false` なら Lead の 1 行（未着なら仮の行）が Repo の行を兼ねる。
#[must_use]
pub(crate) fn is_split_tree(group: &LiveRepoGroup, subs_visible: bool) -> bool {
    group.lead.is_some() && !group.subs.is_empty() && subs_visible
}

/// 見出し行の dot の状態（calculation）。Repo の lane のうち最も急ぐもの（応答待ち → 稼働中）、
/// どれも無ければ Repo の状態。
#[must_use]
pub(crate) fn repo_header_presence(group: &LiveRepoGroup, state: &SidebarState) -> PresenceState {
    if group.is_resuming {
        return PresenceState::Reconnecting;
    }
    let any = |target: PresenceState| {
        group.lanes().any(|l| {
            let awaiting = state.awaiting_input.get(&l.address.key()).copied();
            lane_presence(l, awaiting.unwrap_or(false)) == target
        })
    };
    [PresenceState::Grace, PresenceState::Reconnecting]
        .into_iter()
        .find(|p| any(*p))
        .unwrap_or_else(|| repo_presence(group.repo.state.as_deref()))
}

/// Repo の塊の高さの署名（calculation）。`active` は選択中の lane（ほかの Repo の lane なら無視する）。
#[must_use]
pub(crate) fn block_shape(
    group: &LiveRepoGroup,
    expanded: bool,
    active: Option<(&str, &DetailShape)>,
    add_sub: Option<bool>,
) -> BlockShape {
    BlockShape {
        rows: 1
            + usize::from(is_split_tree(group, expanded))
            + if expanded { group.subs.len() } else { 0 },
        active: active
            .filter(|(addr, _)| group.has_lane(Some(addr)))
            .map(|(addr, detail)| (addr.to_string(), detail.clone())),
        add_sub,
    }
}

/// `repo_path` が起動後に選ぶ予約の Repo か、選択中の lane を持つ Repo なら `true`。
pub(crate) fn is_repo_currently_focused_or_active(
    state: &SidebarState,
    spatial: &LanesSpatialState,
    repo_path: &str,
) -> bool {
    if spatial.pending_focus_repo_path() == Some(repo_path) {
        return true;
    }
    !state.devices_active
        && state
            .active_lane_address
            .as_deref()
            .is_some_and(|active_addr| {
                state
                    .lanes_by_repo
                    .get(repo_path)
                    .is_some_and(|lanes| lanes.iter().any(|l| l.address.key() == active_addr))
            })
}

/// Choose the fallback `(repo_path, lane_address)` to focus immediately when the active/focus repo
/// is paused, preferring the first remaining live repo's root (`lead`) lane.
pub(crate) fn next_focus_lane_after_pause(
    state: &SidebarState,
    spatial: &LanesSpatialState,
    pausing_repo_path: &str,
) -> Option<(String, String)> {
    for repo in ordered_repos(state) {
        if repo.path == pausing_repo_path
            || is_world_repo(state, &repo.path)
            || !is_repo_effectively_current(repo, spatial)
        {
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

/// Sub-lane の三点リーダボタン（`⋯`）に使う Phosphor 単色ベクターアイコン。
pub(crate) const SUB_LANE_MORE_MENU_ICON: CreoIconName = CreoIconName::DotsHorizontal;
/// Sub-lane のコンテクストメニュー内削除項目に使う Phosphor 単色ベクターアイコン。
pub(crate) const SUB_LANE_DELETE_MENU_ICON: CreoIconName = CreoIconName::Trash;

/// Sub-lane の `⋯` コンテクストメニューと削除安全確認の状態（data）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SubLaneMenuState {
    pub(crate) open_menu_lane: Option<(String, String)>,
    pub(crate) confirm_delete_lane: Option<(String, String)>,
}

impl SubLaneMenuState {
    #[must_use]
    pub(crate) fn is_menu_open(&self, key: &(String, String)) -> bool {
        self.open_menu_lane.as_ref() == Some(key)
    }

    #[must_use]
    pub(crate) fn is_confirming_delete(&self, key: &(String, String)) -> bool {
        self.confirm_delete_lane.as_ref() == Some(key)
    }

    pub(crate) fn toggle_menu(&mut self, key: (String, String)) {
        if self.open_menu_lane.as_ref() == Some(&key) {
            self.open_menu_lane = None;
        } else {
            self.open_menu_lane = Some(key);
            self.confirm_delete_lane = None;
        }
    }

    pub(crate) fn request_delete_from_menu(&mut self, key: (String, String)) {
        self.open_menu_lane = None;
        self.confirm_delete_lane = Some(key);
    }

    pub(crate) fn cancel_delete(&mut self) {
        self.confirm_delete_lane = None;
    }

    pub(crate) fn clear(&mut self) {
        self.open_menu_lane = None;
        self.confirm_delete_lane = None;
    }
}

/// lane カード操作バーでの削除・メニュー露出仕様（calculation）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaneActionBarSpec {
    pub(crate) show_more_menu_btn: bool,
    pub(crate) show_context_menu: bool,
    pub(crate) show_confirm_delete: bool,
    /// 画面上に `CreoIconName::Trash` が見えているか（通常時は必ず `false`）。
    pub(crate) visible_trash_icon: bool,
}

#[must_use]
pub(crate) fn lane_action_bar_spec(
    is_sub: bool,
    menu_open: bool,
    confirming_delete: bool,
) -> LaneActionBarSpec {
    if !is_sub {
        return LaneActionBarSpec {
            show_more_menu_btn: false,
            show_context_menu: false,
            show_confirm_delete: false,
            visible_trash_icon: false,
        };
    }
    if confirming_delete {
        return LaneActionBarSpec {
            show_more_menu_btn: false,
            show_context_menu: false,
            show_confirm_delete: true,
            visible_trash_icon: false,
        };
    }
    LaneActionBarSpec {
        show_more_menu_btn: true,
        show_context_menu: menu_open,
        show_confirm_delete: false,
        visible_trash_icon: menu_open,
    }
}

/// 描いた選択中の行の位置（data）。`span` はスクロール前の座標（席替えの途中のずれを含む）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MeasuredLaneRow {
    pub(crate) repo_path: String,
    pub(crate) address: String,
    pub(crate) span: VSpan,
}

pub(crate) struct LanesPanelState {
    pub(crate) add_sub_repo: Option<String>,
    pub(crate) add_sub_slug: Entity<CreoInput>,
    pub(crate) add_sub_branch: Entity<CreoInput>,
    pub(crate) add_sub_agent: String,
    pub(crate) add_sub_pending: bool,
    pub(crate) add_sub_error: Option<String>,
    pub(crate) sub_menu: SubLaneMenuState,
    pub(crate) atlas_popover: super::lanes_atlases::AtlasPopoverState,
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
    pub(crate) search: super::lanes_search::LanesSearchState,
    /// 最後に描いた選択中の行の位置（描画中に書くので `spatial` とは別の cell）。
    selected_row: Rc<RefCell<Option<MeasuredLaneRow>>>,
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
            sub_menu: SubLaneMenuState::default(),
            atlas_popover: super::lanes_atlases::AtlasPopoverState::default(),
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
            search: super::lanes_search::LanesSearchState::new(cx),
            selected_row: Rc::new(RefCell::new(None)),
        }
    }

    pub(crate) fn clear_confirmations(&mut self) {
        self.sub_menu.clear();
        self.atlas_popover.close();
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
    !is_root_lane_name(lane.address.name.as_str())
}

/// lane 名が root（Lead）lane の名前か（旧 root 名も含む）。
pub(crate) fn is_root_lane_name(name: &str) -> bool {
    name == vp_paths::ROOT_LANE_NAME || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&name)
}

/// ピン先・切替先が root（Lead）lane か（calculation）。live lane があればそれで、無ければアドレス
/// 末尾の lane 名で決める（末尾が空なら表示名と同じく `lead` に倒す）。
pub(crate) fn lane_target_is_root(live_lane: Option<&LaneInfo>, address: &str) -> bool {
    live_lane.map_or_else(
        || {
            let tail = address
                .rsplit('/')
                .next()
                .map(str::trim)
                .filter(|seg| !seg.is_empty())
                .unwrap_or(vp_paths::ROOT_LANE_NAME);
            is_root_lane_name(tail)
        },
        |lane| !is_sub_lane(lane),
    )
}

/// root（Lead）lane を示す地側の印（`Compass`）。図（白いタイトル）にせず、`text_tertiary` の
/// 控えめなサイズで置く。`alpha` は地の不透明度。
pub(crate) fn render_lead_compass(
    size_px: f32,
    alpha: f32,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .opacity(alpha)
        .child(
            CreoIcon::new(CreoIconName::Compass)
                .size(CreoIconSize::Custom(logical_px(size_px)))
                .color(to_hsla(theme.text_tertiary)),
        )
        .into_any_element()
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

/// ピン枠の見出しを図 / 地に分ける（calculation）:
/// - root（`lead`）lane: 図 = Repo の表示名（[`display_repo_name`]）、地 = session 名（無ければなし）
///   （全マスが `lead` で並んで見分けがつかない、を避ける）
/// - sub-lane: 図 = session 名（無ければ sub-lane 名）、地 = Repo の表示名
///
/// session 名は [`super::workspace::resolve_lane_custom_session_title`]（live の lane があるときだけ）。
///
/// lane 名は live の `lane.address.name`、無ければ `target.address` の末尾の `/` 区切り
/// （空なら `"lead"`）。Repo 名は `RepoPaneState.name` → `lane.address.repo` → `target.address`
/// の先頭の `/` 区切りの順。
#[must_use]
pub fn pin_display_parts(
    state: &SidebarState,
    ui_focused: &HashMap<String, u32>,
    target: &PinLaneTarget,
) -> (String, Option<String>) {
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
        .map(display_repo_name)
        .filter(|name| !name.is_empty());

    let is_root = lane_label == vp_paths::ROOT_LANE_NAME
        || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&lane_label.as_str());
    let custom_title = found_lane.and_then(|lane| {
        super::workspace::resolve_lane_custom_session_title(lane, ui_focused, &state.session_titles)
    });
    match (is_root, repo_label) {
        (true, Some(repo)) => (repo, custom_title),
        (_, repo) => (custom_title.unwrap_or(lane_label), repo),
    }
}

/// Accessible / text display label for a pinned lane target (`"Vantage Point"`,
/// `"gpui-font (Vantage Point)"`), keeping Lane as Figure and Repo as Ground.
#[must_use]
pub fn pin_display_label(
    state: &SidebarState,
    ui_focused: &HashMap<String, u32>,
    target: &PinLaneTarget,
) -> String {
    let (lane_label, repo_label) = pin_display_parts(state, ui_focused, target);
    match repo_label {
        Some(repo) => format!("{lane_label} ({repo})"),
        None => lane_label,
    }
}

/// 見ている（focused）session か root session が、その `phase` か（calculation）。
fn focused_or_root_in_phase(lane: &LaneInfo, phase: &str) -> bool {
    let Some(reg) = lane.sessions.as_ref() else {
        return false;
    };
    let in_phase = |s: &LaneSessionEntryWire| s.progress.as_ref().is_some_and(|p| p.phase == phase);
    let focused = reg
        .sessions
        .iter()
        .find(|s| s.key == reg.focused)
        .or_else(|| reg.sessions.first());
    let root = reg.sessions.iter().find(|s| s.key == reg.root);
    focused.is_some_and(in_phase) || root.is_some_and(in_phase)
}

pub(crate) fn is_lane_working(lane: &LaneInfo) -> bool {
    matches!(lane.flow_state.as_deref(), Some("working" | "in_progress"))
        || focused_or_root_in_phase(lane, "working")
}

/// lane が人の手を待っているか（calculation）。`awaiting_input` がまだ届いていなくても、session が権限や
/// 質問の回答待ち（`requesting`）なら `true`（行の状態語 `you` と揃える）。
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
        || focused_or_root_in_phase(lane, "requesting")
        || wire_unread_counts.get(&addr).copied().unwrap_or(0) > 0
}

/// lane アドレスの key（chat の `lane`）から `needs_you` を求める。lane 一覧に見つかれば
/// [`is_lane_needs_you`] と同じ判定（応答待ち・`awaiting_user` / `blocked`・未読 wire）、
/// 見つからなければ key で引ける応答待ちと未読 wire だけで判定する。
pub(crate) fn is_lane_key_needs_you(
    state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
    lane_key: &str,
) -> bool {
    state
        .lanes_by_repo
        .values()
        .flatten()
        .find(|l| l.address.key() == lane_key)
        .map_or_else(
            || {
                state.awaiting_input.get(lane_key).copied().unwrap_or(false)
                    || wire_unread_counts.get(lane_key).copied().unwrap_or(0) > 0
            },
            |lane| is_lane_needs_you(state, wire_unread_counts, lane),
        )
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

// Embedded brand vector icons normalized to explicit numeric `width`/`height` + `fill="#000000"`.
// 形（mask）だけを持ち、色は [`brand_icon_svg`] が `fill` を差し替えて付ける（ブランドの色・グラデーション）。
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

/// Agent / Model のブランド（アイコンの形と色の単位）。`model` からベンダが分かればそれを優先し、
/// 分からなければ session の agent に倒す（[`resolve_brand_agent_icon`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BrandAgentIcon {
    /// Anthropic Claude（テラコッタ）
    Claude,
    /// Google Gemini / Antigravity（Google 4 色）
    Antigravity,
    /// OpenAI Codex（青紫〜ラベンダー）
    Codex,
    /// xAI Grok（暗いバッジの上に白銀）
    Grok,
    /// Meta Muse（アズール）
    Muse,
    /// Bokka（ローカル常駐 SLM — モノクロ Phosphor Cpu）
    Bokka,
    OpenCode,
    VpCode,
    Shell,
    /// 未知の agent。ブランド色を持たず、`Robot` をニュートラル色で塗る
    Unknown,
}

/// ブランドの塗り（data）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrandPaint {
    Solid(&'static str),
    /// 左上 → 右下の線形グラデーション（stop は等間隔）
    Linear(&'static [&'static str]),
    /// 暗いバッジ（角丸の面 + 輪郭）の上に単色。白っぽいブランド色を Light / Dark どちらでも沈ませない
    OnBadge {
        glyph: &'static str,
        badge: &'static str,
        outline: &'static str,
    },
}

impl BrandAgentIcon {
    pub(crate) const ALL: [Self; 10] = [
        Self::Claude,
        Self::Antigravity,
        Self::Codex,
        Self::Grok,
        Self::Muse,
        Self::Bokka,
        Self::OpenCode,
        Self::VpCode,
        Self::Shell,
        Self::Unknown,
    ];

    /// 形（`fill="#000000"` の mask SVG）。OpenCode / VPCode / Shell / Unknown は creo-ui 組み込みの形を借りる。
    const fn mask_svg_bytes(self) -> &'static [u8] {
        match self {
            Self::Claude => SVG_AGENT_CLAUDE_BYTES,
            Self::Antigravity => SVG_AGENT_AGY_BYTES,
            Self::Codex => SVG_AGENT_CODEX_BYTES,
            Self::Grok => SVG_AGENT_GROK_BYTES,
            Self::Muse => SVG_AGENT_MUSE_BYTES,
            Self::Bokka => CreoIconName::Cpu.svg_bytes(),
            Self::OpenCode => CreoIconName::Code.svg_bytes(),
            Self::VpCode => CreoIconName::Flask.svg_bytes(),
            Self::Shell => CreoIconName::Terminal.svg_bytes(),
            Self::Unknown => CreoIconName::Robot.svg_bytes(),
        }
    }

    /// ブランドの塗り。Unknown は持たない（テーマのニュートラル色で塗る）。
    const fn paint(self) -> Option<BrandPaint> {
        Some(match self {
            Self::Claude => BrandPaint::Solid("#D97757"),
            Self::Antigravity => BrandPaint::Linear(&["#4285F4", "#34A853", "#FBBC04", "#EA4335"]),
            Self::Codex => BrandPaint::Linear(&["#3941FF", "#7A9DFF", "#B1A7FF"]),
            Self::Grok => BrandPaint::OnBadge {
                glyph: "#F4F4F6",
                badge: "#18181B",
                outline: "#3F3F46",
            },
            Self::Muse => BrandPaint::Linear(&["#0081FB", "#0064E0"]),
            Self::Bokka => BrandPaint::Solid("#71717A"),
            Self::OpenCode => BrandPaint::Solid("#22D3EE"),
            Self::VpCode => BrandPaint::Solid("#34D399"),
            Self::Shell => BrandPaint::Solid("#94A3B8"),
            Self::Unknown => return None,
        })
    }
}

/// mask SVG の塗り。[`brand_icon_svg`] がこの属性をブランドの塗りへ差し替える。
const BRAND_MASK_FILL: &str = r##"fill="#000000""##;
/// グラデーションの id（1 枚の SVG に 1 つだけ置く）。
const BRAND_GRADIENT_ID: &str = "vp-brand-fill";
/// キャッシュする PNG の一辺（px）。表示は 10〜13pt なので Retina の 2x でも十分な解像度。
pub(crate) const BRAND_ICON_RASTER_PX: u32 = 64;

/// `viewBox="minx miny w h"` の幅と高さ（calculation）。
fn svg_view_box_size(svg_head: &str) -> Option<(f32, f32)> {
    let rest = &svg_head[svg_head.find("viewBox=\"")? + "viewBox=\"".len()..];
    let raw = &rest[..rest.find('"')?];
    let nums: Vec<f32> = raw
        .split([' ', ','])
        .filter(|t| !t.is_empty())
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    match nums.as_slice() {
        [_, _, w, h] if *w > 0.0 && *h > 0.0 => Some((*w, *h)),
        _ => None,
    }
}

/// ブランドの色を付けた SVG（calculation）。mask の `fill="#000000"` を単色・グラデーション参照へ差し替え、
/// バッジ付きのブランドは形の背面に角丸の面を敷く。Unknown は `None`（テーマ色で塗る）。
pub(crate) fn brand_icon_svg(icon: BrandAgentIcon) -> Option<String> {
    let paint = icon.paint()?;
    let mask = std::str::from_utf8(icon.mask_svg_bytes()).ok()?;
    let head_end = mask.find('>')? + 1;
    let (head, body) = mask.split_at(head_end);
    let (fill, defs, backdrop) = match paint {
        BrandPaint::Solid(color) => (color.to_string(), String::new(), String::new()),
        BrandPaint::Linear(stops) => {
            let last = stops.len().saturating_sub(1).max(1) as f32;
            let stops_xml: String = stops
                .iter()
                .enumerate()
                .map(|(i, color)| {
                    format!(
                        r#"<stop offset="{:.3}" stop-color="{color}"/>"#,
                        i as f32 / last
                    )
                })
                .collect();
            (
                format!("url(#{BRAND_GRADIENT_ID})"),
                format!(
                    r#"<defs><linearGradient id="{BRAND_GRADIENT_ID}" x1="0" y1="0" x2="1" y2="1">{stops_xml}</linearGradient></defs>"#
                ),
                String::new(),
            )
        }
        BrandPaint::OnBadge {
            glyph,
            badge,
            outline,
        } => {
            let (w, h) = svg_view_box_size(head)?;
            let stroke = w.min(h) * 0.04;
            (
                glyph.to_string(),
                String::new(),
                format!(
                    r#"<rect x="{x:.2}" y="{y:.2}" width="{rw:.2}" height="{rh:.2}" rx="{rx:.2}" fill="{badge}" stroke="{outline}" stroke-width="{stroke:.2}"/>"#,
                    x = stroke / 2.0,
                    y = stroke / 2.0,
                    rw = w - stroke,
                    rh = h - stroke,
                    rx = w.min(h) * 0.24,
                ),
            )
        }
    };
    let fill_attr = format!(r#"fill="{fill}""#);
    let head = head.replace(BRAND_MASK_FILL, &fill_attr);
    let body = body.replace(BRAND_MASK_FILL, &fill_attr);
    Some(format!("{head}{defs}{backdrop}{body}"))
}

/// 色付き SVG を `px`×`px` の PNG に描く（縦横比を保って中央に置く）。
fn rasterize_brand_svg(svg: &str, px: u32) -> Option<Vec<u8>> {
    use resvg::tiny_skia;
    use std::io::Cursor;

    let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default()).ok()?;
    let size = tree.size();
    let (sw, sh) = (size.width(), size.height());
    if !(sw > 0.0 && sh > 0.0) {
        return None;
    }
    let side = px as f32;
    let scale = side / sw.max(sh);
    let tx = (side - sw * scale) / 2.0;
    let ty = (side - sh * scale) / 2.0;
    let mut pixmap = tiny_skia::Pixmap::new(px, px)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, tx, ty),
        &mut pixmap.as_mut(),
    );
    // tiny-skia は premultiplied alpha。PNG は straight alpha なので戻してから書く
    let rgba: Vec<u8> = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    let img = image::RgbaImage::from_raw(px, px, rgba)?;
    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

/// ブランドごとの 64×64 PNG。初めて描く時に 1 度だけ全ブランドをラスタライズして使い回す。
static BRAND_ICON_IMAGES: LazyLock<HashMap<BrandAgentIcon, Arc<gpui::Image>>> =
    LazyLock::new(|| {
        BrandAgentIcon::ALL
            .into_iter()
            .filter_map(|icon| {
                let png = rasterize_brand_svg(&brand_icon_svg(icon)?, BRAND_ICON_RASTER_PX)?;
                Some((
                    icon,
                    Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, png)),
                ))
            })
            .collect()
    });

fn non_empty_trimmed(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// model 名からベンダのブランドを決める（calculation）。`provider/` の前置きと大文字は無視する。
/// ベンダが分からない model（空・`default`・未知の名前）は `None`。
pub(crate) fn brand_from_model(model: &str) -> Option<BrandAgentIcon> {
    let lower = non_empty_trimmed(model)?.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower).trim();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| name.starts_with(p));
    if starts(&["claude", "opus", "sonnet", "haiku", "fable"]) {
        Some(BrandAgentIcon::Claude)
    } else if starts(&["gemini"]) {
        Some(BrandAgentIcon::Antigravity)
    } else if starts(&["gpt-", "o1", "o3", "o4", "codex"]) {
        Some(BrandAgentIcon::Codex)
    } else if starts(&["grok"]) {
        Some(BrandAgentIcon::Grok)
    } else if starts(&["muse", "llama"]) {
        Some(BrandAgentIcon::Muse)
    } else {
        None
    }
}

/// session の agent からブランドを決める（calculation）。空・空白だけは `None`、未知の agent は `Unknown`。
pub(crate) fn brand_from_agent(agent: &str) -> Option<BrandAgentIcon> {
    let normalized = non_empty_trimmed(agent)?.to_ascii_lowercase();
    Some(match normalized.as_str() {
        "claude" | "hd" => BrandAgentIcon::Claude,
        "codex" => BrandAgentIcon::Codex,
        "agy" => BrandAgentIcon::Antigravity,
        "grok" => BrandAgentIcon::Grok,
        "muse" => BrandAgentIcon::Muse,
        "bokka" => BrandAgentIcon::Bokka,
        "opencode" => BrandAgentIcon::OpenCode,
        "vpcode" => BrandAgentIcon::VpCode,
        "shell" => BrandAgentIcon::Shell,
        _ => BrandAgentIcon::Unknown,
    })
}

/// モデル名優先のブランド解決（calculation）。`model` からベンダが分かればそれ、分からなければ agent。
/// どちらからも決まらない（agent が空で model も不明）ときは `None`（アイコンを出さない）。
pub(crate) fn resolve_brand_agent_icon(agent: &str, model: Option<&str>) -> Option<BrandAgentIcon> {
    model
        .and_then(brand_from_model)
        .or_else(|| brand_from_agent(agent))
}

/// 必ずアイコンを返す版。Chat の Agent バッジ用で、決まらなければ `Unknown`（`Robot`）に倒す。
pub(crate) fn resolve_brand_agent_icon_or_robot(
    agent: &str,
    model: Option<&str>,
) -> BrandAgentIcon {
    resolve_brand_agent_icon(agent, model).unwrap_or(BrandAgentIcon::Unknown)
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

/// ブランドアイコンを描く。`opacity` には行の減光などをそのまま渡す（画像だけが明るく
/// 浮かないように）。Unknown と、万一ラスタライズできなかったものは `CreoIcon` を `neutral` で塗る。
pub(crate) fn render_brand_agent_icon(
    icon: BrandAgentIcon,
    size_px: f32,
    neutral: gpui::Hsla,
    opacity: f32,
) -> AnyElement {
    use gpui::StyledImage as _;

    let size = logical_px(size_px);
    if let Some(image) = BRAND_ICON_IMAGES.get(&icon) {
        return gpui::img(Arc::clone(image))
            .size(size)
            .flex_shrink_0()
            .object_fit(gpui::ObjectFit::Contain)
            .opacity(opacity)
            .into_any_element();
    }
    let glyph = match icon {
        BrandAgentIcon::Unknown => CreoIcon::new(CreoIconName::Robot),
        other => CreoIcon::from_svg_bytes(Arc::<[u8]>::from(other.mask_svg_bytes())),
    };
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .opacity(opacity)
        .child(glyph.size(CreoIconSize::Custom(size)).color(neutral))
        .into_any_element()
}

/// lane 行・Session Tab・Engine Strip の agent アイコン。agent が空で model のベンダも分からなければ `None`。
pub(crate) fn render_lane_agent_icon(
    agent: &str,
    model: Option<&str>,
    size_px: f32,
    neutral: gpui::Hsla,
    opacity: f32,
) -> Option<AnyElement> {
    let icon = resolve_brand_agent_icon(agent, model)?;
    Some(render_brand_agent_icon(icon, size_px, neutral, opacity))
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
    let chat = chat_models
        .get(&addr)
        .and_then(|sessions| sessions.get(&session_key));
    resolve_session_model_label(effective_agent, entry, chat)
}

/// 会話の状態を持たない呼び出し側（Workspace の Session Tab / Split Pane Header）向け: session の
/// 登録情報（ACP の options・保存済み settings）だけから model 名を引く（calculation）。
pub(crate) fn resolve_session_entry_model_label(entry: &LaneSessionEntryWire) -> Option<String> {
    resolve_session_model_label(non_empty_trimmed(&entry.agent), Some(entry), None)
}

/// 1 session の model 名（短縮済み）。live の会話 → ACP の options → 保存済みの settings の順に見る
/// （calculation）。`agent` は settings の `settings[agent].model` を引くための実効 agent。
/// Session Tab のように会話の状態を持たない呼び出し側は `chat` に `None` を渡す。
pub(crate) fn resolve_session_model_label(
    effective_agent: Option<&str>,
    entry: Option<&LaneSessionEntryWire>,
    chat: Option<&ChatState>,
) -> Option<String> {
    // 1. Live ChatState (header_model -> codex_config selection/model)
    if let Some(chat) = chat {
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

/// 選択中の lane の状態行: `now ─ 状態語 · ▣n`（now 不在時は状態語から左詰め）。
/// `lead_compass_px` を渡すと、行の先頭に root（Lead）lane の地側 `Compass` を置く。
fn render_lane_status_line_row(
    line: &LaneStatusLine,
    lead_compass_px: Option<f32>,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    let mut row = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(logical_px(4.0));
    if let Some(px) = lead_compass_px {
        row = row.child(render_lead_compass(px, 1.0, theme));
    }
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
    agent_icon_px: f32,
    branch_icon_px: f32,
    /// root（Lead）lane の地側 `Compass` を行の先頭（Agent アイコンの手前）に置くときのサイズ。
    lead_compass_px: Option<f32>,
}

/// 地メタ行に出すもの（agent のアイコン・model・branch）が 1 つでもあるか（calculation）。
fn has_ground_meta(
    lane: &LaneInfo,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
) -> bool {
    let (agent, _entry) = resolve_lane_representative_session(lane);
    let model = resolve_lane_model_label(lane, chat_models);
    model.is_some()
        || lane_branch_trimmed(lane).is_some()
        || resolve_brand_agent_icon(agent.unwrap_or(""), None).is_some()
}

/// 席の属性（agent · model · ⑂ branch）の地メタ行。
fn render_lane_ground_meta_row(
    lane: &LaneInfo,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
    style: GroundMetaStyle,
    theme: &creo_ui_gpui::CreoTheme,
) -> Option<AnyElement> {
    let (agent, _entry) = resolve_lane_representative_session(lane);
    let model_label = resolve_lane_model_label(lane, chat_models);
    let agent_icon = render_lane_agent_icon(
        agent.unwrap_or(""),
        model_label.as_deref(),
        style.agent_icon_px,
        to_hsla(theme.text_tertiary),
        1.0,
    );
    // ↑↓ / dirty は下の地トークン行（`sub_status_tokens`）が出すので、ここでは branch だけ
    let branch = lane_branch_trimmed(lane);
    if agent_icon.is_none() && model_label.is_none() && branch.is_none() {
        return None;
    }
    let text = |s: String| {
        div()
            .min_w_0()
            .text_size(logical_px(10.0))
            .line_height(logical_px(13.0))
            .text_color(to_rgba(theme.text_tertiary))
            .truncate()
            .child(SharedString::from(s))
    };
    let mut row = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(logical_px(4.0));
    if let Some(px) = style.lead_compass_px {
        row = row.child(render_lead_compass(px, 1.0, theme));
    }
    if let Some(icon_el) = agent_icon {
        row = row.child(div().flex_shrink_0().flex().items_center().child(icon_el));
    }
    if let Some(model) = model_label {
        row = if branch.is_some() {
            row.child(text(model).flex_shrink(1.0).max_w(logical_px(110.0)))
                .child(ground_separator(theme))
        } else {
            row.child(text(model).flex_1())
        };
    }
    if let Some(branch) = branch {
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(logical_px(3.0))
                .child(
                    div().flex_shrink_0().flex().items_center().child(
                        CreoIcon::new(CreoIconName::GitBranch)
                            .size(CreoIconSize::Custom(logical_px(style.branch_icon_px)))
                            .color(to_hsla(theme.text_tertiary)),
                    ),
                )
                .child(text(branch).flex_1()),
        );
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
/// 優先順: 人の手が要る（you / stuck / asking）→ いま動いている（working）→
/// 出荷済み（ready）→ 止まっている（stopped）→ idle。flow_state は daemon の
/// `FlowState`（snake_case）で、lead は常に `None` なので session の phase と稼働状態で補う。
pub(crate) fn lane_status_label(lane: &LaneInfo, awaiting_input: bool) -> LaneStatusLabel {
    use LaneStatusTone::{Neutral, Success, Warning};
    let flow = lane.flow_state.as_deref().unwrap_or("");
    let phase = lane_progress_phase(lane);
    if awaiting_input || flow == "awaiting_user" || phase == Some("requesting") {
        return LaneStatusLabel::new("you", Warning);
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

/// 入力待ちを lane に集約し、working だけを活動語で詳しくする。
fn live_status(shell: &VpShell, lane: &LaneInfo, awaiting: bool) -> LaneStatusLabel {
    let addr = lane.address.key();
    let key = super::workspace::ui_focus_for_lane(&shell.ui_focused_session, lane);
    session_status(lane, awaiting, key, |id| {
        shell.ui.chat_models.get(&addr).and_then(|m| m.get(&id))
    })
}

fn session_status<'a>(
    lane: &LaneInfo,
    awaiting: bool,
    key: u32,
    chat_for: impl Fn(u32) -> Option<&'a crate::chat::model::ChatState>,
) -> LaneStatusLabel {
    let Some(reg) = lane.sessions.as_ref() else {
        return lane_status_label(lane, awaiting);
    };
    use super::workspace_panes::{SessionAttention, resolve_session_attention};
    let attention = |id| {
        reg.sessions
            .iter()
            .find(|s| s.key == id)
            .map(|entry| resolve_session_attention(entry, chat_for(id), false))
            .unwrap_or(SessionAttention::Idle)
    };
    let focused = attention(key);
    let root = if key == reg.root {
        focused
    } else {
        attention(reg.root)
    };
    // daemon と UI の選択が異なる場合も、入力待ちは lane の状態判定に先に渡す。
    let needs_input = awaiting || focused == SessionAttention::You || root == SessionAttention::You;
    let status = lane_status_label(lane, needs_input);
    let shown = if focused == SessionAttention::Idle {
        root
    } else {
        focused
    };
    match shown {
        SessionAttention::Active(a) if status.text == "working" => {
            LaneStatusLabel::new(a.label(), LaneStatusTone::Neutral)
        }
        _ => status,
    }
}

/// 地ワンライナー（now ─ 状態語 ─ Board 未読）の中身（data）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneStatusLine {
    pub(crate) now: Option<String>,
    pub(crate) status: LaneStatusLabel,
    pub(crate) board_unread: Option<u32>,
}

/// 地ワンライナーを組み立てる（calculation）。
pub(crate) fn build_lane_status_line(
    status: LaneStatusLabel,
    now: Option<String>,
    canvas_unread: u32,
) -> LaneStatusLine {
    LaneStatusLine {
        now: now.filter(|s| !s.trim().is_empty()),
        status,
        board_unread: (canvas_unread > 0).then_some(canvas_unread),
    }
}

pub(crate) fn lane_now_text(lane: &LaneInfo) -> Option<String> {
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

/// 選択中の行の Wire inbox を開閉する。`lane` は `(repo path, address)`。
fn toggle_wire_inbox(shell: &mut VpShell, lane: (String, String), cx: &mut Context<VpShell>) {
    if shell.lanes_panel.open_wire_lane.as_ref() == Some(&lane) {
        shell.lanes_panel.open_wire_lane = None;
        cx.notify();
        return;
    }
    shell.lanes_panel.open_wire_lane = Some(lane.clone());
    fetch_wire_inbox(shell, lane.0, lane.1, cx);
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

/// 選択中の行の Local URLs を開閉する。`lane` は `(repo path, address)`。
fn toggle_local_urls(shell: &mut VpShell, lane: (String, String), cx: &mut Context<VpShell>) {
    if shell.lanes_panel.open_links_lane.as_ref() == Some(&lane) {
        shell.lanes_panel.open_links_lane = None;
        cx.notify();
        return;
    }
    shell.lanes_panel.open_links_lane = Some(lane.clone());
    load_local_urls(shell, lane.0, lane.1, cx);
}

fn drain_sync_local_urls_result(shell: &mut VpShell) {
    if let Some(res) = shell.ui.last_local_urls.clone() {
        let follow_ups = shell.lanes_panel.on_local_urls_result(&res);
        for ipc in follow_ups {
            shell.send_sidebar_ipc(&ipc);
        }
    }
}

pub(crate) fn load_local_urls(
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

/// 停止中の Repo を起こし、lane が届き次第そこへ移る。
pub(crate) fn resume_repo_and_focus(
    shell: &mut VpShell,
    repo_path: String,
    cx: &mut Context<VpShell>,
) {
    let live_state = shell
        .ui
        .sidebar_state
        .processes
        .iter()
        .find(|p| p.path == repo_path)
        .and_then(|p| p.state.clone());

    shell.lanes_panel.clear_confirmations();
    shell
        .lanes_panel
        .spatial
        .borrow_mut()
        .mark_resuming_with_state(&repo_path, true, live_state.as_deref(), Instant::now());
    // PAUSED からの起床は熱イベント（稼働リストの並びに効く）
    crate::app::on_lanes::note_repo_heat(
        &mut shell.ui,
        &repo_path,
        super::lanes_layers::HeatKind::Resume,
    );

    for msg in build_resume_repo_ipc_messages(&repo_path, live_state.as_deref()) {
        shell.send_sidebar_ipc(&msg);
    }

    schedule_optimistic_timeout_notify(cx);
    cx.notify();
}

/// 稼働中の Repo の Lead へ移り、その address を返す。lane がまだ届いていなければ `None` で、届き次第移る。
pub(crate) fn jump_to_running_repo(
    shell: &mut VpShell,
    repo_path: &str,
    cx: &mut Context<VpShell>,
) -> Option<String> {
    let state = &shell.ui.sidebar_state;
    let origin = state.origin_by_repo.get(repo_path).map(String::as_str);
    let target = state
        .lanes_by_repo
        .get(repo_path)
        .and_then(|lanes| preferred_root_lane(lanes, origin))
        .map(|lane| lane.address.key());
    let mut spatial = shell.lanes_panel.spatial.borrow_mut();
    if let Some(address) = target.clone() {
        spatial.cancel_pending_focus();
        drop(spatial);
        shell.select_lane(repo_path.to_string(), address, cx);
    } else {
        spatial.focus_when_ready(repo_path, Instant::now());
        drop(spatial);
        schedule_optimistic_timeout_notify(cx);
        cx.notify();
    }
    target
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
    shell
        .lanes_panel
        .spatial
        .borrow_mut()
        .mark_resuming_with_state(&repo_path, false, live_state.as_deref(), Instant::now());
    // PAUSED からの起床は熱イベント（稼働リストの並びに効く）
    crate::app::on_lanes::note_repo_heat(
        &mut shell.ui,
        &repo_path,
        super::lanes_layers::HeatKind::Resume,
    );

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

    {
        let mut spatial = shell.lanes_panel.spatial.borrow_mut();
        spatial.mark_pausing(&repo_path, Instant::now());
        spatial.refresh_processings_order();
    }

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

pub(crate) fn micro_icon_btn(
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

pub(crate) fn pin_shortcut_hint(number: usize) -> String {
    #[cfg(target_os = "macos")]
    {
        format!("⌘{number}")
    }
    #[cfg(not(target_os = "macos"))]
    {
        format!("Ctrl+{number}")
    }
}

/// ピン先の Repo 表示名（モノグラム用）。`.vp.kdl` の `name` があればそれ、無ければ
/// [`pin_display_parts`] の Repo 側（root ピンは 1 つ目、sub-lane ピンは 2 つ目）。
pub(crate) fn pin_repo_display_name(
    badge: &super::repo_icon::RepoBadge,
    parts: (String, Option<String>),
    is_root: bool,
) -> String {
    if let Some(name) = badge.name.clone() {
        return name;
    }
    let (first, second) = parts;
    if is_root {
        first
    } else {
        second.unwrap_or(first)
    }
}

/// セル中央の Repo アイコン（`.vp.kdl` の画像 / 組み込み / Luau。無ければモノグラム）+ sub-lane の
/// `S` バッジ。`alpha` は選択状態に応じた控えめさ。
pub(crate) fn render_pin_cell_icon(
    badge: &super::repo_icon::RepoBadge,
    monogram_source: &str,
    icon_ctx: &RepoIconCtx,
    icon_px: f32,
    is_sub: bool,
    alpha: f32,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    let monogram_font = (icon_px * 0.55).max(8.0);
    let icon = repo_icon_element(badge, icon_px, to_rgba(theme.text_secondary), icon_ctx)
        .unwrap_or_else(|| {
            div()
                .size(logical_px(icon_px))
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(to_rgba(theme.surface_bg_emphasis))
                .flex()
                .items_center()
                .justify_center()
                .text_size(logical_px(monogram_font))
                .line_height(logical_px(monogram_font + 1.0))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(pin_monogram(monogram_source)))
                .into_any_element()
        });
    let mut holder = div()
        .relative()
        .size(logical_px(icon_px))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .opacity(alpha)
        .child(icon);
    if is_sub {
        // 同じ Repo の Lead と並べた時の見分け: アイコン右下の極小 `S`（Lead はアイコン単体）
        holder = holder.child(
            div()
                .absolute()
                .right(logical_px(-2.5))
                .bottom(logical_px(-2.5))
                .w(logical_px(8.0))
                .h(logical_px(8.0))
                .rounded(logical_px(2.0))
                .bg(to_rgba(theme.surface_bg_emphasis))
                .border_1()
                .border_color(to_rgba(theme.surface_border))
                .flex()
                .items_center()
                .justify_center()
                .text_size(logical_px(6.0))
                .line_height(logical_px(6.5))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(to_rgba(theme.text_primary))
                .child("S"),
        );
    }
    holder.into_any_element()
}

/// 選択中の lane のピンの割当 / 解除ボタン（番号は行頭の `#N` が出す）。
fn render_lane_pin_action(
    pins: &PinSettings,
    first_free_pin: Option<usize>,
    is_running: bool,
    repo_path: &str,
    addr: &str,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let theme = cx.creo_theme();
    let target = PinLaneTarget {
        path: repo_path.to_string(),
        address: addr.to_string(),
    };
    let pinned = pin_number_of_target(pins, repo_path, addr);
    let (icon, label) = match (pinned, first_free_pin) {
        (Some(n), _) => (
            CreoIconName::PushPinFill,
            format!("Unpin #{n} ({})", pin_shortcut_hint(n)),
        ),
        (None, Some(free)) if is_running => {
            (CreoIconName::PushPin, format!("Pin to #{}", free + 1))
        }
        _ => return None,
    };
    Some(
        micro_ground_icon_btn(format!("lane-pin-{addr}"), label, icon, false, &theme)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                if pinned.is_some() {
                    shell.clear_midi_pin_target(&target, cx);
                } else {
                    shell.pin_lane_to_first_free_slot(target.clone(), cx);
                }
            }))
            .into_any_element(),
    )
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

/// Subagent 子枝の見出し行の高さと、行の上下の余白（見出しの縦中央が枝の高さに揃う）。
const SUBAGENT_TITLE_LINE_PX: f32 = 14.0;
const SUBAGENT_ROW_PAD_Y_PX: f32 = SUBAGENT_BRANCH_Y_PX - SUBAGENT_TITLE_LINE_PX * 0.5;

/// 控えめな行のホバーの面の不透明度（選択中の面 1.0 と段差をつける）。
pub(crate) const ROW_HOVER_BG_ALPHA: f32 = 0.55;
/// lane の `PresenceDot`。通電中だけ外周に `brand_primary` のリング（`◉`）を重ねる。
/// 外側の箱は dot の直径のままで、選択の有無でレイアウト（幅・高さ・中心）は動かない。
/// リングは箱の外へ張り出すので、行の側で `overflow_hidden` を掛けない。
fn render_lane_presence_dot(
    id: SharedString,
    state: PresenceState,
    diameter_px: f32,
    neon: NeonState,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    let mut dot = div()
        .relative()
        .flex_shrink_0()
        .w(logical_px(diameter_px))
        .h(logical_px(diameter_px))
        .child(
            div()
                .opacity(neon.signal_alpha())
                .child(PresenceDot::new(id, state).diameter(diameter_px)),
        );
    if neon.is_on() {
        let ring = dot_selection_ring_diameter(diameter_px);
        dot = dot.child(
            div()
                .absolute()
                .top(logical_px(-DOT_SELECTION_RING_OUTSET_PX))
                .left(logical_px(-DOT_SELECTION_RING_OUTSET_PX))
                .w(logical_px(ring))
                .h(logical_px(ring))
                .rounded_full()
                .border_1()
                .border_color(to_rgba(theme.brand_primary)),
        );
    }
    dot.into_any_element()
}

/// 地トークン列（`Tier B · ~3 · ↑2 · ↓1 · merged`）。
fn render_ground_tokens_row(tokens_list: &[String], theme: &creo_ui_gpui::CreoTheme) -> AnyElement {
    let mut row = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(logical_px(4.0));
    for (idx, token) in tokens_list.iter().enumerate() {
        if idx > 0 {
            row = row.child(ground_separator(theme));
        }
        let color = match token.as_str() {
            "merged" => to_rgba(theme.semantic_success),
            "stalled" => to_rgba(theme.semantic_warning),
            _ => to_rgba(theme.text_tertiary),
        };
        row = row.child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(STATUS_LINE_TEXT_PX))
                .line_height(logical_px(STATUS_LINE_HEIGHT_PX))
                .text_color(color)
                .child(SharedString::from(token.clone())),
        );
    }
    row.into_any_element()
}

/// 選択中の lane の、複数セッションのチップ列。通常クリックは solo、`⌘+クリック` は並列トグル
/// （layout の状態は `VpShell::click_session_tab` に任せる）。
fn render_session_chips_row(
    chips: &[super::lanes_layers::SessionChip],
    addr: &str,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let mut row = div()
        .w_full()
        .min_w_0()
        .pt(logical_px(1.0))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(3.0));
    for chip in chips {
        let key = chip.key;
        let chip_addr = addr.to_string();
        let selected = chip.selected;
        let (bg, border, fg) = if selected {
            (
                to_rgba(theme.brand_primary_subtle),
                to_rgba(theme.brand_primary),
                readable_brand_text(&theme, theme.brand_primary_subtle),
            )
        } else {
            (
                to_rgba(theme.surface_bg_subtle).alpha(0.6),
                to_rgba(theme.surface_border_subtle),
                to_rgba(theme.text_tertiary),
            )
        };
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        let mut el = div()
            .id(SharedString::from(format!(
                "lane-session-chip-{addr}-{key}"
            )))
            .role(Role::Tab)
            .aria_label(SharedString::from(format!(
                "{}{}{}",
                chip.label,
                if chip.is_root { " (Lead)" } else { "" },
                if chip.running { " (working)" } else { "" }
            )))
            .flex_shrink_0()
            .h(logical_px(16.0))
            .px(logical_px(5.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(bg)
            .border_1()
            .border_color(border)
            .flex()
            .items_center()
            .gap(logical_px(3.0))
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |shell, ev: &gpui::ClickEvent, _win, cx| {
                cx.stop_propagation();
                let kind = super::workspace_panes::tab_click_kind(ev.modifiers().platform);
                shell.click_session_tab(chip_addr.clone(), key, kind, cx);
            }));
        if !selected {
            el = el.hover(move |s| s.bg(hover_bg));
        }
        // root（Lead）session のチップだけ、先頭に極小の地側 `Compass` を添える
        if chip.is_root {
            el = el.child(render_lead_compass(9.5, 1.0, &theme));
        }
        if chip.running {
            el = el.child(
                div()
                    .w(logical_px(4.5))
                    .h(logical_px(4.5))
                    .rounded_full()
                    .flex_shrink_0()
                    .bg(to_rgba(theme.semantic_info)),
            );
        }
        row = row.child(
            el.child(
                div()
                    .text_size(logical_px(9.5))
                    .line_height(logical_px(12.0))
                    .text_color(fg)
                    .child(SharedString::from(chip.label.clone())),
            ),
        );
    }
    row.into_any_element()
}

/// lane の chat セッション（`tui` 以外）で稼働中の Subagent を `(session key, 概要)` で集める
/// （calculation）。session key 順に並べる。
fn running_subagents_of_lane(
    lane: &LaneInfo,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
) -> Vec<(u32, crate::chat::model::SubagentOverview)> {
    let Some(sessions) = chat_models.get(&lane.address.key()) else {
        return Vec::new();
    };
    let is_tui = |key: u32| {
        lane.sessions
            .as_ref()
            .and_then(|r| r.sessions.iter().find(|s| s.key == key))
            .is_some_and(|s| s.mode == "tui")
    };
    let mut keys: Vec<u32> = sessions.keys().copied().filter(|k| !is_tui(*k)).collect();
    keys.sort_unstable();
    keys.into_iter()
        .flat_map(|key| {
            sessions[&key]
                .subagent_overviews(crate::chat::model::SubagentListFilter::Running)
                .into_iter()
                .map(move |o| (key, o))
        })
        .collect()
}

/// Subagent の子枝の 2 行目（token 数などの集計）。無ければ行ごと出さない。
fn subagent_metrics(overview: &crate::chat::model::SubagentOverview) -> Option<String> {
    overview
        .task
        .as_ref()
        .map(super::rrail_subagents::subagent_metrics_line)
        .filter(|m| !m.is_empty())
}

/// 稼働中 Subagent の子枝 1 行。クリックでその lane・session へ移り、Rsidebar の Subagents を開く。
fn render_subagent_branch_row(
    repo_path: &str,
    addr: &str,
    session_key: u32,
    overview: &crate::chat::model::SubagentOverview,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let kind = overview
        .subagent_type
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("agent")
        .to_string();
    let title = crate::chat::model::head_line(&overview.title, 36);
    let metrics = subagent_metrics(overview);
    let call_id = overview.call_id.clone();
    let click_repo = repo_path.to_string();
    let click_addr = addr.to_string();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);

    let head = div()
        .w_full()
        .min_w_0()
        .h(logical_px(SUBAGENT_TITLE_LINE_PX))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(9.5))
                .line_height(logical_px(SUBAGENT_TITLE_LINE_PX))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.semantic_info))
                .child(SharedString::from(kind)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(10.5))
                .line_height(logical_px(SUBAGENT_TITLE_LINE_PX))
                .text_color(to_rgba(theme.text_secondary))
                .truncate()
                .child(SharedString::from(title)),
        );

    let mut row = div()
        .id(SharedString::from(format!(
            "lane-subagent-{addr}-{}",
            overview.call_id
        )))
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "Running subagent: {}",
            overview.title
        )))
        .flex_1()
        .min_w_0()
        .px(logical_px(4.0))
        .py(logical_px(SUBAGENT_ROW_PAD_Y_PX))
        .rounded(logical_px(tokens::RADIUS_XS))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .flex_col()
        .child(head)
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            let active = !shell.ui.sidebar_state.devices_active
                && shell.ui.sidebar_state.active_lane_address.as_deref()
                    == Some(click_addr.as_str());
            if !active {
                shell
                    .lanes_panel
                    .spatial
                    .borrow_mut()
                    .cancel_pending_focus();
                shell.select_lane(click_repo.clone(), click_addr.clone(), cx);
            }
            shell.focus_session_from_ui(click_addr.clone(), session_key, cx);
            shell.rrail_ui.selected_subagent = Some(call_id.clone());
            shell.open_rrail_subagents(cx);
            cx.notify();
        }));
    if let Some(m) = metrics {
        row = row.child(
            div()
                .w_full()
                .min_w_0()
                .text_size(logical_px(9.5))
                .line_height(logical_px(12.0))
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(SharedString::from(m)),
        );
    }
    row.into_any_element()
}

/// Sub-lane の `⋯` から開くコンテクストメニュー枠（通常時は非表示のため、サイドバー上に裸のゴミ箱アイコンが出ない）。
fn render_sub_lane_context_menu(
    lane_scope_key: (String, String),
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let addr = lane_scope_key.1.clone();
    let danger_fg = to_rgba(theme.semantic_error);
    let danger_hover_bg = to_rgba(theme.semantic_error).alpha(0.14);
    div()
        .id(SharedString::from(format!("lane-context-menu-{addr}")))
        .occlude()
        .p(logical_px(3.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(to_rgba(theme.surface_surface))
        .border_1()
        .border_color(to_rgba(theme.surface_border))
        .shadow_sm()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            div()
                .id(SharedString::from(format!("lane-menu-delete-{addr}")))
                .role(Role::Button)
                .aria_label("Sub-lane を削除")
                .px(logical_px(8.0))
                .py(logical_px(4.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .flex()
                .items_center()
                .gap(logical_px(6.0))
                .cursor_pointer()
                .hover(move |s| s.bg(danger_hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    shell
                        .lanes_panel
                        .sub_menu
                        .request_delete_from_menu(lane_scope_key.clone());
                    cx.notify();
                }))
                .child(
                    CreoIcon::new(SUB_LANE_DELETE_MENU_ICON)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.semantic_error)),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(danger_fg)
                        .child("Sub-lane を削除"),
                ),
        )
        .into_any_element()
}

/// Sub-lane 削除の 2 段目安全確認ボタン群（`削除` / `戻す`）。
fn render_sub_lane_delete_confirm_buttons(
    repo_path: String,
    addr: String,
    cx: &mut Context<VpShell>,
) -> gpui::Div {
    let cancel_id = SharedString::from(format!("lane-del-cancel-{addr}"));
    div()
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .flex_shrink_0()
        .child(
            CreoButton::new(SharedString::from(format!("lane-del-ok-{addr}")), "削除")
                .variant(CreoButtonVariant::Danger)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.lanes_panel.sub_menu.clear();
                    let msg = serde_json::json!({
                        "t": "lane:delete",
                        "path": repo_path,
                        "address": addr,
                    })
                    .to_string();
                    shell.send_sidebar_ipc(&msg);
                    cx.notify();
                })),
        )
        .child(
            CreoButton::new(cancel_id, "戻す")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.lanes_panel.sub_menu.cancel_delete();
                    cx.notify();
                })),
        )
}

/// 行の枝のスイープの遅れ（拍）。
const ROW_BRANCH_DELAY_BEATS: f32 = 0.25;
/// `lead` の dot から下ろす子の幹のスイープの遅れ（拍）。
const CHILD_STUB_DELAY_BEATS: f32 = 0.5;

/// lane の dot から稼働中の Subagent へ下ろす幹の状態。幹は常に稼働中で、lane が応答待ちなら引力で流れる。
fn subagent_stub_flags(lane_needs_you: bool) -> BranchFlags {
    BranchFlags {
        is_active: false,
        is_working: true,
        is_needs_you: lane_needs_you,
    }
}

/// `sa_idx` 番目（0 始まり）の Subagent の枝のスイープの遅れ（1/8 拍ずつ、最初の子も親より遅れる）。
fn subagent_branch_delay_beats(sa_idx: usize) -> f32 {
    0.125 * (sa_idx as f32 + 1.0)
}

/// Repo の sub-lane の数（Luau アイコンの `ctx.sub_count`）。
pub(crate) fn repo_sub_lane_count(state: &SidebarState, repo_path: &str) -> usize {
    state
        .lanes_by_repo
        .get(repo_path)
        .map_or(0, |lanes| lanes.iter().filter(|l| is_sub_lane(l)).count())
}

/// 1 つの lane の稼働の状態（Luau アイコンの `ctx.state` と拍に使う）。応答待ち → 稼働中 → 待機の順。
fn lane_icon_activity(
    lane: &LaneInfo,
    needs_you: bool,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
) -> AmbientFlowActivity {
    if needs_you {
        AmbientFlowActivity::NeedsYou
    } else if is_lane_working(lane) || !running_subagents_of_lane(lane, chat_models).is_empty() {
        AmbientFlowActivity::Active
    } else {
        AmbientFlowActivity::Calm
    }
}

/// lane 1 本を代表にした Luau アイコンの ctx（稼働リストの行 / Workspace ヘッダ）。
///
/// 状態はその lane（応答待ち → 稼働中 → 待機）、`sub_count` は Repo の sub-lane 数。拍は稼働中・応答待ちで
/// reduced motion でない時だけ取る（アイコン自身はフレームを要求しない）。
pub(crate) fn lane_repo_icon_ctx(
    shell: &VpShell,
    theme: &creo_ui_gpui::CreoTheme,
    repo_path: &str,
    lane: &LaneInfo,
    needs_you: bool,
    active: bool,
    tuning: AmbientTuning,
) -> RepoIconCtx {
    let (state, rhythm) = icon_state_from_activity(
        lane_icon_activity(lane, needs_you, &shell.ui.chat_models),
        tuning,
    );
    RepoIconCtx::new(
        theme,
        state,
        repo_sub_lane_count(&shell.ui.sidebar_state, repo_path),
        active,
        rhythm,
    )
}

/// 停止中 Repo の 1 行（`Paused` 引き出し）。行のクリックで起動してそのまま移り、右端に Atlas ボタンと
/// `▶`（移らずに起動）。
fn render_paused_repo_row(
    shell: &VpShell,
    repo: &RepoPaneState,
    list: &LiveListCtx<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let badge = shell.repo_badge(&repo.path);
    let repo_display = badge.display_name(&repo.name);
    let hover_group = SharedString::from(format!("lane-row-group-{}", repo.path));
    let hover_bg = to_rgba(theme.surface_bg_emphasis).alpha(ROW_HOVER_BG_ALPHA);
    let focus_path = repo.path.clone();
    let background_path = repo.path.clone();
    div()
        .id(SharedString::from(format!(
            "paused-repo-resume-{}",
            repo.path
        )))
        .group(hover_group.clone())
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "Resume and focus {repo_display}"
        )))
        .w_full()
        .min_w_0()
        .h(logical_px(LANE_ROW_HEIGHT_PX))
        .flex_shrink_0()
        .pl(logical_px(LANE_ROW_PAD_LEFT_PX))
        .rounded(logical_px(tokens::RADIUS_S))
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(logical_px(DOT_TITLE_GAP_PX))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            resume_repo_and_focus(shell, focus_path.clone(), cx);
        }))
        .child(
            div().flex_shrink_0().child(
                PresenceDot::new(
                    SharedString::from(format!("paused-dot-{}", repo.path)),
                    PresenceState::Offline,
                )
                .diameter(6.0),
            ),
        )
        .children(repo_icon_element(
            &badge,
            compact_figure_repo_icon_px(list.metrics.repo_icon_size),
            to_rgba(theme.text_secondary),
            &RepoIconCtx::new(
                &theme,
                IconState::Paused,
                repo_sub_lane_count(&shell.ui.sidebar_state, &repo.path),
                false,
                IconRhythm::STILL,
            ),
        ))
        .child(row_title(repo_display.clone(), to_rgba(theme.text_tertiary)).flex_1())
        .child(render_repo_atlas_button(
            shell,
            repo,
            false,
            hover_group,
            list,
            cx,
        ))
        .child(
            micro_ground_icon_btn(
                format!("paused-resume-bg-{}", repo.path),
                format!("Resume {repo_display} in background"),
                CreoIconName::Play,
                false,
                &theme,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                resume_repo_background(shell, background_path.clone(), cx);
            })),
        )
        .into_any_element()
}

struct PausedShelfOpts<'a> {
    paused_repos: &'a [RepoPaneState],
    drawer_open: bool,
    drawer_gen: u64,
    paused_scroll: &'a ScrollHandle,
    reduced_motion: bool,
}

/// ② `Paused` 引き出し（既定は閉。0 件なら出さない）。
fn render_paused_shelf(
    shell: &VpShell,
    opts: PausedShelfOpts<'_>,
    list: &LiveListCtx<'_>,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let PausedShelfOpts {
        paused_repos,
        drawer_open,
        drawer_gen,
        paused_scroll,
        reduced_motion,
    } = opts;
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
                        .child(SharedString::from(format!("Paused ({paused_count})"))),
                ),
        );

    let mut shelf = div()
        .id("lanes-paused-shelf")
        .w_full()
        .flex_shrink_0()
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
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

        for repo in paused_repos {
            rows = rows.child(render_paused_repo_row(shell, repo, list, cx));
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

/// 稼働リストの Repo の塊どうしの縦の間隔。
const PROCESSINGS_GAP_PX: f32 = 2.0;
/// 視界外 reveal を測れないまま試し続けるコマ数の上限（起動中で行がまだ無い等）。
const PROCESSINGS_REVEAL_MAX_ATTEMPTS: u8 = 8;

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 席替え（FLIP グライド）が終わるまで、1 コマごとに描き直す。新しいループが始まったら古いループは止まる。
fn schedule_flip_anim(shell: &VpShell, cx: &mut Context<VpShell>) {
    let anim_gen = shell.lanes_panel.spatial.borrow_mut().begin_flip_anim();
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(FLIP_FRAME).await;
            let keep_going = this
                .update(cx, |shell, cx| {
                    let running = {
                        let spatial = shell.lanes_panel.spatial.borrow();
                        if spatial.flip_anim_gen != anim_gen {
                            return false;
                        }
                        spatial.has_running_flip(Instant::now())
                    };
                    cx.notify();
                    running
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        }
    })
    .detach();
}

/// 前のコマで描いた Repo の塊の縦位置を測る（席替えの旧位置）。スクロールの子は Repo の塊だけなので、
/// 並びの index がそのまま子の index になる。
/// 測った位置には走っている途中のずれが含まれるので、それを引いた layout 上の位置にする。
fn measure_processings_rows(
    spatial: &LanesSpatialState,
    now: Instant,
) -> HashMap<String, MeasuredRow> {
    spatial
        .processings_last_order
        .iter()
        .enumerate()
        .filter_map(|(idx, key)| {
            let b = spatial.processings_scroll.bounds_for_item(idx)?;
            Some((
                key.clone(),
                MeasuredRow {
                    top: b.top().as_f32() - spatial.flip_offset(key, now),
                    height: b.size.height.as_f32(),
                },
            ))
        })
        .collect()
}

/// 予約した reveal（端寄せ / 中央寄せ）を、前のコマの layout で測って当てる（action）。
/// 詳細を開いた行の高さは切り替えたコマの layout にしか出ないので、切り替えた次のコマ以降に試す。
/// 寄せる先は Repo の塊ではなく選択中の行そのもの（下の方の sub-lane でも見える）。
/// すでに別の lane へ切り替わっていれば古い予約は捨てる。測れなければ次のコマで試し直し、
/// [`PROCESSINGS_REVEAL_MAX_ATTEMPTS`] で諦める。再描画が要れば `true`。
fn apply_pending_processings_reveal(
    spatial: &mut LanesSpatialState,
    current_selected: Option<&str>,
    measured_row: Option<&MeasuredLaneRow>,
    now: Instant,
) -> bool {
    let Some(target) = spatial.processings_pending_reveal.clone() else {
        return false;
    };
    let PendingReveal { address, align } = target;
    if current_selected != Some(address.as_str()) {
        spatial.processings_pending_reveal = None;
        spatial.processings_reveal_attempts = 0;
        return false;
    }
    // 前のコマで選択中として描いていなければ、まだ高さが測れない
    let laid_out = spatial.processings_last_selected.as_deref() == Some(address.as_str());
    let measured = measured_row.filter(|row| laid_out && row.address == address);
    let Some(row) = measured else {
        spatial.processings_reveal_attempts = spatial.processings_reveal_attempts.saturating_add(1);
        if spatial.processings_reveal_attempts >= PROCESSINGS_REVEAL_MAX_ATTEMPTS {
            spatial.processings_pending_reveal = None;
            return false;
        }
        return true;
    };
    spatial.processings_pending_reveal = None;
    let scroll = &spatial.processings_scroll;
    let viewport = scroll.bounds();
    // 測った位置には走っている途中の席替えのずれが含まれるので、layout 上の位置に戻す
    let dy = spatial.flip_offset(&row.repo_path, now);
    let item = VSpan {
        top: row.span.top - dy,
        bottom: row.span.bottom - dy,
    };
    let offset = scroll.offset();
    if let Some(y) = align.scroll_offset(
        VSpan {
            top: viewport.top().as_f32(),
            bottom: viewport.bottom().as_f32(),
        },
        item,
        offset.y.as_f32(),
        scroll.max_offset().y.as_f32(),
    ) {
        scroll.set_offset(gpui::point(offset.x, gpui::px(y)));
    }
    false
}

/// 次のコマで描き直す（視界外 reveal を前のコマの layout で測るため）。
fn schedule_next_frame(cx: &mut Context<VpShell>) {
    cx.spawn(async move |this, cx| {
        cx.background_executor().timer(FLIP_FRAME).await;
        let _ = this.update(cx, |_shell, cx| cx.notify());
    })
    .detach();
}

/// 稼働リストの描画で、全行が共有する入力（data）。
struct LiveListCtx<'a> {
    pins: &'a PinSettings,
    first_free_pin: Option<usize>,
    /// Center に開いている lane（Devices 表示中は `None`）。一覧で詳細を開くのはこの 1 行だけ。
    active_address: Option<&'a str>,
    collapsed: &'a HashSet<String>,
    atlas_groups: &'a [super::lanes_atlases::AtlasGroup],
    atlas_sibling_repos: &'a HashSet<&'a str>,
    layout: LiveTreeLayout,
    metrics: EditorMetrics,
    tuning: AmbientTuning,
}

/// 行頭の `#N`（枠なしの等幅数字）。
pub(crate) fn render_pin_number(number: usize, theme: &creo_ui_gpui::CreoTheme) -> AnyElement {
    div()
        .w(logical_px(PIN_SLOT_WIDTH_PX))
        .flex_shrink_0()
        .text_size(logical_px(9.5))
        .line_height(logical_px(14.0))
        .font_features(gpui::FontFeatures(Arc::new(vec![("tnum".into(), 1)])))
        .text_color(to_rgba(theme.text_tertiary))
        .child(SharedString::from(format!("#{number}")))
        .into_any_element()
}

/// ピンの無い Repo の行頭に空ける、`#N` の列。
fn render_pin_spacer(list: &LiveListCtx<'_>) -> AnyElement {
    div()
        .w(logical_px(list.layout.lead_pin_w))
        .flex_shrink_0()
        .into_any_element()
}

/// 行の右端の状態語（枠なしの文字だけ）。
fn render_quiet_signal(signal: QuietSignal, theme: &creo_ui_gpui::CreoTheme) -> AnyElement {
    let color = match signal.tone {
        QuietTone::Attention => to_rgba(theme.semantic_warning),
        QuietTone::Done => to_rgba(theme.semantic_success),
        QuietTone::Running => to_rgba(theme.semantic_info).alpha(0.8),
    };
    div()
        .flex_shrink_0()
        .pr(logical_px(4.0))
        .text_size(logical_px(10.5))
        .line_height(logical_px(14.0))
        .text_color(color)
        .child(signal.text)
        .into_any_element()
}

/// 行のタイトルの文字。
pub(crate) fn row_title(text: String, color: gpui::Rgba) -> gpui::Div {
    div()
        .min_w_0()
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
        .line_height(logical_px(16.0))
        .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
        .text_color(color)
        .truncate()
        .child(SharedString::from(text))
}

/// Repo 行の Atlas ボタン。
fn render_repo_atlas_button(
    shell: &VpShell,
    repo: &RepoPaneState,
    selected: bool,
    hover_group: SharedString,
    list: &LiveListCtx<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    super::lanes_atlases::render_atlas_button(
        shell,
        &super::lanes_atlases::AtlasButtonOpts {
            repo_path: &repo.path,
            local_atlas: repo.atlas.as_deref(),
            groups: list.atlas_groups,
            has_siblings: list.atlas_sibling_repos.contains(repo.path.as_str()),
            selected,
            hover_group,
            sidebar_width: list.metrics.sidebar_width,
        },
        cx,
    )
}

/// `+ Sub` と `⏸`（Repo 単位の操作）。
fn render_repo_actions(repo_path: &str, cx: &mut Context<VpShell>) -> gpui::Div {
    let theme = cx.creo_theme();
    let add_path = repo_path.to_string();
    let pause_path = repo_path.to_string();
    div()
        .flex()
        .items_center()
        .gap(logical_px(1.0))
        .flex_shrink_0()
        .child(
            micro_ground_icon_btn(
                format!("lane-add-sub-{repo_path}"),
                "Add sub-lane",
                CreoIconName::Plus,
                false,
                &theme,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |shell, _ev, window, cx| {
                cx.stop_propagation();
                open_add_sub_form(shell, add_path.clone(), window, cx);
            })),
        )
        .child(
            micro_ground_icon_btn(
                format!("lane-pause-repo-{repo_path}"),
                "Pause repo",
                CreoIconName::Pause,
                false,
                &theme,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                pause_repo(shell, pause_path.clone(), cx);
            })),
        )
}

/// Lead lane がまだ届いていない（起動中・停滞中）Repo の 1 行。lane が無いので選べず、Repo 単位の操作だけを持つ。
fn render_pending_lead_row(
    shell: &VpShell,
    group: &LiveRepoGroup,
    list: &LiveListCtx<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let repo = &group.repo;
    let badge = shell.repo_badge(&repo.path);
    let hover_group = SharedString::from(format!("lane-row-group-{}", repo.path));
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let starting =
        group.is_resuming || matches!(repo.state.as_deref(), Some("starting" | "restarting"));
    let hint = if starting {
        "起動中…"
    } else if is_repo_stalled(&shell.ui.sidebar_state, &repo.path) {
        "接続が停滞中"
    } else {
        "Lane 待機中…"
    };
    div()
        .id(SharedString::from(format!("lane-pending-{}", repo.path)))
        .group(hover_group.clone())
        .w_full()
        .min_w_0()
        .h(logical_px(LANE_ROW_HEIGHT_PX))
        .pl(logical_px(LANE_ROW_PAD_LEFT_PX + list.layout.lead_pin_w))
        .rounded(logical_px(tokens::RADIUS_S))
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .items_center()
        .gap(logical_px(DOT_TITLE_GAP_PX))
        .child(
            div().flex_shrink_0().child(
                PresenceDot::new(
                    SharedString::from(format!("lane-pending-dot-{}", repo.path)),
                    if group.is_resuming {
                        PresenceState::Reconnecting
                    } else {
                        repo_presence(repo.state.as_deref())
                    },
                )
                .diameter(LEAD_DOT_DIAMETER_PX),
            ),
        )
        .children(repo_icon_element(
            &badge,
            compact_figure_repo_icon_px(list.metrics.repo_icon_size),
            to_rgba(theme.text_secondary),
            &RepoIconCtx::new(&theme, IconState::Idle, 0, false, IconRhythm::STILL),
        ))
        .child(row_title(
            badge.display_name(&repo.name),
            to_rgba(theme.text_secondary),
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(10.5))
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(hint),
        )
        .child(
            render_repo_actions(&repo.path, cx)
                .opacity(0.0)
                .group_hover(hover_group.clone(), |s| s.opacity(1.0)),
        )
        .child(render_repo_atlas_button(
            shell,
            repo,
            false,
            hover_group,
            list,
            cx,
        ))
        .into_any_element()
}

fn is_repo_stalled(state: &SidebarState, repo_path: &str) -> bool {
    state
        .lane_sub_state
        .get(repo_path)
        .is_some_and(|s| s == "stalled")
}

/// lane 行の、Repo の中での位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaneRowRole {
    /// Repo の行を兼ねる Lead（sub-lane が無いか、畳んでいる）。
    Lead,
    /// 見出し行の下の、子枝の先頭に置く Lead（[`is_split_tree`]）。後に必ず sub-lane が続く。
    LeadChild,
    /// sub-lane。`is_last` なら幹をここで折って終える。
    Sub { is_last: bool },
}

/// Repo の行の、名前の右に置く開閉シェブロン。畳んでいる間は常に見せ、隠れている本数を添える。
fn render_subs_toggle(
    group: &LiveRepoGroup,
    expanded: bool,
    hover_group: SharedString,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let path = group.repo.path.clone();
    let count = group.subs.len();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let mut el = div()
        .id(SharedString::from(format!("lane-subs-toggle-{path}")))
        .role(Role::Button)
        .aria_label(SharedString::from(if expanded {
            format!("Collapse {count} sub-lanes")
        } else {
            format!("Expand {count} sub-lanes")
        }))
        .flex_shrink_0()
        .h(logical_px(16.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .cursor_pointer()
        .opacity(if expanded { 0.0 } else { 0.75 })
        .group_hover(hover_group, |s| s.opacity(1.0))
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            cx.stop_propagation();
            shell.lanes_panel.clear_confirmations();
            shell
                .lanes_panel
                .spatial
                .borrow_mut()
                .toggle_focus_tree(&path);
            cx.notify();
        }))
        .child(
            CreoIcon::new(if expanded {
                CreoIconName::ChevronDown
            } else {
                CreoIconName::ChevronRight
            })
            .size(CreoIconSize::Xs)
            .color(to_hsla(theme.text_tertiary)),
        );
    if !expanded {
        // 畳んだ中で動いている lane があれば、本数を稼働の色にする
        let color = if group.subs.iter().any(is_lane_working) {
            to_rgba(theme.semantic_info)
        } else {
            to_rgba(theme.text_tertiary)
        };
        el = el.child(
            div()
                .pr(logical_px(2.0))
                .text_size(logical_px(10.0))
                .text_color(color)
                .child(SharedString::from(count.to_string())),
        );
    }
    el.into_any_element()
}

/// lane 行の読み上げ名（calculation）: `Vantage Point / lead (#1 ⌘1)`。
fn lane_row_aria_label(repo: &str, lane: &str, pin: Option<usize>) -> String {
    match pin {
        Some(n) => format!("{repo} / {lane} (#{n} {})", pin_shortcut_hint(n)),
        None => format!("{repo} / {lane}"),
    }
}

/// sub-lane が見えている Repo の見出し行。詳細は開かず、選択の面もまとわない（選択中の表示は子の行が持つ）。
/// クリックで Lead へ移る。
fn render_repo_header_row(
    shell: &VpShell,
    group: &LiveRepoGroup,
    lead: &LaneInfo,
    subs: SubsView,
    list: &LiveListCtx<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let repo = &group.repo;
    let repo_path = repo.path.clone();
    let addr = lead.address.key();
    let state = &shell.ui.sidebar_state;
    let unread = &shell.ui.wire_unread_counts;
    let lead_active = list.active_address == Some(addr.as_str());
    let needs_you = group.lanes().any(|l| is_lane_needs_you(state, unread, l));
    let working = group.lanes().any(|l| {
        is_lane_working(l) || !running_subagents_of_lane(l, &shell.ui.chat_models).is_empty()
    });
    let neon = lane_neon(false, needs_you, 0);
    let title_color = to_rgba(theme.text_secondary).alpha(neon.title_alpha());
    let badge = shell.repo_badge(&repo_path);
    let name = badge.display_name(&repo.name);
    let pin = pin_number_of_target(list.pins, &repo_path, &addr);
    let hover_group = SharedString::from(format!("lane-row-group-{repo_path}"));
    let hover_bg = to_rgba(theme.surface_bg_emphasis).alpha(ROW_HOVER_BG_ALPHA);
    let aria_label = lane_row_aria_label(&name, &lead.address.name, pin);

    let mut main = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(logical_px(DOT_TITLE_GAP_PX))
        .child(render_lane_presence_dot(
            SharedString::from(format!("lane-repo-dot-{repo_path}")),
            repo_header_presence(group, state),
            LEAD_DOT_DIAMETER_PX,
            neon,
            &theme,
        ))
        .children(repo_icon_element(
            &badge,
            compact_figure_repo_icon_px(list.metrics.repo_icon_size),
            title_color,
            &lane_repo_icon_ctx(
                shell,
                &theme,
                &repo_path,
                lead,
                is_lane_needs_you(state, unread, lead),
                lead_active,
                list.tuning,
            ),
        ))
        .child(row_title(name, title_color));
    if subs.is_toggleable() {
        main = main.child(render_subs_toggle(group, true, hover_group.clone(), cx));
    }
    let click_repo = repo_path.clone();
    let click_addr = addr.clone();
    let mut row = div()
        .id(SharedString::from(format!("lane-repo-{repo_path}")))
        .role(Role::Button)
        .aria_label(SharedString::from(aria_label))
        .group(hover_group.clone())
        .relative()
        .w_full()
        .min_w_0()
        .h(logical_px(LANE_ROW_HEIGHT_PX))
        .pl(logical_px(LANE_ROW_PAD_LEFT_PX))
        .rounded(logical_px(tokens::RADIUS_S))
        .flex()
        .items_center()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell
                .lanes_panel
                .spatial
                .borrow_mut()
                .cancel_pending_focus();
            shell.select_lane(click_repo.clone(), click_addr.clone(), cx);
        }))
        .child(match pin {
            Some(n) => render_pin_number(n, &theme),
            None => render_pin_spacer(list),
        })
        .child(main)
        .child(render_repo_atlas_button(
            shell,
            repo,
            lead_active,
            hover_group,
            list,
            cx,
        ))
        .child(render_tree_stub_overlay(
            0.0,
            list.layout.trunk_x(),
            (LANE_ROW_HEIGHT_PX + LEAD_DOT_DIAMETER_PX) * 0.5 + 1.0,
            TreeGuideStyle::for_branch(
                &theme,
                list.tuning,
                BranchFlags {
                    is_active: false,
                    is_working: working,
                    is_needs_you: needs_you,
                },
                CHILD_STUB_DELAY_BEATS,
            ),
        ));
    if pin.is_some() {
        let target = PinLaneTarget {
            path: repo_path,
            address: addr,
        };
        row = row.on_mouse_down(
            MouseButton::Right,
            cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                shell.clear_midi_pin_target(&target, cx);
            }),
        );
    }
    row.into_any_element()
}

/// lane 1 本の行。選択中でなければ控えめな 1 行だけ、選択中なら同じ 1 行目の下に詳細を開く。
/// sub-lane の枝・Subagent の子枝まで含めて 1 つの要素として返す。
fn render_lane_row(
    shell: &VpShell,
    group: &LiveRepoGroup,
    lane: &LaneInfo,
    role: LaneRowRole,
    list: &LiveListCtx<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let repo = &group.repo;
    let repo_path = repo.path.clone();
    let addr = lane.address.key();
    // Repo の行を兼ねるか（Repo 名・アイコン・Atlas ボタン・`#N` の列を持つ）
    let is_repo_row = role == LaneRowRole::Lead;
    let is_active = list.active_address == Some(addr.as_str());
    let state = &shell.ui.sidebar_state;
    let awaiting = state.awaiting_input.get(&addr).copied().unwrap_or(false);
    let wire_unread = shell.ui.wire_unread_counts.get(&addr).copied().unwrap_or(0);
    let needs_you = is_lane_needs_you(state, &shell.ui.wire_unread_counts, lane);
    let status = live_status(shell, lane, awaiting);
    let subagents = running_subagents_of_lane(lane, &shell.ui.chat_models);
    let working = is_lane_working(lane) || !subagents.is_empty();
    let signal = quiet_signal(status, needs_you, wire_unread, working);
    let attention = signal
        .as_ref()
        .is_some_and(|s| s.tone == QuietTone::Attention);
    let neon = lane_neon(is_active, attention, wire_unread);
    let title_color = if is_active {
        to_rgba(theme.text_primary)
    } else {
        to_rgba(theme.text_secondary).alpha(neon.title_alpha())
    };
    // 子枝の Lead の `#N` は見出し行が出す
    let pin = pin_number_of_target(list.pins, &repo_path, &addr)
        .filter(|_| role != LaneRowRole::LeadChild);
    let custom_title = super::workspace::resolve_lane_custom_session_title(
        lane,
        &shell.ui_focused_session,
        &state.session_titles,
    );
    let lane_label = custom_title
        .clone()
        .unwrap_or_else(|| lane.address.name.clone());
    let hover_group = SharedString::from(format!("lane-row-group-{addr}"));

    // ── 1 行目（選択の有無で位置も高さも変わらない） ──
    let mut line = div()
        .w_full()
        .min_w_0()
        .h(logical_px(LANE_ROW_HEIGHT_PX))
        .pl(logical_px(LANE_ROW_PAD_LEFT_PX))
        .flex()
        .items_center();
    line = match pin {
        Some(n) => line.child(render_pin_number(n, &theme)),
        None if is_repo_row => line.child(render_pin_spacer(list)),
        None => line,
    };
    let mut main = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(logical_px(DOT_TITLE_GAP_PX))
        .child(render_lane_presence_dot(
            SharedString::from(format!("lane-dot-{addr}")),
            if group.is_resuming {
                PresenceState::Reconnecting
            } else {
                lane_presence(lane, awaiting)
            },
            if is_repo_row {
                LEAD_DOT_DIAMETER_PX
            } else {
                SUB_DOT_DIAMETER_PX
            },
            neon,
            &theme,
        ));
    let editable =
        is_active.then(|| render_editable_title(shell, &addr, lane_label.clone(), is_repo_row, cx));
    if is_repo_row {
        let badge = shell.repo_badge(&repo_path);
        main = main
            .children(repo_icon_element(
                &badge,
                compact_figure_repo_icon_px(list.metrics.repo_icon_size),
                title_color,
                &lane_repo_icon_ctx(
                    shell,
                    &theme,
                    &repo_path,
                    lane,
                    needs_you,
                    is_active,
                    list.tuning,
                ),
            ))
            .child(row_title(badge.display_name(&repo.name), title_color))
            .children(editable);
        // sub-lane が見えている間は見出し行がこの行に代わるので、ここに来るのは畳んでいる時だけ
        if !group.subs.is_empty() {
            main = main.child(render_subs_toggle(group, false, hover_group.clone(), cx));
        }
    } else {
        if role == LaneRowRole::LeadChild {
            main = main.child(render_lead_compass(10.5, 1.0, &theme));
        }
        main = match editable {
            Some(el) => main.child(el),
            None => main.child(row_title(lane_label.clone(), title_color)),
        };
    }
    line = line.child(main);
    if is_repo_row {
        line = line.child(render_repo_atlas_button(
            shell,
            repo,
            is_active,
            hover_group.clone(),
            list,
            cx,
        ));
    }
    // 選択中の状態語は、すぐ下の状態行が出す
    if !is_active && let Some(signal) = signal {
        line = line.child(render_quiet_signal(signal, &theme));
    }

    let aria_label = lane_row_aria_label(
        &shell.repo_badge(&repo_path).display_name(&repo.name),
        &lane_label,
        pin,
    );
    // ── 行の箱（枠線なし。面は選択中の淡い地と、ホバー時だけ） ──
    let click_repo = repo_path.clone();
    let click_addr = addr.clone();
    let pin_target = PinLaneTarget {
        path: repo_path.clone(),
        address: addr.clone(),
    };
    let hover_bg = to_rgba(theme.surface_bg_emphasis).alpha(ROW_HOVER_BG_ALPHA);
    // 右クリックでピンを外す。1 行目だけに付け、session 名の編集中は付けない（入力欄の右クリックで外れないように）
    let editing_title = shell
        .session_title_edit
        .as_ref()
        .is_some_and(|e| e.lane == addr);
    if pin.is_some() && !editing_title {
        line = line.on_mouse_down(
            MouseButton::Right,
            cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                shell.clear_midi_pin_target(&pin_target, cx);
            }),
        );
    }
    let mut row = div()
        .id(SharedString::from(format!("lane-row-{addr}")))
        .role(Role::Button)
        .aria_label(SharedString::from(aria_label))
        .group(hover_group)
        .relative()
        .flex_1()
        .min_w_0()
        .rounded(logical_px(tokens::RADIUS_S))
        .flex()
        .flex_col()
        .cursor_pointer()
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell
                .lanes_panel
                .spatial
                .borrow_mut()
                .cancel_pending_focus();
            shell.select_lane(click_repo.clone(), click_addr.clone(), cx);
        }))
        .child(line);
    row = if is_active {
        row.bg(to_rgba(theme.surface_bg_emphasis))
    } else {
        row.hover(move |s| s.bg(hover_bg))
    };

    // ── dot の真下から Subagent へ下ろす幹（sub-lane への幹は見出し行が下ろす） ──
    let show_subagents = is_active && !subagents.is_empty();
    if show_subagents {
        let (dot_x, dot_diameter) = if is_repo_row {
            (list.layout.trunk_x(), LEAD_DOT_DIAMETER_PX)
        } else {
            (sub_dot_center_x(pin.is_some()), SUB_DOT_DIAMETER_PX)
        };
        row = row.child(render_tree_stub_overlay(
            0.0,
            dot_x,
            (LANE_ROW_HEIGHT_PX + dot_diameter) * 0.5 + 1.0 + dot_ring_stub_drop(neon),
            TreeGuideStyle::for_branch(
                &theme,
                list.tuning,
                subagent_stub_flags(needs_you),
                CHILD_STUB_DELAY_BEATS,
            ),
        ));
    }
    if is_active {
        let text_x = if is_repo_row {
            list.layout.lead_text_x()
        } else {
            sub_text_x(pin.is_some())
        };
        row = row
            .child(render_lane_detail(
                shell,
                group,
                lane,
                status,
                !matches!(role, LaneRowRole::Sub { .. }),
                text_x,
                list,
                cx,
            ))
            .child(selected_row_probe(shell, &repo_path, &addr));
    }

    // ── 左のガターと枝 ──
    let base_style = TreeGuideStyle::for_branch(&theme, list.tuning, BranchFlags::default(), 0.0);
    let branch = |guide: SizedTreeGuide, flags: BranchFlags, delay: f32| {
        render_sized_tree_gutter(
            guide,
            TreeGuideStyles {
                trunk: base_style,
                branch: TreeGuideStyle::for_branch(&theme, list.tuning, flags, delay),
            },
        )
    };
    // 幹に吊るす行なら、最後の子か
    let last_child = match role {
        LaneRowRole::Lead => None,
        LaneRowRole::LeadChild => Some(false),
        LaneRowRole::Sub { is_last } => Some(is_last),
    };
    let gutter = last_child.map(|is_last| {
        branch(
            list.layout.sub_connector(is_last),
            BranchFlags {
                is_active,
                is_working: working,
                is_needs_you: needs_you,
            },
            ROW_BRANCH_DELAY_BEATS,
        )
    });
    let mut block = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .child(tree_line(gutter, row));

    // ── 稼働中の Subagent の子枝（控えめな行には出さず、状態語 `run` だけで示す） ──
    let shown = if is_active { subagents } else { Vec::new() };
    let last_idx = shown.len().saturating_sub(1);
    for (idx, (session_key, overview)) in shown.into_iter().enumerate() {
        let flags = BranchFlags {
            is_working: true,
            ..BranchFlags::default()
        };
        let delay = subagent_branch_delay_beats(idx);
        let gutters = match last_child {
            None => vec![branch(
                list.layout.lead_subagent_connector(idx < last_idx),
                flags,
                delay,
            )],
            Some(is_last) => vec![
                render_sized_tree_gutter(
                    list.layout.continuation(!is_last),
                    TreeGuideStyles::uniform(base_style),
                ),
                branch(
                    sub_subagent_connector(pin.is_some(), idx < last_idx),
                    flags,
                    delay,
                ),
            ],
        };
        block = block.child(tree_line(
            gutters,
            render_subagent_branch_row(&repo_path, &addr, session_key, &overview, cx),
        ));
    }
    block.into_any_element()
}

/// ガターと中身を横に並べた 1 行（ガターは中身の高さいっぱいに伸びる）。
fn tree_line(gutters: impl IntoIterator<Item = AnyElement>, body: impl IntoElement) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_stretch()
        .children(gutters)
        .child(body)
}

/// 選択中の行の縦位置を測る（視界外 reveal の入力）。スクロールと独立な座標に直して控える。
fn selected_row_probe(shell: &VpShell, repo_path: &str, addr: &str) -> AnyElement {
    let cell = shell.lanes_panel.selected_row.clone();
    let scroll = shell
        .lanes_panel
        .spatial
        .borrow()
        .processings_scroll
        .clone();
    let repo_path = repo_path.to_string();
    let address = addr.to_string();
    gpui::canvas(
        move |bounds, _window, _cx| {
            let scrolled = scroll.offset().y.as_f32();
            *cell.borrow_mut() = Some(MeasuredLaneRow {
                repo_path,
                address,
                span: VSpan {
                    top: bounds.top().as_f32() - scrolled,
                    bottom: bounds.bottom().as_f32() - scrolled,
                },
            });
        },
        |_, (), _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
    .into_any_element()
}

/// 選択中の行の session 名（ダブルクリックで編集）。Repo の行を兼ねる Lead では、Repo 名の隣に地トーンで添える。
fn render_editable_title(
    shell: &VpShell,
    addr: &str,
    label: String,
    beside_repo_name: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    use super::session_title_edit::{TitleEditSurface, is_title_edit_click};
    if let Some(editor) = shell.render_session_title_editor(addr, TitleEditSurface::Current, cx) {
        return editor;
    }
    let theme = cx.creo_theme();
    let edit_addr = addr.to_string();
    let title = row_title(
        label,
        to_rgba(if beside_repo_name {
            theme.text_tertiary
        } else {
            theme.text_primary
        }),
    );
    let title = if beside_repo_name {
        title.text_size(logical_px(10.5))
    } else {
        title
    };
    title
        .id(SharedString::from(format!("lane-title-{addr}")))
        .flex_1()
        .on_click(
            cx.listener(move |shell, ev: &gpui::ClickEvent, window, cx| {
                // シングルクリックは行の選択へ流す
                if is_title_edit_click(ev.click_count()) {
                    cx.stop_propagation();
                    shell.begin_session_title_edit(
                        edit_addr.clone(),
                        TitleEditSurface::Current,
                        window,
                        cx,
                    );
                }
            }),
        )
        .into_any_element()
}

/// 詳細の地トークン。Repo との接続が停滞していれば `stalled` を足す。
fn detail_tokens(state: &SidebarState, group: &LiveRepoGroup, lane: &LaneInfo) -> Vec<String> {
    let mut out = lane
        .sub_status
        .as_ref()
        .map(sub_status_tokens)
        .unwrap_or_default();
    if is_repo_stalled(state, &group.repo.path) {
        out.push("stalled".to_string());
    }
    out
}

/// 選択中の lane の詳細の行構成を、いまの状態から求める（calculation）。
fn detail_shape(
    shell: &VpShell,
    group: &LiveRepoGroup,
    lane: &LaneInfo,
    metrics: EditorMetrics,
) -> DetailShape {
    let panels = &shell.lanes_panel;
    let addr = lane.address.key();
    let key = (group.repo.path.clone(), addr.clone());
    let ui_focused = super::workspace::ui_focus_for_lane(&shell.ui_focused_session, lane);
    DetailShape {
        has_ground_meta: metrics.show_branch_meta && has_ground_meta(lane, &shell.ui.chat_models),
        has_tokens: !detail_tokens(&shell.ui.sidebar_state, group, lane).is_empty(),
        chips: session_chips(lane.sessions.as_ref(), ui_focused).len(),
        delete_menu: (
            panels.sub_menu.is_menu_open(&key),
            panels.sub_menu.is_confirming_delete(&key),
        ),
        subagents: running_subagents_of_lane(lane, &shell.ui.chat_models)
            .iter()
            .map(|(_, o)| subagent_metrics(o).is_some())
            .collect(),
        wire: (panels.open_wire_lane.as_ref() == Some(&key)).then(|| {
            (
                panels.wire_loading.contains(&addr),
                panels
                    .wire_histories
                    .get(&addr)
                    .map_or(0, |h| h.messages.len()),
                panels.wire_expanded_msgs.len(),
                panels
                    .wire_histories
                    .get(&addr)
                    .is_some_and(|h| h.error.is_some()),
            )
        }),
        links: (panels.open_links_lane.as_ref() == Some(&key)).then(|| {
            (
                panels.local_url_loading.contains(&key),
                panels.local_urls_by_lane.get(&key).map_or(0, Vec::len),
                panels.local_url_errors.contains_key(&key),
            )
        }),
    }
}

/// 選択中の 1 行の下に開く詳細: now・状態 → agent · model · branch → 作業ツリーの差分 → session チップ →
/// 操作 → （開いていれば）削除メニュー・Wire・Local URLs。
#[allow(clippy::too_many_arguments)]
fn render_lane_detail(
    shell: &VpShell,
    group: &LiveRepoGroup,
    lane: &LaneInfo,
    status: LaneStatusLabel,
    is_lead: bool,
    text_x: f32,
    list: &LiveListCtx<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let repo_path = group.repo.path.as_str();
    let addr = lane.address.key();
    let lane_key = (repo_path.to_string(), addr.clone());
    let metrics = list.metrics;
    let canvas_unread = shell
        .ui
        .sidebar_state
        .canvas_unread
        .get(&addr)
        .copied()
        .unwrap_or(0);
    let status_line = build_lane_status_line(
        status,
        metrics.show_now_line.then(|| lane_now_text(lane)).flatten(),
        canvas_unread,
    );
    let lead_compass_px = is_lead.then_some(10.5);
    let ground_meta = metrics
        .show_branch_meta
        .then(|| {
            render_lane_ground_meta_row(
                lane,
                &shell.ui.chat_models,
                GroundMetaStyle {
                    agent_icon_px: 11.0,
                    branch_icon_px: 10.5,
                    lead_compass_px,
                },
                &theme,
            )
        })
        .flatten();
    let tokens_list = detail_tokens(&shell.ui.sidebar_state, group, lane);
    let ui_focused = super::workspace::ui_focus_for_lane(&shell.ui_focused_session, lane);
    let chips = session_chips(lane.sessions.as_ref(), ui_focused);

    let mut detail = div()
        .w_full()
        .min_w_0()
        .pl(logical_px(text_x))
        .pr(logical_px(4.0))
        // 詳細の下の余白は Live Editor の card padding（既定 8px で 4px）に連動する
        .pb(logical_px((metrics.card_padding * 0.5).clamp(2.0, 8.0)))
        .flex()
        .flex_col()
        .gap(logical_px(2.0))
        .child(render_lane_status_line_row(
            &status_line,
            lead_compass_px.filter(|_| ground_meta.is_none()),
            &theme,
        ))
        .children(ground_meta);
    if !tokens_list.is_empty() {
        detail = detail.child(render_ground_tokens_row(&tokens_list, &theme));
    }
    if !chips.is_empty() {
        detail = detail.child(render_session_chips_row(&chips, &addr, cx));
    }

    let sub_menu = &shell.lanes_panel.sub_menu;
    let spec = lane_action_bar_spec(
        is_sub_lane(lane),
        sub_menu.is_menu_open(&lane_key),
        sub_menu.is_confirming_delete(&lane_key),
    );
    // ここから下は自分の操作を持つ。クリックを行の選択（`select_lane` は確認やメニューを閉じる）へ流さない
    let mut controls = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(logical_px(2.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .w_full()
                .flex()
                .justify_end()
                .child(if spec.show_confirm_delete {
                    render_sub_lane_delete_confirm_buttons(repo_path.to_string(), addr.clone(), cx)
                } else {
                    render_lane_actions(shell, group, &addr, is_lead, spec, list, cx)
                }),
        );
    if spec.show_context_menu {
        controls = controls.child(
            div()
                .w_full()
                .flex()
                .justify_end()
                .child(render_sub_lane_context_menu(lane_key.clone(), cx)),
        );
    }
    if shell.lanes_panel.open_wire_lane.as_ref() == Some(&lane_key) {
        controls = controls.child(render_inline_wire_inbox(shell, repo_path, &addr, cx));
    }
    if shell.lanes_panel.open_links_lane.as_ref() == Some(&lane_key) {
        controls = controls.child(render_inline_local_urls(shell, repo_path, &addr, cx));
    }
    detail.child(controls).into_any_element()
}

/// 選択中の lane の操作: ピン・Wire・Local URLs・再起動と、Lead なら `+ Sub` / `⏸`、sub-lane なら `⋯`。
fn render_lane_actions(
    shell: &VpShell,
    group: &LiveRepoGroup,
    addr: &str,
    is_lead: bool,
    spec: LaneActionBarSpec,
    list: &LiveListCtx<'_>,
    cx: &mut Context<VpShell>,
) -> gpui::Div {
    let theme = cx.creo_theme();
    let repo_path = group.repo.path.as_str();
    let wire_unread = shell.ui.wire_unread_counts.get(addr).copied().unwrap_or(0);
    let key = (repo_path.to_string(), addr.to_string());

    let wire_key = key.clone();
    let mut wire_btn = micro_ground_icon_btn(
        format!("lane-wire-btn-{addr}"),
        if wire_unread > 0 {
            format!("Open wire inbox ({wire_unread} unread)")
        } else {
            "Open wire inbox".to_string()
        },
        CreoIconName::Chat,
        false,
        &theme,
    )
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .on_click(cx.listener(move |shell, _ev, _win, cx| {
        cx.stop_propagation();
        toggle_wire_inbox(shell, wire_key.clone(), cx);
    }));
    if wire_unread > 0 {
        wire_btn = wire_btn
            .w_auto()
            .px(logical_px(3.0))
            .gap(logical_px(2.0))
            .opacity(1.0)
            .text_size(logical_px(10.5))
            .text_color(to_rgba(theme.semantic_warning))
            .child(SharedString::from(format!("W{wire_unread}")));
    }

    let links_key = key.clone();
    let links_btn = micro_ground_icon_btn(
        format!("lane-links-btn-{addr}"),
        "Toggle local URLs",
        CreoIconName::ExternalLink,
        false,
        &theme,
    )
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .on_click(cx.listener(move |shell, _ev, _win, cx| {
        cx.stop_propagation();
        toggle_local_urls(shell, links_key.clone(), cx);
    }));

    let (restart_repo, restart_addr) = key.clone();
    let restart_btn = micro_ground_icon_btn(
        format!("lane-restart-btn-{addr}"),
        "Restart lane",
        CreoIconName::Refresh,
        false,
        &theme,
    )
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .on_click(cx.listener(move |shell, _ev, _win, cx| {
        cx.stop_propagation();
        let msg = serde_json::json!({
            "t": "lane:restart",
            "path": restart_repo,
            "address": restart_addr,
        })
        .to_string();
        shell.send_sidebar_ipc(&msg);
        cx.notify();
    }));

    let mut actions = div()
        .flex()
        .items_center()
        .gap(logical_px(1.0))
        .flex_shrink_0()
        .children(render_lane_pin_action(
            list.pins,
            list.first_free_pin,
            group.repo.state.as_deref() == Some("running"),
            repo_path,
            addr,
            cx,
        ))
        .child(wire_btn)
        .child(links_btn)
        .child(restart_btn);
    if is_lead {
        actions = actions.child(render_repo_actions(repo_path, cx));
    }
    if spec.show_more_menu_btn {
        actions = actions.child(
            micro_ground_icon_btn(
                format!("lane-more-btn-{addr}"),
                "Sub-lane actions",
                SUB_LANE_MORE_MENU_ICON,
                false,
                &theme,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                shell.lanes_panel.atlas_popover.close();
                shell.lanes_panel.sub_menu.toggle_menu(key.clone());
                cx.notify();
            })),
        );
    }
    actions
}

/// 稼働リストの 1 Repo。sub-lane が見えていれば見出し行の下に Lead → sub-lane を枝で並べ、
/// そうでなければ Lead の 1 行だけ。
fn render_live_repo_block(
    shell: &VpShell,
    group: &LiveRepoGroup,
    list: &LiveListCtx<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let path = &group.repo.path;
    let subs = subs_view(
        group,
        list.collapsed.contains(path),
        list.active_address,
        &shell.ui.sidebar_state,
        &shell.ui.wire_unread_counts,
    );
    let mut block =
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .children(match group.lead.as_ref() {
                Some(lead) if is_split_tree(group, subs.is_visible()) => vec![
                    render_repo_header_row(shell, group, lead, subs, list, cx),
                    render_lane_row(shell, group, lead, LaneRowRole::LeadChild, list, cx),
                ],
                Some(lead) => vec![render_lane_row(
                    shell,
                    group,
                    lead,
                    LaneRowRole::Lead,
                    list,
                    cx,
                )],
                None => vec![render_pending_lead_row(shell, group, list, cx)],
            });
    if shell.lanes_panel.add_sub_repo.as_deref() == Some(path.as_str()) {
        let theme = cx.creo_theme();
        let continues = subs.is_visible() && !group.subs.is_empty();
        block = block.child(tree_line(
            [render_sized_tree_gutter(
                list.layout.continuation(continues),
                TreeGuideStyles::uniform(TreeGuideStyle::for_branch(
                    &theme,
                    list.tuning,
                    BranchFlags::default(),
                    0.0,
                )),
            )],
            div()
                .flex_1()
                .min_w_0()
                .py(logical_px(2.0))
                .child(render_focus_add_sub_form(shell, path, cx)),
        ));
    }
    if subs.is_visible() {
        let last = group.subs.len().saturating_sub(1);
        for (idx, sub) in group.subs.iter().enumerate() {
            block = block.child(render_lane_row(
                shell,
                group,
                sub,
                LaneRowRole::Sub {
                    is_last: idx == last,
                },
                list,
                cx,
            ));
        }
    }
    block.into_any_element()
}

/// ① 稼働リスト（見出し・外枠なしの 1 本の縦スクロール）。スクロールの直下の子 = Repo 1 つ。
fn render_live_list(
    shell: &VpShell,
    groups: &[LiveRepoGroup],
    offsets: &HashMap<String, f32>,
    scroll: &ScrollHandle,
    empty_text: &'static str,
    list: &LiveListCtx<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    if groups.is_empty() {
        // 一覧ごと消えると hover の離脱が来ないので、ここで解いておく
        shell
            .lanes_panel
            .spatial
            .borrow_mut()
            .set_processings_hovered(false);
        return div()
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                CreoScrollList::new("lanes-live-empty")
                    .gap(CreoListGap::S)
                    .padding(SurfacePadding::S)
                    .aria_label("Running lanes")
                    .empty_text(empty_text)
                    .children(Vec::<AnyElement>::new()),
            )
            .into_any_element();
    }
    let mut rows = div()
        .id("lanes-live-scroll")
        .role(Role::List)
        .aria_label("Running lanes")
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(scroll)
        .p(logical_px(tokens::SPACING_XS))
        .flex()
        .flex_col()
        .gap(logical_px(PROCESSINGS_GAP_PX))
        // ホバー中は並びを凍結し、外れたら最新の並びへ席替えする
        .on_hover(cx.listener(|shell, hovered: &bool, _win, cx| {
            shell
                .lanes_panel
                .spatial
                .borrow_mut()
                .set_processings_hovered(*hovered);
            cx.notify();
        }));
    // `measure_processings_rows` が子の index = 並びの index とみなすので、ここには Repo の塊だけを並べる
    for group in groups {
        let mut el = div()
            .relative()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .child(render_live_repo_block(shell, group, list, cx));
        if let Some(dy) = offsets.get(&group.repo.path).copied() {
            el = el.top(logical_px(dy));
        }
        rows = rows.child(el);
    }
    rows.into_any_element()
}

pub(crate) fn render_lanes_panel(
    shell: &VpShell,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let reduced_motion = cx.creo_reduced_motion();
    let pins = restore_pin_settings(shell.runtime.midi_pins.borrow().value(), &theme);
    let now = Instant::now();
    let state = &shell.ui.sidebar_state;

    let (auto_select, partition, collapsed) = {
        let mut spatial = shell.lanes_panel.spatial.borrow_mut();
        let auto_select = spatial.reconcile(state, now);
        (
            auto_select,
            partition_repos_and_lanes(state, &spatial),
            spatial.collapsed_focus_trees.clone(),
        )
    };
    if let Some((ready_repo, ready_addr)) = auto_select {
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |shell, cx| {
                shell.select_lane(ready_repo, ready_addr, cx);
            });
        })
        .detach();
    }
    let LanesPartition { live, paused_repos } = partition;
    let total_repo_count = live.len() + paused_repos.len();

    // Atlas の兄弟 Repo（稼働 + Paused）。行のアイコンの出し方とポップオーバーの中身に使う
    let members: Vec<super::lanes_atlases::AtlasMember> = {
        let running: HashSet<&str> = live.iter().map(|g| g.repo.path.as_str()).collect();
        ordered_repos(state)
            .into_iter()
            .filter(|r| !is_world_repo(state, &r.path))
            .map(|r| super::lanes_atlases::AtlasMember {
                repo: r.clone(),
                running: running.contains(r.path.as_str()),
            })
            .collect()
    };
    let atlas_specs: HashMap<String, Vec<String>> = members
        .iter()
        .map(|m| {
            let badge = shell.repo_badge(&m.repo.path);
            let specs = super::lanes_atlases::effective_atlas_specs(
                m.repo.atlas.as_deref(),
                &badge.creo_atlases,
            );
            (m.repo.path.clone(), specs)
        })
        .collect();
    let atlas_groups = super::lanes_atlases::promote_to_atlases(
        &members,
        &atlas_specs,
        &state.activity.actions_atlases,
        &shell.ui.settings.atlas_order,
    );
    let atlas_sibling_repos = super::lanes_atlases::repos_with_atlas_siblings(&atlas_groups);

    let latest_groups = order_live_groups(
        live,
        &LiveOrderInputs {
            state,
            wire_unread_counts: &shell.ui.wire_unread_counts,
            chat_models: &shell.ui.chat_models,
            pins: &pins,
            warmth: &shell.ui.persist.session.repo_warmth,
            now_ms: now_epoch_ms(),
        },
    );
    let latest_order: Vec<String> = latest_groups.iter().map(|g| g.repo.path.clone()).collect();
    let active_address = if state.devices_active {
        None
    } else {
        state
            .active_lane_address
            .as_deref()
            .filter(|addr| latest_groups.iter().any(|g| g.has_lane(Some(addr))))
    };
    let active_detail = active_address.and_then(|addr| {
        latest_groups.iter().find_map(|g| {
            let lane = g.lanes().find(|l| l.address.key() == addr)?;
            Some((addr, detail_shape(shell, g, lane, metrics)))
        })
    });
    let shapes: std::collections::BTreeMap<String, BlockShape> = latest_groups
        .iter()
        .map(|g| {
            let path = &g.repo.path;
            let subs = subs_view(
                g,
                collapsed.contains(path),
                active_address,
                state,
                &shell.ui.wire_unread_counts,
            );
            let shape = block_shape(
                g,
                subs.is_visible(),
                active_detail.as_ref().map(|(addr, d)| (*addr, d)),
                (shell.lanes_panel.add_sub_repo.as_deref() == Some(path.as_str()))
                    .then(|| shell.lanes_panel.add_sub_error.is_some()),
            );
            (path.clone(), shape)
        })
        .collect();
    // ポップオーバーは行に貼り付いているので、開いている間も並びを動かさない
    let hold_order = shell
        .lanes_panel
        .atlas_popover
        .open_repo()
        .is_some_and(|open| latest_order.iter().any(|p| p == open));

    // 検索中は稼働リストを描かないので、行の位置は測れない。寄せる予約は、一覧へ戻るまで持ち越す
    let searching = shell.lanes_panel.search.cursor.is_active();
    if searching {
        *shell.lanes_panel.selected_row.borrow_mut() = None;
    }

    let (display_order, start_flip, reveal_next_frame, offsets, live_scroll, drawer) = {
        let mut spatial = shell.lanes_panel.spatial.borrow_mut();
        // 視界外 reveal は前のコマの layout で測るので、記録を進める前に当てる
        let measured_row = shell.lanes_panel.selected_row.borrow().clone();
        let retry = !searching
            && apply_pending_processings_reveal(
                &mut spatial,
                active_address,
                measured_row.as_ref(),
                now,
            );
        let selected_changed = spatial.observe_processings_selected_and_arm_reveal(active_address);
        let reveal_next_frame =
            !searching && (retry || spatial.processings_pending_reveal.is_some());
        let order = spatial.resolve_processings_order(&latest_order, hold_order);
        // 選択の切り替えや行数の変化があったコマは、測った高さが古いので滑らせない
        let animate =
            !searching && !reduced_motion && !selected_changed && spatial.last_shapes == shapes;
        let measured = if animate {
            measure_processings_rows(&spatial, now)
        } else {
            HashMap::new()
        };
        let start_flip = spatial.observe_processings_order(
            &order,
            &measured,
            PROCESSINGS_GAP_PX,
            animate,
            now,
            metrics.rhythm_bpm,
        );
        // 検索から戻った最初のコマも、測った高さが古いので滑らせない
        spatial.last_shapes = if searching {
            std::collections::BTreeMap::new()
        } else {
            shapes
        };
        let offsets: HashMap<String, f32> = order
            .iter()
            .map(|k| (k.clone(), spatial.flip_offset(k, now)))
            .filter(|(_, dy)| *dy != 0.0)
            .collect();
        (
            order,
            start_flip,
            reveal_next_frame,
            offsets,
            spatial.processings_scroll.clone(),
            (
                spatial.paused_drawer_open,
                spatial.paused_drawer_gen,
                spatial.paused_scroll.clone(),
            ),
        )
    };
    if start_flip {
        schedule_flip_anim(shell, cx);
    }
    if reveal_next_frame {
        schedule_next_frame(cx);
    }
    let groups = reorder_groups(latest_groups, &display_order);
    let any_lead_pinned = groups.iter().any(|g| {
        g.lead
            .as_ref()
            .is_some_and(|l| pin_number_of_target(&pins, &g.repo.path, &l.address.key()).is_some())
    });
    let list = LiveListCtx {
        pins: &pins,
        first_free_pin: first_free_pin_slot(&pins),
        active_address,
        collapsed: &collapsed,
        atlas_groups: &atlas_groups,
        atlas_sibling_repos: &atlas_sibling_repos,
        layout: LiveTreeLayout::new(any_lead_pinned),
        metrics,
        tuning: AmbientTuning::from_metrics(&metrics, reduced_motion),
    };

    let header = div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_S))
        .child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(to_rgba(theme.text_primary))
                .child("Lanes"),
        )
        .child(super::lanes_search::render_search_field(
            shell,
            total_repo_count,
            cx,
        ))
        .child(super::lanes_search::render_add_repo_button(&theme, cx));
    if searching {
        // 一覧ごと消えると hover の離脱が来ないので、ここで解いておく
        shell
            .lanes_panel
            .spatial
            .borrow_mut()
            .set_processings_hovered(false);
        // Paused の Repo も結果に出るので、下の引き出しは重ねて出さない
        return div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(super::lanes_search::render_search_results(
                shell, metrics, cx,
            ))
            .into_any_element();
    }
    let empty_text = if total_repo_count == 0 {
        "登録済み Repo がありません（+ でフォルダを追加）"
    } else {
        "稼働中の Repo はありません（下の Paused から起動できます）"
    };
    let live_list = render_live_list(
        shell,
        &groups,
        &offsets,
        &live_scroll,
        empty_text,
        &list,
        cx,
    );
    let (drawer_open, drawer_gen, paused_scroll) = drawer;
    let paused_shelf = render_paused_shelf(
        shell,
        PausedShelfOpts {
            paused_repos: &paused_repos,
            drawer_open,
            drawer_gen,
            paused_scroll: &paused_scroll,
            reduced_motion,
        },
        &list,
        cx,
    );

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(live_list)
        .children(paused_shelf)
        .into_any_element()
}

fn render_inline_wire_inbox(
    shell: &VpShell,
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
        format!("wire-refresh-{address}"),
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
                                format!("wire-close-{address}"),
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
                            SharedString::from(format!("wire-ack-{address}-{msg_idx}-{}", msg.id)),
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
                                    "wire-body-{address}-{msg_idx}-{}",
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
        format!("lu-refresh-{address}"),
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
                                format!("lu-close-{address}"),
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
                        "lu-open-{address}-{entry_idx}-{}",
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
                                        "lu-dot-{address}-{entry_idx}-{}",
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
    use crate::ui::devices_panel::PIN_SLOT_COUNT;

    /// 端寄せの予約先（中央寄せの予約なら `None`）。
    fn edge_target(s: &LanesSpatialState) -> Option<&str> {
        s.processings_pending_reveal
            .as_ref()
            .filter(|p| p.align == RevealAlign::Edge)
            .map(|p| p.address.as_str())
    }

    fn center_target(s: &LanesSpatialState) -> Option<&str> {
        s.processings_pending_reveal
            .as_ref()
            .filter(|p| p.align == RevealAlign::Center)
            .map(|p| p.address.as_str())
    }

    #[test]
    fn reveal_align_moves_a_visible_row_only_when_centering() {
        let span = |top, bottom| VSpan { top, bottom };
        let (viewport, visible) = (span(100.0, 400.0), span(320.0, 360.0));
        assert_eq!(
            RevealAlign::Edge.scroll_offset(viewport, visible, 0.0, 1000.0),
            None
        );
        assert_eq!(
            RevealAlign::Center.scroll_offset(viewport, visible, 0.0, 1000.0),
            Some(-90.0)
        );
    }

    #[test]
    fn lane_chosen_from_search_is_centered_once_and_later_moves_use_the_edge() {
        let mut s = LanesSpatialState::new();
        s.observe_processings_selected_and_arm_reveal(Some("/a"));
        s.center_when_selected("/b");
        // 選択がまだ届いていないコマでは待つ
        assert!(!s.observe_processings_selected_and_arm_reveal(Some("/a")));
        assert!(s.processings_pending_reveal.is_none());
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/b")));
        assert_eq!(center_target(&s), Some("/b"));
        // 次の通常の選択移動は端寄せ
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/c")));
        assert_eq!(edge_target(&s), Some("/c"));
    }

    #[test]
    fn choosing_the_already_selected_lane_from_search_still_centers_it() {
        let mut s = LanesSpatialState::new();
        s.observe_processings_selected_and_arm_reveal(Some("/a"));
        s.center_when_selected("/a");
        // 選択は変わっていないので FLIP は止めない（戻り値 false）が、中央へは寄せる
        assert!(!s.observe_processings_selected_and_arm_reveal(Some("/a")));
        assert_eq!(center_target(&s), Some("/a"));
        assert!(s.processings_center_target.is_none());
    }

    #[test]
    fn center_request_is_dropped_when_selection_goes_elsewhere_or_is_cancelled() {
        let mut s = LanesSpatialState::new();
        s.observe_processings_selected_and_arm_reveal(Some("/a"));
        s.center_when_selected("/b");
        s.observe_processings_selected_and_arm_reveal(Some("/c"));
        assert_eq!(edge_target(&s), Some("/c"));
        s.observe_processings_selected_and_arm_reveal(Some("/b"));
        assert_eq!(edge_target(&s), Some("/b"), "古い中央寄せは残らない");

        s.center_when_selected("/d");
        s.cancel_pending_focus();
        s.observe_processings_selected_and_arm_reveal(Some("/d"));
        assert_eq!(edge_target(&s), Some("/d"));
    }

    #[test]
    fn paused_repo_started_from_search_is_centered_when_its_lane_lands() {
        let run = |center: bool| {
            let mut state = SidebarState {
                processes: vec![test_repo("/r/a", "a", Some("stopped"))],
                ..Default::default()
            };
            let now = Instant::now();
            let mut s = LanesSpatialState::new();
            s.observe_processings_selected_and_arm_reveal(Some("other/lane/lead"));
            s.mark_resuming_with_state("/r/a", true, Some("stopped"), now);
            if center {
                s.center_pending_focus();
            }
            assert!(s.reconcile(&state, now).is_none());
            state.processes[0].state = Some("running".into());
            state
                .lanes_by_repo
                .insert("/r/a".into(), vec![test_lane("a", "lead")]);
            let (_, addr) = s.reconcile(&state, now).expect("lane が届いたら選ぶ");
            state.active_lane_address = Some(addr.clone());
            assert!(s.reconcile(&state, now).is_none());
            s.observe_processings_selected_and_arm_reveal(Some(&addr));
            (
                center_target(&s).map(str::to_string),
                edge_target(&s).map(str::to_string),
                addr,
            )
        };
        let (center, edge, addr) = run(true);
        assert_eq!((center, edge), (Some(addr), None));
        // Paused 引き出しからの起動は従来どおり端寄せ
        let (center, edge, addr) = run(false);
        assert_eq!((center, edge), (None, Some(addr)));
    }

    #[test]
    fn observe_processings_selected_reports_only_real_changes() {
        let mut s = LanesSpatialState::new();
        // 初回は「変わった」扱い（FLIP の旧位置は古い高さなので使わない）
        assert!(s.observe_processings_selected(Some("/a")));
        assert!(!s.observe_processings_selected(Some("/a")));
        assert!(s.observe_processings_selected(Some("/b")));
        assert!(s.observe_processings_selected(None));
        assert!(!s.observe_processings_selected(None));
    }

    #[test]
    fn selected_change_arms_reveal_only_for_a_new_lane() {
        let mut s = LanesSpatialState::new();
        // 最初の描画は「変わった」扱いだが reveal はしない（起動直後にスクロール位置を動かさない）
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/a")));
        assert!(s.processings_pending_reveal.is_none());
        // 別の lane に移ったら reveal を予約する
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/b")));
        assert_eq!(edge_target(&s), Some("/b"));
        // 同じ lane のままなら予約を増やさない
        s.processings_pending_reveal = None;
        assert!(!s.observe_processings_selected_and_arm_reveal(Some("/b")));
        assert!(s.processings_pending_reveal.is_none());
        // 選択が消えたら予約も消す
        s.processings_pending_reveal = Some(PendingReveal {
            address: "/b".into(),
            align: RevealAlign::Edge,
        });
        assert!(s.observe_processings_selected_and_arm_reveal(None));
        assert!(s.processings_pending_reveal.is_none());
        // 一度選択を見た後なら、全停止（None）からの再開（Some）では reveal を予約する
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/c")));
        assert_eq!(edge_target(&s), Some("/c"));
    }

    #[test]
    fn startup_none_frames_before_initial_selected_do_not_arm_reveal() {
        // VpShell 起動直後は daemon snapshot 到着前に None のコマが先に走る。
        // 最初の選択（None -> Some("/a")）ではスクロール位置を動かさない
        let mut s = LanesSpatialState::new();
        assert!(!s.observe_processings_selected_and_arm_reveal(None));
        assert!(s.processings_pending_reveal.is_none());
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/a")));
        assert!(s.processings_pending_reveal.is_none());
        // その後に別の lane へ切り替えたとき初めて reveal を予約する
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/b")));
        assert_eq!(edge_target(&s), Some("/b"));
    }

    #[test]
    fn pending_reveal_is_discarded_when_selection_already_moved_elsewhere() {
        let mut s = LanesSpatialState::new();
        let now = Instant::now();
        assert!(s.observe_processings_selected_and_arm_reveal(Some("a/lane/lead")));
        // 同じ Repo の中で sub-lane へ移っても寄せる
        assert!(s.observe_processings_selected_and_arm_reveal(Some("a/lane/x")));
        assert_eq!(edge_target(&s), Some("a/lane/x"));
        // 測る前に別の lane へ切り替わった場合、古い予約は即捨てる
        assert!(!apply_pending_processings_reveal(
            &mut s,
            Some("c/lane/lead"),
            None,
            now
        ));
        assert!(s.processings_pending_reveal.is_none());
        assert_eq!(s.processings_reveal_attempts, 0);
        // 同じコマで新しい選択の予約が立つ
        assert!(s.observe_processings_selected_and_arm_reveal(Some("c/lane/lead")));
        assert_eq!(edge_target(&s), Some("c/lane/lead"));
    }

    #[test]
    fn pending_reveal_waits_for_the_new_row_and_gives_up_after_max_attempts() {
        let row = |address: &str| MeasuredLaneRow {
            repo_path: "/r/a".into(),
            address: address.into(),
            span: VSpan {
                top: 10.0,
                bottom: 40.0,
            },
        };
        let now = Instant::now();
        let armed = || {
            let mut s = LanesSpatialState::new();
            s.observe_processings_selected_and_arm_reveal(Some("a/lane/lead"));
            s.observe_processings_selected_and_arm_reveal(Some("a/lane/x"));
            s
        };
        // 前の選択の行の位置では寄せない。上限までは次のコマで試し直す
        let stale = row("a/lane/lead");
        let mut s = armed();
        for attempt in 1..PROCESSINGS_REVEAL_MAX_ATTEMPTS {
            assert!(apply_pending_processings_reveal(
                &mut s,
                Some("a/lane/x"),
                Some(&stale),
                now
            ));
            assert_eq!(s.processings_reveal_attempts, attempt);
        }
        assert!(!apply_pending_processings_reveal(
            &mut s,
            Some("a/lane/x"),
            Some(&stale),
            now
        ));
        assert!(s.processings_pending_reveal.is_none());

        // 新しい選択の行が測れたら、1 回で予約を使い切る
        let mut s = armed();
        assert!(!apply_pending_processings_reveal(
            &mut s,
            Some("a/lane/x"),
            Some(&row("a/lane/x")),
            now
        ));
        assert!(s.processings_pending_reveal.is_none());
        assert_eq!(s.processings_reveal_attempts, 0);
    }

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
    fn activity_projection_root_prompt_precedes_client_focus_with_idle_daemon_focus() {
        let mut lane = status_test_lane("running", Some(1), None, None);
        lane.sessions = Some(serde_json::from_value(serde_json::json!({
            "root":1, "focused":2, "sessions":[
                {"key":1,"agent":"codex","mode":"gui","progress":{"phase":"requesting","error":false}},
                {"key":2,"agent":"codex","mode":"gui","progress":{"phase":"waiting","error":false}},
                {"key":3,"agent":"codex","mode":"gui","progress":{"phase":"working","now":"testing","error":false}}
            ]
        })).unwrap());
        assert_eq!(session_status(&lane, false, 3, |_| None).text, "you");
    }

    #[test]
    fn activity_projection_root_prompt_precedes_focused_testing() {
        let mut lane = status_test_lane("running", Some(1), None, None);
        lane.sessions=Some(serde_json::from_value(serde_json::json!({
            "root":1, "focused":2, "sessions":[
                {"key":1,"agent":"codex","mode":"gui","progress":{"phase":"requesting","error":false}},
                {"key":2,"agent":"codex","mode":"gui","progress":{"phase":"working","now":"testing","error":false}}
            ]
        })).unwrap());
        assert_eq!(
            session_status(&lane, false, 2, |_| None),
            LaneStatusLabel::new("you", LaneStatusTone::Warning)
        );
        lane.sessions.as_mut().unwrap().sessions[0].progress = None;
        assert_eq!(session_status(&lane, false, 2, |_| None).text, "testing");
        let mut root = crate::chat::model::ChatState::new();
        root.fold_event(&serde_json::json!({"kind":"permission_request","request_id":"p","tool_name":"Bash","input":{}}));
        assert_eq!(
            session_status(&lane, false, 2, |id| (id == 1).then_some(&root)).text,
            "you"
        );
        root.fold_event(&serde_json::json!({"kind":"permission_cancelled","request_id":"p"}));
        assert_eq!(
            session_status(&lane, false, 2, |id| (id == 1).then_some(&root)).text,
            "testing"
        );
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
            ("awaiting_user", "you", LaneStatusTone::Warning),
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
        assert_eq!(lane_status_label(&lane, true).text, "you");
        // 権限要求（requesting）も you
        let req = status_test_lane("running", Some(1), None, Some("requesting"));
        let label = lane_status_label(&req, false);
        assert_eq!((label.text, label.tone), ("you", LaneStatusTone::Warning));
        // ready を出した後でも、いま動いていれば今を出す
        assert_eq!(lane_status_label(&lane, false).text, "working");
        // 止まっている lane でも、出荷済み（ready）は stopped より優先して出す
        let stale = status_test_lane("stopped", None, Some("completed"), None);
        assert_eq!(lane_status_label(&stale, false).text, "ready");
    }

    #[test]
    fn build_lane_status_line_drops_blank_now_and_zero_unread() {
        let idle = LaneStatusLabel::new("idle", LaneStatusTone::Neutral);
        let line = build_lane_status_line(idle, Some("設計を読む".into()), 0);
        assert_eq!(line.now.as_deref(), Some("設計を読む"));
        assert_eq!(line.board_unread, None);
        assert_eq!(line.status, idle);
        let line = build_lane_status_line(idle, Some("  ".into()), 2);
        assert_eq!(line.now, None);
        assert_eq!(line.board_unread, Some(2));
    }

    #[test]
    fn pin_repo_display_name_prefers_vp_kdl_name_then_repo_side_of_parts() {
        use super::super::repo_icon::RepoBadge;
        let plain = RepoBadge::default();
        // root ピン: parts = (Repo 表示名, セッション名)
        assert_eq!(
            pin_repo_display_name(&plain, ("Vantage Point".into(), Some("設計".into())), true),
            "Vantage Point"
        );
        // sub-lane ピン: parts = (lane / セッション名, Repo 表示名)
        assert_eq!(
            pin_repo_display_name(&plain, ("fix-auth".into(), Some("Creo Ui".into())), false),
            "Creo Ui"
        );
        // Repo 名が引けない sub-lane は 1 つ目に倒す
        assert_eq!(
            pin_repo_display_name(&plain, ("fix-auth".into(), None), false),
            "fix-auth"
        );
        // `.vp.kdl` の name が最優先
        let named = RepoBadge {
            name: Some("VP".into()),
            ..RepoBadge::default()
        };
        assert_eq!(
            pin_repo_display_name(&named, ("fix-auth".into(), Some("Creo Ui".into())), false),
            "VP"
        );
    }

    #[test]
    fn lane_target_is_root_uses_live_lane_then_address_tail() {
        let root: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
        }))
        .unwrap();
        let sub: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "gpui-font", "key": "vp/lane/gpui-font"},
        }))
        .unwrap();
        assert!(lane_target_is_root(Some(&root), "vp/lane/lead"));
        assert!(!lane_target_is_root(Some(&sub), "vp/lane/gpui-font"));
        // live lane が無いときはアドレス末尾の lane 名で決める（旧 root 名も root）
        assert!(lane_target_is_root(None, "vp/lane/lead"));
        assert!(lane_target_is_root(None, "vp/lane/main"));
        assert!(!lane_target_is_root(None, "vp/lane/gpui-font"));
        assert!(lane_target_is_root(None, "vp/lane/"));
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

        // Root lane with matching process -> 図 = Repo の表示名、地なし
        let root_target = PinLaneTarget {
            path: "/repos/vp".into(),
            address: "vp/lane/lead".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &HashMap::new(), &root_target),
            ("Vantage Point".into(), None)
        );
        assert_eq!(
            pin_display_label(&state, &HashMap::new(), &root_target),
            "Vantage Point"
        );

        // 旧名の root lane（main）も root 扱い -> 図 = lane.address.repo の表示名
        let unnamed_target = PinLaneTarget {
            path: "/repos/unnamed".into(),
            address: "fallback-repo/lane/main".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &HashMap::new(), &unnamed_target),
            ("Fallback Repo".into(), None)
        );
        assert_eq!(
            pin_display_label(&state, &HashMap::new(), &unnamed_target),
            "Fallback Repo"
        );

        // Sub-lane -> ("gpui-font", Some("Vantage Point"))
        let sub_target = PinLaneTarget {
            path: "/repos/vp".into(),
            address: "vp/lane/gpui-font".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &HashMap::new(), &sub_target),
            ("gpui-font".into(), Some("Vantage Point".into()))
        );
        assert_eq!(
            pin_display_label(&state, &HashMap::new(), &sub_target),
            "gpui-font (Vantage Point)"
        );

        // Offline sub-lane -> ("old-sub", Some("Gone"))
        let offline_sub = PinLaneTarget {
            path: "/repos/gone".into(),
            address: "gone/lane/old-sub".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &HashMap::new(), &offline_sub),
            ("old-sub".into(), Some("Gone".into()))
        );
        assert_eq!(
            pin_display_label(&state, &HashMap::new(), &offline_sub),
            "old-sub (Gone)"
        );

        // Offline root lane -> ("Gone", None)
        let offline_root = PinLaneTarget {
            path: "/repos/gone".into(),
            address: "gone/lane/lead".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &HashMap::new(), &offline_root),
            ("Gone".into(), None)
        );
        assert_eq!(
            pin_display_label(&state, &HashMap::new(), &offline_root),
            "Gone"
        );

        // Malformed single-segment address -> no duplicate repo ground
        let malformed = PinLaneTarget {
            path: "/repos/none".into(),
            address: "orphan".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &HashMap::new(), &malformed),
            ("orphan".into(), None)
        );
        assert_eq!(
            pin_display_label(&state, &HashMap::new(), &malformed),
            "orphan"
        );

        // Empty address -> fallback to ROOT_LANE_NAME ("lead")
        let empty = PinLaneTarget {
            path: "/repos/none".into(),
            address: "".into(),
        };
        assert_eq!(
            pin_display_parts(&state, &HashMap::new(), &empty),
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
            atlas: None,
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
            atlas: None,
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
            atlas: None,
        }
    }

    #[test]
    fn lane_key_needs_you_matches_lane_info_rules_and_falls_back_to_key_lookups() {
        let mut state = SidebarState::default();
        let mut unread = HashMap::new();
        let mut blocked = test_lane("/repos/vp", "blocked");
        blocked.flow_state = Some("blocked".into());
        let quiet = test_lane("/repos/vp", "quiet");
        state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![blocked.clone(), quiet.clone()]);
        // lane 一覧に居れば flow_state（blocked / awaiting_user）も見る
        assert!(is_lane_key_needs_you(
            &state,
            &unread,
            &blocked.address.key()
        ));
        assert!(!is_lane_key_needs_you(
            &state,
            &unread,
            &quiet.address.key()
        ));
        unread.insert(quiet.address.key(), 2);
        assert!(is_lane_key_needs_you(&state, &unread, &quiet.address.key()));
        // 一覧に居ない lane は key で引ける応答待ち・未読だけで判定する
        let ghost = "/repos/other/lane/ghost";
        assert!(!is_lane_key_needs_you(&state, &unread, ghost));
        state.awaiting_input.insert(ghost.into(), true);
        assert!(is_lane_key_needs_you(&state, &unread, ghost));
    }

    #[test]
    fn branch_delays_are_clean_beat_fractions_that_lag_parent_to_child() {
        assert_eq!(ROW_BRANCH_DELAY_BEATS, 0.25);
        assert_eq!(CHILD_STUB_DELAY_BEATS, 0.5);
        assert_eq!(subagent_branch_delay_beats(0), 0.125);
        assert_eq!(subagent_branch_delay_beats(1), 0.25);
        assert_eq!(subagent_branch_delay_beats(3), 0.5);
    }

    #[test]
    fn subagent_stub_follows_the_lane_needs_you_and_stays_working() {
        use super::super::lanes_tree::branch_activity;
        let quiet = subagent_stub_flags(false);
        let pulled = subagent_stub_flags(true);
        assert!(quiet.is_working && pulled.is_working);
        assert!(!quiet.is_active && !pulled.is_active);
        let activity = |f: BranchFlags| branch_activity(f.is_active, f.is_working, f.is_needs_you);
        assert_eq!(activity(quiet), AmbientFlowActivity::Active);
        assert_eq!(activity(pulled), AmbientFlowActivity::NeedsYou);
    }

    #[test]
    fn pin_display_parts_show_custom_session_title() {
        let mut state = SidebarState::default();
        state
            .processes
            .push(RepoPaneState::new("/repos/vp", "vantage-point"));
        let lane = |name: &str, title: Option<&str>| -> LaneInfo {
            serde_json::from_value(serde_json::json!({
                "address": {"repo": "vp", "name": name, "key": format!("vp/lane/{name}")},
                "state": "running",
                "sessions": {"root": 1, "focused": 1, "sessions": [
                    {"key": 1, "agent": "claude", "mode": "tui", "title": title}
                ]}
            }))
            .unwrap()
        };
        state.lanes_by_repo.insert(
            "/repos/vp".into(),
            vec![
                lane("lead", Some("lead の名前")),
                lane("gpui-font", Some("フォント")),
                lane("plain", None),
            ],
        );
        let target = |addr: &str| PinLaneTarget {
            path: "/repos/vp".into(),
            address: addr.into(),
        };
        let none = HashMap::new();
        assert_eq!(
            pin_display_parts(&state, &none, &target("vp/lane/lead")),
            ("Vantage Point".into(), Some("lead の名前".into()))
        );
        assert_eq!(
            pin_display_parts(&state, &none, &target("vp/lane/gpui-font")),
            ("フォント".into(), Some("Vantage Point".into()))
        );
        assert_eq!(
            pin_display_parts(&state, &none, &target("vp/lane/plain")),
            ("plain".into(), Some("Vantage Point".into()))
        );
    }

    #[test]
    fn paused_drawer_toggles_independently_of_processings() {
        // Paused を開閉してもホバー・凍結を壊さない
        let mut spatial = LanesSpatialState::new();
        assert!(!spatial.paused_drawer_open);
        spatial.set_processings_hovered(true);
        let _ = spatial.resolve_processings_order(&["/a".to_string()], false);
        assert!(spatial.processings_frozen.is_some());

        spatial.toggle_paused_drawer();
        assert!(spatial.paused_drawer_open);
        assert_eq!(spatial.paused_drawer_gen, 1);
        assert!(spatial.processings_hovered);
        assert!(spatial.processings_frozen.is_some());

        spatial.toggle_paused_drawer();
        assert!(!spatial.paused_drawer_open);
    }

    #[test]
    fn processings_order_freezes_while_hovered_and_releases_on_leave_or_pin_action() {
        let mut spatial = LanesSpatialState::new();
        let ab = vec!["/a".to_string(), "/b".into()];
        let ba = vec!["/b".to_string(), "/a".into()];

        // ホバーしていないときは最新の並び
        assert_eq!(spatial.resolve_processings_order(&ab, false), ab);
        assert_eq!(spatial.resolve_processings_order(&ba, false), ba);

        // ホバー中は最初に見た並びのまま（新しい Repo は末尾へ）
        spatial.set_processings_hovered(true);
        assert_eq!(spatial.resolve_processings_order(&ab, false), ab);
        assert_eq!(spatial.resolve_processings_order(&ba, false), ab);
        let with_c = vec!["/c".to_string(), "/b".into(), "/a".into()];
        assert_eq!(
            spatial.resolve_processings_order(&with_c, false),
            vec!["/a", "/b", "/c"]
        );

        // ピン / ⏸ 操作をしたら、ホバー中でも最新へ
        spatial.refresh_processings_order();
        assert_eq!(spatial.resolve_processings_order(&with_c, false), with_c);

        // カーソルが外れたら最新へ
        assert_eq!(
            spatial.resolve_processings_order(&ab, false),
            with_c
                .iter()
                .filter(|p| ab.contains(p))
                .cloned()
                .collect::<Vec<_>>()
        );
        // カーソルが外れても、行に貼り付くポップオーバーを開いている間は動かさない
        spatial.set_processings_hovered(false);
        assert_eq!(spatial.resolve_processings_order(&ab, true), ba);
        assert_eq!(spatial.resolve_processings_order(&ab, false), ab);
    }

    #[test]
    fn observe_processings_order_starts_flip_only_when_open_animated_and_reordered() {
        let t0 = Instant::now();
        let mut spatial = LanesSpatialState::new();
        let ab = vec!["/a".to_string(), "/b".into()];
        let ba = vec!["/b".to_string(), "/a".into()];
        let measured: HashMap<String, MeasuredRow> = [
            (
                "/a".to_string(),
                MeasuredRow {
                    top: 0.0,
                    height: 20.0,
                },
            ),
            (
                "/b".to_string(),
                MeasuredRow {
                    top: 23.0,
                    height: 20.0,
                },
            ),
        ]
        .into_iter()
        .collect();

        // 初回は記録だけ
        assert!(!spatial.observe_processings_order(&ab, &measured, 3.0, true, t0, 82.7));
        assert_eq!(spatial.processings_last_order, ab);
        // 並びが同じなら何もしない
        assert!(!spatial.observe_processings_order(&ab, &measured, 3.0, true, t0, 82.7));

        // 入れ替わったら席替えが始まる
        assert!(spatial.observe_processings_order(&ba, &measured, 3.0, true, t0, 82.7));
        assert!((spatial.flip_offset("/b", t0) - 23.0).abs() < 1e-3);
        assert!((spatial.flip_offset("/a", t0) + 23.0).abs() < 1e-3);
        assert!(spatial.has_running_flip(t0));
        // 半拍後には終わる
        let later = t0 + super::super::lanes_layers::FLIP_GLIDE_DURATION;
        assert!(!spatial.has_running_flip(later));
        assert_eq!(spatial.flip_offset("/a", later), 0.0);

        // reduced motion（animate = false）では即座に入れ替える
        assert!(!spatial.observe_processings_order(&ab, &measured, 3.0, false, t0, 82.7));
        assert!(spatial.flip_tracks.is_empty());
        assert_eq!(spatial.processings_last_order, ab);

        // 席替えループの世代
        let g1 = spatial.begin_flip_anim();
        let g2 = spatial.begin_flip_anim();
        assert_ne!(g1, g2);
        assert_eq!(spatial.flip_anim_gen, g2);
    }

    #[test]
    fn flip_glides_correctly_around_a_tall_selected_card() {
        // 詳細を開いた行（高さ 240）と控えめな行（高さ 24）が混ざった並びの席替え
        let t0 = Instant::now();
        let mut spatial = LanesSpatialState::new();
        let row = |top: f32, height: f32| MeasuredRow { top, height };
        let measured: HashMap<String, MeasuredRow> = [
            ("/a".to_string(), row(0.0, 24.0)),
            ("/sel".to_string(), row(27.0, 240.0)),
            ("/c".to_string(), row(270.0, 24.0)),
        ]
        .into_iter()
        .collect();
        let before = vec!["/a".to_string(), "/sel".into(), "/c".into()];
        let after = vec!["/c".to_string(), "/a".into(), "/sel".into()];
        assert!(!spatial.observe_processings_order(&before, &measured, 3.0, true, t0, 82.7));
        assert!(spatial.observe_processings_order(&after, &measured, 3.0, true, t0, 82.7));
        // /c は 270 → 0、/a は 0 → 27、/sel は 27 → 54（大きな高さのぶんずれる量が違う）
        assert!((spatial.flip_offset("/c", t0) - 270.0).abs() < 1e-3);
        assert!((spatial.flip_offset("/a", t0) + 27.0).abs() < 1e-3);
        assert!((spatial.flip_offset("/sel", t0) + 27.0).abs() < 1e-3);
    }

    #[test]
    fn selected_switch_frame_snaps_instead_of_gliding_from_stale_heights() {
        // 選択が切り替わるコマは animate = false で渡す（render_lanes_panel）。
        // 走っていた席替えも消え、古い高さからのずれが残らない
        let t0 = Instant::now();
        let mut spatial = LanesSpatialState::new();
        let row = |top: f32, height: f32| MeasuredRow { top, height };
        let measured: HashMap<String, MeasuredRow> = [
            ("/a".to_string(), row(0.0, 240.0)),
            ("/b".to_string(), row(243.0, 24.0)),
        ]
        .into_iter()
        .collect();
        let ab = vec!["/a".to_string(), "/b".into()];
        let ba = vec!["/b".to_string(), "/a".into()];
        assert!(spatial.observe_processings_selected(Some("/a")));
        assert!(!spatial.observe_processings_order(&ab, &measured, 3.0, true, t0, 82.7));
        assert!(spatial.observe_processings_order(&ba, &measured, 3.0, true, t0, 82.7));
        assert!(spatial.has_running_flip(t0));

        // 選択が /b に移り、同じコマで並びも戻る
        let changed = spatial.observe_processings_selected(Some("/b"));
        assert!(changed);
        assert!(!spatial.observe_processings_order(&ab, &measured, 3.0, !changed, t0, 82.7));
        assert!(!spatial.has_running_flip(t0));
        assert_eq!(spatial.flip_offset("/a", t0), 0.0);
        assert_eq!(spatial.flip_offset("/b", t0), 0.0);
        assert_eq!(spatial.processings_last_order, ab);
    }

    #[test]
    fn tree_toggle_height_change_without_reorder_starts_no_flip() {
        // sub-lane の開閉で塊の高さだけが変わっても、並びが同じなら席替えしない
        let t0 = Instant::now();
        let mut spatial = LanesSpatialState::new();
        let row = |top: f32, height: f32| MeasuredRow { top, height };
        let expanded: HashMap<String, MeasuredRow> = [
            ("/sel".to_string(), row(0.0, 240.0)),
            ("/b".to_string(), row(243.0, 24.0)),
        ]
        .into_iter()
        .collect();
        let collapsed: HashMap<String, MeasuredRow> = [
            ("/sel".to_string(), row(0.0, 60.0)),
            ("/b".to_string(), row(63.0, 24.0)),
        ]
        .into_iter()
        .collect();
        let order = vec!["/sel".to_string(), "/b".into()];
        assert!(!spatial.observe_processings_order(&order, &expanded, 3.0, true, t0, 82.7));
        assert!(!spatial.observe_processings_order(&order, &collapsed, 3.0, true, t0, 82.7));
        assert!(spatial.flip_tracks.is_empty());
        assert_eq!(spatial.flip_offset("/b", t0), 0.0);
    }

    fn sample_pins(slots: Vec<Option<(&str, &str)>>) -> PinSettings {
        let mut padded: Vec<Option<PinLaneTarget>> = slots
            .into_iter()
            .map(|s| {
                s.map(|(path, address)| PinLaneTarget {
                    path: path.into(),
                    address: address.into(),
                })
            })
            .collect();
        padded.resize(PIN_SLOT_COUNT, None);
        PinSettings {
            slots: padded,
            colors: vec!["#3b82f6".into(); PIN_SLOT_COUNT],
            dim_gain: 1.0,
        }
    }

    /// 稼働中の Repo を lane 名の並びで足す。
    fn add_repo(state: &mut SidebarState, name: &str, lanes: &[&str]) {
        let path = format!("/r/{name}");
        state
            .processes
            .push(test_repo(&path, name, Some("running")));
        state
            .lanes_by_repo
            .insert(path, lanes.iter().map(|l| test_lane(name, l)).collect());
    }

    fn lane_mut<'a>(state: &'a mut SidebarState, repo: &str, lane: &str) -> &'a mut LaneInfo {
        state
            .lanes_by_repo
            .get_mut(&format!("/r/{repo}"))
            .and_then(|ls| ls.iter_mut().find(|l| l.address.name == lane))
            .expect("lane")
    }

    /// 起動中に並べた Repo path の順（熱量なし）。
    fn ordered(
        state: &SidebarState,
        unread: &HashMap<String, usize>,
        pins: &PinSettings,
        warm: &[(&str, f64)],
    ) -> Vec<String> {
        let warmth = warm
            .iter()
            .map(|(name, score)| {
                (
                    format!("/r/{name}"),
                    crate::session_state::RepoWarmthEntry {
                        heat_score: *score,
                        last_heat_ms: 1_000,
                    },
                )
            })
            .collect();
        order_live_groups(
            partition_repos_and_lanes(state, &LanesSpatialState::new()).live,
            &LiveOrderInputs {
                state,
                wire_unread_counts: unread,
                chat_models: &HashMap::new(),
                pins,
                warmth: &warmth,
                now_ms: 1_000,
            },
        )
        .into_iter()
        .map(|g| g.repo.name)
        .collect()
    }

    #[test]
    fn partition_puts_running_repos_in_one_list_and_everything_stopped_in_paused() {
        let mut state = SidebarState::default();
        state.activity.world_path = Some("/r/world".into());
        add_repo(&mut state, "alpha", &["lead"]);
        add_repo(&mut state, "world", &["lead"]);
        add_repo(&mut state, "beta", &["sub-2", "lead", "sub-1"]);
        add_repo(&mut state, "gamma", &[]);
        let mut stopped = test_repo("/r/dormant", "dormant", Some("stopped"));
        // Atlas に所属していても、停止中なら Paused に入る
        stopped.atlas = Some("vantage-point".into());
        state.processes.push(stopped);
        state.processes.push(test_repo("/r/none", "none", None));

        let part = partition_repos_and_lanes(&state, &LanesSpatialState::new());
        let live: Vec<(&str, Option<&str>, Vec<&str>)> = part
            .live
            .iter()
            .map(|g| {
                (
                    g.repo.name.as_str(),
                    g.lead.as_ref().map(|l| l.address.name.as_str()),
                    g.subs.iter().map(|l| l.address.name.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            live,
            [
                ("alpha", Some("lead"), vec![]),
                ("beta", Some("lead"), vec!["sub-1", "sub-2"]),
                ("gamma", None, vec![]),
            ],
            "World は出さず、sub-lane は親の Repo に付いたまま"
        );
        let paused: Vec<&str> = part.paused_repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(paused, ["dormant", "none"]);
    }

    #[test]
    fn every_lane_appears_exactly_once() {
        let mut state = SidebarState::default();
        add_repo(&mut state, "a", &["lead", "sub-1", "sub-2"]);
        add_repo(&mut state, "b", &["lead"]);
        let part = partition_repos_and_lanes(&state, &LanesSpatialState::new());
        let mut keys: Vec<String> = part
            .live
            .iter()
            .flat_map(LiveRepoGroup::lanes)
            .map(|l| l.address.key())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            ["a/lane/lead", "a/lane/sub-1", "a/lane/sub-2", "b/lane/lead"]
        );
    }

    #[test]
    fn live_order_is_fixed_pins_then_needs_you_then_working_then_idle() {
        let mut state = SidebarState::default();
        for name in [
            "idle-pin", "idle-hot", "idle-a", "idle-b", "busy", "busy-pin", "ready", "asking",
        ] {
            add_repo(&mut state, name, &["lead"]);
        }
        // sub-lane だけが応答待ち / ピン持ちでも、Repo ごと動く
        add_repo(&mut state, "sub-asks", &["lead", "x"]);
        lane_mut(&mut state, "busy", "lead").flow_state = Some("working".into());
        lane_mut(&mut state, "busy-pin", "lead").flow_state = Some("working".into());
        lane_mut(&mut state, "ready", "lead").flow_state = Some("ready".into());
        state.awaiting_input.insert("asking/lane/lead".into(), true);
        let unread = HashMap::from([("sub-asks/lane/x".to_string(), 1)]);
        let pins = sample_pins(vec![
            Some(("/r/idle-pin", "idle-pin/lane/lead")),
            None,
            Some(("/r/sub-asks", "sub-asks/lane/x")),
            None,
            Some(("/r/busy-pin", "busy-pin/lane/lead")),
            // 消えた lane に残ったピンでは順位が上がらない
            Some(("/r/idle-b", "idle-b/lane/gone")),
        ]);
        assert_eq!(
            ordered(&state, &unread, &pins, &[("idle-hot", 5.0), ("ready", 1.0)]),
            [
                "idle-pin", "sub-asks",
                "busy-pin", // #1 → #3 → #5（帯に左右されない）
                "asking",   // Need you
                "ready", "busy", // 稼働中（熱量）
                "idle-hot", "idle-a", "idle-b", // Idle（熱量 → 登録順）
            ]
        );
    }

    #[test]
    fn band_counts_live_sub_lanes_but_not_engineless_worktrees() {
        let mut state = SidebarState::default();
        add_repo(&mut state, "a", &["lead", "x"]);
        let band = |state: &SidebarState| {
            let part = partition_repos_and_lanes(state, &LanesSpatialState::new());
            live_band_of(&part.live[0], state, &HashMap::new(), &HashMap::new())
        };
        assert_eq!(band(&state), LiveBand::Working, "生きた sub-lane を持つ");
        // engine を持たない軽量 worktree（daemon は spawning / pid なしで載せる）は稼働に数えない
        lane_mut(&mut state, "a", "x").state = "spawning".into();
        assert_eq!(band(&state), LiveBand::Idle);
        lane_mut(&mut state, "a", "x").pid = Some(42);
        assert_eq!(band(&state), LiveBand::Working);
        // 応答待ちは稼働中より先
        lane_mut(&mut state, "a", "x").flow_state = Some("awaiting_user".into());
        assert_eq!(band(&state), LiveBand::NeedsYou);
    }

    #[test]
    fn requesting_session_needs_you_even_before_awaiting_input_arrives() {
        // 見ている session・root のどちらが待っていても、状態語・帯・sub-lane の展開が揃う
        for (focused, root) in [(1, 2), (2, 1)] {
            let mut state = SidebarState::default();
            add_repo(&mut state, "a", &["lead", "x"]);
            lane_mut(&mut state, "a", "x").sessions = serde_json::from_value(serde_json::json!({
                "root": root, "focused": focused, "sessions": [
                    {"key": 1, "agent": "claude", "mode": "gui", "progress": {"phase": "requesting", "error": false}},
                    {"key": 2, "agent": "claude", "mode": "gui"}
                ]
            }))
            .unwrap();
            assert!(state.awaiting_input.is_empty());
            let none = HashMap::new();
            let group = partition_repos_and_lanes(&state, &LanesSpatialState::new())
                .live
                .remove(0);
            let lane = &group.subs[0];
            assert_eq!(session_status(lane, false, focused, |_| None).text, "you");
            assert!(is_lane_needs_you(&state, &none, lane));
            assert_eq!(
                live_band_of(&group, &state, &none, &HashMap::new()),
                LiveBand::NeedsYou
            );
            assert_eq!(
                subs_view(&group, true, None, &state, &none),
                SubsView::ForcedOpen
            );
        }
    }

    #[test]
    fn sub_lanes_show_by_default_and_cannot_be_folded_while_selected_or_needs_you() {
        use SubsView::{Collapsed, Expanded, ForcedOpen};
        let mut state = SidebarState::default();
        add_repo(&mut state, "a", &["lead", "x"]);
        let group = partition_repos_and_lanes(&state, &LanesSpatialState::new())
            .live
            .remove(0);
        let none = HashMap::new();
        let view = |collapsed, active, state: &SidebarState| {
            subs_view(&group, collapsed, active, state, &none)
        };
        // Repo を選んでいなくても見える
        assert_eq!(view(false, None, &state), Expanded);
        assert_eq!(view(true, None, &state), Collapsed);
        assert_eq!(view(true, Some("a/lane/lead"), &state), Collapsed);
        // 畳んだ印の有無に関係なく、開いたまま（シェブロンも出さない）
        for collapsed in [false, true] {
            assert_eq!(view(collapsed, Some("a/lane/x"), &state), ForcedOpen);
        }
        state.awaiting_input.insert("a/lane/x".into(), true);
        for collapsed in [false, true] {
            assert_eq!(view(collapsed, None, &state), ForcedOpen);
        }
        assert!(!ForcedOpen.is_toggleable() && ForcedOpen.is_visible());
        assert!(Expanded.is_toggleable() && Expanded.is_visible());
        assert!(Collapsed.is_toggleable() && !Collapsed.is_visible());

        // Lead が無い Repo にはシェブロンを置く行が無いので、必ず開く
        let mut orphan = SidebarState::default();
        add_repo(&mut orphan, "b", &["x"]);
        let g = partition_repos_and_lanes(&orphan, &LanesSpatialState::new())
            .live
            .remove(0);
        assert_eq!(subs_view(&g, true, None, &orphan, &none), ForcedOpen);
    }

    #[test]
    fn running_subagent_alone_puts_the_repo_in_the_working_band() {
        let mut state = SidebarState::default();
        add_repo(&mut state, "a", &["lead"]);
        let part = partition_repos_and_lanes(&state, &LanesSpatialState::new());
        let mut chat = ChatState::new();
        for ev in [
            serde_json::json!({"kind": "thought_chunk", "text": "go"}),
            serde_json::json!({"kind": "tool_call", "id": "c", "name": "Agent", "input": {"description": "Review"}}),
            serde_json::json!({"kind": "subagent_task", "parent_tool_use_id": "c", "task_id": "t", "status": "running"}),
        ] {
            chat.fold_event(&ev);
        }
        let chats = HashMap::from([("a/lane/lead".to_string(), HashMap::from([(1, chat)]))]);
        let none = HashMap::new();
        let band = |chats: &HashMap<_, _>| live_band_of(&part.live[0], &state, &none, chats);
        assert_eq!(band(&HashMap::new()), LiveBand::Idle);
        assert_eq!(band(&chats), LiveBand::Working);
    }

    #[test]
    fn quiet_row_shows_only_one_plain_word() {
        use LaneStatusTone::{Neutral, Success, Warning};
        let show = |text, tone, needs_you, wire, working| {
            quiet_signal(LaneStatusLabel::new(text, tone), needs_you, wire, working)
                .map(|s| (s.text.to_string(), s.tone))
        };
        let word = |t: &str, tone| Some((t.to_string(), tone));
        // 待機中・停止中は無表示
        assert_eq!(show("idle", Neutral, false, 0, false), None);
        assert_eq!(show("stopped", Neutral, false, 0, false), None);
        assert_eq!(
            show("reading", Neutral, false, 0, true),
            word("run", QuietTone::Running)
        );
        assert_eq!(
            show("ready", Success, false, 0, false),
            word("ready", QuietTone::Done)
        );
        // 応答待ちは未読 wire より先、未読 wire は稼働中・出荷待ちより先
        assert_eq!(
            show("you", Warning, true, 3, true),
            word("you", QuietTone::Attention)
        );
        assert_eq!(
            show("blocked", Warning, true, 0, false),
            word("you", QuietTone::Attention)
        );
        assert_eq!(
            show("ready", Success, true, 2, true),
            word("W2", QuietTone::Attention)
        );
        // 応答待ちではない行き詰まりも黙って隠さない
        assert_eq!(
            show("stuck", Warning, false, 0, false),
            word("stuck", QuietTone::Attention)
        );
    }

    #[test]
    fn block_shape_changes_only_with_things_that_change_the_height() {
        let mut state = SidebarState::default();
        add_repo(&mut state, "a", &["lead", "x"]);
        let g = partition_repos_and_lanes(&state, &LanesSpatialState::new())
            .live
            .remove(0);
        let plain = DetailShape::default();
        let two_chips = DetailShape {
            chips: 2,
            ..DetailShape::default()
        };
        let base = block_shape(&g, true, None, None);
        // ほかの Repo の選択と、その詳細の行数は、この塊の高さに関係しない
        assert_eq!(
            block_shape(&g, true, Some(("b/lane/lead", &two_chips)), None),
            base
        );
        let on_x = block_shape(&g, true, Some(("a/lane/x", &plain)), None);
        for other in [
            block_shape(&g, false, None, None),
            block_shape(&g, true, Some(("a/lane/lead", &plain)), None),
            on_x.clone(),
            block_shape(&g, true, None, Some(false)),
            block_shape(&g, true, None, Some(true)),
        ] {
            assert_ne!(other, base);
        }
        // 選択は同じでも、session が 2 つになってチップの行が増えたら高さが変わる
        assert_ne!(
            block_shape(&g, true, Some(("a/lane/x", &two_chips)), None),
            on_x
        );
    }

    #[test]
    fn lead_moves_under_the_repo_header_only_while_sub_lanes_are_visible() {
        let mut state = SidebarState::default();
        add_repo(&mut state, "a", &["lead", "x", "y"]);
        add_repo(&mut state, "solo", &["lead"]);
        add_repo(&mut state, "orphan", &["x"]);
        let live = partition_repos_and_lanes(&state, &LanesSpatialState::new()).live;
        let [a, solo, orphan] = &live[..] else {
            panic!("3 repos")
        };
        let rows = |g, visible| block_shape(g, visible, None, None).rows;
        // 見出し + Lead の子行 + sub-lane 2 本
        assert!(is_split_tree(a, true));
        assert_eq!(rows(a, true), 4);
        // 畳めば Lead の 1 行だけ
        assert!(!is_split_tree(a, false));
        assert_eq!(rows(a, false), 1);
        // sub-lane が無い Repo は常に 1 行
        assert!(!is_split_tree(solo, true));
        assert_eq!(rows(solo, true), 1);
        // Lead が届いていない Repo は仮の行 + sub-lane
        assert!(!is_split_tree(orphan, true));
        assert_eq!(rows(orphan, true), 2);
    }

    #[test]
    fn repo_header_dot_shows_the_most_urgent_lane() {
        let mut state = SidebarState::default();
        add_repo(&mut state, "a", &["lead", "x"]);
        let presence = |state: &SidebarState, resuming| {
            let mut group = partition_repos_and_lanes(state, &LanesSpatialState::new())
                .live
                .remove(0);
            group.is_resuming = resuming;
            repo_header_presence(&group, state)
        };
        assert_eq!(presence(&state, false), PresenceState::Online);
        assert_eq!(presence(&state, true), PresenceState::Reconnecting);
        lane_mut(&mut state, "a", "lead").sessions = serde_json::from_value(serde_json::json!({
            "root": 1, "focused": 1, "sessions": [
                {"key": 1, "agent": "claude", "mode": "gui", "progress": {"phase": "working", "error": false}}
            ]
        }))
        .unwrap();
        assert_eq!(presence(&state, false), PresenceState::Reconnecting);
        // 応答待ちは、どの lane でも稼働中より先
        state.awaiting_input.insert("a/lane/x".into(), true);
        assert_eq!(presence(&state, false), PresenceState::Grace);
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
        // 0ms optimistic resume + focus on stopped repo /repos/b
        spatial.mark_resuming("/repos/b", true, t0);

        let part = partition_repos_and_lanes(&state, &spatial);
        assert!(part.live[1].is_resuming && !part.live[0].is_resuming);
        assert!(part.paused_repos.is_empty());
        let groups: Vec<&str> = part.live.iter().map(|g| g.repo.path.as_str()).collect();
        assert_eq!(groups, vec!["/repos/a", "/repos/b"]);

        // 0ms optimistic pause on running repo /repos/a
        spatial.mark_pausing("/repos/a", t0);
        let part_paused = partition_repos_and_lanes(&state, &spatial);
        let groups: Vec<&str> = part_paused
            .live
            .iter()
            .map(|g| g.repo.path.as_str())
            .collect();
        assert_eq!(groups, vec!["/repos/b"]);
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
    fn pending_focus_dispatches_select_lane_exactly_once() {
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
        // User resumes paused /repos/b while /repos/a stays running & active
        spatial.mark_resuming("/repos/b", true, t0);

        // Daemon reports /repos/b running + lanes loaded, but async `select_lane` has not run yet
        // so `active_lane_address` still points at /repos/a on this frame.
        state.processes[1].state = Some("running".into());
        state
            .lanes_by_repo
            .insert("/repos/b".into(), vec![test_lane("b", "lead")]);

        let auto_select = spatial.reconcile(&state, t0 + Duration::from_secs(1));
        assert_eq!(auto_select, Some(("/repos/b".into(), "b/lane/lead".into())));

        // A second render before `select_lane` lands must NOT dispatch duplicate `auto_select`
        assert_eq!(spatial.reconcile(&state, t0 + Duration::from_secs(1)), None);

        // Next tick: `select_lane` updates `active_lane_address` -> pending clears
        state.active_lane_address = Some("b/lane/lead".into());
        assert_eq!(spatial.reconcile(&state, t0 + Duration::from_secs(1)), None);
        assert!(spatial.pending_focus_repo_on_ready.is_none());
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

        // Resume /repos/b, daemon reaches "running" but lanes remain empty (stalled LanesLoaded)
        spatial.mark_resuming("/repos/b", true, t0);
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

        // Manual selection while pending cancels focus override immediately
        let t1 = t0 + Duration::from_secs(10);
        spatial.mark_resuming("/repos/b", true, t1);
        assert_eq!(spatial.pending_focus_repo_path(), Some("/repos/b"));
        spatial.cancel_pending_focus();
        assert!(spatial.pending_focus_repo_on_ready.is_none());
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

        // Pause /repos/a optimistically, then immediately resume before daemon reports "stopped"
        spatial.mark_pausing("/repos/a", t0);
        spatial.mark_resuming_with_state("/repos/a", true, Some("running"), t0);

        // Stale "running" frame right after resume must NOT clear optimistic_resuming prematurely
        assert_eq!(
            spatial.reconcile(&state, t0 + Duration::from_millis(50)),
            None
        );
        assert!(spatial.optimistic_resuming.contains_key("/repos/a"));

        // Preceding stop lands ("stopping" -> "stopped"): repo must remain in the live list (no snapback)
        state.processes[0].state = Some("stopped".into());
        assert_eq!(
            spatial.reconcile(&state, t0 + Duration::from_millis(200)),
            None
        );
        assert!(spatial.optimistic_resuming.contains_key("/repos/a"));
        let during_stop = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(
            during_stop.live.first().map(|g| g.repo.path.as_str()),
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
    fn brand_from_agent_maps_all_known_agents_and_blank_is_none() {
        let cases = [
            ("claude", BrandAgentIcon::Claude),
            ("hd", BrandAgentIcon::Claude),
            (" Claude ", BrandAgentIcon::Claude),
            ("codex", BrandAgentIcon::Codex),
            ("agy", BrandAgentIcon::Antigravity),
            ("GROK", BrandAgentIcon::Grok),
            ("muse ", BrandAgentIcon::Muse),
            ("opencode", BrandAgentIcon::OpenCode),
            ("VPCode", BrandAgentIcon::VpCode),
            ("  shell", BrandAgentIcon::Shell),
            ("custom-agent", BrandAgentIcon::Unknown),
        ];
        for (agent, expected) in cases {
            assert_eq!(brand_from_agent(agent), Some(expected), "{agent:?}");
            assert_eq!(
                resolve_brand_agent_icon(agent, None),
                Some(expected),
                "{agent:?}"
            );
        }
        assert_eq!(brand_from_agent(""), None);
        assert_eq!(brand_from_agent("   "), None);
        assert_eq!(resolve_brand_agent_icon("", None), None);
    }

    #[test]
    fn brand_from_model_detects_vendor_prefixes_and_ignores_provider_and_case() {
        let cases = [
            ("claude-opus-4-6", Some(BrandAgentIcon::Claude)),
            ("anthropic/claude-sonnet-4", Some(BrandAgentIcon::Claude)),
            ("opus", Some(BrandAgentIcon::Claude)),
            ("Sonnet[1m]", Some(BrandAgentIcon::Claude)),
            ("haiku", Some(BrandAgentIcon::Claude)),
            ("fable", Some(BrandAgentIcon::Claude)),
            ("gemini-3-flash", Some(BrandAgentIcon::Antigravity)),
            ("google/Gemini-4-carbon", Some(BrandAgentIcon::Antigravity)),
            ("gpt-5.4", Some(BrandAgentIcon::Codex)),
            ("openai/gpt-5-codex", Some(BrandAgentIcon::Codex)),
            ("o1-preview", Some(BrandAgentIcon::Codex)),
            ("o3-mini", Some(BrandAgentIcon::Codex)),
            ("o4-mini", Some(BrandAgentIcon::Codex)),
            ("codex-mini-latest", Some(BrandAgentIcon::Codex)),
            ("grok-4", Some(BrandAgentIcon::Grok)),
            ("xai/grok-code-fast", Some(BrandAgentIcon::Grok)),
            ("muse-1", Some(BrandAgentIcon::Muse)),
            ("meta/Llama-4-maverick", Some(BrandAgentIcon::Muse)),
            ("", None),
            ("   ", None),
            ("default", None),
            ("qwen3-coder", None),
            ("gpt5", None),
        ];
        for (model, expected) in cases {
            assert_eq!(brand_from_model(model), expected, "{model:?}");
        }
    }

    #[test]
    fn resolve_brand_agent_icon_prefers_model_vendor_and_falls_back_to_agent() {
        // model のベンダが分かれば agent より優先
        assert_eq!(
            resolve_brand_agent_icon("opencode", Some("anthropic/claude-opus-4-5")),
            Some(BrandAgentIcon::Claude)
        );
        assert_eq!(
            resolve_brand_agent_icon("claude", Some("gpt-5-codex")),
            Some(BrandAgentIcon::Codex)
        );
        assert_eq!(
            resolve_brand_agent_icon("", Some("gemini-3-pro")),
            Some(BrandAgentIcon::Antigravity)
        );
        assert_eq!(
            resolve_brand_agent_icon("custom-agent", Some("grok-4")),
            Some(BrandAgentIcon::Grok)
        );
        // 未設定・不明な model は agent に倒す
        assert_eq!(
            resolve_brand_agent_icon("codex", Some("default")),
            Some(BrandAgentIcon::Codex)
        );
        assert_eq!(
            resolve_brand_agent_icon("shell", Some("qwen3-coder")),
            Some(BrandAgentIcon::Shell)
        );
        assert_eq!(
            resolve_brand_agent_icon("muse", Some("")),
            Some(BrandAgentIcon::Muse)
        );
        // どちらからも決まらなければ None（lane 行はアイコンを出さない）/ Robot（Chat バッジ）
        assert_eq!(resolve_brand_agent_icon(" ", Some("qwen3-coder")), None);
        assert_eq!(
            resolve_brand_agent_icon_or_robot(" ", Some("qwen3-coder")),
            BrandAgentIcon::Unknown
        );
        assert_eq!(
            resolve_brand_agent_icon_or_robot("", None),
            BrandAgentIcon::Unknown
        );
        assert_eq!(
            resolve_brand_agent_icon_or_robot("custom-agent", None),
            BrandAgentIcon::Unknown
        );
        assert_eq!(
            resolve_brand_agent_icon_or_robot("", Some("haiku")),
            BrandAgentIcon::Claude
        );
    }

    #[test]
    fn embedded_brand_masks_are_normalized_opaque_svgs() {
        for icon in BrandAgentIcon::ALL {
            let xml = std::str::from_utf8(icon.mask_svg_bytes())
                .expect("embedded SVG must be valid UTF-8");
            assert!(xml.starts_with("<svg "), "{icon:?} must start with <svg");
            assert!(xml.ends_with("</svg>"), "{icon:?} must end with </svg>");
            assert!(
                xml.contains(BRAND_MASK_FILL),
                "{icon:?} must carry fill=\"#000000\" so the brand fill can replace it"
            );
            assert!(!xml.contains("currentColor"), "{icon:?}");
            assert!(svg_view_box_size(xml).is_some(), "{icon:?} needs a viewBox");
        }
    }

    #[test]
    fn brand_icon_svg_replaces_mask_fill_with_brand_colors() {
        let expect_colors: [(BrandAgentIcon, &[&str]); 9] = [
            (BrandAgentIcon::Claude, &["#D97757"]),
            (
                BrandAgentIcon::Antigravity,
                &["#4285F4", "#34A853", "#FBBC04", "#EA4335"],
            ),
            (BrandAgentIcon::Codex, &["#3941FF", "#7A9DFF", "#B1A7FF"]),
            (BrandAgentIcon::Grok, &["#F4F4F6", "#18181B"]),
            (BrandAgentIcon::Muse, &["#0081FB", "#0064E0"]),
            (BrandAgentIcon::Bokka, &["#71717A"]),
            (BrandAgentIcon::OpenCode, &["#22D3EE"]),
            (BrandAgentIcon::VpCode, &["#34D399"]),
            (BrandAgentIcon::Shell, &["#94A3B8"]),
        ];
        for (icon, colors) in expect_colors {
            let svg = brand_icon_svg(icon).expect("brand icon has a colored SVG");
            assert!(
                !svg.contains(BRAND_MASK_FILL),
                "{icon:?} still has the mask fill"
            );
            for color in colors {
                assert!(svg.contains(color), "{icon:?} must contain {color}");
            }
            let gradient = svg.contains("<linearGradient");
            assert_eq!(
                gradient,
                matches!(
                    icon,
                    BrandAgentIcon::Antigravity | BrandAgentIcon::Codex | BrandAgentIcon::Muse
                ),
                "{icon:?} gradient presence"
            );
            if gradient {
                assert!(
                    svg.contains(&format!("url(#{BRAND_GRADIENT_ID})")),
                    "{icon:?}"
                );
            }
            // 背面のバッジは Grok だけ（白銀を Light テーマでも沈ませない）
            assert_eq!(
                svg.contains("<rect"),
                icon == BrandAgentIcon::Grok,
                "{icon:?}"
            );
        }
        // Unknown はブランド色を持たない（テーマのニュートラル色で Robot を塗る）
        assert_eq!(brand_icon_svg(BrandAgentIcon::Unknown), None);
    }

    #[test]
    fn brand_icons_rasterize_to_64px_pngs_in_brand_color() {
        fn decode(png: &[u8]) -> image::RgbaImage {
            image::load_from_memory_with_format(png, image::ImageFormat::Png)
                .expect("valid PNG")
                .to_rgba8()
        }
        for icon in BrandAgentIcon::ALL {
            let Some(svg) = brand_icon_svg(icon) else {
                continue;
            };
            let png = rasterize_brand_svg(&svg, BRAND_ICON_RASTER_PX)
                .unwrap_or_else(|| panic!("{icon:?} must rasterize"));
            let img = decode(&png);
            assert_eq!(img.dimensions(), (64, 64), "{icon:?}");
            let opaque = img.pixels().filter(|p| p[3] == 255).count();
            assert!(
                opaque > 64,
                "{icon:?} must paint solid pixels (got {opaque})"
            );
        }

        // Claude はテラコッタ #D97757 一色で塗られる
        let claude = decode(
            &rasterize_brand_svg(
                &brand_icon_svg(BrandAgentIcon::Claude).unwrap(),
                BRAND_ICON_RASTER_PX,
            )
            .unwrap(),
        );
        assert!(
            claude
                .pixels()
                .filter(|p| p[3] == 255)
                .all(|p| (p[0], p[1], p[2]) == (0xD9, 0x77, 0x57)),
            "Claude solid pixels must be terracotta"
        );

        // Grok は暗いバッジ（四隅の内側）の上に白銀
        let grok = decode(
            &rasterize_brand_svg(
                &brand_icon_svg(BrandAgentIcon::Grok).unwrap(),
                BRAND_ICON_RASTER_PX,
            )
            .unwrap(),
        );
        let inner = grok.get_pixel(32, 4);
        assert_eq!(inner[3], 255, "badge must be opaque inside");
        assert!(
            inner[0] < 0x40 && inner[1] < 0x40 && inner[2] < 0x40,
            "badge fill must be dark: {inner:?}"
        );
        assert!(
            grok.pixels()
                .any(|p| p[3] == 255 && p[0] > 0xE0 && p[1] > 0xE0 && p[2] > 0xE0),
            "Grok glyph must be silver on the badge"
        );
        // キャッシュは Unknown 以外の全ブランドを持つ
        assert_eq!(BRAND_ICON_IMAGES.len(), BrandAgentIcon::ALL.len() - 1);
        assert!(!BRAND_ICON_IMAGES.contains_key(&BrandAgentIcon::Unknown));
    }

    #[test]
    fn session_entry_model_label_reads_acp_options_then_settings_without_chat() {
        let entry: LaneSessionEntryWire = serde_json::from_value(serde_json::json!({
            "key": 3,
            "agent": "opencode",
            "mode": "gui",
            "settings": {"opencode": {"model": "anthropic/claude-sonnet-4-20250514"}}
        }))
        .unwrap();
        assert_eq!(
            resolve_session_entry_model_label(&entry).as_deref(),
            Some("claude-sonnet-4")
        );
        // Session Tab はこの model でブランドを決める（agent は opencode でも Claude）
        assert_eq!(
            resolve_brand_agent_icon(
                &entry.agent,
                resolve_session_entry_model_label(&entry).as_deref()
            ),
            Some(BrandAgentIcon::Claude)
        );

        let acp: LaneSessionEntryWire = serde_json::from_value(serde_json::json!({
            "key": 1,
            "agent": "agy",
            "mode": "gui",
            "acp_config": {"options": [{"id": "model", "current_value": "google/gemini-3-pro"}]},
            "settings": {"agy": {"model": "gpt-5.4"}}
        }))
        .unwrap();
        assert_eq!(
            resolve_session_entry_model_label(&acp).as_deref(),
            Some("gemini-3-pro")
        );

        let bare: LaneSessionEntryWire = serde_json::from_value(serde_json::json!({
            "key": 2,
            "agent": "shell",
            "mode": "tui"
        }))
        .unwrap();
        assert_eq!(resolve_session_entry_model_label(&bare), None);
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
            ("bokka", "Bokka"),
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

    // mem_1Ci6gTED4r5JnMDivWCFAA: 第 1 段の幹の色・スイープ統一 & Repo 操作バー整理 & Sub-lane `⋯` メニュー削除動線
    #[test]
    fn sub_lane_hides_trash_behind_more_menu_and_lead_never_shows_it() {
        assert_eq!(SUB_LANE_MORE_MENU_ICON, CreoIconName::DotsHorizontal);
        assert_eq!(SUB_LANE_DELETE_MENU_ICON, CreoIconName::Trash);
        // Lead lane には `⋯` メニューも削除動線も一切出ない
        for (menu_open, confirming) in [(false, false), (true, false), (false, true)] {
            let lead_spec = lane_action_bar_spec(false, menu_open, confirming);
            assert!(!lead_spec.show_more_menu_btn);
            assert!(!lead_spec.show_context_menu);
            assert!(!lead_spec.show_confirm_delete);
            assert!(!lead_spec.visible_trash_icon);
        }

        // Sub-lane 通常時（メニュー閉）: `⋯` ボタンのみ控えめに出ており、画面上のゴミ箱アイコンは 0 個
        let sub_rest = lane_action_bar_spec(true, false, false);
        assert!(sub_rest.show_more_menu_btn);
        assert!(!sub_rest.show_context_menu);
        assert!(!sub_rest.show_confirm_delete);
        assert!(!sub_rest.visible_trash_icon);

        // Sub-lane で `⋯` を開いたときだけコンテクストメニュー内に削除項目（Trash アイコン）が現れる
        let sub_open = lane_action_bar_spec(true, true, false);
        assert!(sub_open.show_more_menu_btn);
        assert!(sub_open.show_context_menu);
        assert!(!sub_open.show_confirm_delete);
        assert!(sub_open.visible_trash_icon);

        // メニューから削除を選んだ後は 2 段目の `削除 / 戻す` 安全確認へ遷移し、メニューは閉じる
        let sub_confirm = lane_action_bar_spec(true, false, true);
        assert!(!sub_confirm.show_more_menu_btn);
        assert!(!sub_confirm.show_context_menu);
        assert!(sub_confirm.show_confirm_delete);
        assert!(!sub_confirm.visible_trash_icon);

        // SubLaneMenuState の開閉・2 段確認・クリア遷移
        let mut menu = SubLaneMenuState::default();
        let sub_a = ("/repos/vp".to_string(), "vp/lane/sub-a".to_string());
        let sub_b = ("/repos/vp".to_string(), "vp/lane/sub-b".to_string());
        assert!(!menu.is_menu_open(&sub_a));
        assert!(!menu.is_confirming_delete(&sub_a));

        menu.toggle_menu(sub_a.clone());
        assert!(menu.is_menu_open(&sub_a));
        // 再クリックで閉じる
        menu.toggle_menu(sub_a.clone());
        assert!(!menu.is_menu_open(&sub_a));

        // メニュー内削除クリックでメニューが閉じて安全確認へ遷移
        menu.toggle_menu(sub_a.clone());
        menu.request_delete_from_menu(sub_a.clone());
        assert!(!menu.is_menu_open(&sub_a));
        assert!(menu.is_confirming_delete(&sub_a));

        // 別 sub-lane のメニューを開くと前の確認は解除される
        menu.toggle_menu(sub_b.clone());
        assert!(!menu.is_confirming_delete(&sub_a));
        assert!(menu.is_menu_open(&sub_b));

        // lane 選択 / pause / resume 時の clear で両方 None に戻る
        menu.clear();
        assert!(!menu.is_menu_open(&sub_b));
        assert!(!menu.is_confirming_delete(&sub_b));
    }
}
