//! Lanes sidebar panel — `PINNED · #1–#8` 先頭固定 + `OTHERS`（Primary Atlas / PROCs）+ `PAUSED`:
//! - ① `PINNED · #1–#8`（1 件以上あるとき表示）: 有効なピン留め lane をスロット 1→8 昇順・`1 slot = 1 行` で固定。
//!   ピン済みの lane は下段 `OTHERS` から lane 単位で完全除外（Q1 = 案 A, Q3 = 案 1）
//! - ② `OTHERS`（単一共通スクロール下段）:
//!   - `ATLASES` 昇格層（位置固定・0 件枠非表示）: 複数 Atlas 所属 Repo は Primary（先頭 1 つ）だけに配置し、
//!     副 Atlas はバッジで補足（Q2 = 案 1）
//!   - `PROCs` 主リスト: 未昇格の稼働 Repo（熱対流・ホバー凍結・FLIP グライド）
//! - ③ `PAUSED` 引き出し（既定は閉）: 未昇格の停止中 Repo
//!
//! 全層で「選択中の 1 lane だけが通電して光る」（通電ネオン ON / 消灯ネオン管、[`super::lanes_layers`]）。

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
use super::ambient_path::{AmbientFlowActivity, AmbientTuning};
use super::devices_panel::{PIN_SLOT_COUNT, PinLaneTarget, PinSettings, restore_pin_settings};
pub use super::devices_panel::{first_free_pin_slot, pin_number_of, pin_number_of_target};
use super::editor_host::EditorMetrics;
use super::lanes_layers::{
    CHILD_DOTS_MAX, ChildDotTone, ChildDotsSummary, DOT_SELECTION_RING_OUTSET_PX, FLIP_FRAME,
    FlipTrack, MeasuredRow, NEON_OFF_FILL_ALPHA, NEON_OFF_OUTLINE_ALPHA, NeonState,
    ProcessingSortKey, TailAlpha, VSpan, apply_frozen_order, capped_count_and_overflow,
    child_dot_tone, compute_flip_starts, display_repo_name, dot_ring_stub_drop,
    dot_selection_ring_diameter, lane_neon, lane_order_key, order_processing_repos, pin_monogram,
    reveal_scroll_offset, session_chips, sub_status_tokens, tail_alpha, visible_dots_and_overflow,
};
use super::lanes_tree::{
    BranchFlags, FocusLaneRole, FocusTreeLayout, LANE_ROW_BORDER_PX, LANE_TITLE_LINE_PX,
    LEAD_CONTENT_INDENT_PX, LEAD_DOT_DIAMETER_PX, LEAD_DOT_TITLE_GAP_PX, LEAD_ROW_PAD_LEFT_PX,
    PROJECT_DOT_DIAMETER_PX, PROJECT_DOT_ICON_GAP_PX, PROJECT_HEADER_PAD_X_PX,
    PROJECT_HEADER_ROW_PX, SUB_DOT_DIAMETER_PX, SUB_ROW_PAD_LEFT_PX, SUB_ROW_WRAP_PAD_Y_PX,
    SizedTreeGuide, TREE_L1_TRUNK_X, TREE_L2_TRUNK_X, TreeGuide, TreeGuideStyle, TreeGuideStyles,
    compact_figure_repo_icon_px, compact_ground_repo_icon_px, focus_lane_guides_for_layout,
    focus_row_is_compact_for_keyline, lane_row_dot_center_y, lane_row_pad_y,
    render_sized_tree_gutter, render_tree_stub_overlay, subagent_row_guides,
};
pub use super::midi_navigation::parse_hex_rgba;
use super::repo_icon::{RepoIconCtx, icon_state_from_activity, repo_icon_element};
use super::repo_icon_luau::{IconRhythm, IconState};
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

/// Lanes パネル 3 層の空間状態と、楽観的な `PAUSED <-> PROCESSINGS` 遷移の状態。
pub(crate) struct LanesSpatialState {
    pub(crate) optimistic_resuming: HashMap<String, OptimisticResume>,
    pub(crate) optimistic_pausing: HashMap<String, Instant>,
    pub(crate) pending_focus_repo_on_ready: Option<PendingFocusOnReady>,
    pub(crate) has_initialized_focus: bool,
    pub(crate) last_focus_repo_path: Option<String>,
    /// Selected カードに出す Repo が変わった回数（ツリーカードの reveal transition の世代）。
    pub(crate) focus_spotlight_gen: u64,
    pub(crate) collapsed_focus_trees: HashSet<String>,
    pub(crate) paused_drawer_open: bool,
    pub(crate) paused_drawer_gen: u64,
    pub(crate) paused_scroll: ScrollHandle,
    pub(crate) processings_scroll: ScrollHandle,
    /// `PROCESSINGS` で Selected カードとして開いている Repo を一度でも見たか（初回の検知用）。
    pub(crate) processings_selected_seen: bool,
    /// 前のコマで Selected カードとして開いていた Repo。
    pub(crate) processings_last_selected: Option<String>,
    /// 視界外なら見える位置へ寄せる予約（Selected に切り替わった Repo の path）。
    pub(crate) processings_pending_reveal: Option<String>,
    /// 予約した reveal を試したコマ数（測れないまま居座らないための上限に使う）。
    pub(crate) processings_reveal_attempts: u8,
    /// `PROCESSINGS` の一覧にカーソルが乗っている。
    pub(crate) processings_hovered: bool,
    /// ホバー中に凍結した並び（カーソルが外れるか、ピン / `⏸` 操作で解く）。
    pub(crate) processings_frozen: Option<Vec<String>>,
    /// 前のコマで描いた `PROCESSINGS` の並び（FLIP の旧位置の元）。
    pub(crate) processings_last_order: Vec<String>,
    /// 単一共通スクロール内で `PROCs` の先頭 Repo が始まる子 index（前コマの実測基準）。
    pub(crate) processings_last_base_idx: usize,
    /// 前コマの `ATLASES` ブロック縦寸署名（変化したコマは `PROCs` の FLIP グライドを抑止する）。
    pub(crate) last_atlas_layout_sig: u64,
    /// 前コマの `PINNED · #1–#8` ブロック縦寸署名（変化したコマは `PROCs` の FLIP グライドを抑止する）。
    pub(crate) last_pinned_layout_sig: u64,
    /// 前コマの `PROCs` 各 Repo の実描画行数（順序非依存の path キー。`AllRows` 等で行数が変わったコマのみ FLIP を抑止する）。
    pub(crate) last_procs_row_counts: std::collections::BTreeMap<String, usize>,
    /// 前コマの `ATLASES` 昇格 Repo path → 所属 `AtlasGroup` のスクロール子 index（視界外 reveal 用）。
    pub(crate) last_atlas_item_by_repo: HashMap<String, usize>,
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
            has_initialized_focus: false,
            last_focus_repo_path: None,
            focus_spotlight_gen: 0,
            collapsed_focus_trees: HashSet::new(),
            paused_drawer_open: false,
            paused_drawer_gen: 0,
            paused_scroll: ScrollHandle::new(),
            processings_scroll: ScrollHandle::new(),
            processings_selected_seen: false,
            processings_last_selected: None,
            processings_pending_reveal: None,
            processings_reveal_attempts: 0,
            processings_hovered: false,
            processings_frozen: None,
            processings_last_order: Vec::new(),
            processings_last_base_idx: 1,
            last_atlas_layout_sig: 0,
            last_pinned_layout_sig: 0,
            last_procs_row_counts: std::collections::BTreeMap::new(),
            last_atlas_item_by_repo: HashMap::new(),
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
                return true;
            }
        }
        false
    }

    /// `PAUSED` 引き出しを開閉する（`PROCESSINGS` は常時展開の主リストなので排他は無い）。
    pub(crate) fn toggle_paused_drawer(&mut self) {
        self.paused_drawer_open = !self.paused_drawer_open;
        if self.paused_drawer_open {
            self.paused_drawer_gen = self.paused_drawer_gen.wrapping_add(1).max(1);
        }
    }

    /// Selected カードとして開く Repo を記録し、前のコマから変わっていれば `true`（最初の実 Selected も `true`）。
    /// 変わったコマは Selected カードと畳んだ行の高さが入れ替わるので、FLIP の旧位置（古い高さ）を使わない。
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

    /// [`Self::observe_processings_selected`] に加えて、別の Repo へ切り替わったら視界外 reveal を予約する。
    /// 最初の実 Selected の描画では予約しない（起動直後にスクロール位置を動かさない）。選択が消えたら予約も消す。
    pub(crate) fn observe_processings_selected_and_arm_reveal(
        &mut self,
        selected: Option<&str>,
    ) -> bool {
        let first = !self.processings_selected_seen && selected.is_some();
        let changed = self.observe_processings_selected(selected);
        if changed {
            self.processings_reveal_attempts = 0;
            self.processings_pending_reveal = if first {
                None
            } else {
                selected.map(str::to_string)
            };
        }
        changed
    }

    /// `PROCESSINGS` の一覧へのホバーの出入り。外れたら凍結を解く。
    pub(crate) fn set_processings_hovered(&mut self, hovered: bool) {
        self.processings_hovered = hovered;
        if !hovered {
            self.processings_frozen = None;
        }
    }

    /// ピン / `⏸` の操作をしたら、ホバー中でも最新の並びへ反映する。
    pub(crate) fn refresh_processings_order(&mut self) {
        self.processings_frozen = None;
    }

    /// 描く並びを決める（ホバー中なら凍結した並び）。
    pub(crate) fn resolve_processings_order(&mut self, latest: &[String]) -> Vec<String> {
        if !self.processings_hovered {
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

/// `PROCESSINGS` の 1 Repo ぶん（= 席替えの単位）。lane が無ければ仮置き行 1 本。
/// `rows` は描画で畳んでも全 lane を保持する（並び替えの `needs_you`・ヘッダ集計の入力）。
#[derive(Debug, Clone)]
pub(crate) struct ProcessingRepoGroup {
    pub(crate) repo: RepoPaneState,
    pub(crate) rows: Vec<FlatCurrentLaneRow>,
}

/// `PROCESSINGS` の 1 Repo をどう描くか（calculation の結果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessingGroupView {
    /// 選択中の Repo: 定位置のまま Selected カード（3 段ツリー）として開く。
    Selected,
    /// 非選択の Repo: `rows[idx]`（root 行、または単一残存行）1 本だけ。配下はグルーピングドットで示す。
    RootOnly(usize),
    /// 非選択の Repo で root（`lead`）がピン留め除外され複数の sub-lane が残っている: 全行を表示する。
    AllRows,
}

/// `PROCESSINGS` の 1 Repo の描き方を決める（calculation）。非選択の 1 行は root（`lead`）行。
/// ピン順で sub-lane が先に並んでいても root を選び、root が無ければ 1 件だけなら先頭行、
/// 複数残っているなら（`lead` がピン留め除外された状態）取りこぼさないよう全行を表示する。
#[must_use]
pub(crate) fn processings_group_view(
    group: &ProcessingRepoGroup,
    selected_repo_path: Option<&str>,
) -> ProcessingGroupView {
    if selected_repo_path == Some(group.repo.path.as_str()) {
        return ProcessingGroupView::Selected;
    }
    if let Some(root_idx) = group
        .rows
        .iter()
        .position(|r| r.lane.as_ref().is_none_or(|l| !is_sub_lane(l)))
    {
        return ProcessingGroupView::RootOnly(root_idx);
    }
    if group.rows.len() > 1 {
        ProcessingGroupView::AllRows
    } else {
        ProcessingGroupView::RootOnly(0)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LanesPartition {
    /// Selected カードとして開く Repo（Center に開いている lane の Repo）のツリー。
    pub(crate) focus: Option<FocusRepoView>,
    /// 全稼働 Repo（選択中の Repo も定位置に残す）。`ordered_repos` の順。
    pub(crate) processing: Vec<ProcessingRepoGroup>,
    pub(crate) paused_repos: Vec<RepoPaneState>,
}

impl LanesPartition {
    /// Selected カードとして開く Repo のツリー。
    pub(crate) fn focus(&self) -> Option<&FocusRepoView> {
        self.focus.as_ref()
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

/// 登録 Repo と lane を 3 層モデル（`#1..#8` / PROCESSINGS / PAUSED）へ決定論的に投影する（calculation）:
/// 1. `focus`: Selected カードのツリー（`lead` root + 派生 `sub-lane`）
/// 2. `processing`: 全稼働 Repo（`focus` の Repo も含む）を `ordered_repos` の順で。並べ替えは
///    [`order_processing_groups`] が行う
/// 3. `paused_repos`: 停止中 / 楽観的に停止中の Repo
///
/// Selected カードに出す Repo の決め方: `pending_focus_repo_path` → `!devices_active` のときの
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
            focus: None,
            processing: Vec::new(),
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

    let lanes_of = |repo: &RepoPaneState| -> &[LaneInfo] {
        state
            .lanes_by_repo
            .get(&repo.path)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    };

    let focus = current_repos.get(focus_idx).map(|repo| {
        let origin = state.origin_by_repo.get(&repo.path).map(String::as_str);
        let (root_ref, sub_refs) = split_focus_repo_lanes(lanes_of(repo), origin);
        FocusRepoView {
            repo: (*repo).clone(),
            root_lane: root_ref.cloned(),
            sub_lanes: sub_refs.into_iter().cloned().collect(),
            is_resuming: spatial.optimistic_resuming.contains_key(&repo.path),
        }
    });

    let processing = current_repos
        .into_iter()
        .map(|repo| {
            let is_resuming = spatial.optimistic_resuming.contains_key(&repo.path);
            let lanes = lanes_of(repo);
            let rows = if lanes.is_empty() {
                vec![FlatCurrentLaneRow {
                    repo: repo.clone(),
                    lane: None,
                    is_resuming,
                }]
            } else {
                let mut sorted_lanes = lanes.to_vec();
                sorted_lanes.sort_by_key(|l| (is_sub_lane(l), l.address.name.clone()));
                sorted_lanes
                    .into_iter()
                    .map(|lane| FlatCurrentLaneRow {
                        repo: repo.clone(),
                        lane: Some(lane),
                        is_resuming,
                    })
                    .collect()
            };
            ProcessingRepoGroup {
                repo: repo.clone(),
                rows,
            }
        })
        .collect();

    LanesPartition {
        focus,
        processing,
        paused_repos,
    }
}

/// `PROCESSINGS` の並べ替えに要る外部の入力（data）。
pub(crate) struct ProcessingOrderInputs<'a> {
    pub(crate) state: &'a SidebarState,
    pub(crate) wire_unread_counts: &'a HashMap<String, usize>,
    pub(crate) warmth:
        &'a std::collections::BTreeMap<String, crate::session_state::RepoWarmthEntry>,
    pub(crate) now_ms: u64,
}

/// Repo が持つピンの最小番号（`1..=8`）。テスト互換ヘルパー。
#[cfg(test)]
pub(crate) fn min_pin_slot_of_repo(pins: &PinSettings, repo_path: &str) -> Option<usize> {
    pins.slots
        .iter()
        .take(PIN_SLOT_COUNT)
        .position(|slot| slot.as_ref().is_some_and(|t| t.path == repo_path))
        .map(|idx| idx + 1)
}

/// ピンスロット番号（`1..=8`）の色 hex（未設定なら既定ブルー）。
#[must_use]
pub(crate) fn pin_slot_hex(pins: &PinSettings, slot_1_based: usize) -> &str {
    slot_1_based
        .checked_sub(1)
        .and_then(|idx| pins.colors.get(idx))
        .map(String::as_str)
        .unwrap_or("#3b82f6")
}

/// `PINNED · #1–#8` セクションの 1 行（スロット 1→8 昇順、`1 slot = 1 行`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PinnedLaneEntry {
    pub(crate) slot: usize,
    pub(crate) repo_path: String,
    pub(crate) lane_key: String,
}

/// `pins.slots` から有効（稼働中 Repo に実在し、World lane ではない）なピン済み lane を
/// スロット `1..=8` 昇順・同一 `(repo_path, lane_key)` は先頭スロットのみ採用で集める（純粋関数）。
#[must_use]
pub(crate) fn collect_pinned_lane_entries(
    state: &SidebarState,
    pins: &PinSettings,
    running_repo_paths: &HashSet<&str>,
) -> Vec<PinnedLaneEntry> {
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut entries: Vec<PinnedLaneEntry> = Vec::new();
    for (idx, slot_opt) in pins.slots.iter().take(PIN_SLOT_COUNT).enumerate() {
        let Some(target) = slot_opt.as_ref() else {
            continue;
        };
        if super::world_center::is_world_lane_in(state, &target.path, &target.address) {
            continue;
        }
        if !running_repo_paths.contains(target.path.as_str()) {
            continue;
        }
        let lane_exists = state
            .lanes_by_repo
            .get(&target.path)
            .is_some_and(|lanes| lanes.iter().any(|l| l.address.key() == target.address));
        if !lane_exists {
            continue;
        }
        let pair = (target.path.clone(), target.address.clone());
        if !seen.insert(pair.clone()) {
            continue;
        }
        entries.push(PinnedLaneEntry {
            slot: idx + 1,
            repo_path: pair.0,
            lane_key: pair.1,
        });
    }
    entries
}

/// `collect_pinned_lane_entries` の結果から重複除外用の `(repo_path, lane_key)` 集合を作る。
#[must_use]
pub(crate) fn pinned_lane_key_set(entries: &[PinnedLaneEntry]) -> HashSet<(String, String)> {
    entries
        .iter()
        .map(|e| (e.repo_path.clone(), e.lane_key.clone()))
        .collect()
}

/// `#1–#8` にピン留めされた `(repo_path, lane_key)` を下段 `OTHERS` の `processing` / `focus` から
/// lane 単位で除外する（Q1 = 案 A, Q3 = 案 1）。全 lane が除外された Repo は `processing` から外れる。
/// `active_lane_address` がピン留め済みであっても、未ピンの sibling lane（または元々 lane が 0 件）が
/// 残っていれば `focus` は維持する（通電ハイライトは `active_lane_address == addr` 基準のため二重点灯しない）。
#[must_use]
pub(crate) fn filter_pinned_from_partition(
    mut partition: LanesPartition,
    pinned: &HashSet<(String, String)>,
) -> LanesPartition {
    if pinned.is_empty() {
        return partition;
    }
    partition.processing = partition
        .processing
        .into_iter()
        .filter_map(|mut group| {
            let repo_path = group.repo.path.clone();
            group.rows.retain(|row| {
                row.lane
                    .as_ref()
                    .is_none_or(|lane| !pinned.contains(&(repo_path.clone(), lane.address.key())))
            });
            (!group.rows.is_empty()).then_some(group)
        })
        .collect();

    if let Some(mut focus) = partition.focus.take() {
        let repo_path = focus.repo.path.clone();
        let had_lanes = focus.root_lane.is_some() || !focus.sub_lanes.is_empty();
        if focus
            .root_lane
            .as_ref()
            .is_some_and(|l| pinned.contains(&(repo_path.clone(), l.address.key())))
        {
            focus.root_lane = None;
        }
        focus
            .sub_lanes
            .retain(|l| !pinned.contains(&(repo_path.clone(), l.address.key())));
        if !had_lanes || focus.root_lane.is_some() || !focus.sub_lanes.is_empty() {
            partition.focus = Some(focus);
        }
    }
    partition
}

/// `PROCESSINGS`（`OTHERS`）の未ピン sub-lane ドット色だけを集計する（Q1 = 案 A / M-4）。
fn unpinned_sub_lane_dot_tones(
    repo_path: &str,
    lanes: &[LaneInfo],
    pinned: &HashSet<(String, String)>,
    state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
) -> Vec<ChildDotTone> {
    let filtered = lanes
        .iter()
        .filter(|l| !pinned.contains(&(repo_path.to_string(), l.address.key())));
    sub_lane_dot_tones(filtered, state, wire_unread_counts)
}

/// `PINNED · #1–#8` セクションの縦寸署名（`(slot, lane_key, has_line2)` やインライン `+ Sub` フォーム開閉が変われば FLIP を 1 コマ抑止）。
#[must_use]
pub(crate) fn pinned_layout_signature(
    entries: &[PinnedLaneEntry],
    state: &SidebarState,
    atlas_memberships: &HashMap<String, super::lanes_atlases::RepoAtlasMembership>,
    inline_add_sub_repo: Option<&str>,
) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    entries.len().hash(&mut hasher);
    inline_add_sub_repo.hash(&mut hasher);
    for e in entries {
        e.slot.hash(&mut hasher);
        e.repo_path.hash(&mut hasher);
        e.lane_key.hash(&mut hasher);
        let has_branch = state
            .lanes_by_repo
            .get(&e.repo_path)
            .and_then(|ls| ls.iter().find(|l| l.address.key() == e.lane_key))
            .is_some_and(|l| lane_branch_trimmed(l).is_some());
        let has_atlas = atlas_memberships.contains_key(&e.repo_path);
        (has_branch || has_atlas).hash(&mut hasher);
    }
    hasher.finish()
}

/// `PROCs` の各 Repo の実描画行数（順序非依存の `BTreeMap`）。
/// `AllRows` のときだけ `rows.len()`、それ以外は `1` 行として扱うため、並び替えだけでは変化しない。
#[must_use]
pub(crate) fn procs_rendered_row_counts(
    groups: &[ProcessingRepoGroup],
    selected_repo_path: Option<&str>,
) -> std::collections::BTreeMap<String, usize> {
    groups
        .iter()
        .map(|g| {
            let count = match processings_group_view(g, selected_repo_path) {
                ProcessingGroupView::AllRows => g.rows.len(),
                ProcessingGroupView::Selected | ProcessingGroupView::RootOnly(_) => 1,
            };
            (g.repo.path.clone(), count)
        })
        .collect()
}

/// `OTHERS` の `PROCESSINGS` Repo とその中の lane を並べ替えた、最新の並び（calculation）。
/// Q1 = 案 A によりピン済み lane は上段 `PINNED` へ抜けるため、生 `pins` に依存せず
/// Repo: `needs_you` → 熱対流（[`order_processing_repos`]）、lane: `lead` → `sub-lane`（名前順）で並べる。
pub(crate) fn order_processing_groups(
    groups: Vec<ProcessingRepoGroup>,
    inputs: &ProcessingOrderInputs<'_>,
) -> Vec<ProcessingRepoGroup> {
    let keys: Vec<ProcessingSortKey> = groups
        .iter()
        .map(|g| ProcessingSortKey {
            path: g.repo.path.clone(),
            min_pin_slot: None,
            needs_you: g.rows.iter().any(|r| {
                r.lane
                    .as_ref()
                    .is_some_and(|l| is_lane_needs_you(inputs.state, inputs.wire_unread_counts, l))
            }),
            warmth: inputs
                .warmth
                .get(&g.repo.path)
                .map_or(0.0, |w| w.warmth_at(inputs.now_ms)),
        })
        .collect();
    let order = order_processing_repos(&keys);
    let mut by_path: HashMap<String, ProcessingRepoGroup> = groups
        .into_iter()
        .map(|g| (g.repo.path.clone(), g))
        .collect();
    order
        .into_iter()
        .filter_map(|path| by_path.remove(&path))
        .map(|mut g| {
            g.rows.sort_by_key(|r| match r.lane.as_ref() {
                Some(l) => lane_order_key(None, is_sub_lane(l), &l.address.name),
                None => (u8::MAX, 0, String::new()),
            });
            g
        })
        .collect()
}

/// 非選択のフラット行の見出し（図 = `primary`、地 = `secondary`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlatRowLabels {
    pub(crate) primary: String,
    pub(crate) secondary: String,
}

/// フラット行の見出しを決める。root（`lead`）行は Repo の表示名を主役にし、`lead`（session 名が
/// あればそれ）は地トーンで横に添える（どの Repo の行も `lead` から始まって見分けがつかない、を避ける）。
/// sub-lane 行は session 名（無ければ sub-lane 名）が主役で、Repo の表示名を地に添える。
///
/// `repo_display` は表示名（`.vp.kdl` の `name`、無ければ [`display_repo_name`]。[`super::repo_icon::RepoBadge::display_name`]）。
#[must_use]
pub(crate) fn flat_row_labels(
    repo_display: String,
    lane: &LaneInfo,
    custom_title: Option<&str>,
) -> FlatRowLabels {
    let lane_label = custom_title.unwrap_or(&lane.address.name).to_string();
    if is_sub_lane(lane) {
        FlatRowLabels {
            primary: lane_label,
            secondary: repo_display,
        }
    } else {
        FlatRowLabels {
            primary: repo_display,
            secondary: lane_label,
        }
    }
}

/// `repo_path` が Selected カードの Repo か、active lane を持つ Repo なら `true`。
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
        .focus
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

/// Repo ヘッダー（2 段目操作バー）に並べる操作ボタンの種別（calculation の正本）。
/// `↻`（リロード）と `🗑`（Repo 削除）は出さず、`Actions` 遷移・Sub-lane 追加・一時停止の 3 つのみに絞る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusRepoHeaderAction {
    OpenActions,
    AddSubLane,
    PauseRepo,
}

impl FocusRepoHeaderAction {
    /// 各ボタンに使う Phosphor 単色ベクターアイコン。`OpenActions` は L-Rail の `NavSection::Actions` と単一正本を共有する。
    #[must_use]
    pub(crate) fn icon(self) -> CreoIconName {
        match self {
            Self::OpenActions => super::lrail::section_icon(super::NavSection::Actions),
            Self::AddSubLane => CreoIconName::Plus,
            Self::PauseRepo => CreoIconName::Pause,
        }
    }
}

/// Sub-lane の三点リーダボタン（`⋯`）に使う Phosphor 単色ベクターアイコン。
pub(crate) const SUB_LANE_MORE_MENU_ICON: CreoIconName = CreoIconName::DotsHorizontal;
/// Sub-lane のコンテクストメニュー内削除項目に使う Phosphor 単色ベクターアイコン。
pub(crate) const SUB_LANE_DELETE_MENU_ICON: CreoIconName = CreoIconName::Trash;

/// PAUSED 引き出しおよび `ATLASES` 内停止中 Repo 行の右端に並べる操作ボタンの種別（`🗑` 無し）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PausedRepoRowAction {
    AtlasMenu,
    ResumeBackground,
}

impl PausedRepoRowAction {
    #[must_use]
    pub(crate) const fn icon(self) -> CreoIconName {
        match self {
            Self::AtlasMenu => super::lanes_atlases::ATLAS_MORE_MENU_ICON,
            Self::ResumeBackground => CreoIconName::Play,
        }
    }
}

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

/// Selected カード 2 段目ヘッダーのアクション一覧（calculation）。
/// `ATLASES` 内（`in_atlas == true`）ではグループ見出しに `Actions` があるため重複を省き、`+` と `⏸` の 2 ボタンに絞る。
#[must_use]
pub(crate) fn focus_repo_header_actions_for(in_atlas: bool) -> &'static [FocusRepoHeaderAction] {
    if in_atlas {
        &[
            FocusRepoHeaderAction::AddSubLane,
            FocusRepoHeaderAction::PauseRepo,
        ]
    } else {
        &[
            FocusRepoHeaderAction::OpenActions,
            FocusRepoHeaderAction::AddSubLane,
            FocusRepoHeaderAction::PauseRepo,
        ]
    }
}

#[cfg(test)]
#[must_use]
pub(crate) fn focus_repo_header_actions() -> &'static [FocusRepoHeaderAction] {
    focus_repo_header_actions_for(false)
}

#[must_use]
pub(crate) fn paused_repo_row_actions() -> &'static [PausedRepoRowAction] {
    &[
        PausedRepoRowAction::AtlasMenu,
        PausedRepoRowAction::ResumeBackground,
    ]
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

/// 第 1 段の幹（Project `●` → インラインフォーム → Lead `╰─ ◎`）の `BranchFlags`。
/// Lead が存在するときは Lead 専用の接続線として Lead の状態を共有し、孤児 Sub-lane のみのときだけ地トーンに倒す。
#[must_use]
pub(crate) fn focus_level1_trunk_flags(
    focus: &FocusRepoView,
    state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
) -> BranchFlags {
    let Some(lead) = focus.root_lane.as_ref() else {
        return BranchFlags::default();
    };
    let active_addr = if state.devices_active {
        None
    } else {
        state.active_lane_address.as_deref()
    };
    let addr = lead.address.key();
    BranchFlags {
        is_active: active_addr == Some(addr.as_str()),
        is_working: is_lane_working(lead),
        is_needs_you: is_lane_needs_you(state, wire_unread_counts, lead),
    }
}

pub(crate) struct LanesPanelState {
    pub(crate) add_sub_repo: Option<String>,
    pub(crate) add_sub_slug: Entity<CreoInput>,
    pub(crate) add_sub_branch: Entity<CreoInput>,
    pub(crate) add_sub_agent: String,
    pub(crate) add_sub_pending: bool,
    pub(crate) add_sub_error: Option<String>,
    pub(crate) sub_menu: SubLaneMenuState,
    pub(crate) atlases: super::lanes_atlases::AtlasesViewState,
    pub(crate) atlas_capture_input: Entity<CreoInput>,
    pub(crate) atlas_actions_scroll: ScrollHandle,
    pub(crate) open_wire_lane: Option<(String, String)>,
    /// `open_wire_lane` を開いた区画（[`RowScope::scope`]）。同じ lane が複数の Atlas 枠に出ても、開いた枠にだけ出す。
    pub(crate) open_wire_scope: Option<String>,
    /// Wire broker addresses (`agent@<repo>/<lane>`) are globally keyed by `address`.
    pub(crate) wire_loading: HashSet<String>,
    pub(crate) wire_histories: HashMap<String, WireInboxSnapshot>,
    pub(crate) wire_expanded_msgs: HashSet<String>,
    pub(crate) open_links_lane: Option<(String, String)>,
    /// `open_links_lane` を開いた区画（[`RowScope::scope`]）。
    pub(crate) open_links_scope: Option<String>,
    pub(crate) local_urls_by_lane: HashMap<(String, String), Vec<LocalUrlEntryView>>,
    pub(crate) local_url_probes: HashMap<(String, String, String), LocalUrlProbeView>,
    pub(crate) local_url_errors: HashMap<(String, String), String>,
    pub(crate) local_url_loading: HashSet<(String, String)>,
    local_url_load_gen: HashMap<(String, String), u64>,
    pending_local_url_reqs: HashMap<String, LocalUrlReqMeta>,
    next_local_url_req: u64,
    pub(crate) spatial: RefCell<LanesSpatialState>,
    /// Atlas グループごとに手動展開している Sub レポ折りたたみ枠（グループ鍵の集合）。
    pub(crate) expanded_sub_repo_groups: HashSet<String>,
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
        let weak_atlas_cap = cx.weak_entity();
        let atlas_capture_input = cx.new(|cx| {
            CreoInput::new("この Atlas に Action を追加…", cx).on_submit(
                move |_text, window, cx| {
                    let weak = weak_atlas_cap.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |shell, cx| {
                            super::lanes_atlases::submit_atlas_inline_capture(shell, window, cx);
                        });
                    });
                },
            )
        });
        Self {
            add_sub_repo: None,
            add_sub_slug,
            add_sub_branch,
            add_sub_agent: String::new(),
            add_sub_pending: false,
            add_sub_error: None,
            sub_menu: SubLaneMenuState::default(),
            atlases: super::lanes_atlases::AtlasesViewState::default(),
            atlas_capture_input,
            atlas_actions_scroll: ScrollHandle::new(),
            open_wire_lane: None,
            open_wire_scope: None,
            wire_loading: HashSet::new(),
            wire_histories: HashMap::new(),
            wire_expanded_msgs: HashSet::new(),
            open_links_lane: None,
            open_links_scope: None,
            local_urls_by_lane: HashMap::new(),
            local_url_probes: HashMap::new(),
            local_url_errors: HashMap::new(),
            local_url_loading: HashSet::new(),
            local_url_load_gen: HashMap::new(),
            pending_local_url_reqs: HashMap::new(),
            next_local_url_req: 1,
            spatial: RefCell::new(LanesSpatialState::new()),
            expanded_sub_repo_groups: HashSet::new(),
        }
    }

    pub(crate) fn toggle_sub_repo_group(&mut self, key: &str) {
        if !self.expanded_sub_repo_groups.remove(key) {
            self.expanded_sub_repo_groups.insert(key.to_string());
        }
    }

    #[must_use]
    pub(crate) fn is_sub_repo_group_expanded(&self, key: &str) -> bool {
        self.expanded_sub_repo_groups.contains(key)
    }

    pub(crate) fn clear_confirmations(&mut self) {
        self.sub_menu.clear();
        self.atlases.menu_repo = None;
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
/// 控えめなサイズで置く。`alpha` は行の地の不透明度（`neon.meta_alpha()` / `alpha.body`）。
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

/// ブランドアイコンを描く。`opacity` には行の消灯（`alpha.body`）などをそのまま渡す（画像だけが明るく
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

/// 地の明度を掛けた区切りの `·`。
fn dim_separator(theme: &creo_ui_gpui::CreoTheme, alpha: TailAlpha) -> gpui::Div {
    ground_separator(theme).opacity(0.65 * alpha.body)
}

/// 地ワンライナーの尾（状態語 + Board 未読）。どちらも `flex_shrink_0` で見切れない。
fn lane_status_tail(
    line: &LaneStatusLine,
    alpha: TailAlpha,
    theme: &creo_ui_gpui::CreoTheme,
) -> Vec<AnyElement> {
    let mut out = vec![
        div()
            .flex_shrink_0()
            .text_size(logical_px(STATUS_LINE_TEXT_PX))
            .line_height(logical_px(STATUS_LINE_HEIGHT_PX))
            .text_color(status_tone_color(line.status.tone, theme).alpha(alpha.word))
            .child(SharedString::from(line.status.text))
            .into_any_element(),
    ];
    if let Some(n) = line.board_unread {
        out.push(dim_separator(theme, alpha).into_any_element());
        out.push(
            div()
                .flex_shrink_0()
                .opacity(alpha.body)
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
/// `lead_compass_px` を渡すと、行の先頭に root（Lead）lane の地側 `Compass` を置く。
fn render_lane_status_line_row(
    line: &LaneStatusLine,
    indent_px: f32,
    lead_compass_px: Option<f32>,
    alpha: TailAlpha,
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
    if let Some(px) = lead_compass_px {
        row = row.child(render_lead_compass(px, alpha.body, theme));
    }
    if let Some(now) = line.now.as_ref() {
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(11.0))
                .line_height(logical_px(STATUS_LINE_HEIGHT_PX))
                .text_color(to_rgba(theme.text_secondary))
                .opacity(alpha.body)
                .truncate()
                .child(SharedString::from(now.clone())),
        );
    }
    row.children(lane_status_tail(line, alpha, theme))
        .into_any_element()
}

#[derive(Debug, Clone, Copy)]
struct GroundMetaStyle {
    indent_px: f32,
    agent_icon_px: f32,
    branch_icon_px: f32,
    include_git_counters: bool,
    /// root（Lead）lane の地側 `Compass` を行の先頭（Agent アイコンの手前）に置くときのサイズ。
    lead_compass_px: Option<f32>,
}

/// 席の属性（agent · model · ⑂ branch）の地メタ行。`status` を渡すと（非選択の Flat 行）、
/// 同じ 1 行の後ろに `· now · 状態語 · ▣n` を凝縮する。model と branch は上限幅つきで縮み、
/// now が残りを埋めて切り詰められる。状態語と Board 未読は縮まないので見切れない。
fn render_lane_ground_meta_row(
    lane: &LaneInfo,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
    style: GroundMetaStyle,
    status: Option<&LaneStatusLine>,
    alpha: TailAlpha,
    theme: &creo_ui_gpui::CreoTheme,
) -> Option<AnyElement> {
    let (agent, _entry) = resolve_lane_representative_session(lane);
    let model_label = resolve_lane_model_label(lane, chat_models);
    // モデル名優先のブランド色アイコン。消灯・非選択行の `alpha.body` は画像の opacity に直接掛け、
    // 画像だけが明るく浮かないようにする（外側の箱では二重に掛けない）
    let agent_icon = render_lane_agent_icon(
        agent.unwrap_or(""),
        model_label.as_deref(),
        style.agent_icon_px,
        to_hsla(theme.text_tertiary),
        alpha.body,
    );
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
    if let Some(px) = style.lead_compass_px {
        row = row.child(render_lead_compass(px, alpha.body, theme));
    }

    if let Some(icon_el) = agent_icon {
        let mut icon_box = div().flex_shrink_0().flex().items_center().child(icon_el);
        if model_label.is_none() && has_git {
            icon_box = icon_box.mr(logical_px(2.0));
        }
        row = row.child(icon_box);
    }

    if let Some(model) = model_label {
        let mut model_el = div()
            .min_w_0()
            .text_size(logical_px(10.0))
            .line_height(logical_px(13.0))
            .text_color(to_rgba(theme.text_tertiary))
            .opacity(alpha.body)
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
                    .opacity(0.65 * alpha.body)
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
                .opacity(alpha.body)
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
            row = row.child(dim_separator(theme, alpha));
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
                        .opacity(alpha.body)
                        .truncate()
                        .child(SharedString::from(now.clone())),
                )
                .child(dim_separator(theme, alpha));
        }
        row = row.children(lane_status_tail(line, alpha, theme));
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
    let now = now.filter(|s| !s.trim().is_empty()).filter(|_| {
        !compact
            || status.text == "working"
            || super::activity::Activity::reported(status.text).is_some()
    });
    LaneStatusLine {
        now,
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

/// lane のインラインパネル（wire inbox / local URLs）がこの区画で開いているか（calculation）。
/// 同じ lane が複数の Atlas 枠に出ても、開いた区画（`open_scope`）にだけ出す。区画の記録が無ければ従来通りどこでも。
#[must_use]
pub(crate) fn inline_lane_panel_open_here(
    open: Option<&(String, String)>,
    open_scope: Option<&str>,
    key: &(String, String),
    here: &str,
) -> bool {
    open == Some(key) && open_scope.is_none_or(|s| s == here)
}

/// インラインパネルのトグル後の状態（calculation）。同じ区画で開いていれば閉じ、別の区画で開いていればそちらへ移す。
/// 戻り値の 3 つ目は「開いた（中身を取りに行く）」か。
#[must_use]
pub(crate) fn toggled_inline_lane_panel(
    open: Option<&(String, String)>,
    open_scope: Option<&str>,
    key: (String, String),
    here: &str,
) -> (Option<(String, String)>, Option<String>, bool) {
    if inline_lane_panel_open_here(open, open_scope, &key, here) {
        (None, None, false)
    } else {
        (Some(key), Some(here.to_string()), true)
    }
}

fn toggle_wire_inbox(
    shell: &mut VpShell,
    scope: &str,
    repo_path: String,
    address: String,
    cx: &mut Context<VpShell>,
) {
    let (open, open_scope, opened) = toggled_inline_lane_panel(
        shell.lanes_panel.open_wire_lane.as_ref(),
        shell.lanes_panel.open_wire_scope.as_deref(),
        (repo_path.clone(), address.clone()),
        scope,
    );
    shell.lanes_panel.open_wire_lane = open;
    shell.lanes_panel.open_wire_scope = open_scope;
    if !opened {
        cx.notify();
        return;
    }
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
    scope: &str,
    repo_path: String,
    address: String,
    cx: &mut Context<VpShell>,
) {
    let (open, open_scope, opened) = toggled_inline_lane_panel(
        shell.lanes_panel.open_links_lane.as_ref(),
        shell.lanes_panel.open_links_scope.as_deref(),
        (repo_path.clone(), address.clone()),
        scope,
    );
    shell.lanes_panel.open_links_lane = open;
    shell.lanes_panel.open_links_scope = open_scope;
    if !opened {
        cx.notify();
        return;
    }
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
    // PAUSED からの起床は熱イベント（PROCESSINGS の熱対流の並びに効く）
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
    // PAUSED からの起床は熱イベント（PROCESSINGS の熱対流の並びに効く）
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

/// アクティブ Repo のツリーカードの、右端・下端の内側余白。
const FOCUS_CARD_PAD_END_PX: f32 = 6.0;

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
            let pin_hex = pin_slot_hex(pins, num);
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
                        shell
                            .lanes_panel
                            .spatial
                            .borrow_mut()
                            .refresh_processings_order();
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
                shell
                    .lanes_panel
                    .spatial
                    .borrow_mut()
                    .refresh_processings_order();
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

/// sub-lane 行の内側で、`PresenceDot` 中心の X（行の枠線 + 左 padding + dot の半径）。
const SUB_ROW_DOT_X: f32 = LANE_ROW_BORDER_PX + SUB_ROW_PAD_LEFT_PX + SUB_DOT_DIAMETER_PX * 0.5;
/// Subagent 子枝の行の上端から、見出し行の縦中央までの高さ（枝を折る位置）。
const SUBAGENT_ROW_PAD_Y_PX: f32 = 2.0;
const SUBAGENT_TITLE_LINE_PX: f32 = 14.0;
const SUBAGENT_ROW_CENTER_Y: f32 = SUBAGENT_ROW_PAD_Y_PX + SUBAGENT_TITLE_LINE_PX * 0.5;

/// 通電ネオン ON / 消灯ネオン管の、行の面・枠・タイトル色（data）。
#[derive(Debug, Clone, Copy)]
struct NeonRowStyle {
    neon: NeonState,
    bg: gpui::Rgba,
    border: gpui::Rgba,
    title: gpui::Rgba,
    preheat_bg: gpui::Rgba,
    preheat_border: gpui::Rgba,
}

impl NeonRowStyle {
    fn new(neon: NeonState, theme: &creo_ui_gpui::CreoTheme) -> Self {
        // 選択中は緑の面・全周の緑枠・緑ティント文字を使わず、無彩色の暗面 + 純白タイトルにする。
        // 緑は Status Dot の外周リング（[`render_lane_presence_dot`]）1 本だけに絞る（最小面積の選択表現）。
        let (bg, border, title) = if neon.is_on() {
            (
                to_rgba(theme.surface_bg_emphasis),
                to_rgba(theme.surface_border),
                to_rgba(theme.text_primary),
            )
        } else {
            (
                to_rgba(theme.surface_bg_subtle).alpha(NEON_OFF_FILL_ALPHA),
                to_rgba(theme.surface_border_subtle).alpha(NEON_OFF_OUTLINE_ALPHA),
                to_rgba(theme.text_secondary).alpha(neon.title_alpha()),
            )
        };
        Self {
            neon,
            bg,
            border,
            title,
            preheat_bg: to_rgba(theme.surface_bg_emphasis).alpha(NEON_PREHEAT_BG_ALPHA),
            preheat_border: to_rgba(theme.surface_border).alpha(NEON_PREHEAT_BORDER_ALPHA),
        }
    }

    /// ホバー: 消灯中のガラス管だけ半段ふわっと予熱する（通電中はそのまま）。
    fn hover(self, s: gpui::StyleRefinement) -> gpui::StyleRefinement {
        if self.neon.is_on() {
            s
        } else {
            s.bg(self.preheat_bg).border_color(self.preheat_border)
        }
    }
}

/// 非選択ホバー予熱の面の不透明度（選択中の暗面 1.0 と半段差をつける）。
const NEON_PREHEAT_BG_ALPHA: f32 = 0.65;
/// 非選択ホバー予熱の枠の不透明度。
const NEON_PREHEAT_BORDER_ALPHA: f32 = 0.75;

/// lane の `PresenceDot`。通電中だけ外周に `brand_primary` のリング（`◉`）を重ねる。
/// 外側の箱は dot の直径のままで、選択の有無でレイアウト（幅・高さ・中心）は動かない。
/// リングは箱の外へ張り出すので、祖先の `overflow_hidden` には [`with_dot_ring_clearance`] を掛ける。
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

/// `overflow_hidden` の箱の左縁に dot が接しているとき、外周リングの張り出しぶんだけ箱を左へ広げる
/// （負の margin と同じ量の padding で、中身の位置は 1px も動かさない）。
/// 幅は `flex_1` か親の stretch に任せること。`w_full` と併用すると右端が張り出しぶん縮む。
fn with_dot_ring_clearance(el: gpui::Div) -> gpui::Div {
    el.ml(logical_px(-DOT_SELECTION_RING_OUTSET_PX))
        .pl(logical_px(DOT_SELECTION_RING_OUTSET_PX))
}

/// `SubStatusWire` の地トークン列（`Tier B · ~3 · ↑2 · ↓1 · merged`）。
fn render_ground_tokens_row(
    tokens_list: &[String],
    indent_px: f32,
    neon: NeonState,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    let mut row = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .pl(logical_px(indent_px))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .opacity(neon.meta_alpha());
    for (idx, token) in tokens_list.iter().enumerate() {
        if idx > 0 {
            row = row.child(ground_separator(theme));
        }
        let color = if token == "merged" {
            to_rgba(theme.semantic_success)
        } else {
            to_rgba(theme.text_tertiary)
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

/// 複数セッションのチップ列。通常クリックは solo、`⌘+クリック` は並列トグル
/// （layout の状態は `VpShell::click_session_tab` に任せる）。
#[allow(clippy::too_many_arguments)]
fn render_session_chips_row(
    chips: &[super::lanes_layers::SessionChip],
    lane_uid: &str,
    repo_path: &str,
    addr: &str,
    lane_is_active: bool,
    neon: NeonState,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let mut row = div()
        .w_full()
        .min_w_0()
        .pl(logical_px(LEAD_CONTENT_INDENT_PX))
        .pt(logical_px(1.0))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(3.0))
        .opacity(neon.meta_alpha().max(0.7));
    for chip in chips {
        let key = chip.key;
        let chip_repo = repo_path.to_string();
        let chip_addr = addr.to_string();
        let selected = chip.selected && lane_is_active;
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
                "lane-session-chip-{lane_uid}-{key}"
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
                if !lane_is_active {
                    shell
                        .lanes_panel
                        .spatial
                        .borrow_mut()
                        .cancel_pending_focus();
                    shell.select_lane(chip_repo.clone(), chip_addr.clone(), cx);
                }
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

/// sub-lane ごとの子ドットの色を集める（calculation）。並べ替えは [`ChildDotsSummary::new`] が行う。
fn sub_lane_dot_tones<'a>(
    lanes: impl IntoIterator<Item = &'a LaneInfo>,
    state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
) -> Vec<ChildDotTone> {
    lanes
        .into_iter()
        .filter(|lane| is_sub_lane(lane))
        .map(|lane| {
            let wire_unread = wire_unread_counts
                .get(&lane.address.key())
                .copied()
                .unwrap_or(0);
            child_dot_tone(
                is_lane_needs_you(state, wire_unread_counts, lane),
                wire_unread,
                is_lane_working(lane),
            )
        })
        .collect()
}

/// 複数 lane の稼働中 Subagent の総数（calculation）。
fn running_subagents_total<'a>(
    lanes: impl IntoIterator<Item = &'a LaneInfo>,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
) -> usize {
    lanes
        .into_iter()
        .map(|lane| running_subagents_of_lane(lane, chat_models).len())
        .sum()
}

/// 子の状態・数のグルーピングドット（sub-lane カプセル + 稼働中 Subagent カプセル）。
/// 両方 0 件なら `None`（枠も出さない）。0 件の側のカプセルは出さない。
fn render_child_dots_clusters(
    summary: &ChildDotsSummary,
    neon: NeonState,
    theme: &creo_ui_gpui::CreoTheme,
) -> Option<AnyElement> {
    if summary.is_empty() {
        return None;
    }
    let (cap_h, cap_px, dot_gap, max_dots) = (12.0, 4.0, 2.5, CHILD_DOTS_MAX);
    let (sub_dot_px, agent_dot_px) = (4.5, 3.0);
    let overflow_text_px = 8.0;

    let capsule = || {
        div()
            .flex_shrink_0()
            .h(logical_px(cap_h))
            .px(logical_px(cap_px))
            .rounded_full()
            .bg(to_rgba(theme.surface_bg_subtle).alpha(0.55))
            .border_1()
            .border_color(to_rgba(theme.surface_border_subtle).alpha(0.65))
            .flex()
            .items_center()
            .gap(logical_px(dot_gap))
    };
    let dot = |diameter: f32, color: gpui::Rgba| {
        div()
            .flex_shrink_0()
            .w(logical_px(diameter))
            .h(logical_px(diameter))
            .rounded_full()
            .bg(color)
    };
    let overflow_label = |n: usize| {
        div()
            .flex_shrink_0()
            .text_size(logical_px(overflow_text_px))
            .line_height(logical_px(cap_h - 2.0))
            .text_color(to_rgba(theme.text_tertiary))
            .child(SharedString::from(format!("+{n}")))
    };

    let mut clusters = div()
        .flex()
        .items_center()
        .gap(logical_px(3.0))
        .flex_shrink_0();

    if !summary.sub_lanes.is_empty() {
        let (shown, overflow) = visible_dots_and_overflow(&summary.sub_lanes, max_dots);
        let mut cap = capsule();
        for tone in shown {
            let color = match tone {
                // needs_you は消灯中でもパイロットとして明度 1.0
                ChildDotTone::NeedsYou => to_rgba(theme.semantic_warning),
                ChildDotTone::Working => {
                    to_rgba(theme.semantic_info).alpha(if neon.is_on() { 1.0 } else { 0.85 })
                }
                ChildDotTone::Idle => {
                    to_rgba(theme.text_tertiary).alpha(if neon.is_on() { 0.55 } else { 0.38 })
                }
            };
            cap = cap.child(dot(sub_dot_px, color));
        }
        if overflow > 0 {
            cap = cap.child(overflow_label(overflow));
        }
        clusters = clusters.child(cap);
    }

    if summary.running_subagents > 0 {
        let (shown, overflow) = capped_count_and_overflow(summary.running_subagents, max_dots);
        let color = to_rgba(theme.brand_primary).alpha(if neon.is_on() { 0.92 } else { 0.75 });
        let mut cap = capsule();
        for _ in 0..shown {
            cap = cap.child(dot(agent_dot_px, color));
        }
        if overflow > 0 {
            cap = cap.child(overflow_label(overflow));
        }
        clusters = clusters.child(cap);
    }

    Some(clusters.into_any_element())
}

/// 稼働中 Subagent の子枝 1 行。クリックでその lane・session へ移り、Rsidebar の Subagents を開く。
fn render_subagent_branch_row(
    lane_uid: &str,
    repo_path: &str,
    addr: &str,
    session_key: u32,
    overview: &crate::chat::model::SubagentOverview,
    neon: NeonState,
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
    let metrics = overview
        .task
        .as_ref()
        .map(super::rrail_subagents::subagent_metrics_line)
        .filter(|m| !m.is_empty());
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
                .text_color(to_rgba(theme.text_secondary).alpha(neon.title_alpha()))
                .truncate()
                .child(SharedString::from(title)),
        );

    let mut row = div()
        .id(SharedString::from(format!(
            "lane-subagent-{lane_uid}-{}",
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
                .text_color(to_rgba(theme.text_tertiary).alpha(neon.meta_alpha()))
                .truncate()
                .child(SharedString::from(m)),
        );
    }
    row.into_any_element()
}

/// Sub-lane の `⋯` から開くコンテクストメニュー枠（通常時は非表示のため、サイドバー上に裸のゴミ箱アイコンが出ない）。
fn render_sub_lane_context_menu(
    lane_uid: &str,
    lane_scope_key: (String, String),
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let danger_fg = to_rgba(theme.semantic_error);
    let danger_hover_bg = to_rgba(theme.semantic_error).alpha(0.14);
    div()
        .id(SharedString::from(format!("lane-context-menu-{lane_uid}")))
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
                .id(SharedString::from(format!("lane-menu-delete-{lane_uid}")))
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
    lane_uid: &str,
    repo_path: String,
    addr: String,
    cx: &mut Context<VpShell>,
) -> gpui::Div {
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
            CreoButton::new(
                SharedString::from(format!("lane-del-cancel-{lane_uid}")),
                "戻す",
            )
            .variant(CreoButtonVariant::Ghost)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.lanes_panel.sub_menu.cancel_delete();
                cx.notify();
            })),
        )
}

struct FocusLaneRenderOpts<'a> {
    repo_path: &'a str,
    /// 描いている区画（[`RowScope::scope`]）。インラインパネルの開閉を枠ごとに分ける。
    panel_scope: &'a str,
    is_running: bool,
    role: FocusLaneRole,
    layout: FocusTreeLayout,
    lane_uid: String,
    tuning: AmbientTuning,
    /// `lead` 行が sub-lane を折りたたんでいる間、隠れている子の状態・数（展開中・sub 行は `None`）。
    collapsed_children: Option<ChildDotsSummary>,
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
    let now_line = lane_now_text(lane);
    let panel_scope = opts.panel_scope.to_string();
    let wire_open = inline_lane_panel_open_here(
        shell.lanes_panel.open_wire_lane.as_ref(),
        shell.lanes_panel.open_wire_scope.as_deref(),
        &lane_scope_key,
        &panel_scope,
    );
    let links_open = inline_lane_panel_open_here(
        shell.lanes_panel.open_links_lane.as_ref(),
        shell.lanes_panel.open_links_scope.as_deref(),
        &lane_scope_key,
        &panel_scope,
    );
    let action_spec = lane_action_bar_spec(
        is_sub,
        shell.lanes_panel.sub_menu.is_menu_open(&lane_scope_key),
        shell
            .lanes_panel
            .sub_menu
            .is_confirming_delete(&lane_scope_key),
    );

    let needs_you = is_lane_needs_you(&shell.ui.sidebar_state, &shell.ui.wire_unread_counts, lane);
    let neon = lane_neon(is_active, needs_you, wire_unread);
    let row_style = NeonRowStyle::new(neon, &theme);
    let name_color = row_style.title;

    let title_label = super::workspace::resolve_lane_custom_session_title(
        lane,
        &shell.ui_focused_session,
        &shell.ui.sidebar_state.session_titles,
    )
    .unwrap_or_else(|| lane_title_label(&lane.address.name));

    let status_line = build_lane_status_line(
        live_status(shell, lane, awaiting),
        now_line.filter(|_| metrics.show_now_line),
        canvas_unread,
        false,
    );

    let click_repo = repo_path.clone();
    let click_addr = addr.clone();

    // Title row: PresenceDot（第 2 段の幹はこの dot の中心の真下）+ lane 名 + ツリー開閉シェブロン（右隣）。
    // dot 8.0 + gap 6.0 = 14.0 で、下の status / ground meta / tokens / chips 行と文字頭 X が完全一致する。
    let dot_diameter = if is_lead {
        LEAD_DOT_DIAMETER_PX
    } else {
        SUB_DOT_DIAMETER_PX
    };
    let title_gap = if is_lead {
        LEAD_DOT_TITLE_GAP_PX
    } else {
        LEAD_CONTENT_INDENT_PX - SUB_DOT_DIAMETER_PX
    };
    let title_row = div()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(logical_px(title_gap))
        .child(render_lane_presence_dot(
            SharedString::from(format!("lane-dot-{lane_uid}")),
            lane_presence(lane, awaiting),
            dot_diameter,
            neon,
            &theme,
        ));
    let mut title_row = with_dot_ring_clearance(title_row);

    // タイトルのダブルクリックで session 名を編集する（シングルクリックは親の lane 選択に流す）。
    let title_el = match shell.render_session_title_editor(
        &addr,
        super::session_title_edit::TitleEditSurface::Current,
        cx,
    ) {
        Some(editor) => editor,
        None => {
            let edit_addr = addr.clone();
            let mut el = div()
                .id(SharedString::from(format!("lane-title-{lane_uid}")))
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .line_height(logical_px(LANE_TITLE_LINE_PX))
                .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                .text_color(name_color)
                .truncate()
                .child(SharedString::from(title_label))
                .on_click(
                    cx.listener(move |shell, ev: &gpui::ClickEvent, window, cx| {
                        if super::session_title_edit::is_title_edit_click(ev.click_count()) {
                            cx.stop_propagation();
                            shell.begin_session_title_edit(
                                edit_addr.clone(),
                                super::session_title_edit::TitleEditSurface::Current,
                                window,
                                cx,
                            );
                        }
                    }),
                );
            if !(is_lead && has_subs) {
                el = el.flex_1();
            }
            el.into_any_element()
        }
    };
    title_row = title_row.child(title_el);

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
                    shell.lanes_panel.clear_confirmations();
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

    if is_lead
        && has_subs
        && !tree_expanded
        && let Some(dots) = opts
            .collapsed_children
            .as_ref()
            .and_then(|summary| render_child_dots_clusters(summary, neon, &theme))
    {
        title_row = title_row.child(dots);
    }

    // 外周リングが dot の左に張り出すので、`overflow_hidden` の箱を張り出しぶん左へ広げる
    let mut left_select = with_dot_ring_clearance(div())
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
    // 地は消灯の明度に落とすが、パイロット球の lane の `you` だけは 1.0 で灯す
    let line_alpha = tail_alpha(neon, status_line.status.text);
    // root（Lead）lane の地側 `Compass`: 地メタ行があればその先頭、無ければ status 地行の先頭に置く
    let lead_compass_px = (!is_sub).then_some(10.5);
    let ground_meta = if metrics.show_branch_meta {
        render_lane_ground_meta_row(
            lane,
            &shell.ui.chat_models,
            GroundMetaStyle {
                indent_px: LEAD_CONTENT_INDENT_PX,
                agent_icon_px: 11.0,
                branch_icon_px: 10.5,
                // ↑↓ / dirty は下の地トークン行（`sub_status_tokens`）が出すので、ここでは branch だけ
                include_git_counters: false,
                lead_compass_px,
            },
            None,
            line_alpha,
            &theme,
        )
    } else {
        None
    };
    left_select = left_select.child(render_lane_status_line_row(
        &status_line,
        LEAD_CONTENT_INDENT_PX,
        lead_compass_px.filter(|_| ground_meta.is_none()),
        line_alpha,
        &theme,
    ));
    left_select = left_select.children(ground_meta);

    // 地トークン（Tier / ~dirty / ↑↓ / merged）
    if let Some(tokens_row) = lane
        .sub_status
        .as_ref()
        .map(sub_status_tokens)
        .filter(|t| !t.is_empty())
        .map(|t| render_ground_tokens_row(&t, LEAD_CONTENT_INDENT_PX, neon, &theme))
    {
        left_select = left_select.child(tokens_row);
    }

    // 複数セッションチップ（2 つ以上のときだけ）
    let ui_focused = super::workspace::ui_focus_for_lane(&shell.ui_focused_session, lane);
    let chips = session_chips(lane.sessions.as_ref(), ui_focused);
    if !chips.is_empty() {
        left_select = left_select.child(render_session_chips_row(
            &chips, &lane_uid, &repo_path, &addr, is_active, neon, cx,
        ));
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
    )
    .map(|el| {
        div()
            .flex_shrink_0()
            .opacity(neon.signal_alpha())
            .child(el)
            .into_any_element()
    });

    let wire_repo = repo_path.clone();
    let wire_scope = panel_scope.clone();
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
                toggle_wire_inbox(shell, &wire_scope, wire_repo.clone(), wire_addr.clone(), cx);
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
            toggle_wire_inbox(shell, &wire_scope, wire_repo.clone(), wire_addr.clone(), cx);
        }))
        .into_any_element()
    };

    let links_repo = repo_path.clone();
    let links_scope = panel_scope.clone();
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
        toggle_local_urls(
            shell,
            &links_scope,
            links_repo.clone(),
            links_addr.clone(),
            cx,
        );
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

    let lane_actions = if action_spec.show_confirm_delete {
        render_sub_lane_delete_confirm_buttons(&lane_uid, repo_path.clone(), addr.clone(), cx)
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
        if action_spec.show_more_menu_btn {
            let menu_key = lane_scope_key.clone();
            actions = actions.child(
                micro_ground_icon_btn(
                    format!("lane-more-btn-{lane_uid}"),
                    "Sub-lane actions",
                    SUB_LANE_MORE_MENU_ICON,
                    false,
                    &theme,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    shell.lanes_panel.atlases.menu_repo = None;
                    shell.lanes_panel.sub_menu.toggle_menu(menu_key.clone());
                    cx.notify();
                })),
            );
        }
        actions
    };

    // At narrow sidebar widths (200px minimum), stack actions cleanly below the title row
    // so lane names and tree branches never get crushed or overlap.
    let compact_width =
        focus_row_is_compact_for_keyline(metrics.sidebar_width, opts.layout.keyline_x)
            || action_spec.show_confirm_delete;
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
            .bg(row_style.bg)
            .border_1()
            .border_color(row_style.border)
            .hover(move |s| row_style.hover(s))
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
            .bg(row_style.bg)
            .border_1()
            .border_color(row_style.border)
            .hover(move |s| row_style.hover(s))
            .flex()
            .items_start()
            .justify_between()
            .gap(logical_px(2.0))
            .child(left_select)
            .child(lane_actions)
    };

    // 3 段ネストツリーのガター（`project > ╰─ lead > ├─ sub-lane / ╰─ sub-lane`）。
    // 幾何は `focus_lane_guides_for_layout`（縦マスター基準線 `keyline_x` に連動）、描画は極細の canvas 線。
    let guides = focus_lane_guides_for_layout(
        opts.role,
        lane_row_dot_center_y(metrics.card_padding),
        opts.layout,
    );
    let working = is_lane_working(lane);
    // 拍単位の遅れ: 行の枝 = 1/4 拍、子の幹 = 1/2 拍、Subagent の枝 = 1/8 拍ずつ（親 → 子へ伝わる）
    let base_style = TreeGuideStyle::for_branch(&theme, opts.tuning, BranchFlags::default(), 0.0);
    let branch_style = TreeGuideStyle::for_branch(
        &theme,
        opts.tuning,
        BranchFlags {
            is_active,
            is_working: working,
            is_needs_you: needs_you,
        },
        ROW_BRANCH_DELAY_BEATS,
    );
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
            render_sized_tree_gutter(*guide, styles)
        })
        .collect();

    let subagents = running_subagents_of_lane(lane, &shell.ui.chat_models);
    let mut row_body = div().relative().flex_1().min_w_0();
    if !is_lead {
        row_body = row_body.py(logical_px(SUB_ROW_WRAP_PAD_Y_PX));
    }
    row_body = row_body.child(lane_row);
    if !subagents.is_empty() && guides.child_stub_top.is_none() {
        // 稼働中の Subagent へ、この lane の dot の真下から幹を下ろす
        let (dot_x, stub_top) = if is_lead {
            (
                TREE_L2_TRUNK_X,
                lane_row_dot_center_y(metrics.card_padding) + LEAD_DOT_DIAMETER_PX * 0.5 + 1.0,
            )
        } else {
            (
                SUB_ROW_DOT_X,
                SUB_ROW_WRAP_PAD_Y_PX
                    + lane_row_dot_center_y(metrics.card_padding)
                    + SUB_DOT_DIAMETER_PX * 0.5
                    + 1.0,
            )
        };
        // 通電中は外周リングの下端から生やす（内側の暗い隙間を幹が貫かない）。この lane が応答待ちなら
        // 幹も引力で流れる（Subagent の枝そのものは稼働中のまま）
        row_body = row_body.child(render_tree_stub_overlay(
            0.0,
            dot_x,
            stub_top + dot_ring_stub_drop(neon),
            TreeGuideStyle::for_branch(
                &theme,
                opts.tuning,
                subagent_stub_flags(needs_you),
                CHILD_STUB_DELAY_BEATS,
            ),
        ));
    }
    if let Some(stub_top) = guides.child_stub_top {
        // `lead` の dot の真下から第 2 段の幹を下ろす（下のカードや sub-lane の幹へ繋がる）
        row_body = row_body.child(render_tree_stub_overlay(
            0.0,
            TREE_L2_TRUNK_X,
            stub_top + dot_ring_stub_drop(neon),
            TreeGuideStyle::for_branch(
                &theme,
                opts.tuning,
                BranchFlags {
                    is_active: false,
                    is_working: working,
                    is_needs_you: needs_you,
                },
                CHILD_STUB_DELAY_BEATS,
            ),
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

    // 稼働中の Subagent の子枝（完了したら次の描画で消える）
    let sub_count = subagents.len();
    for (sa_idx, (session_key, overview)) in subagents.into_iter().enumerate() {
        let is_last_sa = sa_idx + 1 == sub_count;
        let continues = !is_last_sa || (is_lead && has_subs && tree_expanded);
        let sa_guides = subagent_row_guides(
            opts.role,
            &guides,
            continues,
            SUBAGENT_ROW_CENTER_Y,
            SUB_ROW_DOT_X,
            opts.layout,
        );
        let sa_guide_len = sa_guides.len();
        let gutter_els: Vec<AnyElement> = sa_guides
            .into_iter()
            .enumerate()
            .map(|(idx, g)| {
                let styles = if idx + 1 == sa_guide_len {
                    TreeGuideStyles {
                        trunk: base_style,
                        branch: TreeGuideStyle::for_branch(
                            &theme,
                            opts.tuning,
                            BranchFlags {
                                is_working: true,
                                ..BranchFlags::default()
                            },
                            subagent_branch_delay_beats(sa_idx),
                        ),
                    }
                } else {
                    TreeGuideStyles::uniform(base_style)
                };
                render_sized_tree_gutter(g, styles)
            })
            .collect();
        block = block.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_stretch()
                .children(gutter_els)
                .child(render_subagent_branch_row(
                    &lane_uid,
                    &repo_path,
                    &addr,
                    session_key,
                    &overview,
                    neon,
                    cx,
                )),
        );
    }

    if action_spec.show_context_menu {
        let menu_gutters: Vec<AnyElement> = guides
            .cards
            .iter()
            .map(|guide| render_sized_tree_gutter(*guide, TreeGuideStyles::uniform(base_style)))
            .collect();
        block = block.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_stretch()
                .children(menu_gutters)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .py(logical_px(2.0))
                        .flex()
                        .justify_end()
                        .child(render_sub_lane_context_menu(
                            &lane_uid,
                            lane_scope_key.clone(),
                            cx,
                        )),
                ),
        );
    }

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
            .map(|guide| render_sized_tree_gutter(*guide, TreeGuideStyles::uniform(base_style)))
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

/// Repo 行・カードを描く区画（data）。同じ Repo の `⋯` メニューの開閉が混線しないよう区画名で区切る。
/// `atlas_badge` は Primary Atlas 枠内で副 Atlas を控えめに補足するタグ（例: `+plugins`）。
#[derive(Debug, Clone, Copy)]
struct RowScope<'a> {
    /// `procs` / `paused` / Atlas 枠なら [`super::lanes_atlases::atlas_member_id_scope`]。
    scope: &'a str,
    atlas_badge: Option<&'a str>,
    /// 区画の中での並び位置（コンパクト行の要素 ID に使う）。
    row_idx: usize,
}

impl RowScope<'static> {
    const PROCS: Self = Self {
        scope: "procs",
        atlas_badge: None,
        row_idx: 0,
    };
    const PAUSED: Self = Self {
        scope: "paused",
        atlas_badge: None,
        row_idx: 0,
    };
}

impl RowScope<'_> {
    /// `⋯` メニューの開閉の鍵（[`super::lanes_atlases::atlas_scope_key`]）。
    fn menu_key(&self, repo_path: &str) -> String {
        super::lanes_atlases::atlas_scope_key(self.scope, repo_path)
    }
}

/// 控えめな Atlas 所属バッジ（`PINNED` では `Vantage Point +1`、`OTHERS` では副 Atlas `+plugins` 等）。
fn render_atlas_badge_pill(
    label: Option<&str>,
    theme: &creo_ui_gpui::CreoTheme,
) -> Option<AnyElement> {
    let label = label?;
    Some(
        div()
            .flex_shrink_0()
            .max_w(logical_px(116.0))
            .px(logical_px(4.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .border_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .bg(to_rgba(theme.surface_bg_subtle))
            .text_size(logical_px(9.5))
            .line_height(logical_px(13.0))
            .text_color(to_rgba(theme.text_tertiary))
            .truncate()
            .child(SharedString::from(label.to_string()))
            .into_any_element(),
    )
}

struct FocusCardRenderOpts<'a> {
    focus_gen: u64,
    tree_expanded: bool,
    in_atlas: bool,
    scope: RowScope<'a>,
    pins: &'a PinSettings,
    first_free_pin: Option<usize>,
    metrics: EditorMetrics,
    reduced_motion: bool,
}

/// `menu_key` は [`RowScope::menu_key`]（枠ごとに別の鍵 — 同じ Repo の別の枠のメニューは開かない）。
fn toggle_repo_atlas_menu(shell: &mut VpShell, menu_key: &str, cx: &mut Context<VpShell>) {
    shell.lanes_panel.sub_menu.open_menu_lane = None;
    shell.lanes_panel.atlases.toggle_menu(menu_key);
    cx.notify();
}

/// `CURRENT` カード上縁の横スイープの高さ。
const CURRENT_TOP_COMET_H_PX: f32 = 3.0;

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

/// `CURRENT` 上縁の彗星の状態（calculation）。どれかの lane が `needs_you` なら `NeedsYou`
/// （引力で視線を誘導）、そうでなく working / 稼働中の Subagent があれば `Active`、それ以外は `Calm`。
fn current_top_activity(
    focus: &FocusRepoView,
    state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
) -> AmbientFlowActivity {
    let needs_you = focus
        .root_lane
        .iter()
        .chain(focus.sub_lanes.iter())
        .any(|lane| is_lane_needs_you(state, wire_unread_counts, lane));
    if needs_you {
        AmbientFlowActivity::NeedsYou
    } else if current_is_busy(focus, chat_models) {
        AmbientFlowActivity::Active
    } else {
        AmbientFlowActivity::Calm
    }
}

/// `CURRENT` の Repo のどれかの lane が working か、稼働中の Subagent が 1 件以上あるか（calculation）。
fn current_is_busy(
    focus: &FocusRepoView,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
) -> bool {
    focus
        .root_lane
        .iter()
        .chain(focus.sub_lanes.iter())
        .any(|lane| {
            is_lane_working(lane) || !running_subagents_of_lane(lane, chat_models).is_empty()
        })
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

/// lane 1 本を代表にした Luau アイコンの ctx（PROCESSINGS の行 / Workspace ヘッダ）。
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

fn render_focus_repo_card(
    shell: &VpShell,
    focus: &FocusRepoView,
    opts: FocusCardRenderOpts<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let FocusCardRenderOpts {
        focus_gen,
        tree_expanded,
        in_atlas,
        scope,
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
    // 数字の lane 数の代わりに、sub-lane の状態ドットをカプセルで並べる（sub-lane 0 件なら何も出さない）
    let header_child_dots = ChildDotsSummary::new(
        sub_lane_dot_tones(
            focus.sub_lanes.iter(),
            &shell.ui.sidebar_state,
            &shell.ui.wire_unread_counts,
        ),
        0,
    );
    let dot_state = if focus.is_resuming {
        PresenceState::Reconnecting
    } else {
        repo_presence(repo.state.as_deref())
    };

    // `.vp.kdl` の表示名・アイコン・creo_atlas（キャッシュ済み、0 syscall）
    let badge = shell.repo_badge(&repo.path);
    let tuning = AmbientTuning::from_metrics(&metrics, reduced_motion);
    let top_activity = current_top_activity(
        focus,
        &shell.ui.sidebar_state,
        &shell.ui.wire_unread_counts,
        &shell.ui.chat_models,
    );
    // Luau アイコンの ctx: CURRENT の Repo はフォーカス中。拍は上縁の彗星（同じ activity）に相乗りする
    let icon_ctx = {
        let (state, rhythm) = icon_state_from_activity(top_activity, tuning);
        RepoIconCtx::new(
            &theme,
            state,
            repo_sub_lane_count(&shell.ui.sidebar_state, &repo.path),
            true,
            rhythm,
        )
    };

    let candidate_icon_px =
        FocusTreeLayout::compute(metrics.repo_icon_size, true, metrics.sidebar_width).icon_px;
    let icon_el = repo_icon_element(
        &badge,
        candidate_icon_px,
        to_rgba(theme.text_secondary),
        &icon_ctx,
    );
    let layout =
        FocusTreeLayout::compute(candidate_icon_px, icon_el.is_some(), metrics.sidebar_width);

    // 左カラム（幅 = keyline_x）: PresenceDot（中心 X = TREE_L1_TRUNK_X = 5.0）+ Repo アイコン（縦中央）
    let header_left_col = div()
        .w(logical_px(layout.keyline_x))
        .h(logical_px(layout.header_left_h))
        .pl(logical_px(PROJECT_HEADER_PAD_X_PX))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(logical_px(PROJECT_DOT_ICON_GAP_PX))
        .child(
            div().flex_shrink_0().child(
                PresenceDot::new(
                    SharedString::from(format!("focus-repo-dot-{}", repo.path)),
                    dot_state,
                )
                .diameter(PROJECT_DOT_DIAMETER_PX),
            ),
        )
        .children(icon_el);

    // 右カラム（左端 = keyline_x、縦 2 段）:
    // 1 段目 = フル幅の Repo 表示名 + 右端 `⋯`（Atlas 昇格/解除メニュー）
    // 2 段目 = sub-lane 状態ピル +（PROCs は Actions / + / ⏸、ATLASES 内は + / ⏸ の 2 ボタンのみ）
    let menu_repo_key = scope.menu_key(&repo_path);
    let atlas_menu_open = shell.lanes_panel.atlases.is_menu_open(&menu_repo_key);
    let repo_title_row = div()
        .w_full()
        .min_w_0()
        .h(logical_px(PROJECT_HEADER_ROW_PX))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(4.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .line_height(logical_px(PROJECT_HEADER_ROW_PX))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_secondary))
                .truncate()
                .child(SharedString::from(badge.display_name(&repo.name))),
        )
        .children(render_atlas_badge_pill(scope.atlas_badge, &theme))
        .child(
            micro_ground_icon_btn(
                format!("focus-repo-atlas-menu-{}-{}", scope.scope, repo.path),
                "Repository Atlas settings",
                super::lanes_atlases::ATLAS_MORE_MENU_ICON,
                atlas_menu_open,
                &theme,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                toggle_repo_atlas_menu(shell, &menu_repo_key, cx);
            })),
        );

    let left_status_el = if stalled {
        Some(
            CreoPill::new("stalled")
                .variant(CreoPillVariant::Warning)
                .size(CreoPillSize::S)
                .into_any_element(),
        )
    } else {
        render_child_dots_clusters(&header_child_dots, NeonState::Off { pilot: false }, &theme)
    };

    let open_actions_count =
        super::actions_panel::open_actions_count_for_atlas_spec(shell, badge.creo_atlas.as_deref());
    let actions_label = match open_actions_count {
        Some(n) if n > 0 => format!("Actions · {n}"),
        _ => "Actions".to_string(),
    };
    let actions_hover_bg = to_rgba(theme.surface_bg_emphasis);
    let actions_hover_fg = to_rgba(theme.text_primary);
    let mut right_controls = div()
        .flex()
        .items_center()
        .gap(logical_px(2.0))
        .flex_shrink_0();
    for &header_action in focus_repo_header_actions_for(in_atlas) {
        let btn: AnyElement = match header_action {
            FocusRepoHeaderAction::OpenActions => {
                let actions_repo = repo.path.clone();
                div()
                    .id(SharedString::from(format!(
                        "focus-repo-actions-{}",
                        repo.path
                    )))
                    .role(Role::Button)
                    .aria_label("Open Actions for this repository")
                    .flex_shrink_0()
                    .h(logical_px(PROJECT_HEADER_ROW_PX))
                    .px(logical_px(6.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .flex()
                    .items_center()
                    .gap(logical_px(3.5))
                    .cursor_pointer()
                    .text_size(logical_px(10.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(to_rgba(theme.text_tertiary))
                    .hover(move |s| s.bg(actions_hover_bg).text_color(actions_hover_fg))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        super::actions_panel::open_for_repo(shell, &actions_repo, cx);
                    }))
                    .child(
                        CreoIcon::new(header_action.icon())
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.text_tertiary)),
                    )
                    .child(SharedString::from(actions_label.clone()))
                    .into_any_element()
            }
            FocusRepoHeaderAction::AddSubLane => {
                let add_sub_path = repo.path.clone();
                micro_ground_icon_btn(
                    format!("focus-repo-add-sub-{}", repo.path),
                    "Add sub-lane",
                    header_action.icon(),
                    false,
                    &theme,
                )
                .on_click(cx.listener(move |shell, _ev, window, cx| {
                    open_add_sub_form(shell, add_sub_path.clone(), window, cx);
                }))
                .into_any_element()
            }
            FocusRepoHeaderAction::PauseRepo => {
                let pause_path = repo.path.clone();
                micro_ground_icon_btn(
                    format!("focus-repo-pause-{}", repo.path),
                    "Pause project processes",
                    header_action.icon(),
                    false,
                    &theme,
                )
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    pause_repo(shell, pause_path.clone(), cx);
                }))
                .into_any_element()
            }
        };
        right_controls = right_controls.child(btn);
    }

    let mut action_bar_row = div()
        .w_full()
        .min_w_0()
        .min_h(logical_px(PROJECT_HEADER_ROW_PX))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(4.0));
    action_bar_row = if let Some(status_el) = left_status_el {
        action_bar_row
            .justify_between()
            .child(status_el)
            .child(right_controls)
    } else {
        action_bar_row.justify_end().child(right_controls)
    };

    let header_right_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(logical_px(2.0))
        .child(repo_title_row)
        .child(action_bar_row);

    let header_row = div()
        .w_full()
        .min_w_0()
        .pr(logical_px(PROJECT_HEADER_PAD_X_PX))
        .flex()
        .flex_row()
        .items_start()
        .child(header_left_col)
        .child(header_right_col);

    let has_children = focus.root_lane.is_some() || !focus.sub_lanes.is_empty();
    let l1_flags =
        focus_level1_trunk_flags(focus, &shell.ui.sidebar_state, &shell.ui.wire_unread_counts);
    let trunk_style = TreeGuideStyle::for_branch(&theme, tuning, l1_flags, 0.0);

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
            layout.header_stub_top_y,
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

    if atlas_menu_open {
        let menu_el = super::lanes_atlases::render_repo_atlas_context_menu(
            shell,
            &format!("focus-{}-{}", scope.scope, repo.path),
            &repo_path,
            repo.atlas.as_deref(),
            cx,
        );
        content_col = content_col.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_stretch()
                .child(render_sized_tree_gutter(
                    SizedTreeGuide {
                        width_px: layout.l1_gutter_w,
                        guide: TreeGuide::continuation(has_children, TREE_L1_TRUNK_X),
                    },
                    TreeGuideStyles::uniform(trunk_style),
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .pb(logical_px(2.0))
                        .flex()
                        .justify_end()
                        .child(menu_el),
                ),
        );
    }

    if shell.lanes_panel.add_sub_repo.as_deref() == Some(repo_path.as_str()) {
        // インライン `+ Sub` フォームの横でも第 1 段の幹（幅 l1_gutter_w、Lead と同トーン）を途切れさせない
        let form = render_focus_add_sub_form(shell, &repo_path, cx);
        content_col = content_col.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_stretch()
                .child(render_sized_tree_gutter(
                    SizedTreeGuide {
                        width_px: layout.l1_gutter_w,
                        guide: TreeGuide::continuation(has_children, TREE_L1_TRUNK_X),
                    },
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
            // 折りたたみ中（▸）だけ、隠れている sub-lane の状態と、その配下の稼働中 Subagent の数を
            // `lead` 行に寄せて見せる
            let collapsed_children = (has_subs && !tree_expanded).then(|| {
                ChildDotsSummary::new(
                    sub_lane_dot_tones(
                        focus.sub_lanes.iter(),
                        &shell.ui.sidebar_state,
                        &shell.ui.wire_unread_counts,
                    ),
                    running_subagents_total(focus.sub_lanes.iter(), &shell.ui.chat_models),
                )
            });
            tree_body = tree_body.child(render_focus_lane_item(
                shell,
                root,
                FocusLaneRenderOpts {
                    repo_path: &repo_path,
                    panel_scope: scope.scope,
                    is_running,
                    role: FocusLaneRole::Lead {
                        has_subs,
                        tree_expanded,
                    },
                    layout,
                    lane_uid: root_uid,
                    tuning,
                    collapsed_children,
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
                        panel_scope: scope.scope,
                        is_running,
                        role,
                        layout,
                        lane_uid: sub_uid,
                        tuning,
                        collapsed_children: None,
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
        .relative()
        .flex()
        .flex_row()
        .items_stretch()
        // 左端に常時のバーは引かない（Repo 全体が点灯して見えないよう、光るのは選択中の 1 lane のみ）
        .child(content_col)
        // 稼働中・応答待ちだけ、上縁を `vp-rhythm` の向き（既定は左端から右端）へ彗星が走る（待機中は
        // 何も描かない）。Center Composer 上縁と同じ向き・拍・位相。応答待ちは引力で加速する
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(logical_px(CURRENT_TOP_COMET_H_PX))
                .child(super::ambient_path::render_current_top_comet(
                    CURRENT_TOP_COMET_H_PX,
                    to_rgba(theme.brand_primary),
                    top_activity,
                    tuning,
                )),
        );

    // CURRENT に出す Repo が変わったら縦に開く（reduced motion では即時）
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

struct FlatRowOpts<'a> {
    pinned_keys: &'a HashSet<(String, String)>,
    pins: &'a PinSettings,
    first_free_pin: Option<usize>,
    metrics: EditorMetrics,
}

fn render_flat_current_row(
    shell: &VpShell,
    scope: RowScope<'_>,
    row: &FlatCurrentLaneRow,
    opts: FlatRowOpts<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let FlatRowOpts {
        pinned_keys,
        pins,
        first_free_pin,
        metrics,
    } = opts;
    let theme = cx.creo_theme();
    let row_idx = scope.row_idx;
    let repo = &row.repo;
    let repo_path = repo.path.clone();
    let is_running = repo.state.as_deref() == Some("running");

    let Some(lane) = row.lane.as_ref() else {
        // Starting / resuming repo with no lanes received yet: single flat placeholder row
        let pause_path = repo_path.clone();
        let placeholder_menu_path = scope.menu_key(&repo_path);
        let placeholder_menu_open = shell
            .lanes_panel
            .atlases
            .is_menu_open(&placeholder_menu_path);
        let sc = scope.scope;
        let placeholder_dot = if row.is_resuming {
            PresenceState::Reconnecting
        } else {
            repo_presence(repo.state.as_deref())
        };
        let atlas_menu_btn = micro_ground_icon_btn(
            format!("flat-atlas-placeholder-{sc}-{row_idx}-{}", repo.path),
            "Repository Atlas settings",
            super::lanes_atlases::ATLAS_MORE_MENU_ICON,
            placeholder_menu_open,
            &theme,
        )
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            cx.stop_propagation();
            toggle_repo_atlas_menu(shell, &placeholder_menu_path, cx);
        }));
        let pause_btn = micro_ground_icon_btn(
            format!("flat-pause-placeholder-{sc}-{row_idx}-{}", repo.path),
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

        let starting_badge = shell.repo_badge(&repo.path);
        let starting_row = div()
            .id(SharedString::from(format!(
                "flat-starting-{sc}-{row_idx}-{}",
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
                                    "flat-dot-starting-{sc}-{row_idx}-{}",
                                    repo.path
                                )),
                                placeholder_dot,
                            )
                            .diameter(7.5),
                        ),
                    )
                    .children(repo_icon_element(
                        &starting_badge,
                        compact_figure_repo_icon_px(metrics.repo_icon_size),
                        to_rgba(theme.text_secondary),
                        // 起動中で lane がまだ届いていない = 待機・拍なし
                        &RepoIconCtx::new(&theme, IconState::Idle, 0, false, IconRhythm::STILL),
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .line_height(logical_px(15.0))
                            .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                            .text_color(to_rgba(theme.text_secondary))
                            .truncate()
                            .child(SharedString::from(starting_badge.display_name(&repo.name))),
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
                            .child("起動中…"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(2.0))
                    .flex_shrink_0()
                    .child(atlas_menu_btn)
                    .child(pause_btn),
            );
        if placeholder_menu_open {
            return div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(logical_px(2.0))
                .child(starting_row)
                .child(div().w_full().flex().justify_end().child(
                    super::lanes_atlases::render_repo_atlas_context_menu(
                        shell,
                        &format!("starting-{sc}-{row_idx}-{}", repo.path),
                        &repo_path,
                        repo.atlas.as_deref(),
                        cx,
                    ),
                ))
                .into_any_element();
        }
        return starting_row.into_any_element();
    };

    let addr = lane.address.key();
    let lane_uid = format!("flat-{}-{row_idx}-{addr}", scope.scope);
    let atlas_menu_key = scope.menu_key(&repo_path);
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
    let panel_scope = scope.scope.to_string();
    let wire_open = inline_lane_panel_open_here(
        shell.lanes_panel.open_wire_lane.as_ref(),
        shell.lanes_panel.open_wire_scope.as_deref(),
        &lane_scope_key,
        &panel_scope,
    );
    let links_open = inline_lane_panel_open_here(
        shell.lanes_panel.open_links_lane.as_ref(),
        shell.lanes_panel.open_links_scope.as_deref(),
        &lane_scope_key,
        &panel_scope,
    );

    let click_repo = repo_path.clone();
    let click_addr = addr.clone();

    let custom_title = super::workspace::resolve_lane_custom_session_title(
        lane,
        &shell.ui_focused_session,
        &shell.ui.sidebar_state.session_titles,
    );
    let badge = shell.repo_badge(&repo.path);
    let labels = flat_row_labels(
        badge.display_name(&repo.name),
        lane,
        custom_title.as_deref(),
    );
    let is_active = !shell.ui.sidebar_state.devices_active
        && shell.ui.sidebar_state.active_lane_address.as_deref() == Some(addr.as_str());
    let needs_you = is_lane_needs_you(&shell.ui.sidebar_state, &shell.ui.wire_unread_counts, lane);
    let neon = lane_neon(is_active, needs_you, wire_unread);
    let row_style = NeonRowStyle::new(neon, &theme);
    // Luau アイコンの ctx（この行の lane の状態。拍は稼働中・応答待ちの時だけ、他の部品のフレームに相乗り）
    let icon_ctx = lane_repo_icon_ctx(
        shell,
        &theme,
        &repo_path,
        lane,
        needs_you,
        is_active,
        AmbientTuning::from_metrics(&metrics, cx.creo_reduced_motion()),
    );
    let flat_dot_state = if row.is_resuming {
        PresenceState::Reconnecting
    } else {
        lane_presence(lane, awaiting)
    };
    // 子の状態・数: root 行はその Repo の未ピン sub-lane + `lead` 自身の稼働中 Subagent（M-4）、
    // sub-lane 行はその sub-lane 自身の稼働中 Subagent だけ
    let flat_child_dots = {
        let own_subagents = running_subagents_of_lane(lane, &shell.ui.chat_models).len();
        let tones = if is_sub {
            Vec::new()
        } else {
            shell
                .ui
                .sidebar_state
                .lanes_by_repo
                .get(&repo_path)
                .map(|lanes| {
                    unpinned_sub_lane_dot_tones(
                        &repo_path,
                        lanes,
                        pinned_keys,
                        &shell.ui.sidebar_state,
                        &shell.ui.wire_unread_counts,
                    )
                })
                .unwrap_or_default()
        };
        ChildDotsSummary::new(tones, own_subagents)
    };
    let primary_line = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(logical_px(5.0))
        .child(render_lane_presence_dot(
            SharedString::from(format!("flat-dot-{lane_uid}")),
            flat_dot_state,
            7.5,
            neon,
            &theme,
        ))
        // root 行は Repo 名が図 → 図の前にアイコン（行のネオン状態の文字色で塗る）
        .children(if is_sub {
            None
        } else {
            repo_icon_element(
                &badge,
                compact_figure_repo_icon_px(metrics.repo_icon_size),
                row_style.title,
                &icon_ctx,
            )
        })
        .child(
            div()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .line_height(logical_px(15.0))
                .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                .text_color(row_style.title)
                .truncate()
                .child(SharedString::from(labels.primary)),
        )
        .children(render_atlas_badge_pill(scope.atlas_badge, &theme))
        .children(render_child_dots_clusters(&flat_child_dots, neon, &theme))
        .child({
            // 地ラベル（session 名 / `lead`）。root 行だけ先頭に地側の `Compass` を添える
            let secondary = div()
                .min_w_0()
                .text_size(logical_px(10.5))
                .line_height(logical_px(14.0))
                .font_weight(gpui::FontWeight::NORMAL)
                .text_color(to_rgba(theme.text_tertiary).alpha(neon.meta_alpha()))
                .truncate()
                .child(SharedString::from(labels.secondary));
            let mut ground = div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(logical_px(3.0));
            if is_sub {
                // sub-lane 行は Repo 名が地 → 地の Repo 名の前に小さいアイコン
                ground = ground.children(repo_icon_element(
                    &badge,
                    compact_ground_repo_icon_px(metrics.repo_icon_size),
                    to_rgba(theme.text_tertiary).alpha(neon.meta_alpha()),
                    &icon_ctx,
                ));
            } else {
                ground = ground.child(render_lead_compass(10.0, neon.meta_alpha(), &theme));
            }
            ground.child(secondary)
        });

    let mut left_select = with_dot_ring_clearance(div())
        .id(SharedString::from(format!("flat-lane-row-{lane_uid}")))
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(logical_px(2.0))
        .cursor_pointer()
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            {
                let mut spatial = shell.lanes_panel.spatial.borrow_mut();
                spatial.cancel_pending_focus();
            }
            shell.select_lane(click_repo.clone(), click_addr.clone(), cx);
        }))
        .child(primary_line);

    // 2 行目（地ワンライナー）: agent · model · ⑂ branch · (now) · 状態語 · ▣n
    let status_line = build_lane_status_line(
        live_status(shell, lane, awaiting),
        metrics.show_now_line.then(|| lane_now_text(lane)).flatten(),
        canvas_unread,
        true,
    );
    let ground_style = GroundMetaStyle {
        indent_px: 12.5,
        agent_icon_px: 10.5,
        branch_icon_px: 10.0,
        include_git_counters: false,
        lead_compass_px: None,
    };
    let line_alpha = tail_alpha(neon, status_line.status.text);
    let ground_line = if metrics.show_branch_meta {
        render_lane_ground_meta_row(
            lane,
            &shell.ui.chat_models,
            ground_style,
            Some(&status_line),
            line_alpha,
            &theme,
        )
    } else {
        Some(render_lane_status_line_row(
            &status_line,
            ground_style.indent_px,
            None,
            line_alpha,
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
    )
    .map(|el| {
        div()
            .flex_shrink_0()
            .opacity(neon.signal_alpha())
            .child(el)
            .into_any_element()
    });

    let flat_action_spec = lane_action_bar_spec(
        is_sub,
        shell.lanes_panel.sub_menu.is_menu_open(&lane_scope_key),
        shell
            .lanes_panel
            .sub_menu
            .is_confirming_delete(&lane_scope_key),
    );

    let right_actions = if flat_action_spec.show_confirm_delete {
        render_sub_lane_delete_confirm_buttons(&lane_uid, repo_path.clone(), addr.clone(), cx)
    } else {
        let mut actions = div()
            .flex()
            .items_center()
            .gap(logical_px(2.0))
            .flex_shrink_0()
            .children(pin_action_el);

        if wire_unread > 0 {
            let wire_repo = repo_path.clone();
            let wire_scope = panel_scope.clone();
            let wire_addr = addr.clone();
            actions = actions.child(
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
                        toggle_wire_inbox(
                            shell,
                            &wire_scope,
                            wire_repo.clone(),
                            wire_addr.clone(),
                            cx,
                        );
                    }))
                    .child(
                        CreoPill::new(SharedString::from(format!("W{wire_unread}")))
                            .variant(CreoPillVariant::Brand)
                            .size(CreoPillSize::S),
                    ),
            );
        }

        // Ground-toned `⋯` Atlas menu + `⏸` Pause button on root (`lead`) rows
        if !is_sub {
            let atlas_menu_path = atlas_menu_key.clone();
            let atlas_menu_open = shell.lanes_panel.atlases.is_menu_open(&atlas_menu_key);
            let pause_path = repo_path.clone();
            actions = actions
                .child(
                    micro_ground_icon_btn(
                        format!("flat-atlas-menu-btn-{lane_uid}"),
                        "Repository Atlas settings",
                        super::lanes_atlases::ATLAS_MORE_MENU_ICON,
                        atlas_menu_open,
                        &theme,
                    )
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        cx.stop_propagation();
                        toggle_repo_atlas_menu(shell, &atlas_menu_path, cx);
                    })),
                )
                .child(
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
        } else if flat_action_spec.show_more_menu_btn {
            let menu_key = lane_scope_key.clone();
            actions = actions.child(
                micro_ground_icon_btn(
                    format!("lane-more-btn-{lane_uid}"),
                    "Sub-lane actions",
                    SUB_LANE_MORE_MENU_ICON,
                    false,
                    &theme,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    shell.lanes_panel.atlases.menu_repo = None;
                    shell.lanes_panel.sub_menu.toggle_menu(menu_key.clone());
                    cx.notify();
                })),
            );
        }
        actions
    };

    let row_el = div()
        .w_full()
        .min_w_0()
        .px(logical_px(6.0))
        .py(logical_px(5.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(row_style.bg)
        .border_1()
        .border_color(row_style.border)
        .hover(move |s| row_style.hover(s))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(4.0))
        .child(left_select)
        .child(right_actions);

    // 1 lane = 1 本のガラス管（消灯中も輪郭が残るので、区切り線は引かない）
    let mut wrapper = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(logical_px(2.0))
        .child(row_el);
    if !is_sub && shell.lanes_panel.atlases.is_menu_open(&atlas_menu_key) {
        wrapper = wrapper.child(div().w_full().flex().justify_end().child(
            super::lanes_atlases::render_repo_atlas_context_menu(
                shell,
                &lane_uid,
                &repo_path,
                repo.atlas.as_deref(),
                cx,
            ),
        ));
    }
    if flat_action_spec.show_context_menu {
        wrapper = wrapper.child(div().w_full().flex().justify_end().child(
            render_sub_lane_context_menu(&lane_uid, lane_scope_key.clone(), cx),
        ));
    }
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

/// 停止中 Repo の 1 行（`PAUSED` 引き出しと `ATLASES` 内停止メンバーの共通正本）。
/// 行本体クリックで起動＆フォーカス、右端に `⋯`（Atlas 昇格/解除メニュー）と `▶`（バックグラウンド起動）。
fn render_paused_repo_row(
    shell: &VpShell,
    scope: RowScope<'_>,
    uid_prefix: &str,
    idx: usize,
    repo: &RepoPaneState,
    repo_icon_size: f32,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let paused_icon_px = compact_figure_repo_icon_px(repo_icon_size);
    let repo_path = repo.path.clone();
    let badge = shell.repo_badge(&repo.path);
    let repo_display = badge.display_name(&repo.name);
    let focus_resume_path = repo_path.clone();
    let bg_resume_path = repo_path.clone();
    let menu_key = scope.menu_key(&repo_path);
    let menu_open = shell.lanes_panel.atlases.is_menu_open(&menu_key);

    let row_body = div()
        .id(SharedString::from(format!(
            "{uid_prefix}-repo-resume-{idx}-{}",
            repo.path
        )))
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "Resume and focus {}",
            repo_display.clone()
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
                    SharedString::from(format!("{uid_prefix}-dot-{idx}-{}", repo.path)),
                    PresenceState::Offline,
                )
                .diameter(6.0),
            ),
        )
        .children(repo_icon_element(
            &badge,
            paused_icon_px,
            to_rgba(theme.text_secondary),
            &RepoIconCtx::new(
                &theme,
                IconState::Paused,
                repo_sub_lane_count(&shell.ui.sidebar_state, &repo.path),
                false,
                IconRhythm::STILL,
            ),
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .line_height(logical_px(14.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_secondary))
                .truncate()
                .child(SharedString::from(repo_display.clone())),
        )
        .children(render_atlas_badge_pill(scope.atlas_badge, &theme));

    let mut actions = div()
        .flex()
        .items_center()
        .gap(logical_px(2.0))
        .flex_shrink_0();
    for &paused_action in paused_repo_row_actions() {
        match paused_action {
            PausedRepoRowAction::AtlasMenu => {
                let menu_path = menu_key.clone();
                let menu_btn = micro_ground_icon_btn(
                    format!("{uid_prefix}-atlas-menu-{idx}-{}", repo.path),
                    format!("Atlas settings for {}", repo_display.clone()),
                    paused_action.icon(),
                    menu_open,
                    &theme,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    toggle_repo_atlas_menu(shell, &menu_path, cx);
                }));
                actions = actions.child(menu_btn);
            }
            PausedRepoRowAction::ResumeBackground => {
                let resume_path = bg_resume_path.clone();
                let bg_resume_btn = micro_ground_icon_btn(
                    format!("{uid_prefix}-resume-bg-{idx}-{}", repo.path),
                    format!("Resume {} in background", repo_display.clone()),
                    paused_action.icon(),
                    false,
                    &theme,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    resume_repo_background(shell, resume_path.clone(), cx);
                }));
                actions = actions.child(bg_resume_btn);
            }
        }
    }

    let paused_row = div()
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
        .child(actions);

    if menu_open {
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(logical_px(2.0))
            .child(paused_row)
            .child(div().w_full().flex().justify_end().child(
                super::lanes_atlases::render_repo_atlas_context_menu(
                    shell,
                    &format!("{uid_prefix}-{idx}-{}", repo.path),
                    &repo_path,
                    repo.atlas.as_deref(),
                    cx,
                ),
            ))
            .into_any_element()
    } else {
        paused_row.into_any_element()
    }
}

struct PausedShelfOpts<'a> {
    paused_repos: &'a [RepoPaneState],
    drawer_open: bool,
    drawer_gen: u64,
    paused_scroll: &'a ScrollHandle,
    reduced_motion: bool,
    repo_icon_size: f32,
}

fn render_paused_shelf(
    shell: &VpShell,
    opts: PausedShelfOpts<'_>,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let PausedShelfOpts {
        paused_repos,
        drawer_open,
        drawer_gen,
        paused_scroll,
        reduced_motion,
        repo_icon_size,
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
            rows = rows.child(render_paused_repo_row(
                shell,
                RowScope::PAUSED,
                "paused",
                idx,
                repo,
                repo_icon_size,
                cx,
            ));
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

/// ① 先頭固定ピンセクションの見出し。
pub(crate) const PINNED_HEADER_LABEL: &str = "PINNED · #1–#8";
/// ② ピン留め以外をまとめる下段セクションの見出し。
pub(crate) const OTHERS_HEADER_LABEL: &str = "OTHERS";
/// ② 主リストの見出し（L-Peek）。稼働中の Repo を並べる層の短い呼び名。
pub(crate) const PROCS_HEADER_LABEL: &str = "PROCs";

/// `PROCESSINGS` の Repo の塊どうしの縦の間隔。
const PROCESSINGS_GAP_PX: f32 = 3.0;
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

/// 前のコマで描いた `PROCs` の塊の縦位置を測る（席替えの旧位置）。
/// 単一共通スクロール内では `ATLASES` 層やセクション見出しが先頭に並ぶため、`processings_last_base_idx` を足して引く。
/// 測った位置には走っている途中のずれが含まれるので、それを引いた layout 上の位置にする。
fn measure_processings_rows(
    spatial: &LanesSpatialState,
    now: Instant,
) -> HashMap<String, MeasuredRow> {
    let base = spatial.processings_last_base_idx;
    spatial
        .processings_last_order
        .iter()
        .enumerate()
        .filter_map(|(idx, key)| {
            let b = spatial.processings_scroll.bounds_for_item(base + idx)?;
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

/// 単一共通スクロール内で `target` Repo（`PROCs` または `ATLASES`）のスクロール子 index を解決する（calculation）。
#[must_use]
pub(crate) fn resolve_reveal_scroll_item_idx(
    target: &str,
    procs_last_order: &[String],
    procs_base_idx: usize,
    atlas_item_by_repo: &HashMap<String, usize>,
) -> Option<usize> {
    procs_last_order
        .iter()
        .position(|k| k == target)
        .map(|idx| procs_base_idx + idx)
        .or_else(|| atlas_item_by_repo.get(target).copied())
}

/// 予約した視界外 reveal を、前のコマの layout で測って当てる（action）。
/// Selected カードの高さは切り替えたコマの layout にしか出ないので、切り替えた次のコマ以降に試す。
/// すでに別の Repo へ切り替わっていれば古い予約は捨てる。測れなければ次のコマで試し直し、
/// [`PROCESSINGS_REVEAL_MAX_ATTEMPTS`] で諦める。再描画が要れば `true`。
fn apply_pending_processings_reveal(
    spatial: &mut LanesSpatialState,
    current_selected: Option<&str>,
    now: Instant,
) -> bool {
    let Some(target) = spatial.processings_pending_reveal.clone() else {
        return false;
    };
    if current_selected != Some(target.as_str()) {
        spatial.processings_pending_reveal = None;
        spatial.processings_reveal_attempts = 0;
        return false;
    }
    // 前のコマで Selected として描いていなければ、まだ高さが測れない
    let laid_out = spatial.processings_last_selected.as_deref() == Some(target.as_str());
    let measured = laid_out
        .then(|| {
            resolve_reveal_scroll_item_idx(
                &target,
                &spatial.processings_last_order,
                spatial.processings_last_base_idx,
                &spatial.last_atlas_item_by_repo,
            )
        })
        .flatten()
        .and_then(|idx| spatial.processings_scroll.bounds_for_item(idx));
    let Some(b) = measured else {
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
    let dy = spatial.flip_offset(&target, now);
    let item = VSpan {
        top: b.top().as_f32() - dy,
        bottom: b.bottom().as_f32() - dy,
    };
    let offset = scroll.offset();
    if let Some(y) = reveal_scroll_offset(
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

struct ProcessingsShelfOpts<'a> {
    pinned_entries: &'a [PinnedLaneEntry],
    pinned_keys: &'a HashSet<(String, String)>,
    atlas_memberships: &'a HashMap<String, super::lanes_atlases::RepoAtlasMembership>,
    atlas_groups: &'a [super::lanes_atlases::AtlasGroup],
    /// Selected の Repo のカードを開く Atlas 枠。
    atlas_expanded_key: Option<&'a str>,
    action_items: &'a [crate::pane::ActionItem],
    groups: &'a [ProcessingRepoGroup],
    offsets: &'a HashMap<String, f32>,
    scroll: &'a ScrollHandle,
    /// Selected カードとして定位置で開く Repo（`partition.focus()`）。
    selected: Option<&'a FocusRepoView>,
    focus_gen: u64,
    tree_expanded: bool,
    reduced_motion: bool,
    pins: &'a PinSettings,
    first_free_pin: Option<usize>,
    metrics: EditorMetrics,
    empty_text: &'static str,
    has_unpromoted_paused: bool,
}

fn render_pinned_section_header_bar(
    count: usize,
    you_count: usize,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    let mut right = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(6.0));
    if you_count > 0 {
        right = right.child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(3.0))
                .child(
                    div()
                        .w(logical_px(5.0))
                        .h(logical_px(5.0))
                        .rounded_full()
                        .bg(to_rgba(theme.semantic_error)),
                )
                .child(
                    div()
                        .text_size(logical_px(10.0))
                        .line_height(logical_px(12.0))
                        .text_color(to_rgba(theme.semantic_warning))
                        .child(SharedString::from(format!("{you_count} you"))),
                ),
        );
    }
    right = right.child(
        div()
            .flex_shrink_0()
            .text_size(logical_px(10.0))
            .line_height(logical_px(12.0))
            .text_color(to_rgba(theme.text_tertiary))
            .child(SharedString::from(format!("{count} / {PIN_SLOT_COUNT}"))),
    );

    div()
        .id("lanes-pinned-header")
        .w_full()
        .h(logical_px(24.0))
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_XS))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .min_w_0()
                .text_size(logical_px(10.5))
                .line_height(logical_px(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(PINNED_HEADER_LABEL),
        )
        .child(right)
        .into_any_element()
}

/// `PINNED · #1–#8` セクションの 1 行（`1 slot = 1 行`）。
/// 上部 2px スロットアクセント + `#N` バッジ + status dot + Repo 名 + session/lane 名、
/// 下段に branch 名（あれば）と Atlas 所属バッジ（primary + `+N`）。
fn render_pinned_lane_row(
    shell: &VpShell,
    entry: &PinnedLaneEntry,
    atlas_badge: Option<&str>,
    has_focus_card_in_others: bool,
    pins: &PinSettings,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let theme = cx.creo_theme();
    let repo = shell
        .ui
        .sidebar_state
        .processes
        .iter()
        .find(|p| p.path == entry.repo_path)?;
    let lane = shell
        .ui
        .sidebar_state
        .lanes_by_repo
        .get(&entry.repo_path)?
        .iter()
        .find(|l| l.address.key() == entry.lane_key)?;

    let slot = entry.slot;
    let pin_hex = pin_slot_hex(pins, slot);
    let addr = lane.address.key();
    let is_sub = is_sub_lane(lane);
    let is_resuming = shell
        .lanes_panel
        .spatial
        .borrow()
        .optimistic_resuming
        .contains_key(&entry.repo_path);
    let awaiting = shell
        .ui
        .sidebar_state
        .awaiting_input
        .get(&addr)
        .copied()
        .unwrap_or(false);
    let wire_unread = shell.ui.wire_unread_counts.get(&addr).copied().unwrap_or(0);
    let is_active = !shell.ui.sidebar_state.devices_active
        && shell.ui.sidebar_state.active_lane_address.as_deref() == Some(addr.as_str());
    let needs_you = is_lane_needs_you(&shell.ui.sidebar_state, &shell.ui.wire_unread_counts, lane);
    let neon = lane_neon(is_active, needs_you, wire_unread);
    let row_style = NeonRowStyle::new(neon, &theme);

    let badge = shell.repo_badge(&entry.repo_path);
    let repo_display = badge.display_name(&repo.name);
    let custom_title = super::workspace::resolve_lane_custom_session_title(
        lane,
        &shell.ui_focused_session,
        &shell.ui.sidebar_state.session_titles,
    );
    let lane_label = custom_title.unwrap_or_else(|| lane.address.name.clone());
    let branch_label = lane_branch_trimmed(lane);
    let dot_state = if is_resuming {
        PresenceState::Reconnecting
    } else {
        lane_presence(lane, awaiting)
    };
    let icon_ctx = lane_repo_icon_ctx(
        shell,
        &theme,
        &entry.repo_path,
        lane,
        needs_you,
        is_active,
        AmbientTuning::from_metrics(&metrics, cx.creo_reduced_motion()),
    );

    let top_accent_color = parse_hex_rgba(pin_hex, if is_active { 1.0 } else { 0.72 });
    let border_color = if is_active {
        to_rgba(theme.brand_primary)
    } else if needs_you {
        to_rgba(theme.semantic_error)
    } else {
        row_style.border
    };
    let bg_color = if is_active {
        to_rgba(theme.surface_surface)
    } else {
        to_rgba(theme.surface_bg_subtle)
    };
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let hover_group = SharedString::from(format!("lanes-pinned-row-group-{slot}-{addr}"));

    let slot_badge = div()
        .flex_shrink_0()
        .h(logical_px(16.0))
        .px(logical_px(4.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .bg(parse_hex_rgba(pin_hex, if is_active { 0.24 } else { 0.14 }))
        .border_1()
        .border_color(parse_hex_rgba(pin_hex, if is_active { 0.85 } else { 0.55 }))
        .flex()
        .items_center()
        .justify_center()
        .text_size(logical_px(9.5))
        .line_height(logical_px(12.0))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(to_rgba(theme.text_primary))
        .child(SharedString::from(format!("#{slot}")));

    let mut line1 = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(logical_px(4.5))
        .child(slot_badge)
        .child(render_lane_presence_dot(
            SharedString::from(format!("pinned-dot-{slot}-{addr}")),
            dot_state,
            6.5,
            neon,
            &theme,
        ))
        .children(repo_icon_element(
            &badge,
            compact_figure_repo_icon_px(metrics.repo_icon_size),
            row_style.title,
            &icon_ctx,
        ))
        .child(
            div()
                .min_w_0()
                .flex_shrink(1.0)
                .max_w(logical_px(110.0))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .line_height(logical_px(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(if is_active {
                    to_rgba(theme.text_primary)
                } else {
                    to_rgba(theme.text_secondary)
                })
                .truncate()
                .child(SharedString::from(repo_display.clone())),
        )
        .child({
            let mut lane_part = div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(logical_px(2.5));
            if !is_sub {
                lane_part = lane_part.child(render_lead_compass(9.5, 0.85, &theme));
            }
            lane_part.child(
                div()
                    .min_w_0()
                    .text_size(logical_px(10.5))
                    .line_height(logical_px(14.0))
                    .text_color(to_rgba(theme.text_tertiary))
                    .truncate()
                    .child(SharedString::from(lane_label.clone())),
            )
        });
    if !is_sub {
        let add_sub_path = entry.repo_path.clone();
        line1 = line1.child(
            micro_ground_icon_btn(
                format!("pinned-add-sub-{slot}-{addr}"),
                "Add sub-lane",
                CreoIconName::Plus,
                false,
                &theme,
            )
            .flex_shrink_0()
            .opacity(0.0)
            .group_hover(hover_group.clone(), |s| s.opacity(0.85))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |shell, _ev, window, cx| {
                cx.stop_propagation();
                open_add_sub_form(shell, add_sub_path.clone(), window, cx);
            })),
        );
    }
    if wire_unread > 0 {
        line1 = line1.child(
            div().flex_shrink_0().child(
                CreoPill::new(SharedString::from(format!("W{wire_unread}")))
                    .variant(CreoPillVariant::Brand)
                    .size(CreoPillSize::S),
            ),
        );
    }

    let mut line2 = div()
        .w_full()
        .min_w_0()
        .pl(logical_px(2.0))
        .flex()
        .items_center()
        .gap(logical_px(4.5));
    let has_branch = branch_label.is_some();
    if let Some(branch) = branch_label {
        line2 = line2.child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .items_center()
                .gap(logical_px(2.5))
                .child(
                    div().flex_shrink_0().child(
                        CreoIcon::new(CreoIconName::GitBranch)
                            .size(CreoIconSize::Custom(logical_px(9.5)))
                            .color(to_hsla(theme.text_tertiary)),
                    ),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_size(logical_px(9.5))
                        .line_height(logical_px(13.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .truncate()
                        .child(SharedString::from(branch)),
                ),
        );
    }
    if let Some(badge_el) = render_atlas_badge_pill(atlas_badge, &theme) {
        line2 = line2.child(badge_el);
    }

    let mut body = div()
        .w_full()
        .min_w_0()
        .px(logical_px(6.0))
        .py(logical_px(4.0))
        .flex()
        .flex_col()
        .gap(logical_px(2.5))
        .child(line1);
    if has_branch || atlas_badge.is_some() {
        body = body.child(line2);
    }

    let clear_target = PinLaneTarget {
        path: entry.repo_path.clone(),
        address: addr.clone(),
    };
    let shortcut = pin_shortcut_hint(slot);
    let card = div()
        .id(SharedString::from(format!(
            "lanes-pinned-row-{slot}-{addr}"
        )))
        .group(hover_group)
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "Pinned #{slot} {repo_display} {lane_label} ({shortcut})"
        )))
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .rounded(logical_px(tokens::RADIUS_S))
        .overflow_hidden()
        .bg(bg_color)
        .border_1()
        .border_color(border_color)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .flex_col()
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |shell, _ev, _win, cx| {
                cx.stop_propagation();
                shell.clear_midi_pin_target(&clear_target, cx);
            }),
        )
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell
                .lanes_panel
                .spatial
                .borrow_mut()
                .cancel_pending_focus();
            shell.select_pin_by_number(slot, cx);
        }))
        .child(
            div()
                .w_full()
                .h(logical_px(2.0))
                .flex_shrink_0()
                .bg(top_accent_color),
        )
        .child(body);

    let show_inline_add_sub = !is_sub
        && !has_focus_card_in_others
        && shell.lanes_panel.add_sub_repo.as_deref() == Some(entry.repo_path.as_str());
    if show_inline_add_sub {
        Some(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(logical_px(2.0))
                .child(card)
                .child(render_focus_add_sub_form(shell, &entry.repo_path, cx))
                .into_any_element(),
        )
    } else {
        Some(card.into_any_element())
    }
}

fn render_section_header_bar(
    id: &'static str,
    label: &'static str,
    count: usize,
    you_count: usize,
    working_count: usize,
    top_border: bool,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    let mut summary = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(6.0));
    if you_count > 0 {
        summary = summary.child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(3.0))
                .child(
                    div()
                        .w(logical_px(5.0))
                        .h(logical_px(5.0))
                        .rounded_full()
                        .bg(to_rgba(theme.semantic_error)),
                )
                .child(
                    div()
                        .text_size(logical_px(10.0))
                        .line_height(logical_px(12.0))
                        .text_color(to_rgba(theme.semantic_warning))
                        .child(SharedString::from(format!("{you_count} you"))),
                ),
        );
    }
    if working_count > 0 {
        summary = summary.child(
            div()
                .text_size(logical_px(10.0))
                .line_height(logical_px(12.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(format!("{working_count} working"))),
        );
    }

    let mut bar = div()
        .id(id)
        .w_full()
        .h(logical_px(26.0))
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_XS))
        .flex()
        .items_center()
        .justify_between();
    if top_border {
        bar = bar
            .mt(logical_px(4.0))
            .pt(logical_px(2.0))
            .border_t_1()
            .border_color(to_rgba(theme.surface_border_subtle));
    }
    bar.child(
        div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .text_size(logical_px(10.5))
                    .line_height(logical_px(14.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(label),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(logical_px(10.0))
                    .line_height(logical_px(12.0))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(count.to_string())),
            ),
    )
    .child(summary)
    .into_any_element()
}

struct AtlasGroupRenderOpts<'a> {
    action_items: &'a [crate::pane::ActionItem],
    /// 今の `ATLASES` の表示順（Atlas 鍵）。見出しの `↑` / `↓` の有効・無効と並び替えの起点。
    displayed_keys: &'a [String],
    /// Selected の Repo のカードを開く枠（[`super::lanes_atlases::expanded_atlas_key`]）。
    expanded_key: Option<&'a str>,
    pinned_keys: &'a HashSet<(String, String)>,
    selected: Option<&'a FocusRepoView>,
    focus_gen: u64,
    tree_expanded: bool,
    reduced_motion: bool,
    pins: &'a PinSettings,
    first_free_pin: Option<usize>,
    metrics: EditorMetrics,
}

/// ② `ATLASES` の 1 グループ枠（位置固定。見出しにホバー時だけの `↑` / `↓` と右端に `Actions` 1 個 +
/// インラインドロワー + 稼働中 `●` / 停止中 `○` 兄弟 Repo）。
///
/// Q2 = 案 1: 各 Repo は primary Atlas の 1 枠にだけ配置され、副 Atlas は控えめなバッジで補足する。
/// 要素 ID と `⋯` メニューの鍵は枠ごとに区切る（[`RowScope`]）。
fn render_atlas_group_card(
    shell: &VpShell,
    group: &super::lanes_atlases::AtlasGroup,
    opts: &AtlasGroupRenderOpts<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let key = group.identity.key.clone();
    let is_collapsed = shell.lanes_panel.atlases.is_collapsed(&key);
    let is_actions_open = shell.lanes_panel.atlases.is_actions_open(&key);
    let selected_path = opts.selected.map(|f| f.repo.path.as_str());
    let expands_here = opts.expanded_key == Some(key.as_str());
    let member_id_scope = super::lanes_atlases::atlas_member_id_scope(&key);

    let group_you = group
        .members
        .iter()
        .filter_map(|m| match m {
            super::lanes_atlases::AtlasMember::Running(g) => Some(g),
            super::lanes_atlases::AtlasMember::Paused(_) => None,
        })
        .flat_map(|g| g.rows.iter())
        .filter_map(|r| r.lane.as_ref())
        .filter(|l| is_lane_needs_you(&shell.ui.sidebar_state, &shell.ui.wire_unread_counts, l))
        .count();

    let open_actions_count = super::actions_panel::open_actions_count_for_atlas_id(
        opts.action_items,
        group.identity.atlas_id.as_deref(),
    );
    let actions_label = super::lanes_atlases::atlas_actions_label(open_actions_count);

    let toggle_key = key.clone();
    let mut left_toggle = div()
        .id(SharedString::from(format!("atlas-group-toggle-{key}")))
        .role(Role::Button)
        .aria_label(SharedString::from(if is_collapsed {
            format!("Expand Atlas {}", group.identity.name)
        } else {
            format!("Collapse Atlas {}", group.identity.name)
        }))
        .flex_1()
        .min_w_0()
        .h(logical_px(24.0))
        .px(logical_px(4.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .cursor_pointer()
        .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell.lanes_panel.atlases.toggle_collapsed(&toggle_key);
            cx.notify();
        }))
        .child(
            div().flex_shrink_0().child(
                CreoIcon::new(super::lanes_atlases::atlas_group_chevron_icon(is_collapsed))
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(theme.text_tertiary)),
            ),
        )
        .child(
            div()
                .min_w_0()
                .text_size(logical_px(11.0))
                .line_height(logical_px(13.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_secondary))
                .truncate()
                .child(SharedString::from(group.identity.name.clone())),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(10.0))
                .line_height(logical_px(12.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(group.members.len().to_string())),
        );
    if group_you > 0 {
        left_toggle = left_toggle.child(
            div()
                .flex_shrink_0()
                .w(logical_px(5.0))
                .h(logical_px(5.0))
                .rounded_full()
                .bg(to_rgba(theme.semantic_error)),
        );
    }

    let actions_key = key.clone();
    let actions_hover_bg = to_rgba(theme.surface_bg_emphasis);
    let actions_hover_fg = to_rgba(theme.text_primary);
    let actions_fg = if is_actions_open {
        to_rgba(theme.text_primary)
    } else {
        to_rgba(theme.text_tertiary)
    };
    let actions_icon_color = if is_actions_open {
        to_hsla(theme.text_primary)
    } else {
        to_hsla(theme.text_tertiary)
    };
    let mut actions_btn = div()
        .id(SharedString::from(format!("atlas-group-actions-{key}")))
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "Toggle Actions drawer for {}",
            group.identity.name
        )))
        .flex_shrink_0()
        .h(logical_px(22.0))
        .px(logical_px(6.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(3.5))
        .cursor_pointer()
        .text_size(logical_px(10.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(actions_fg)
        .hover(move |s| s.bg(actions_hover_bg).text_color(actions_hover_fg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            cx.stop_propagation();
            shell.lanes_panel.atlases.toggle_actions(&actions_key);
            cx.notify();
        }))
        .child(
            CreoIcon::new(super::lanes_atlases::atlas_header_actions_icon())
                .size(CreoIconSize::Xs)
                .color(actions_icon_color),
        )
        .child(SharedString::from(actions_label));
    if is_actions_open {
        actions_btn = actions_btn.bg(to_rgba(theme.surface_bg_emphasis));
    }

    // 並び替え `↑` / `↓`: 待機中の見出しをすっきり保つため、見出しにホバーした時だけ見せる（先頭・末尾は無効）
    let hover_group = SharedString::from(format!("atlas-group-head-{key}"));
    let mut move_btns = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(1.0));
    for dir in [
        super::lanes_atlases::AtlasMoveDir::Up,
        super::lanes_atlases::AtlasMoveDir::Down,
    ] {
        let enabled = super::lanes_atlases::atlas_move_enabled(opts.displayed_keys, &key, dir);
        let (id_part, label) = match dir {
            super::lanes_atlases::AtlasMoveDir::Up => ("up", "Move Atlas group up"),
            super::lanes_atlases::AtlasMoveDir::Down => ("down", "Move Atlas group down"),
        };
        let mut btn = micro_ground_icon_btn(
            format!("atlas-group-move-{id_part}-{key}"),
            label,
            super::lanes_atlases::atlas_move_icon(dir),
            !enabled,
            &theme,
        )
        .opacity(0.0)
        .group_hover(hover_group.clone(), move |s| {
            s.opacity(if enabled { 0.42 } else { 0.22 })
        });
        if enabled {
            let displayed = opts.displayed_keys.to_vec();
            let move_key = key.clone();
            btn = btn
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    super::lanes_atlases::move_atlas_group(shell, &displayed, &move_key, dir, cx);
                }));
        }
        move_btns = move_btns.child(btn);
    }

    let header_row = div()
        .group(hover_group)
        .w_full()
        .min_w_0()
        .px(logical_px(2.0))
        .py(logical_px(2.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(4.0))
        .child(left_toggle)
        .child(move_btns)
        .child(actions_btn);

    let mut frame = div()
        .id(SharedString::from(format!("atlas-group-card-{key}")))
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .child(header_row);

    if is_actions_open {
        frame = frame.child(super::lanes_atlases::render_atlas_inline_actions_drawer(
            shell,
            &group.identity,
            opts.action_items,
            cx,
        ));
    }

    let render_member = |member_idx: usize,
                         member: &super::lanes_atlases::AtlasMember,
                         cx: &mut Context<VpShell>|
     -> AnyElement {
        let member_path = member.repo().path.clone();
        let secondary_badge = super::lanes_atlases::format_secondary_atlas_badge(
            group.secondary_atlases_of(&member_path),
        );
        let scope = RowScope {
            scope: &member_id_scope,
            atlas_badge: secondary_badge.as_deref(),
            row_idx: member_idx,
        };
        match member {
            super::lanes_atlases::AtlasMember::Running(proc_group) => {
                // Selected を開かない枠では、選択中の Repo も 1 行のコンパクト行
                let view_selected = if expands_here { selected_path } else { None };
                match (
                    processings_group_view(proc_group, view_selected),
                    opts.selected,
                ) {
                    (ProcessingGroupView::Selected, Some(focus)) => render_focus_repo_card(
                        shell,
                        focus,
                        FocusCardRenderOpts {
                            focus_gen: opts.focus_gen,
                            tree_expanded: opts.tree_expanded,
                            in_atlas: true,
                            scope,
                            pins: opts.pins,
                            first_free_pin: opts.first_free_pin,
                            metrics: opts.metrics,
                            reduced_motion: opts.reduced_motion,
                        },
                        cx,
                    ),
                    (ProcessingGroupView::RootOnly(idx), _) => match proc_group.rows.get(idx) {
                        Some(row) => render_flat_current_row(
                            shell,
                            scope,
                            row,
                            FlatRowOpts {
                                pinned_keys: opts.pinned_keys,
                                pins: opts.pins,
                                first_free_pin: opts.first_free_pin,
                                metrics: opts.metrics,
                            },
                            cx,
                        ),
                        None => div().into_any_element(),
                    },
                    (ProcessingGroupView::AllRows, _) => {
                        let mut stack = div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(logical_px(2.0));
                        for (sub_i, row) in proc_group.rows.iter().enumerate() {
                            let row_scope = RowScope {
                                scope: &member_id_scope,
                                atlas_badge: if sub_i == 0 {
                                    secondary_badge.as_deref()
                                } else {
                                    None
                                },
                                row_idx: member_idx * 100 + sub_i,
                            };
                            stack = stack.child(render_flat_current_row(
                                shell,
                                row_scope,
                                row,
                                FlatRowOpts {
                                    pinned_keys: opts.pinned_keys,
                                    pins: opts.pins,
                                    first_free_pin: opts.first_free_pin,
                                    metrics: opts.metrics,
                                },
                                cx,
                            ));
                        }
                        stack.into_any_element()
                    }
                    (ProcessingGroupView::Selected, None) => div().into_any_element(),
                }
            }
            super::lanes_atlases::AtlasMember::Paused(paused_repo) => render_paused_repo_row(
                shell,
                scope,
                &member_id_scope,
                member_idx,
                paused_repo,
                opts.metrics.repo_icon_size,
                cx,
            ),
        }
    };

    if is_collapsed {
        let visible = super::lanes_atlases::visible_atlas_members(
            group,
            true,
            selected_path,
            opts.expanded_key,
        );
        if !visible.is_empty() {
            let mut body = div()
                .w_full()
                .min_w_0()
                .px(logical_px(3.0))
                .pb(logical_px(3.0))
                .flex()
                .flex_col()
                .gap(logical_px(2.0));
            for (member_idx, member) in visible.into_iter().enumerate() {
                body = body.child(render_member(member_idx, member, cx));
            }
            frame = frame.child(body);
        }
    } else if !group.members.is_empty() {
        let display = super::lanes_atlases::resolve_atlas_group_display(
            group,
            selected_path,
            expands_here,
            shell.lanes_panel.is_sub_repo_group_expanded(&key),
            &shell.ui.sidebar_state,
            &shell.ui.wire_unread_counts,
        );
        let mut body = div()
            .w_full()
            .min_w_0()
            .px(logical_px(3.0))
            .pb(logical_px(3.0))
            .flex()
            .flex_col()
            .gap(logical_px(2.0));

        let mut next_idx = 0usize;
        for member in &display.primary {
            body = body.child(render_member(next_idx, member, cx));
            next_idx += 1;
        }

        if !display.sub.is_empty() {
            let sub_count = display.sub.len();
            let auto_expanded = display.auto_expanded;
            let sub_expanded = display.sub_expanded;
            let first_sub_name = display.sub.first().map(|m| {
                let badge = shell.repo_badge(&m.repo().path);
                badge.display_name(&m.repo().name)
            });
            let mut sub_toggle = div()
                .id(SharedString::from(format!("atlas-sub-repos-toggle-{key}")))
                .w_full()
                .min_w_0()
                .h(logical_px(20.0))
                .px(logical_px(4.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .flex()
                .items_center()
                .gap(logical_px(4.0))
                .child(
                    CreoIcon::new(super::lanes_atlases::atlas_group_chevron_icon(
                        !sub_expanded,
                    ))
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(theme.text_tertiary)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(logical_px(10.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(format!("Sub repos ({sub_count})"))),
                );
            if auto_expanded {
                // 自動展開中はクリックによる反転で状態が裏で汚染されないよう非対話にする
                sub_toggle = sub_toggle
                    .aria_label(SharedString::from(format!(
                        "{sub_count} sub repos in {} (auto-expanded while active or working)",
                        group.identity.name
                    )))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(logical_px(9.5))
                            .text_color(to_rgba(theme.text_tertiary))
                            .opacity(0.7)
                            .child("· auto"),
                    );
            } else {
                let sub_toggle_key = key.clone();
                let hover_bg = to_rgba(theme.surface_bg_emphasis);
                sub_toggle = sub_toggle
                    .role(Role::Button)
                    .aria_label(SharedString::from(if sub_expanded {
                        format!("Collapse {sub_count} sub repos in {}", group.identity.name)
                    } else {
                        format!("Expand {sub_count} sub repos in {}", group.identity.name)
                    }))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.lanes_panel.toggle_sub_repo_group(&sub_toggle_key);
                        cx.notify();
                    }));
            }
            if !sub_expanded && let Some(first_name) = first_sub_name {
                sub_toggle = sub_toggle.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(logical_px(10.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .opacity(0.7)
                        .child(SharedString::from(first_name)),
                );
            }
            body = body.child(sub_toggle);

            if sub_expanded {
                let mut sub_inner = div()
                    .w_full()
                    .min_w_0()
                    .pl(logical_px(6.0))
                    .border_l_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .flex()
                    .flex_col()
                    .gap(logical_px(1.5));
                for member in &display.sub {
                    sub_inner = sub_inner.child(render_member(next_idx, member, cx));
                    next_idx += 1;
                }
                // `w_full` + `ml` は Taffy で右端が 8px はみ出すため、外側ラッパーの `pl` でインデントする
                body = body.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pl(logical_px(8.0))
                        .child(sub_inner),
                );
            }
        }
        frame = frame.child(body);
    }

    frame.into_any_element()
}

/// ① `PINNED · #1–#8`（ピン済み 1 件以上のとき表示）と ② `OTHERS`（`ATLASES` + 未所属 `PROCs`）を
/// 1 本の共通縦スクロール（`flex_1`）の中に上下に並べて流す。
fn render_processings_shelf(
    shell: &VpShell,
    opts: ProcessingsShelfOpts<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let ProcessingsShelfOpts {
        pinned_entries,
        pinned_keys,
        atlas_memberships,
        atlas_groups,
        atlas_expanded_key,
        action_items,
        groups,
        offsets,
        scroll,
        selected,
        focus_gen,
        tree_expanded,
        reduced_motion,
        pins,
        first_free_pin,
        metrics,
        empty_text,
        has_unpromoted_paused,
    } = opts;
    let theme = cx.creo_theme();
    let count = groups.len();
    // 集計は畳んだ sub-lane も含めて、全 lane で数える
    let lanes = || {
        groups
            .iter()
            .flat_map(|g| g.rows.iter())
            .filter_map(|r| r.lane.as_ref())
    };
    let you_count = lanes()
        .filter(|l| is_lane_needs_you(&shell.ui.sidebar_state, &shell.ui.wire_unread_counts, l))
        .count();
    let working_count = lanes().filter(|l| is_lane_working(l)).count();

    let shelf = div()
        .id("lanes-processings-shelf")
        .w_full()
        .flex_1()
        .min_h_0()
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col();

    if pinned_entries.is_empty() && atlas_groups.is_empty() && groups.is_empty() {
        // 一覧ごと消えると hover の離脱が来ないので、ここで解いておく
        shell
            .lanes_panel
            .spatial
            .borrow_mut()
            .set_processings_hovered(false);
        let header_bar = render_section_header_bar(
            "lanes-processings-header",
            PROCS_HEADER_LABEL,
            0,
            0,
            0,
            false,
            &theme,
        );
        // ピン済み・昇格 Repo・稼働 Repo がすべて 0 件: 主領域に空表示を出し、PAUSED は下端に留める
        let empty = CreoScrollList::new("lanes-processings-empty")
            .gap(CreoListGap::S)
            .padding(SurfacePadding::S)
            .aria_label("Processing repositories")
            .empty_text(empty_text)
            .children(Vec::<AnyElement>::new());
        return shelf
            .child(div().px(logical_px(tokens::SPACING_XS)).child(header_bar))
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(empty),
            )
            .into_any_element();
    }

    if groups.is_empty() {
        shell
            .lanes_panel
            .spatial
            .borrow_mut()
            .set_processings_hovered(false);
    }

    let selected_path = selected.map(|f| f.repo.path.as_str());
    let mut rows = div()
        .id("lanes-processings-scroll")
        .role(Role::List)
        .aria_label("Pinned lanes, atlases, and processing repositories")
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(scroll)
        .px(logical_px(tokens::SPACING_XS))
        .pt(logical_px(2.0))
        .pb(logical_px(tokens::SPACING_XS))
        .flex()
        .flex_col()
        .gap(logical_px(PROCESSINGS_GAP_PX))
        // ホバー中は PROCs の熱対流の並びを凍結し、外れたら最新の並びへ席替えする
        .on_hover(cx.listener(|shell, hovered: &bool, _win, cx| {
            shell
                .lanes_panel
                .spatial
                .borrow_mut()
                .set_processings_hovered(*hovered);
            cx.notify();
        }));

    let has_pinned = !pinned_entries.is_empty();
    let atlas_other_count: usize = atlas_groups
        .iter()
        .map(|g| {
            g.members
                .iter()
                .map(|m| match m {
                    super::lanes_atlases::AtlasMember::Running(pg) => pg.rows.len(),
                    super::lanes_atlases::AtlasMember::Paused(_) => 1,
                })
                .sum::<usize>()
        })
        .sum();
    let procs_other_count: usize = groups.iter().map(|g| g.rows.len()).sum();
    let others_count = atlas_other_count + procs_other_count;

    // ── ① 最上段: PINNED · #1–#8（ピン済みが 1 件以上あるとき表示） ──
    if has_pinned {
        let pinned_you = pinned_entries
            .iter()
            .filter(|e| {
                shell
                    .ui
                    .sidebar_state
                    .lanes_by_repo
                    .get(&e.repo_path)
                    .and_then(|ls| ls.iter().find(|l| l.address.key() == e.lane_key))
                    .is_some_and(|l| {
                        is_lane_needs_you(&shell.ui.sidebar_state, &shell.ui.wire_unread_counts, l)
                    })
            })
            .count();
        rows = rows.child(render_pinned_section_header_bar(
            pinned_entries.len(),
            pinned_you,
            &theme,
        ));
        for entry in pinned_entries {
            let atlas_badge = atlas_memberships
                .get(&entry.repo_path)
                .map(super::lanes_atlases::format_repo_atlas_badge);
            let has_focus_card = selected_path == Some(entry.repo_path.as_str());
            if let Some(el) = render_pinned_lane_row(
                shell,
                entry,
                atlas_badge.as_deref(),
                has_focus_card,
                pins,
                metrics,
                cx,
            ) {
                rows = rows.child(el);
            }
        }
        // ── ② OTHERS 見出し（残り件数） ──
        rows = rows.child(render_section_header_bar(
            "lanes-others-header",
            OTHERS_HEADER_LABEL,
            others_count,
            0,
            0,
            true,
            &theme,
        ));
    }

    // ── ATLASES（primary Atlas のみ・0 件枠非表示） ──
    if !atlas_groups.is_empty() {
        let atlas_lanes = || {
            atlas_groups
                .iter()
                .flat_map(|g| g.members.iter())
                .filter_map(|m| match m {
                    super::lanes_atlases::AtlasMember::Running(pg) => Some(pg),
                    super::lanes_atlases::AtlasMember::Paused(_) => None,
                })
                .flat_map(|pg| pg.rows.iter())
                .filter_map(|r| r.lane.as_ref())
        };
        let atlas_you = atlas_lanes()
            .filter(|l| is_lane_needs_you(&shell.ui.sidebar_state, &shell.ui.wire_unread_counts, l))
            .count();
        let atlas_working = atlas_lanes().filter(|l| is_lane_working(l)).count();
        rows = rows.child(render_section_header_bar(
            "lanes-atlases-header",
            super::lanes_atlases::ATLASES_HEADER_LABEL,
            atlas_groups.len(),
            atlas_you,
            atlas_working,
            false,
            &theme,
        ));
        let displayed_keys = super::lanes_atlases::unpinned_atlas_keys(atlas_groups);
        let atlas_opts = AtlasGroupRenderOpts {
            action_items,
            displayed_keys: &displayed_keys,
            expanded_key: atlas_expanded_key,
            pinned_keys,
            selected,
            focus_gen,
            tree_expanded,
            reduced_motion,
            pins,
            first_free_pin,
            metrics,
        };
        for atlas_group in atlas_groups {
            rows = rows.child(render_atlas_group_card(shell, atlas_group, &atlas_opts, cx));
        }
    }

    // ── PROCs 見出し + 未昇格の稼働 Repo 一覧 ──
    rows = rows.child(render_section_header_bar(
        "lanes-processings-header",
        PROCS_HEADER_LABEL,
        count,
        you_count,
        working_count,
        !atlas_groups.is_empty(),
        &theme,
    ));

    if groups.is_empty() {
        let quiet_empty = if has_pinned && atlas_groups.is_empty() && has_unpromoted_paused {
            "未昇格の稼働中 lane はすべてピン留めされています（下の PAUSED から再開できます）"
        } else if has_pinned && atlas_groups.is_empty() {
            "稼働中の lane はすべてピン留めされています"
        } else if has_unpromoted_paused {
            "未昇格の稼働中 Repo はありません（下の PAUSED から再開できます）"
        } else {
            "未昇格の Repo はありません"
        };
        rows = rows.child(
            div()
                .w_full()
                .px(logical_px(tokens::SPACING_XS))
                .py(logical_px(tokens::SPACING_XS))
                .text_size(logical_px(10.5))
                .text_color(to_rgba(theme.text_tertiary))
                .child(quiet_empty),
        );
    } else {
        // item base_idx..: PROCs の Repo 1 つ = scroll の子 1 つ（`bounds_for_item(base + idx)` が塊の位置）
        for group in groups {
            let mut group_el = div()
                .relative()
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(logical_px(2.0));
            if let Some(dy) = offsets.get(&group.repo.path).copied() {
                group_el = group_el.top(logical_px(dy));
            }
            let view = processings_group_view(group, selected_path);
            group_el = match (view, selected) {
                (ProcessingGroupView::Selected, Some(focus)) => {
                    group_el.child(render_focus_repo_card(
                        shell,
                        focus,
                        FocusCardRenderOpts {
                            focus_gen,
                            tree_expanded,
                            in_atlas: false,
                            scope: RowScope::PROCS,
                            pins,
                            first_free_pin,
                            metrics,
                            reduced_motion,
                        },
                        cx,
                    ))
                }
                (ProcessingGroupView::RootOnly(idx), _) => match group.rows.get(idx) {
                    Some(row) => group_el.child(render_flat_current_row(
                        shell,
                        RowScope::PROCS,
                        row,
                        FlatRowOpts {
                            pinned_keys,
                            pins,
                            first_free_pin,
                            metrics,
                        },
                        cx,
                    )),
                    None => group_el,
                },
                (ProcessingGroupView::AllRows, _) => {
                    for (sub_i, row) in group.rows.iter().enumerate() {
                        let row_scope = RowScope {
                            scope: "procs",
                            atlas_badge: None,
                            row_idx: sub_i,
                        };
                        group_el = group_el.child(render_flat_current_row(
                            shell,
                            row_scope,
                            row,
                            FlatRowOpts {
                                pinned_keys,
                                pins,
                                first_free_pin,
                                metrics,
                            },
                            cx,
                        ));
                    }
                    group_el
                }
                // Selected なのに focus が無い組み合わせは起きない（selected_path は focus から作る）
                (ProcessingGroupView::Selected, None) => group_el,
            };
            rows = rows.child(group_el);
        }
    }

    shelf.child(rows).into_any_element()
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
    let now = Instant::now();

    let (auto_select, focus_gen, focus_tree_expanded, raw_partition) = {
        let mut spatial = shell.lanes_panel.spatial.borrow_mut();
        let auto_select = spatial.reconcile(&shell.ui.sidebar_state, now);
        let partition = partition_repos_and_lanes(&shell.ui.sidebar_state, &spatial);
        let focus_path = partition.focus().map(|f| f.repo.path.as_str());
        spatial.sync_focus_spotlight(focus_path);
        let focus_tree_expanded =
            focus_path.is_none_or(|path| !spatial.collapsed_focus_trees.contains(path));
        (
            auto_select,
            spatial.focus_spotlight_gen,
            focus_tree_expanded,
            partition,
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

    // ① PINNED · #1–#8 セット（find_available_pin_lane と同じ state == "running" && !optimistic_pausing 条件）
    let running_repo_paths: HashSet<&str> = {
        let spatial = shell.lanes_panel.spatial.borrow();
        shell
            .ui
            .sidebar_state
            .processes
            .iter()
            .filter(|p| {
                p.state.as_deref() == Some("running")
                    && !spatial.optimistic_pausing.contains_key(&p.path)
            })
            .map(|p| p.path.as_str())
            .collect()
    };
    let pinned_entries =
        collect_pinned_lane_entries(&shell.ui.sidebar_state, &pins, &running_repo_paths);
    let pinned_key_set = pinned_lane_key_set(&pinned_entries);

    // ② ATLASES への昇格（Q2 = 案 1）: ローカル `repos.kdl` `atlas` 属性 → `.vp.kdl` `creo { atlas }` の優先順。
    // 複数所属の Repo は Primary（先頭 1 つ）の枠だけに配置し、副 Atlas はバッジで補足する。
    let registration_order: Vec<String> = ordered_repos(&shell.ui.sidebar_state)
        .into_iter()
        .map(|r| r.path.clone())
        .collect();
    let atlas_specs: HashMap<String, Vec<String>> = shell
        .ui
        .sidebar_state
        .processes
        .iter()
        .filter_map(|repo| {
            let badge = shell.repo_badge(&repo.path);
            let specs = super::lanes_atlases::effective_atlas_specs(
                repo.atlas.as_deref(),
                &badge.creo_atlases,
            );
            (!specs.is_empty()).then(|| (repo.path.clone(), specs))
        })
        .collect();
    let catalog = &shell.ui.sidebar_state.activity.actions_atlases;
    let atlas_memberships: HashMap<String, super::lanes_atlases::RepoAtlasMembership> = atlas_specs
        .iter()
        .filter_map(|(path, specs)| {
            super::lanes_atlases::resolve_repo_atlases(specs, catalog).map(|m| (path.clone(), m))
        })
        .collect();
    let (partition, atlas_groups) = super::lanes_atlases::promote_to_atlases(
        raw_partition,
        &registration_order,
        &atlas_specs,
        catalog,
        &shell.ui.settings.atlas_order,
        &pins,
    );
    // Q1 = 案 A, Q3 = 案 1: 上段 PINNED に載った lane を下段 OTHERS（Atlas 枠・PROCs・Selected カード）から
    // lane 単位で完全除外し、0 件になった Repo 行・Atlas 枠を非表示にする（未ピン sibling があれば focus は維持）
    let partition = filter_pinned_from_partition(partition, &pinned_key_set);
    let atlas_groups =
        super::lanes_atlases::filter_pinned_from_atlases(atlas_groups, &pinned_key_set);
    // Q2 = 案 1: 各 Repo は Primary Atlas の 1 枠にだけ居る
    let atlas_home_keys: HashMap<String, String> = atlas_memberships
        .iter()
        .map(|(path, m)| (path.clone(), m.primary.key.clone()))
        .collect();
    let action_items = super::actions_panel::effective_actions(
        &shell.ui.sidebar_state.activity.actions,
        &shell.actions_panel.optimistic_done,
        &shell.actions_panel.pending_captures,
    );
    let open_drawer_item_count = shell
        .lanes_panel
        .atlases
        .open_actions
        .as_deref()
        .and_then(|open_key| {
            atlas_groups
                .iter()
                .find(|g| g.identity.key == open_key)
                .and_then(|g| {
                    super::actions_panel::open_actions_count_for_atlas_id(
                        &action_items,
                        g.identity.atlas_id.as_deref(),
                    )
                })
        })
        .unwrap_or(0);

    // ③ PROCs の並び（未昇格の稼働 Repo のみ）: ピン → needs_you → 熱対流。ホバー中は凍結、変わったら席替え
    let latest_groups = order_processing_groups(
        partition.processing.clone(),
        &ProcessingOrderInputs {
            state: &shell.ui.sidebar_state,
            wire_unread_counts: &shell.ui.wire_unread_counts,
            warmth: &shell.ui.persist.session.repo_warmth,
            now_ms: now_epoch_ms(),
        },
    );
    let latest_order: Vec<String> = latest_groups.iter().map(|g| g.repo.path.clone()).collect();
    let selected_path = partition.focus().map(|f| f.repo.path.clone());
    let atlas_expanded_key: Option<String> = selected_path
        .as_deref()
        .and_then(|p| atlas_home_keys.get(p).cloned());
    let prefix_len = if pinned_entries.is_empty() {
        0
    } else {
        // PINNED header + 各ピン行 + OTHERS header
        2 + pinned_entries.len()
    };
    let scroll_layout = super::lanes_atlases::compute_shared_scroll_layout_with_prefix(
        prefix_len,
        &atlas_groups,
        &atlas_home_keys,
    );
    let atlas_layout_sig = super::lanes_atlases::atlas_layout_signature(
        &super::lanes_atlases::AtlasLayoutSignatureInputs {
            atlas_groups: &atlas_groups,
            view: &shell.lanes_panel.atlases,
            selected_repo_path: selected_path.as_deref(),
            expanded_key: atlas_expanded_key.as_deref(),
            open_drawer_item_count,
            expanded_sub_repos: &shell.lanes_panel.expanded_sub_repo_groups,
            sidebar_state: &shell.ui.sidebar_state,
            wire_unread_counts: &shell.ui.wire_unread_counts,
        },
    );
    let inline_add_sub_repo = shell
        .lanes_panel
        .add_sub_repo
        .as_deref()
        .filter(|path| selected_path.as_deref() != Some(*path));
    let pinned_layout_sig = pinned_layout_signature(
        &pinned_entries,
        &shell.ui.sidebar_state,
        &atlas_memberships,
        inline_add_sub_repo,
    );
    let procs_row_counts = procs_rendered_row_counts(&latest_groups, selected_path.as_deref());
    let (
        display_order,
        start_flip,
        reveal_next_frame,
        flip_offsets,
        processings_scroll,
        paused_drawer_open,
        paused_drawer_gen,
        paused_scroll,
    ) = {
        let mut spatial = shell.lanes_panel.spatial.borrow_mut();
        // 視界外 reveal は前のコマの layout（並び・Selected の高さ）で測るので、記録を進める前に当てる
        let reveal_next_frame =
            apply_pending_processings_reveal(&mut spatial, selected_path.as_deref(), now);
        let selected_changed =
            spatial.observe_processings_selected_and_arm_reveal(selected_path.as_deref());
        let reveal_next_frame = reveal_next_frame || spatial.processings_pending_reveal.is_some();
        let order = spatial.resolve_processings_order(&latest_order);
        let atlas_shifted = spatial.last_atlas_layout_sig != atlas_layout_sig
            || spatial.last_pinned_layout_sig != pinned_layout_sig
            || spatial.last_procs_row_counts != procs_row_counts
            || spatial.processings_last_base_idx != scroll_layout.processings_base_idx;
        // Selected 切替または上段 PINNED / ATLASES / PROCs 行数の高さ変化があったコマは滑らせない
        let animate = !reduced_motion && !selected_changed && !atlas_shifted;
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
        spatial.processings_last_base_idx = scroll_layout.processings_base_idx;
        spatial.last_atlas_layout_sig = atlas_layout_sig;
        spatial.last_pinned_layout_sig = pinned_layout_sig;
        spatial.last_procs_row_counts = procs_row_counts;
        spatial.last_atlas_item_by_repo = scroll_layout.atlas_item_by_repo;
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
            spatial.paused_drawer_open,
            spatial.paused_drawer_gen,
            spatial.paused_scroll.clone(),
        )
    };
    if start_flip {
        schedule_flip_anim(shell, cx);
    }
    if reveal_next_frame {
        schedule_next_frame(cx);
    }
    let mut groups_by_path: HashMap<String, ProcessingRepoGroup> = latest_groups
        .into_iter()
        .map(|g| (g.repo.path.clone(), g))
        .collect();
    let processing_groups: Vec<ProcessingRepoGroup> = display_order
        .iter()
        .filter_map(|p| groups_by_path.remove(p))
        .collect();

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

    let empty_text = if total_repo_count == 0 {
        "登録済み Repo がありません（+ Repo でフォルダを追加）"
    } else {
        "稼働中の Repo はありません（下の PAUSED からワンクリックで再開）"
    };

    // ① PINNED · #1–#8 + ② OTHERS（ATLASES + PROCs、単一共通スクロール）
    let processings_shelf = render_processings_shelf(
        shell,
        ProcessingsShelfOpts {
            pinned_entries: &pinned_entries,
            pinned_keys: &pinned_key_set,
            atlas_memberships: &atlas_memberships,
            atlas_groups: &atlas_groups,
            atlas_expanded_key: atlas_expanded_key.as_deref(),
            action_items: &action_items,
            groups: &processing_groups,
            offsets: &flip_offsets,
            scroll: &processings_scroll,
            selected: partition.focus(),
            focus_gen,
            tree_expanded: focus_tree_expanded,
            reduced_motion,
            pins: &pins,
            first_free_pin,
            metrics,
            empty_text,
            has_unpromoted_paused: !partition.paused_repos.is_empty(),
        },
        cx,
    );

    // ③ PAUSED（0 件のときは非表示で高さ 0px）
    let paused_shelf = render_paused_shelf(
        shell,
        PausedShelfOpts {
            paused_repos: &partition.paused_repos,
            drawer_open: paused_drawer_open,
            drawer_gen: paused_drawer_gen,
            paused_scroll: &paused_scroll,
            reduced_motion,
            repo_icon_size: metrics.repo_icon_size,
        },
        cx,
    );

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(processings_shelf)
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
                                    shell.lanes_panel.open_wire_scope = None;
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
                                    shell.lanes_panel.open_links_scope = None;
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

    fn processing_group(path: &str, name: &str, lanes: &[&str]) -> ProcessingRepoGroup {
        let repo = test_repo(path, name, Some("running"));
        let rows = if lanes.is_empty() {
            vec![FlatCurrentLaneRow {
                repo: repo.clone(),
                lane: None,
                is_resuming: false,
            }]
        } else {
            lanes
                .iter()
                .map(|l| FlatCurrentLaneRow {
                    repo: repo.clone(),
                    lane: Some(test_lane(name, l)),
                    is_resuming: false,
                })
                .collect()
        };
        ProcessingRepoGroup { repo, rows }
    }

    #[test]
    fn inline_lane_panel_opens_only_in_the_frame_it_was_opened_from() {
        let key = ("/r/vp".to_string(), "vp/lane/lead".to_string());
        // 枠 A で開く
        let (open, scope, opened) = toggled_inline_lane_panel(None, None, key.clone(), "atlas-a");
        assert!(opened);
        assert!(inline_lane_panel_open_here(
            open.as_ref(),
            scope.as_deref(),
            &key,
            "atlas-a"
        ));
        assert!(
            !inline_lane_panel_open_here(open.as_ref(), scope.as_deref(), &key, "atlas-b"),
            "同じ lane でも別の Atlas 枠には出さない"
        );
        // 枠 B で押すと B へ移る（閉じない）
        let (open_b, scope_b, opened_b) =
            toggled_inline_lane_panel(open.as_ref(), scope.as_deref(), key.clone(), "atlas-b");
        assert!(opened_b);
        assert!(inline_lane_panel_open_here(
            open_b.as_ref(),
            scope_b.as_deref(),
            &key,
            "atlas-b"
        ));
        // 同じ枠でもう一度押すと閉じる
        let (closed, closed_scope, reopened) =
            toggled_inline_lane_panel(open_b.as_ref(), scope_b.as_deref(), key.clone(), "atlas-b");
        assert!(!reopened);
        assert_eq!((closed, closed_scope), (None, None));
        // 区画の記録が無い（外から開いた）ならどこでも出す
        assert!(inline_lane_panel_open_here(Some(&key), None, &key, "procs"));
    }

    #[test]
    fn processings_group_view_expands_only_the_selected_repo_in_place() {
        let alpha = processing_group("/repos/alpha", "alpha", &["lead", "feat-a"]);
        // 選択中の Repo は Selected カード
        assert_eq!(
            processings_group_view(&alpha, Some("/repos/alpha")),
            ProcessingGroupView::Selected
        );
        // 非選択は root 行 1 本だけ（sub-lane の個別行は出さない）
        assert_eq!(
            processings_group_view(&alpha, Some("/repos/beta")),
            ProcessingGroupView::RootOnly(0)
        );
        assert_eq!(
            processings_group_view(&alpha, None),
            ProcessingGroupView::RootOnly(0)
        );
    }

    #[test]
    fn processings_group_view_picks_lead_even_when_a_pinned_sub_lane_sorts_first() {
        // ピン順で sub-lane が先頭に来ても、非選択の 1 行は root（lead）
        let beta = processing_group("/repos/beta", "beta", &["feat-x", "lead", "feat-y"]);
        assert_eq!(
            processings_group_view(&beta, None),
            ProcessingGroupView::RootOnly(1)
        );
        // lane がまだ無い（起動中）なら仮置き行
        let gamma = processing_group("/repos/gamma", "gamma", &[]);
        assert_eq!(
            processings_group_view(&gamma, None),
            ProcessingGroupView::RootOnly(0)
        );
        // root が無い（sub-lane だけ）なら先頭行に倒す
        let delta = processing_group("/repos/delta", "delta", &["feat-z"]);
        assert_eq!(
            processings_group_view(&delta, None),
            ProcessingGroupView::RootOnly(0)
        );
    }

    #[test]
    fn non_selected_group_keeps_all_rows_for_needs_you_ordering() {
        // 描画は root 1 行に絞っても、group.rows は全 lane を保持する（並びと集計の入力）
        let mut state = SidebarState::default();
        for name in ["alpha", "beta"] {
            state
                .processes
                .push(test_repo(&format!("/repos/{name}"), name, Some("running")));
        }
        state
            .lanes_by_repo
            .insert("/repos/alpha".into(), vec![test_lane("alpha", "lead")]);
        state.lanes_by_repo.insert(
            "/repos/beta".into(),
            vec![test_lane("beta", "lead"), test_lane("beta", "feat-b")],
        );
        state.active_lane_address = Some("alpha/lane/lead".into());
        // 非選択 beta の sub-lane だけが needs_you
        state.awaiting_input.insert("beta/lane/feat-b".into(), true);

        let spatial = LanesSpatialState::new();
        let part = partition_repos_and_lanes(&state, &spatial);
        let beta = part
            .processing
            .iter()
            .find(|g| g.repo.path == "/repos/beta")
            .expect("beta group");
        assert_eq!(beta.rows.len(), 2);
        assert!(matches!(
            processings_group_view(beta, part.focus().map(|f| f.repo.path.as_str())),
            ProcessingGroupView::RootOnly(_)
        ));

        let unread = HashMap::new();
        let warmth = std::collections::BTreeMap::new();
        let ordered = order_processing_groups(
            part.processing.clone(),
            &ProcessingOrderInputs {
                state: &state,
                wire_unread_counts: &unread,
                warmth: &warmth,
                now_ms: 0,
            },
        );
        // sub-lane の needs_you で beta が先頭へ
        assert_eq!(ordered[0].repo.path, "/repos/beta");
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
    fn selected_change_arms_reveal_only_for_a_new_repo() {
        let mut s = LanesSpatialState::new();
        // 最初の描画は「変わった」扱いだが reveal はしない（起動直後にスクロール位置を動かさない）
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/a")));
        assert!(s.processings_pending_reveal.is_none());
        // 別の Repo に移ったら reveal を予約する
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/b")));
        assert_eq!(s.processings_pending_reveal.as_deref(), Some("/b"));
        // 同じ Repo のままなら予約を増やさない
        s.processings_pending_reveal = None;
        assert!(!s.observe_processings_selected_and_arm_reveal(Some("/b")));
        assert!(s.processings_pending_reveal.is_none());
        // 選択が消えたら予約も消す
        s.processings_pending_reveal = Some("/b".into());
        assert!(s.observe_processings_selected_and_arm_reveal(None));
        assert!(s.processings_pending_reveal.is_none());
        // 一度 Selected を見た後なら、全停止（None）からの再開（Some）では reveal を予約する
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/c")));
        assert_eq!(s.processings_pending_reveal.as_deref(), Some("/c"));
    }

    #[test]
    fn startup_none_frames_before_initial_selected_do_not_arm_reveal() {
        // VpShell 起動直後は daemon snapshot 到着前に None のコマが先に走る。
        // 最初の実 Selected（None -> Some("/a")）ではスクロール位置を動かさない
        let mut s = LanesSpatialState::new();
        assert!(!s.observe_processings_selected_and_arm_reveal(None));
        assert!(s.processings_pending_reveal.is_none());
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/a")));
        assert!(s.processings_pending_reveal.is_none());
        // その後に別の Repo へ切り替えたとき初めて reveal を予約する
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/b")));
        assert_eq!(s.processings_pending_reveal.as_deref(), Some("/b"));
    }

    #[test]
    fn pending_reveal_is_discarded_when_selection_already_moved_elsewhere() {
        let mut s = LanesSpatialState::new();
        let now = Instant::now();
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/a")));
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/b")));
        assert_eq!(s.processings_pending_reveal.as_deref(), Some("/b"));
        // 次のコマで /b の layout を測る前に /c へ切り替わった場合、/b の予約は即捨てる
        assert!(!apply_pending_processings_reveal(&mut s, Some("/c"), now));
        assert!(s.processings_pending_reveal.is_none());
        assert_eq!(s.processings_reveal_attempts, 0);
        // 同じコマで /c の予約が新しく立つ
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/c")));
        assert_eq!(s.processings_pending_reveal.as_deref(), Some("/c"));
    }

    #[test]
    fn pending_reveal_gives_up_after_max_unmeasured_attempts() {
        let mut s = LanesSpatialState::new();
        let now = Instant::now();
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/a")));
        assert!(s.observe_processings_selected_and_arm_reveal(Some("/b")));
        s.processings_last_order = vec!["/a".into(), "/b".into()];
        // 未レイアウトの ScrollHandle は bounds_for_item が None。上限未満は再試行を続ける
        for attempt in 1..PROCESSINGS_REVEAL_MAX_ATTEMPTS {
            assert!(apply_pending_processings_reveal(&mut s, Some("/b"), now));
            assert_eq!(s.processings_reveal_attempts, attempt);
            assert_eq!(s.processings_pending_reveal.as_deref(), Some("/b"));
        }
        // PROCESSINGS_REVEAL_MAX_ATTEMPTS 回目で予約を消して諦める
        assert!(!apply_pending_processings_reveal(&mut s, Some("/b"), now));
        assert_eq!(
            s.processings_reveal_attempts,
            PROCESSINGS_REVEAL_MAX_ATTEMPTS
        );
        assert!(s.processings_pending_reveal.is_none());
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

    // mem_1ChzXjcPgYUX3Cb8Dmqi2v: CURRENT 上縁は needs_you で引力、稼働で Settle、静かなら 0 RAF
    #[test]
    fn current_top_activity_prefers_needs_you_then_busy_then_calm() {
        let state = SidebarState::default();
        let chat_models = HashMap::new();
        let mut unread = HashMap::new();
        let lead = test_lane("/repos/vp", "lead");
        let sub = test_lane("/repos/vp", "sub");
        let focus = FocusRepoView {
            repo: test_repo("/repos/vp", "vp", Some("running")),
            root_lane: Some(lead.clone()),
            sub_lanes: vec![sub.clone()],
            is_resuming: false,
        };
        assert_eq!(
            current_top_activity(&focus, &state, &unread, &chat_models),
            AmbientFlowActivity::Calm
        );

        let mut working_sub = sub.clone();
        working_sub.flow_state = Some("working".into());
        let busy = FocusRepoView {
            sub_lanes: vec![working_sub],
            ..focus.clone()
        };
        assert_eq!(
            current_top_activity(&busy, &state, &unread, &chat_models),
            AmbientFlowActivity::Active
        );

        // sub-lane に未読 wire があれば、稼働中でも needs_you が勝つ
        unread.insert(sub.address.key(), 1);
        assert_eq!(
            current_top_activity(&busy, &state, &unread, &chat_models),
            AmbientFlowActivity::NeedsYou
        );
        assert_eq!(
            current_top_activity(&focus, &state, &unread, &chat_models),
            AmbientFlowActivity::NeedsYou
        );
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

        // ② PROCESSINGS: 選択中の beta も含めて全稼働 Repo を ordered_repos の順で（Q3 = B）
        let group_paths: Vec<&str> = part
            .processing
            .iter()
            .map(|g| g.repo.path.as_str())
            .collect();
        assert_eq!(
            group_paths,
            vec!["/repos/alpha", "/repos/beta", "/repos/gamma"]
        );
        let alpha_lanes: Vec<&str> = part.processing[0]
            .rows
            .iter()
            .filter_map(|r| r.lane.as_ref().map(|l| l.address.name.as_str()))
            .collect();
        assert_eq!(alpha_lanes, vec!["lead", "feat-a"]);
        // gamma は lane がまだ無いので仮置き行 1 本
        assert_eq!(part.processing[2].rows.len(), 1);
        assert!(part.processing[2].rows[0].lane.is_none());

        // ③ Paused repos separated cleanly
        let paused_names: Vec<&str> = part.paused_repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(paused_names, vec!["dormant", "idle-none"]);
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
            part.processing
                .iter()
                .map(|g| g.repo.path.clone())
                .collect()
        };

        // active なし → 先頭の稼働 Repo が CURRENT
        let first = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(
            first.focus().map(|f| f.repo.path.as_str()),
            Some("/repos/a")
        );

        // 末尾の c を選ぶと CURRENT は c。PROCESSINGS の元の並びは変わらない
        state.active_lane_address = Some("c/lane/lead".into());
        let last = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(order(&last), vec!["/repos/a", "/repos/b", "/repos/c"]);
        assert_eq!(last.focus().map(|f| f.repo.path.as_str()), Some("/repos/c"));

        // devices 表示中は active lane を見ず、先頭にフォールバック
        state.devices_active = true;
        let devices = partition_repos_and_lanes(&state, &spatial);
        assert_eq!(
            devices.focus().map(|f| f.repo.path.as_str()),
            Some("/repos/a")
        );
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
    fn flat_row_labels_lead_with_display_repo_name_for_root_and_lane_name_for_sub() {
        // root（lead）行: 一次認知は Repo の表示名。lead は地トーンで横に添えるだけ
        let root = flat_row_labels(
            display_repo_name("creo-memories"),
            &test_lane("creo-memories", "lead"),
            None,
        );
        assert_eq!(root.primary, "Creo Memories");
        assert_eq!(root.secondary, "lead");

        // sub-lane 行: 主役は sub-lane 名、地に Repo の表示名
        let sub = test_lane("ladyland", "starter-set-transport");
        assert!(is_sub_lane(&sub));
        let labels = flat_row_labels(display_repo_name("ladyland"), &sub, None);
        assert_eq!(labels.primary, "starter-set-transport");
        assert_eq!(labels.secondary, "Ladyland");
    }

    #[test]
    fn flat_row_labels_put_custom_session_title_in_the_lane_slot() {
        // root: Repo は主役のまま、地の lead 枠が session 名になる
        let root = flat_row_labels(
            display_repo_name("creo-memories"),
            &test_lane("creo-memories", "lead"),
            Some("設計"),
        );
        assert_eq!(root.primary, "Creo Memories");
        assert_eq!(root.secondary, "設計");
        // sub: session 名が主役、地に Repo
        let sub = test_lane("ladyland", "starter-set-transport");
        let labels = flat_row_labels(display_repo_name("ladyland"), &sub, Some("輸送の直し"));
        assert_eq!(labels.primary, "輸送の直し");
        assert_eq!(labels.secondary, "Ladyland");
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
        // PROCESSINGS は常時展開の主リスト。PAUSED を開閉してもホバー・凍結を壊さない
        let mut spatial = LanesSpatialState::new();
        assert!(!spatial.paused_drawer_open);
        spatial.set_processings_hovered(true);
        let _ = spatial.resolve_processings_order(&["/a".to_string()]);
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

        // ホバーしていないときは最新の並び（常時展開なので開閉は無い）
        assert_eq!(spatial.resolve_processings_order(&ab), ab);
        assert_eq!(spatial.resolve_processings_order(&ba), ba);

        // ホバー中は最初に見た並びのまま（新しい Repo は末尾へ）
        spatial.set_processings_hovered(true);
        assert_eq!(spatial.resolve_processings_order(&ab), ab);
        assert_eq!(spatial.resolve_processings_order(&ba), ab);
        let with_c = vec!["/c".to_string(), "/b".into(), "/a".into()];
        assert_eq!(
            spatial.resolve_processings_order(&with_c),
            vec!["/a", "/b", "/c"]
        );

        // ピン / ⏸ 操作をしたら、ホバー中でも最新へ
        spatial.refresh_processings_order();
        assert_eq!(spatial.resolve_processings_order(&with_c), with_c);

        // カーソルが外れたら最新へ
        assert_eq!(
            spatial.resolve_processings_order(&ab),
            with_c
                .iter()
                .filter(|p| ab.contains(p))
                .cloned()
                .collect::<Vec<_>>()
        );
        spatial.set_processings_hovered(false);
        assert_eq!(spatial.resolve_processings_order(&ab), ab);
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
        // Selected カード（高さ 240）と畳んだ行（高さ 24）が混ざった並びの席替え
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
        // Selected が切り替わるコマは animate = false で渡す（render_lanes_panel）。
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
        // ツリーの開閉で Selected カードの高さだけが変わっても、並びが同じなら席替えしない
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

    #[test]
    fn order_processing_groups_sorts_by_needs_you_then_warmth_ignoring_stale_raw_pins() {
        let mut state = SidebarState::default();
        for name in ["cold", "hot", "asking", "stale_pin"] {
            state
                .processes
                .push(test_repo(&format!("/r/{name}"), name, Some("running")));
        }
        state
            .lanes_by_repo
            .insert("/r/cold".into(), vec![test_lane("cold", "lead")]);
        state
            .lanes_by_repo
            .insert("/r/hot".into(), vec![test_lane("hot", "lead")]);
        state
            .lanes_by_repo
            .insert("/r/asking".into(), vec![test_lane("asking", "lead")]);
        state.lanes_by_repo.insert(
            "/r/stale_pin".into(),
            vec![
                test_lane("stale_pin", "lead"),
                test_lane("stale_pin", "b-sub"),
                test_lane("stale_pin", "a-sub"),
            ],
        );
        state.awaiting_input.insert("asking/lane/lead".into(), true);
        // stale_pin に旧ピンが残っていても、OTHERS 側は needs_you -> warmth の順（生 pins 非依存）
        let _stale_pins = sample_pins(vec![
            None,
            Some(("/r/stale_pin", "stale_pin/lane/b-sub")),
            None,
            None,
            None,
            Some(("/r/stale_pin", "stale_pin/lane/lead")),
        ]);
        let mut warmth = std::collections::BTreeMap::new();
        warmth.insert(
            "/r/hot".to_string(),
            crate::session_state::RepoWarmthEntry {
                heat_score: 3.0,
                last_heat_ms: 1_000,
            },
        );
        warmth.insert(
            "/r/cold".to_string(),
            crate::session_state::RepoWarmthEntry {
                heat_score: 0.5,
                last_heat_ms: 1_000,
            },
        );
        let wire = HashMap::new();
        let part = partition_repos_and_lanes(&state, &LanesSpatialState::new());
        let ordered = order_processing_groups(
            part.processing,
            &ProcessingOrderInputs {
                state: &state,
                wire_unread_counts: &wire,
                warmth: &warmth,
                now_ms: 1_000,
            },
        );
        let paths: Vec<&str> = ordered.iter().map(|g| g.repo.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/r/asking", "/r/hot", "/r/cold", "/r/stale_pin"]
        );
        // Repo 内も生 pins ではなく lead -> sub-lane（名前順）
        let lanes: Vec<&str> = ordered[3]
            .rows
            .iter()
            .filter_map(|r| r.lane.as_ref().map(|l| l.address.name.as_str()))
            .collect();
        assert_eq!(lanes, vec!["lead", "a-sub", "b-sub"]);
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
        let groups: Vec<&str> = part
            .processing
            .iter()
            .map(|g| g.repo.path.as_str())
            .collect();
        assert_eq!(groups, vec!["/repos/a", "/repos/b"]);

        // 0ms optimistic pause on running repo /repos/a
        spatial.mark_pausing("/repos/a", t0);
        let part_paused = partition_repos_and_lanes(&state, &spatial);
        let groups: Vec<&str> = part_paused
            .processing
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
    fn procs_header_label_is_the_short_name() {
        assert_eq!(PROCS_HEADER_LABEL, "PROCs");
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

    // mem_1Ci6gTED4r5JnMDivWCFAA: 第 1 段の幹の色・スイープ統一 & Repo 操作バー整理 & Sub-lane `⋯` メニュー削除動線
    #[test]
    fn focus_level1_trunk_flags_unify_with_lead_lane_and_fallback_to_calm_when_orphaned() {
        let mut state = SidebarState::default();
        let mut unread = HashMap::new();
        let mut lead = test_lane("vp", "lead");
        let sub = test_lane("vp", "feat-x");
        state.active_lane_address = Some(lead.address.key());

        let focus = FocusRepoView {
            repo: test_repo("/repos/vp", "vp", Some("running")),
            root_lane: Some(lead.clone()),
            sub_lanes: vec![sub.clone()],
            is_resuming: false,
        };
        // Lead 選択中: Repo ● 真下から ╰─ ◎ まで is_active = true の緑 1 本ライン
        assert_eq!(
            focus_level1_trunk_flags(&focus, &state, &unread),
            BranchFlags {
                is_active: true,
                is_working: false,
                is_needs_you: false,
            }
        );

        // Sub-lane 選択中でも Lead が working / needs_you なら第 1 段の幹も連動して流れる
        state.active_lane_address = Some(sub.address.key());
        lead.flow_state = Some("working".into());
        unread.insert(lead.address.key(), 1);
        let busy_lead_focus = FocusRepoView {
            root_lane: Some(lead.clone()),
            ..focus.clone()
        };
        assert_eq!(
            focus_level1_trunk_flags(&busy_lead_focus, &state, &unread),
            BranchFlags {
                is_active: false,
                is_working: true,
                is_needs_you: true,
            }
        );

        // OrphanSub のみの異常ケースでは共有地トーン（default）
        let orphan_focus = FocusRepoView {
            root_lane: None,
            ..busy_lead_focus
        };
        assert_eq!(
            focus_level1_trunk_flags(&orphan_focus, &state, &unread),
            BranchFlags::default()
        );
    }

    #[test]
    fn repo_header_and_paused_rows_drop_reload_and_trash_and_sub_lane_hides_trash_behind_more_menu()
    {
        // Repo ヘッダーは `Actions` / `+` / `⏸` の 3 アクションのみ（`↻` も `🗑` も無い）
        assert_eq!(
            focus_repo_header_actions(),
            &[
                FocusRepoHeaderAction::OpenActions,
                FocusRepoHeaderAction::AddSubLane,
                FocusRepoHeaderAction::PauseRepo,
            ]
        );
        // Repo ヘッダーの `Actions` アイコンは L-Rail の `NavSection::Actions`（Phosphor Tray）と 100% 同一正本
        assert_eq!(
            FocusRepoHeaderAction::OpenActions.icon(),
            super::super::lrail::section_icon(super::super::NavSection::Actions)
        );
        assert_eq!(
            FocusRepoHeaderAction::OpenActions.icon(),
            CreoIconName::Tray
        );
        assert_eq!(FocusRepoHeaderAction::AddSubLane.icon(), CreoIconName::Plus);
        assert_eq!(FocusRepoHeaderAction::PauseRepo.icon(), CreoIconName::Pause);
        assert_eq!(SUB_LANE_MORE_MENU_ICON, CreoIconName::DotsHorizontal);
        assert_eq!(SUB_LANE_DELETE_MENU_ICON, CreoIconName::Trash);
        // PAUSED 行も `⋯`（Atlas 昇格メニュー）+ `▶` バックグラウンド再開のみ（`🗑` 無し）
        assert_eq!(
            paused_repo_row_actions(),
            &[
                PausedRepoRowAction::AtlasMenu,
                PausedRepoRowAction::ResumeBackground,
            ]
        );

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

    #[test]
    fn focus_repo_header_actions_for_atlas_drops_duplicate_actions_button_and_keeps_trash_zero() {
        assert_eq!(
            focus_repo_header_actions_for(false),
            &[
                FocusRepoHeaderAction::OpenActions,
                FocusRepoHeaderAction::AddSubLane,
                FocusRepoHeaderAction::PauseRepo,
            ]
        );
        assert_eq!(
            focus_repo_header_actions_for(true),
            &[
                FocusRepoHeaderAction::AddSubLane,
                FocusRepoHeaderAction::PauseRepo,
            ],
            "ATLASES 内の Selected カードは重複する Actions を外し + / ⏸ の 2 ボタンのみ"
        );
        assert_eq!(
            paused_repo_row_actions(),
            &[
                PausedRepoRowAction::AtlasMenu,
                PausedRepoRowAction::ResumeBackground,
            ]
        );
        for action in paused_repo_row_actions() {
            assert_ne!(action.icon(), CreoIconName::Trash);
        }
        assert_eq!(
            PausedRepoRowAction::AtlasMenu.icon(),
            CreoIconName::DotsHorizontal
        );
        assert_eq!(
            PausedRepoRowAction::ResumeBackground.icon(),
            CreoIconName::Play
        );
    }

    #[test]
    fn resolve_reveal_scroll_item_idx_finds_both_procs_and_promoted_atlas_repos() {
        let procs = vec!["/r/other".to_string(), "/r/extra".to_string()];
        let atlas_map: HashMap<String, usize> =
            [("/r/vp".to_string(), 1), ("/r/creo".to_string(), 2)]
                .into_iter()
                .collect();
        assert_eq!(
            resolve_reveal_scroll_item_idx("/r/other", &procs, 4, &atlas_map),
            Some(4)
        );
        assert_eq!(
            resolve_reveal_scroll_item_idx("/r/extra", &procs, 4, &atlas_map),
            Some(5)
        );
        assert_eq!(
            resolve_reveal_scroll_item_idx("/r/vp", &procs, 4, &atlas_map),
            Some(1)
        );
        assert_eq!(
            resolve_reveal_scroll_item_idx("/r/unknown", &procs, 4, &atlas_map),
            None
        );
    }

    #[test]
    fn collect_pinned_lane_entries_orders_1_to_8_dedups_and_skips_invalid_or_world() {
        let mut state = SidebarState::default();
        state.activity.world_path = Some("/repos/world".into());
        let mut a = RepoPaneState::new("/repos/a", "a");
        a.state = Some("running".into());
        let mut b = RepoPaneState::new("/repos/b", "b");
        b.state = Some("running".into());
        let mut stopped = RepoPaneState::new("/repos/stopped", "stopped");
        stopped.state = Some("stopped".into());
        let mut world = RepoPaneState::new("/repos/world", "world");
        world.state = Some("running".into());
        state.processes = vec![a, b, stopped, world];
        state.lanes_by_repo.insert(
            "/repos/a".into(),
            vec![test_lane("a", "lead"), test_lane("a", "sub-1")],
        );
        state
            .lanes_by_repo
            .insert("/repos/b".into(), vec![test_lane("b", "lead")]);
        state
            .lanes_by_repo
            .insert("/repos/stopped".into(), vec![test_lane("stopped", "lead")]);
        state
            .lanes_by_repo
            .insert("/repos/world".into(), vec![test_lane("world", "lead")]);

        let running: HashSet<&str> = ["/repos/a", "/repos/b", "/repos/world"]
            .into_iter()
            .collect();
        let pins = sample_pins(vec![
            None,                                          // #1 empty
            Some(("/repos/b", "b/lane/lead")),             // #2 valid
            Some(("/repos/world", "world/lane/lead")),     // #3 world -> skip
            Some(("/repos/stopped", "stopped/lane/lead")), // #4 stopped -> skip
            Some(("/repos/b", "b/lane/lead")),             // #5 duplicate of #2 -> skip
            Some(("/repos/a", "a/lane/missing")),          // #6 missing lane -> skip
            Some(("/repos/a", "a/lane/sub-1")),            // #7 valid
        ]);

        let entries = collect_pinned_lane_entries(&state, &pins, &running);
        assert_eq!(
            entries,
            vec![
                PinnedLaneEntry {
                    slot: 2,
                    repo_path: "/repos/b".into(),
                    lane_key: "b/lane/lead".into(),
                },
                PinnedLaneEntry {
                    slot: 7,
                    repo_path: "/repos/a".into(),
                    lane_key: "a/lane/sub-1".into(),
                },
            ]
        );
    }

    #[test]
    fn filter_pinned_from_partition_dedups_by_lane_and_preserves_unpinned_siblings() {
        let mut state = SidebarState::default();
        let mut alpha = RepoPaneState::new("/repos/alpha", "alpha");
        alpha.state = Some("running".into());
        let mut beta = RepoPaneState::new("/repos/beta", "beta");
        beta.state = Some("running".into());
        state.processes = vec![alpha, beta];
        state.lanes_by_repo.insert(
            "/repos/alpha".into(),
            vec![
                test_lane("alpha", "lead"),
                test_lane("alpha", "sub-1"),
                test_lane("alpha", "sub-2"),
            ],
        );
        state
            .lanes_by_repo
            .insert("/repos/beta".into(), vec![test_lane("beta", "lead")]);
        // active lane is unpinned alpha/lead
        state.active_lane_address = Some("alpha/lane/lead".into());

        let spatial = LanesSpatialState::new();
        let part = partition_repos_and_lanes(&state, &spatial);

        // Q1 + Q3: alpha/sub-1 and beta/lead are pinned
        let pinned: HashSet<(String, String)> = [
            ("/repos/alpha".into(), "alpha/lane/sub-1".into()),
            ("/repos/beta".into(), "beta/lane/lead".into()),
        ]
        .into_iter()
        .collect();
        let filtered = filter_pinned_from_partition(part, &pinned);

        // beta is fully pinned -> dropped from Others
        assert_eq!(filtered.processing.len(), 1);
        assert_eq!(filtered.processing[0].repo.path, "/repos/alpha");
        let remaining_alpha: Vec<String> = filtered.processing[0]
            .rows
            .iter()
            .filter_map(|r| r.lane.as_ref().map(|l| l.address.key()))
            .collect();
        assert_eq!(remaining_alpha, vec!["alpha/lane/lead", "alpha/lane/sub-2"]);

        // Focus tree for alpha also drops pinned sub-1 while keeping lead and sub-2
        let focus = filtered.focus.expect("alpha focus remains");
        assert_eq!(
            focus.root_lane.as_ref().map(|l| l.address.key()),
            Some("alpha/lane/lead".into())
        );
        let focus_subs: Vec<String> = focus.sub_lanes.iter().map(|l| l.address.key()).collect();
        assert_eq!(focus_subs, vec!["alpha/lane/sub-2"]);
    }

    #[test]
    fn pinning_lead_keeps_unpinned_sub_lanes_in_focus_and_all_rows() {
        let mut state = SidebarState::default();
        let mut alpha = RepoPaneState::new("/repos/alpha", "alpha");
        alpha.state = Some("running".into());
        state.processes = vec![alpha];
        state.lanes_by_repo.insert(
            "/repos/alpha".into(),
            vec![
                test_lane("alpha", "lead"),
                test_lane("alpha", "sub-1"),
                test_lane("alpha", "sub-2"),
            ],
        );
        // Active lane is pinned lead -> H-1: focus stays with root_lane=None and remaining sub-lanes
        state.active_lane_address = Some("alpha/lane/lead".into());
        let spatial = LanesSpatialState::new();
        let part = partition_repos_and_lanes(&state, &spatial);
        let pinned: HashSet<(String, String)> = [("/repos/alpha".into(), "alpha/lane/lead".into())]
            .into_iter()
            .collect();
        let filtered = filter_pinned_from_partition(part, &pinned);
        let focus = filtered
            .focus
            .expect("H-1: focus remains when unpinned sibling lanes survive");
        assert!(focus.root_lane.is_none());
        let subs: Vec<String> = focus.sub_lanes.iter().map(|l| l.address.key()).collect();
        assert_eq!(subs, vec!["alpha/lane/sub-1", "alpha/lane/sub-2"]);
        assert_eq!(filtered.processing.len(), 1);
        assert_eq!(
            processings_group_view(&filtered.processing[0], None),
            ProcessingGroupView::AllRows
        );
    }

    #[test]
    fn unpinned_sub_lane_dot_tones_excludes_pinned_sub_lanes() {
        let mut state = SidebarState::default();
        let lanes = vec![
            test_lane("alpha", "lead"),
            test_lane("alpha", "sub-pinned"),
            test_lane("alpha", "sub-open"),
        ];
        state
            .awaiting_input
            .insert("alpha/lane/sub-pinned".into(), true);
        let unread = HashMap::new();
        let pinned: HashSet<(String, String)> =
            [("/repos/alpha".into(), "alpha/lane/sub-pinned".into())]
                .into_iter()
                .collect();
        let tones = unpinned_sub_lane_dot_tones("/repos/alpha", &lanes, &pinned, &state, &unread);
        assert_eq!(tones.len(), 1);
        assert_eq!(tones[0], ChildDotTone::Idle);
    }

    #[test]
    fn pinned_layout_signature_tracks_slot_lane_line2_and_inline_add_sub() {
        let mut state = SidebarState::default();
        let mut lane_no_branch = test_lane("alpha", "lead");
        lane_no_branch.branch = None;
        state
            .lanes_by_repo
            .insert("/repos/alpha".into(), vec![lane_no_branch]);
        let entries = vec![PinnedLaneEntry {
            slot: 1,
            repo_path: "/repos/alpha".into(),
            lane_key: "alpha/lane/lead".into(),
        }];
        let empty_memberships = HashMap::new();
        let base = pinned_layout_signature(&entries, &state, &empty_memberships, None);

        // Slot change alters signature
        let moved = vec![PinnedLaneEntry {
            slot: 2,
            repo_path: "/repos/alpha".into(),
            lane_key: "alpha/lane/lead".into(),
        }];
        assert_ne!(
            base,
            pinned_layout_signature(&moved, &state, &empty_memberships, None)
        );

        // Inline + Sub form opening under a pinned lead row alters signature
        assert_ne!(
            base,
            pinned_layout_signature(&entries, &state, &empty_memberships, Some("/repos/alpha"))
        );

        // Branch appearing (line2 toggled on) alters signature
        let mut lane_with_branch = test_lane("alpha", "lead");
        lane_with_branch.branch = Some("wip/test".into());
        state
            .lanes_by_repo
            .insert("/repos/alpha".into(), vec![lane_with_branch]);
        assert_ne!(
            base,
            pinned_layout_signature(&entries, &state, &empty_memberships, None)
        );
    }

    #[test]
    fn procs_rendered_row_counts_is_order_independent_and_tracks_all_rows_height() {
        let a = processing_group("/repos/a", "a", &["lead", "sub-1"]);
        let b = processing_group("/repos/b", "b", &["sub-1", "sub-2"]);
        let order_ab = vec![a.clone(), b.clone()];
        let order_ba = vec![b, a];
        let counts_ab = procs_rendered_row_counts(&order_ab, None);
        let counts_ba = procs_rendered_row_counts(&order_ba, None);
        // Reordering alone must not invalidate FLIP
        assert_eq!(counts_ab, counts_ba);
        assert_eq!(counts_ab.get("/repos/a"), Some(&1));
        assert_eq!(counts_ab.get("/repos/b"), Some(&2));

        // Same repo gaining a third orphaned sub-lane changes rendered height
        let b_grown = processing_group("/repos/b", "b", &["sub-1", "sub-2", "sub-3"]);
        let counts_grown = procs_rendered_row_counts(&[order_ab[0].clone(), b_grown], None);
        assert_ne!(counts_ab, counts_grown);
        assert_eq!(counts_grown.get("/repos/b"), Some(&3));
    }

    #[test]
    fn pinned_and_others_header_labels_match_spec() {
        assert_eq!(PINNED_HEADER_LABEL, "PINNED · #1–#8");
        assert_eq!(OTHERS_HEADER_LABEL, "OTHERS");
    }
}
