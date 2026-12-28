//! World Center view (`NavSection::World`) — Lanes の Repo 作業面と完全に分離された World 側の Center。
//!
//! - `WorldSelection::WorldAgent` / `WorldSubLane(addr)`:
//!   active lane が対象の World lane と一致しているときのみ既存の [`super::workspace::render_workspace`] を描画し、
//!   未接続・未起動・同期待ちのときは Repo lane を漏らさず World 専用の案内・起動カードを出す。
//! - `WorldSelection::BokkaBase`:
//!   常駐ローカル Agent 基地（歩荷くんアバター + 常駐状態 + Sync + 3 タブ: Overview / Models / Lab）。
//! - `WorldSelection::BokkaRole(role)`:
//!   役割別ボッカ画面（パンくず + アバター + ON/OFF スイッチ + 担当モデル情報 + 実行履歴 / 待機状態）。
//! - `WorldSelection::CustomBokka(id)`:
//!   育つ常駐 Bokka の会話と `CONTEXT.md` / `MEMORY.md`（[`super::bokka_companion`]）。

use std::collections::HashMap;
use std::time::Instant;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoPill, CreoPillSize, CreoPillVariant, CreoSegmented, CreoSegmentedSize,
    CreoSurface, CreoSwitch, CreoSwitchSize, CreoTheme, PresenceDot, PresenceState,
    SurfaceElevation, SurfacePadding, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Window, div,
};
use vp_bokka::overview::{BokkaOverview, ModelRow};
use vp_bokka::resident::{ResidentState, ResidentStatus, chat_model_rank};
use vp_bokka::{BokkaRole, RoleStates, SessionNamingBrain};
use vp_chains::{ChainRun, ChainRunState};

use super::NavSection;
use super::VpShell;
use super::bokka_bot::{self, BokkaSignals, TitleOutcome, bokka_mood, bokka_pose, bokka_speech};
use super::devices_panel::PinLaneTarget;
use super::lanes_panel::{is_sub_lane, ordered_repos};
use super::workspace::find_active_lane_in;
use super::world_panel::{
    bokka_resident_presence, bokka_resident_summary, bokka_title_activity,
    ensure_bokka_overview_fresh, ensure_bokka_tick, ensure_title_outcomes, resolve_world_root_lane,
    world_agent_status_label,
};
use crate::pane::SidebarState;

/// `World` セクション内で Center に表示する対象。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum WorldSelection {
    /// World の root lane（`Machine Agent`）。
    #[default]
    WorldAgent,
    /// World 配下の sub-lane（address key）。
    WorldSubLane(String),
    /// 常駐ローカル Agent 基地（`Bokka Base`）。
    BokkaBase,
    /// 対話常駐型ローカル SLM チャット（`Bokka Chat`）。
    BokkaChat,
    /// 役割別ボッカ画面（`Session Title` / `Topic Watch`）。
    BokkaRole(BokkaRole),
    /// ユーザーが生やした育つ常駐 Bokka（companion ID）。
    CustomBokka(String),
}

/// Center 画面ごとのスクロールハンドル。
#[derive(Default)]
pub(crate) struct WorldCenterState {
    pub(crate) base_scroll: ScrollHandle,
    pub(crate) role_scrolls: HashMap<BokkaRole, ScrollHandle>,
}

impl WorldCenterState {
    /// 役割ごとの独立したスクロールハンドルを返す。
    pub(crate) fn role_scroll(&mut self, role: BokkaRole) -> ScrollHandle {
        self.role_scrolls.entry(role).or_default().clone()
    }
}

/// `NavSection::World` と他セクションを行き来するときの状態遷移プラン（純粋）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct WorldTransitionPlan {
    /// `devices_panel.last_active_lane`（Repo 側の単一正本）に記憶すべき非 World lane。
    pub(crate) save_last_repo_lane: Option<PinLaneTarget>,
    /// `lane:select` IPC で選択し直すべき対象 `(repo_path, address)`。
    pub(crate) select_lane: Option<PinLaneTarget>,
    /// 復元できる稼働中 Repo lane が無い場合に `active_lane_address` をクリアするか。
    pub(crate) clear_active_lane: bool,
    /// 存在しない sub-lane を指していた場合などに補正する `WorldSelection`。
    pub(crate) corrected_selection: Option<WorldSelection>,
    /// `BokkaBase` / `BokkaRole` の履歴更新のため Chain runs を取り直すか。
    pub(crate) refresh_chains: bool,
}

/// 役割ノードの短い英語表示名（3 段ツリー・Center 見出し用）。
#[must_use]
pub(crate) const fn bokka_role_node_label(role: BokkaRole) -> &'static str {
    match role {
        BokkaRole::SessionNaming => "Session Title",
        BokkaRole::TopicShift => "Topic Watch",
    }
}

/// 役割ごとの説明文。
#[must_use]
pub(crate) const fn bokka_role_description(role: BokkaRole) -> &'static str {
    match role {
        BokkaRole::SessionNaming => {
            "会話の内容を読み取り、日本語（15 文字以内・体言止め）でセッション名を自動で付けます。"
        }
        BokkaRole::TopicShift => {
            "埋め込みモデルで会話の話題変化を検知し、必要になったときにセッション名の付け直しを促します。"
        }
    }
}

/// 役割ごとの担当モデルを `ResidentStatus` から選ぶ。
#[must_use]
pub(crate) fn bokka_role_assigned_model(
    role: BokkaRole,
    resident: Option<&ResidentStatus>,
) -> Option<&str> {
    let st = resident?;
    match role {
        BokkaRole::SessionNaming => st.chat_model.as_deref(),
        BokkaRole::TopicShift => st.embed_model.as_deref(),
    }
    .map(str::trim)
    .filter(|s| !s.is_empty())
}

/// 画面に出す担当モデル。命名の頭脳がクラウドなら、常駐のモデルではなくその頭脳。
#[must_use]
pub(crate) fn bokka_role_model_label(
    role: BokkaRole,
    states: RoleStates,
    resident: Option<&ResidentStatus>,
) -> Option<&str> {
    if role == BokkaRole::SessionNaming {
        match states.session_naming_brain {
            SessionNamingBrain::Local => {}
            SessionNamingBrain::Haiku => return Some("Claude Haiku（外部送信）"),
            SessionNamingBrain::Hydrogen => return Some("Gemini Hydrogen（外部送信）"),
        }
    }
    bokka_role_assigned_model(role, resident)
}

/// 命名の頭脳ごとの、会話がどこへ行くかの表示。
#[must_use]
pub(crate) const fn session_brain_disclosure(brain: SessionNamingBrain) -> &'static str {
    if brain.is_cloud() {
        "外部送信あり（会話断片を送信）"
    } else {
        "完全ローカル"
    }
}

/// 頭脳セレクタの項目（[`SessionNamingBrain::ALL`] の順）。
#[must_use]
pub(crate) fn session_brain_segment_labels() -> [String; 3] {
    SessionNamingBrain::ALL.map(|b| match b {
        SessionNamingBrain::Local => format!("{}（既定）", b.label()),
        _ => b.label().to_string(),
    })
}

/// 役割ごとのステータスラベル（3 段ツリー・一覧カード用）。
#[must_use]
pub(crate) const fn bokka_role_status_label(role: BokkaRole, states: RoleStates) -> &'static str {
    if !states.is_enabled(role) {
        "OFF"
    } else if !states.is_effective(role) {
        "休止"
    } else {
        "ON"
    }
}

/// 役割ごとのステータス pill バリアント。
#[must_use]
pub(crate) const fn bokka_role_status_variant(
    role: BokkaRole,
    states: RoleStates,
) -> CreoPillVariant {
    if !states.is_enabled(role) {
        CreoPillVariant::Neutral
    } else if !states.is_effective(role) {
        CreoPillVariant::Warning
    } else {
        CreoPillVariant::Success
    }
}

/// 役割ノードの `PresenceDot` 状態。
#[must_use]
pub(crate) const fn bokka_role_presence(
    role: BokkaRole,
    states: RoleStates,
    resident: Option<&ResidentStatus>,
) -> PresenceState {
    if !states.is_effective(role) {
        return PresenceState::Offline;
    }
    // クラウドの命名は常駐推論の状態に依らない。
    if matches!(role, BokkaRole::SessionNaming) && states.session_naming_brain.is_cloud() {
        return PresenceState::Online;
    }
    bokka_resident_presence(resident)
}

/// `(repo_path, address)` が World repo の lane かどうか（純粋）。
#[must_use]
pub(crate) fn is_world_lane_in(state: &SidebarState, repo_path: &str, address: &str) -> bool {
    let Some(world_path) = state
        .activity
        .world_path
        .as_deref()
        .filter(|p| !p.is_empty())
    else {
        return false;
    };
    repo_path == world_path
        || state
            .lanes_by_repo
            .get(world_path)
            .is_some_and(|lanes| lanes.iter().any(|l| l.address.key() == address))
}

/// `WorldSelection` に対応する World lane `(repo_path, address)` を解決する。
/// `WorldSubLane` が既に消えていれば `WorldAgent`（root lane）へフォールバックする。
#[must_use]
pub(crate) fn resolve_world_target_lane(
    state: &SidebarState,
    selection: &WorldSelection,
) -> (Option<PinLaneTarget>, Option<WorldSelection>) {
    match selection {
        WorldSelection::BokkaBase
        | WorldSelection::BokkaChat
        | WorldSelection::BokkaRole(_)
        | WorldSelection::CustomBokka(_) => (None, None),
        WorldSelection::WorldAgent => {
            let target = resolve_world_root_lane(state).map(|(wp, lane)| PinLaneTarget {
                path: wp.to_string(),
                address: lane.address.key(),
            });
            (target, None)
        }
        WorldSelection::WorldSubLane(addr) => {
            if let Some(world_path) = state
                .activity
                .world_path
                .as_deref()
                .filter(|p| !p.is_empty())
                && let Some(lanes) = state.lanes_by_repo.get(world_path)
                && lanes.iter().any(|l| l.address.key() == *addr)
            {
                return (
                    Some(PinLaneTarget {
                        path: world_path.to_string(),
                        address: addr.clone(),
                    }),
                    None,
                );
            }
            let fallback = resolve_world_root_lane(state).map(|(wp, lane)| PinLaneTarget {
                path: wp.to_string(),
                address: lane.address.key(),
            });
            (fallback, Some(WorldSelection::WorldAgent))
        }
    }
}

/// World Center で `workspace::render_workspace` を安全に描画してよい状態か。
/// active lane が World repo に属し、選択中の `WorldSelection` と一致しているときだけ `true`。
#[must_use]
pub(crate) fn world_center_matches_active_lane(
    state: &SidebarState,
    selection: &WorldSelection,
) -> bool {
    let Some((repo_path, lane)) = find_active_lane_in(state) else {
        return false;
    };
    let addr = lane.address.key();
    if !is_world_lane_in(state, repo_path, &addr) {
        return false;
    }
    match selection {
        WorldSelection::WorldAgent => {
            resolve_world_root_lane(state).is_some_and(|(_, root)| root.address.key() == addr)
        }
        WorldSelection::WorldSubLane(target_addr) => addr == *target_addr,
        WorldSelection::BokkaBase
        | WorldSelection::BokkaChat
        | WorldSelection::BokkaRole(_)
        | WorldSelection::CustomBokka(_) => false,
    }
}

/// `state.processes` 上で稼働中（`running`）の Repo かどうか。
/// 停止（`PAUSED`）や削除後も `lanes_by_repo` にキャッシュが残るため必ずここで絞る。
fn is_repo_running(state: &SidebarState, repo_path: &str) -> bool {
    state
        .processes
        .iter()
        .any(|proc| proc.path == repo_path && proc.state.as_deref() == Some("running"))
}

/// 稼働中 Repo に属する最初の非 World lane を返す（running lane を優先）。
#[must_use]
pub(crate) fn first_available_non_world_lane(state: &SidebarState) -> Option<PinLaneTarget> {
    let mut fallback: Option<PinLaneTarget> = None;
    for proc in ordered_repos(state) {
        if proc.state.as_deref() != Some("running") {
            continue;
        }
        let Some(lanes) = state.lanes_by_repo.get(&proc.path) else {
            continue;
        };
        for lane in lanes {
            let addr = lane.address.key();
            if is_world_lane_in(state, &proc.path, &addr) {
                continue;
            }
            let target = PinLaneTarget {
                path: proc.path.clone(),
                address: addr,
            };
            if lane.pid.is_some() || lane.state == "running" {
                return Some(target);
            }
            if fallback.is_none() {
                fallback = Some(target);
            }
        }
    }
    fallback
}

/// 記憶していた非 World lane が稼働中 Repo に実在すればそれを、無効/停止/未記録なら
/// 稼働中 Repo の最初の非 World lane を返す（全 Repo 停止中なら `None`）。
#[must_use]
pub(crate) fn resolve_repo_restore_lane(
    state: &SidebarState,
    last_repo_lane: Option<&PinLaneTarget>,
) -> Option<PinLaneTarget> {
    if let Some(last) = last_repo_lane
        && !is_world_lane_in(state, &last.path, &last.address)
        && is_repo_running(state, &last.path)
        && state
            .lanes_by_repo
            .get(&last.path)
            .is_some_and(|lanes| lanes.iter().any(|l| l.address.key() == last.address))
    {
        return Some(last.clone());
    }
    first_available_non_world_lane(state)
}

/// `NavSection` 遷移時の World / Lanes 2 面分離プランを計算する（純粋・テスト容易）。
#[must_use]
pub(crate) fn plan_world_section_transition(
    prev: NavSection,
    next: NavSection,
    state: &SidebarState,
    selection: &WorldSelection,
    last_repo_lane: Option<&PinLaneTarget>,
) -> WorldTransitionPlan {
    let mut plan = WorldTransitionPlan::default();

    // 非 World → World 進入
    if prev != NavSection::World && next == NavSection::World {
        if prev != NavSection::Devices
            && let Some((repo_path, lane)) = find_active_lane_in(state)
        {
            let addr = lane.address.key();
            if !is_world_lane_in(state, repo_path, &addr) {
                plan.save_last_repo_lane = Some(PinLaneTarget {
                    path: repo_path.to_string(),
                    address: addr,
                });
            }
        }
        match selection {
            WorldSelection::WorldAgent | WorldSelection::WorldSubLane(_) => {
                let (target, corrected) = resolve_world_target_lane(state, selection);
                plan.corrected_selection = corrected;
                if let Some(t) = target
                    && state.active_lane_address.as_deref() != Some(t.address.as_str())
                {
                    plan.select_lane = Some(t);
                }
            }
            WorldSelection::BokkaBase | WorldSelection::BokkaRole(_) => {
                plan.refresh_chains = true;
            }
            WorldSelection::BokkaChat | WorldSelection::CustomBokka(_) => {}
        }
        return plan;
    }

    // World / Devices → Lanes / Actions 復帰（World lane を漏らさない）
    if matches!(prev, NavSection::World | NavSection::Devices)
        && matches!(next, NavSection::Lanes | NavSection::Actions)
    {
        let active_is_world = find_active_lane_in(state).is_some_and(|(repo_path, lane)| {
            is_world_lane_in(state, repo_path, &lane.address.key())
        });
        if state.active_lane_address.is_none() || active_is_world {
            if let Some(restore) = resolve_repo_restore_lane(state, last_repo_lane) {
                plan.save_last_repo_lane = Some(restore.clone());
                plan.select_lane = Some(restore);
            } else if active_is_world {
                plan.clear_active_lane = true;
            }
        }
    }

    plan
}

/// `LanesLoaded` / `ActivityUpdate` 到着後に現在のセクションと active lane を整合させる（純粋）。
#[must_use]
pub(crate) fn reconcile_lanes_after_load(
    active_section: NavSection,
    state: &SidebarState,
    selection: &WorldSelection,
    last_repo_lane: Option<&PinLaneTarget>,
) -> WorldTransitionPlan {
    let mut plan = WorldTransitionPlan::default();
    match active_section {
        NavSection::World => match selection {
            WorldSelection::WorldAgent | WorldSelection::WorldSubLane(_) => {
                let (target, corrected) = resolve_world_target_lane(state, selection);
                plan.corrected_selection = corrected;
                let effective = plan.corrected_selection.as_ref().unwrap_or(selection);
                if !world_center_matches_active_lane(state, effective)
                    && let Some(t) = target
                {
                    plan.select_lane = Some(t);
                }
            }
            WorldSelection::BokkaBase
            | WorldSelection::BokkaChat
            | WorldSelection::BokkaRole(_)
            | WorldSelection::CustomBokka(_) => {}
        },
        NavSection::Lanes | NavSection::Actions => {
            let active_is_world = find_active_lane_in(state).is_some_and(|(repo_path, lane)| {
                is_world_lane_in(state, repo_path, &lane.address.key())
            });
            if active_is_world {
                if let Some(restore) = resolve_repo_restore_lane(state, last_repo_lane) {
                    plan.save_last_repo_lane = Some(restore.clone());
                    plan.select_lane = Some(restore);
                } else {
                    plan.clear_active_lane = true;
                }
            }
        }
        NavSection::Devices | NavSection::Settings => {}
    }
    plan
}

/// World Center の最外枠コンテナ。
/// `CreoEdgeShell` 内で `error_banner` 共存時も 100% 超過せず、子に縦方向の flex 高さを配る。
#[must_use]
pub(crate) fn world_center_page_shell() -> gpui::Div {
    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_col()
}

/// `CreoScrollList`（自身に `min_h_0` を持たず `flex_1` のみ）を直接包むホストコンテナ。
/// `display: flex; flex-direction: column; flex: 1; min-height: 0; overflow: hidden` を満たす。
#[must_use]
pub(crate) fn world_center_scroll_body_host() -> gpui::Div {
    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_col()
}

/// モデル一覧を Chat 系（翻訳専用を含む） / Embedding 系に分ける。
/// `mmproj` 等の補助ファイルと空名行はどちらからも除外する。
/// 翻訳専用モデルは `Models` タブで見えるよう Chat 系に残し、選択ガード側で非活性化する。
#[must_use]
pub(crate) fn split_models_by_kind(models: &[ModelRow]) -> (Vec<&ModelRow>, Vec<&ModelRow>) {
    let mut chat = Vec::new();
    let mut embed = Vec::new();
    for row in models {
        let key = super::bokka_models::model_lab_key(row);
        if super::bokka_models::is_embed_model_row(row) {
            embed.push(row);
        } else if !key.trim().is_empty()
            && !super::bokka_models::is_mmproj_model_row(row)
            && (super::bokka_models::is_translation_model_row(row)
                || chat_model_rank(&key).is_some())
        {
            chat.push(row);
        }
    }
    (chat, embed)
}

/// `session:title` の実行履歴を新しい順に並べて返す。
#[must_use]
pub(crate) fn filter_session_title_runs(runs: &[ChainRun]) -> Vec<&ChainRun> {
    let mut filtered: Vec<&ChainRun> = runs
        .iter()
        .filter(|r| r.chain_id == bokka_bot::TITLE_CHAIN_ID)
        .collect();
    filtered.sort_by_key(|r| {
        std::cmp::Reverse(
            r.finished_at_ms
                .or(r.started_at_ms)
                .unwrap_or(r.created_at_ms),
        )
    });
    filtered
}

/// `session:title` 履歴の実行時間を短く整形する。
#[must_use]
pub(crate) fn format_run_duration_ms(run: &ChainRun) -> Option<String> {
    let start = run.started_at_ms?;
    let end = run.finished_at_ms?;
    let ms = end.saturating_sub(start);
    if ms < 1_000 {
        Some(format!("{ms}ms"))
    } else if ms < 60_000 {
        let tenths = (ms + 50) / 100;
        Some(format!("{}.{}s", tenths / 10, tenths % 10))
    } else {
        let secs = ms / 1_000;
        Some(format!("{}m{}s", secs / 60, secs % 60))
    }
}

/// `session:title` 履歴の経過時刻を短く整形する。
#[must_use]
pub(crate) fn format_run_age(run: &ChainRun, now_ms: u64) -> String {
    let anchor = run
        .finished_at_ms
        .or(run.started_at_ms)
        .unwrap_or(run.created_at_ms);
    let age_ms = now_ms.saturating_sub(anchor);
    if age_ms < 60_000 {
        let secs = age_ms / 1_000;
        if secs == 0 {
            "now".to_string()
        } else {
            format!("{secs}s 前")
        }
    } else if age_ms < 3_600_000 {
        format!("{}m 前", age_ms / 60_000)
    } else if age_ms < 86_400_000 {
        format!("{}h 前", age_ms / 3_600_000)
    } else {
        format!("{}d 前", age_ms / 86_400_000)
    }
}

/// `ChainRunState` をラベルと pill バリアントへ変換する。
#[must_use]
pub(crate) const fn format_chain_state_label(
    state: &ChainRunState,
) -> (&'static str, CreoPillVariant) {
    match state {
        ChainRunState::Queued => ("Queued", CreoPillVariant::Neutral),
        ChainRunState::Running { .. } => ("Running", CreoPillVariant::Info),
        ChainRunState::Reborn { .. } => ("Reborn", CreoPillVariant::Warning),
        ChainRunState::Succeeded => ("Done", CreoPillVariant::Success),
        ChainRunState::Failed { .. } => ("Failed", CreoPillVariant::Error),
        ChainRunState::Cancelled => ("Cancelled", CreoPillVariant::Neutral),
    }
}

/// 履歴行の表示対象名（`"Session Title · "` 接頭辞を外す）。
#[must_use]
pub(crate) fn clean_title_run_target(label: &str) -> &str {
    let trimmed = label.trim();
    trimmed
        .strip_prefix("Session Title · ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
}

/// World sub-lane 名（表示用）を探す。
fn find_world_sub_lane_name(state: &SidebarState, target_addr: &str) -> String {
    if let Some(world_path) = state.activity.world_path.as_deref()
        && let Some(lanes) = state.lanes_by_repo.get(world_path)
        && let Some(lane) = lanes.iter().find(|l| l.address.key() == target_addr)
    {
        return if is_sub_lane(lane) {
            lane.address.name.clone()
        } else {
            "Machine Agent".to_string()
        };
    }
    target_addr.to_string()
}

// ── 描画 ────────────────────────────────────────────────────────────────────────────────────

pub(crate) fn render_world_center(
    shell: &mut VpShell,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let selection = shell.world_panel.selection.clone();
    match selection {
        WorldSelection::WorldAgent | WorldSelection::WorldSubLane(_) => {
            if world_center_matches_active_lane(&shell.ui.sidebar_state, &selection) {
                super::workspace::render_workspace(shell, window, cx)
            } else {
                hide_non_workspace_surfaces(shell, cx);
                render_world_lane_empty(shell, &selection, cx)
            }
        }
        WorldSelection::BokkaBase => {
            hide_non_workspace_surfaces(shell, cx);
            render_bokka_base_page(shell, cx)
        }
        WorldSelection::BokkaChat => {
            hide_non_workspace_surfaces(shell, cx);
            super::bokka_chat::render_bokka_chat_page(shell, window, cx)
        }
        WorldSelection::BokkaRole(role) => {
            hide_non_workspace_surfaces(shell, cx);
            render_bokka_role_page(shell, role, cx)
        }
        WorldSelection::CustomBokka(id) => {
            hide_non_workspace_surfaces(shell, cx);
            super::bokka_companion::render_companion_page(shell, &id, window, cx)
        }
    }
}

fn hide_non_workspace_surfaces(shell: &mut VpShell, cx: &mut Context<VpShell>) {
    shell.board_ui.clear_image_viewer(cx);
    shell.board_ui.hide_webview();
    crate::chat::view::sync_rendered_chats(
        &mut shell.chat_ui.scrolls,
        &mut shell.ui.chat_models,
        &[],
    );
    shell.pane_drag = None;
}

fn render_world_lane_empty(
    shell: &VpShell,
    selection: &WorldSelection,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let state = &shell.ui.sidebar_state;
    let world_path = state.activity.world_path.clone().filter(|p| !p.is_empty());
    let (resolved_target, corrected) = resolve_world_target_lane(state, selection);
    let is_sub_selection = matches!(selection, WorldSelection::WorldSubLane(_));
    let sub_missing = is_sub_selection && corrected.is_some();
    let title = match selection {
        WorldSelection::WorldSubLane(addr) => find_world_sub_lane_name(state, addr),
        _ => super::world_panel::WORLD_LEAD_LABEL.to_string(),
    };

    let description = if !state.activity.node_online {
        "Daemon に接続していないため、Machine Workspace を表示できません。"
    } else if world_path.is_none() {
        "Machine がまだ設定・接続されていません。接続が完了するとこの領域に Machine Agent が表示されます。"
    } else if sub_missing {
        "選択中の Machine sub-lane は見つかりません。Machine Agent へ戻れます。"
    } else if resolved_target.is_some() {
        if is_sub_selection {
            "Machine sub-lane の表示を同期しています。"
        } else {
            "Machine Agent の表示を同期しています。"
        }
    } else {
        "Machine Agent はまだ起動していません。下のボタンから起動リクエストを送信できます。"
    };

    let mut actions = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));

    if sub_missing {
        actions = actions.child(
            CreoButton::new("world-center-back-agent", "Machine Agent へ戻る")
                .variant(CreoButtonVariant::Primary)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.select_world_target(WorldSelection::WorldAgent, cx);
                })),
        );
    } else if resolved_target.is_some() {
        let reopen = selection.clone();
        actions = actions.child(
            CreoButton::new("world-center-open-target", "開く")
                .variant(CreoButtonVariant::Primary)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.select_world_target(reopen.clone(), cx);
                })),
        );
    } else if let Some(wp) = world_path
        && !is_sub_selection
        && resolve_world_root_lane(state).is_none()
    {
        let root_addr = format!("world/lane/{}", vp_paths::ROOT_LANE_NAME);
        actions = actions.child(
            CreoButton::new("world-center-start-agent", "Machine Agent を起動")
                .variant(CreoButtonVariant::Primary)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    let msg = serde_json::json!({
                        "t": "lane:restart",
                        "path": wp,
                        "address": root_addr,
                    })
                    .to_string();
                    shell.send_sidebar_ipc(&msg);
                    cx.notify();
                })),
        );
    }

    actions = actions.child(
        CreoButton::new("world-center-open-bokka", "Bokka Base を開く")
            .variant(CreoButtonVariant::Secondary)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.select_world_target(WorldSelection::BokkaBase, cx);
            })),
    );

    world_center_page_shell()
        .child(
            div()
                .id("world-center-lane-empty-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .min_w_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .child(
                    div()
                        .w_full()
                        .min_h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p(logical_px(tokens::SPACING_XL))
                        .child(
                            CreoSurface::new()
                                .elevation(SurfaceElevation::Card)
                                .padding(SurfacePadding::L)
                                .map_div(|d| {
                                    d.max_w(logical_px(500.0))
                                        .flex()
                                        .flex_col()
                                        .gap(logical_px(tokens::SPACING_S))
                                })
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(logical_px(tokens::SPACING_S))
                                        .child(
                                            CreoIcon::new(CreoIconName::Robot)
                                                .size(CreoIconSize::Custom(logical_px(20.0)))
                                                .color(to_hsla(theme.text_secondary)),
                                        )
                                        .child(
                                            div()
                                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_L))
                                                .font_weight(gpui::FontWeight::BOLD)
                                                .text_color(to_rgba(theme.text_primary))
                                                .child(SharedString::from(title)),
                                        )
                                        .child(
                                            CreoPill::new(world_agent_status_label(false))
                                                .variant(CreoPillVariant::Neutral)
                                                .size(CreoPillSize::S),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                        .text_color(to_rgba(theme.text_secondary))
                                        .child(description),
                                )
                                .child(actions),
                        ),
                ),
        )
        .into_any_element()
}

pub(crate) fn bokka_avatar_state(
    shell: &VpShell,
    overview: &BokkaOverview,
    cx: &mut Context<VpShell>,
) -> (
    bokka_bot::BokkaMood,
    bokka_bot::BokkaPose,
    bokka_bot::BokkaSpeech,
) {
    let wp = &shell.world_panel;
    let now = Instant::now();
    let title = bokka_title_activity(shell);
    let has_error = wp.last_bokka_error.is_some() || overview.config_error.is_some();
    let signals = BokkaSignals {
        resident: overview.resident.as_ref(),
        sync_in_flight: wp.sync_in_flight,
        chat_generating: shell.bokka_chat.is_generating(),
        title: &title,
        poked: wp.is_bokka_poked(now),
        has_error,
    };
    let mood = bokka_mood(&signals);
    let reduced_motion = cx.creo_reduced_motion();
    let pose_beat = if reduced_motion { 1 } else { wp.bokka_beat };
    let pose = bokka_pose(mood, pose_beat);
    let speech = bokka_speech(&signals, wp.bokka_poke_count.saturating_sub(1));
    ensure_bokka_tick(shell, mood, cx);
    (mood, pose, speech)
}

pub(crate) fn render_bokka_avatar_with_bubble(
    id: &'static str,
    shell: &VpShell,
    overview: &BokkaOverview,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> (AnyElement, AnyElement) {
    let (mood, pose, speech) = bokka_avatar_state(shell, overview, cx);

    let avatar = div()
        .id(id)
        .flex_shrink_0()
        .cursor_pointer()
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.world_panel.poke_bokka(Instant::now());
            cx.notify();
        }))
        .child(bokka_bot::render_bokka_avatar(mood, pose, theme))
        .into_any_element();

    let bubble = div()
        .max_w_full()
        .px(logical_px(8.0))
        .py(logical_px(3.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_1()
        .border_color(to_rgba(if speech.event_linked {
            theme.brand_primary
        } else {
            theme.surface_border_subtle
        }))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(if speech.event_linked {
            theme.text_primary
        } else {
            theme.text_secondary
        }))
        .truncate()
        .child(SharedString::from(speech.text))
        .into_any_element();

    (avatar, bubble)
}

fn render_bokka_base_page(shell: &mut VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let overview = ensure_bokka_overview_fresh(shell, cx);
    ensure_title_outcomes(shell, cx);

    let (chat_models, _embed_models) = split_models_by_kind(&overview.models);
    let active_chat_keys: Vec<String> = chat_models
        .iter()
        .filter(|row| super::bokka_models::is_lab_selectable_row(row))
        .map(|row| super::bokka_models::model_lab_key(row))
        .collect();
    if !shell.bokka_lab.core.running {
        shell
            .bokka_models
            .core
            .sync_lab_selection_to_active(&active_chat_keys);
    }

    let (avatar, bubble) =
        render_bokka_avatar_with_bubble("world-center-bokka-avatar", shell, &overview, &theme, cx);

    let resident = overview.resident.as_ref();
    let resident_dot = bokka_resident_presence(resident);
    let resident_summary = bokka_resident_summary(resident);
    let backend_label = resident
        .map(|s| s.backend.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("none");
    let sync_in_flight =
        shell.world_panel.sync_in_flight || shell.bokka_models.core.is_transfer_in_flight();
    let active_tab = shell.bokka_models.core.active_tab;
    let model_count = overview.models.len();
    let lab_count = shell.bokka_models.core.lab_selected_models.len();

    let header = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_M))
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_S))
                .min_w_0()
                .child(avatar)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap(logical_px(2.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(logical_px(tokens::SPACING_XS))
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_L))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(to_rgba(theme.text_primary))
                                        .child(super::world_panel::BOKKA_NODE_LABEL),
                                )
                                .child(
                                    PresenceDot::new("world-center-bokka-dot", resident_dot)
                                        .diameter(8.0),
                                )
                                .child(
                                    CreoPill::new(SharedString::from(resident_summary))
                                        .variant(match resident_dot {
                                            PresenceState::Online => CreoPillVariant::Success,
                                            PresenceState::Reconnecting => CreoPillVariant::Info,
                                            PresenceState::Grace => CreoPillVariant::Warning,
                                            PresenceState::Offline => CreoPillVariant::Neutral,
                                        })
                                        .size(CreoPillSize::S),
                                )
                                .child(
                                    CreoPill::new(SharedString::from(format!(
                                        "backend: {backend_label}"
                                    )))
                                    .variant(CreoPillVariant::Neutral)
                                    .size(CreoPillSize::S),
                                ),
                        )
                        .child(bubble),
                ),
        )
        .child(
            div().flex_shrink_0().child(
                CreoButton::new(
                    "world-center-bokka-sync",
                    if sync_in_flight { "Sync…" } else { "Sync" },
                )
                .variant(if overview.pins_synced {
                    CreoButtonVariant::Secondary
                } else {
                    CreoButtonVariant::Primary
                })
                .size(CreoButtonSize::S)
                .disabled(sync_in_flight)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    if shell.bokka_models.core.active_tab
                        != super::bokka_models::BokkaBaseTab::Models
                    {
                        shell.select_bokka_base_tab(super::bokka_models::BokkaBaseTab::Models, cx);
                    }
                    shell.trigger_bokka_sync(cx);
                })),
            ),
        );

    let tabs_bar =
        super::bokka_models::render_bokka_base_tabs(active_tab, model_count, lab_count, &theme, cx);

    let header_block = div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_L))
        .pt(logical_px(tokens::SPACING_L))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_S))
        .child(header)
        .child(tabs_bar);

    let body = match active_tab {
        super::bokka_models::BokkaBaseTab::Overview => {
            let mut summary_rows = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS));

            let info_line = |label: &'static str, value: String| {
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_S))
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .child(
                        div()
                            .w(logical_px(110.0))
                            .flex_shrink_0()
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(label),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(to_rgba(theme.text_secondary))
                            .child(SharedString::from(value)),
                    )
            };

            if let Some(st) = resident {
                if let Some(ep) = st.endpoint.as_deref().filter(|s| !s.is_empty()) {
                    summary_rows = summary_rows.child(info_line("Endpoint", ep.to_string()));
                }
                if let Some(cm) = st.chat_model.as_deref().filter(|s| !s.is_empty()) {
                    summary_rows = summary_rows.child(info_line("Chat model", cm.to_string()));
                }
                if let Some(em) = st.embed_model.as_deref().filter(|s| !s.is_empty()) {
                    summary_rows = summary_rows.child(info_line("Embed model", em.to_string()));
                }
                if !st.message.trim().is_empty() {
                    summary_rows =
                        summary_rows.child(info_line("Status message", st.message.clone()));
                }
            } else {
                summary_rows = summary_rows.child(info_line("Endpoint", "未起動".to_string()));
            }
            summary_rows = summary_rows.child(info_line(
                "Config",
                overview.config_path.display().to_string(),
            ));
            if !overview.models_dir.as_os_str().is_empty() {
                summary_rows = summary_rows.child(info_line(
                    "Models dir",
                    overview.models_dir.display().to_string(),
                ));
            }

            let mut summary_card = CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::M)
                .map_div(|d| {
                    d.w_full()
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
                        .flex_wrap()
                        .gap(logical_px(tokens::SPACING_S))
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child("基地ステータス"),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(logical_px(tokens::SPACING_XS))
                                .child(
                                    CreoButton::new(
                                        "world-center-quick-models",
                                        "モデル一覧を開く",
                                    )
                                    .variant(CreoButtonVariant::Secondary)
                                    .size(CreoButtonSize::S)
                                    .on_click(cx.listener(
                                        |shell, _ev, _win, cx| {
                                            shell.select_bokka_base_tab(
                                                super::bokka_models::BokkaBaseTab::Models,
                                                cx,
                                            );
                                        },
                                    )),
                                )
                                .child(
                                    CreoButton::new("world-center-quick-lab", "モデル比較ラボへ")
                                        .variant(CreoButtonVariant::Ghost)
                                        .size(CreoButtonSize::S)
                                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                                            shell.select_bokka_base_tab(
                                                super::bokka_models::BokkaBaseTab::Lab,
                                                cx,
                                            );
                                        })),
                                ),
                        ),
                )
                .child(summary_rows);

            if let Some(err) = shell
                .world_panel
                .last_bokka_error
                .as_deref()
                .or(overview.config_error.as_deref())
            {
                summary_card = summary_card.child(
                    div()
                        .mt(logical_px(tokens::SPACING_XS))
                        .px(logical_px(tokens::SPACING_S))
                        .py(logical_px(tokens::SPACING_XS))
                        .rounded(logical_px(tokens::RADIUS_S))
                        .border_1()
                        .border_color(to_rgba(theme.surface_border_subtle))
                        .bg(to_rgba(theme.surface_bg_subtle))
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoIcon::new(CreoIconName::Warning)
                                .size(CreoIconSize::Xs)
                                .color(to_hsla(theme.text_secondary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(err.to_string())),
                        ),
                );
            }

            // 配下のボッカ一覧カード
            let role_states = overview.role_states();
            let naming_enabled = role_states.is_enabled(BokkaRole::SessionNaming);
            let hover_bg = to_rgba(theme.surface_bg_emphasis);

            let mut roles_grid = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_S));

            // 対話常駐型 `Bokka Chat` カード（先頭）
            let chat_generating = shell.bokka_chat.is_generating();
            let chat_session_count = shell.bokka_chat.store.sessions().len();
            let chat_model_label = shell
                .bokka_chat
                .preferred_model_override()
                .map(|ov| format!("指定: {ov}"))
                .unwrap_or_else(|| {
                    resident
                        .and_then(|s| s.chat_model.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("未割当")
                        .to_string()
                });
            let chat_status_label = if chat_generating {
                "生成中"
            } else if resident.is_some_and(|s| s.state == ResidentState::Ready) {
                "Ready"
            } else {
                "待機"
            };
            let chat_status_variant = if chat_generating {
                CreoPillVariant::Info
            } else if resident.is_some_and(|s| s.state == ResidentState::Ready) {
                CreoPillVariant::Success
            } else {
                CreoPillVariant::Neutral
            };
            let chat_detail = if chat_generating {
                "応答を生成中…".to_string()
            } else if chat_session_count > 0 {
                format!("会話 {chat_session_count} 件")
            } else {
                "対話セッションを開く".to_string()
            };
            let chat_card = CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::M)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(logical_px(tokens::SPACING_M))
                        .hover(move |s| s.bg(hover_bg))
                })
                .child(
                    div()
                        .id("world-center-bokka-chat-card")
                        .flex_1()
                        .min_w_0()
                        .cursor_pointer()
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.select_world_target(WorldSelection::BokkaChat, cx);
                        }))
                        .flex()
                        .flex_col()
                        .gap(logical_px(4.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(logical_px(tokens::SPACING_XS))
                                .child(
                                    PresenceDot::new(
                                        "world-center-bokka-chat-dot",
                                        if chat_generating {
                                            PresenceState::Reconnecting
                                        } else {
                                            resident_dot
                                        },
                                    )
                                    .diameter(8.0),
                                )
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(to_rgba(theme.text_primary))
                                        .child(super::bokka_chat::BOKKA_CHAT_NODE_LABEL),
                                )
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                        .text_color(to_rgba(theme.text_tertiary))
                                        .child("対話常駐"),
                                )
                                .child(
                                    CreoPill::new(chat_status_label)
                                        .variant(chat_status_variant)
                                        .size(CreoPillSize::S),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(logical_px(tokens::SPACING_S))
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .child(SharedString::from(format!("model: {chat_model_label}")))
                                .child(SharedString::from("·"))
                                .child(SharedString::from(chat_detail)),
                        ),
                )
                .child(
                    div()
                        .id("world-center-bokka-chat-open")
                        .flex_shrink_0()
                        .p(logical_px(4.0))
                        .rounded(logical_px(tokens::RADIUS_S))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.select_world_target(WorldSelection::BokkaChat, cx);
                        }))
                        .child(
                            CreoIcon::new(CreoIconName::ChevronRight)
                                .size(CreoIconSize::Xs)
                                .color(to_hsla(theme.text_tertiary)),
                        ),
                );
            roles_grid = roles_grid.child(chat_card);

            for role in BokkaRole::ALL {
                let checked = role_states.is_enabled(role);
                let switch_disabled = role == BokkaRole::TopicShift && !naming_enabled;
                let status_label = bokka_role_status_label(role, role_states);
                let status_variant = bokka_role_status_variant(role, role_states);
                let role_dot = bokka_role_presence(role, role_states, resident);
                let model_label =
                    bokka_role_model_label(role, role_states, resident).unwrap_or("未割当");
                let latest_line = match role {
                    BokkaRole::SessionNaming => match bokka_title_activity(shell) {
                        bokka_bot::TitleActivity::Naming { target } => format!("命名中: {target}"),
                        bokka_bot::TitleActivity::JustNamed {
                            target,
                            title,
                            ago_secs,
                        } => format!("直近: {target} → 「{title}」（{ago_secs}s 前）"),
                        bokka_bot::TitleActivity::Quiet => {
                            let count =
                                filter_session_title_runs(&shell.rrail_ui.chains.runs).len();
                            if count > 0 {
                                format!("履歴 {count} 件")
                            } else {
                                "待機中".to_string()
                            }
                        }
                    },
                    BokkaRole::TopicShift => {
                        if !naming_enabled && checked {
                            "セッションの命名が OFF のため休止中".to_string()
                        } else if checked {
                            "話題変化の検知待機中".to_string()
                        } else {
                            "停止中".to_string()
                        }
                    }
                };

                let weak = cx.weak_entity();
                let switch_id =
                    SharedString::from(format!("world-center-role-switch-{}", role.id()));
                let card_id = SharedString::from(format!("world-center-role-card-{}", role.id()));
                let chevron_id =
                    SharedString::from(format!("world-center-role-open-{}", role.id()));

                let role_card = CreoSurface::new()
                    .elevation(SurfaceElevation::Card)
                    .padding(SurfacePadding::M)
                    .map_div(|d| {
                        d.w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(logical_px(tokens::SPACING_M))
                            .hover(move |s| s.bg(hover_bg))
                    })
                    .child(
                        div()
                            .id(card_id)
                            .flex_1()
                            .min_w_0()
                            .cursor_pointer()
                            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                shell.select_world_target(WorldSelection::BokkaRole(role), cx);
                            }))
                            .flex()
                            .flex_col()
                            .gap(logical_px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(logical_px(tokens::SPACING_XS))
                                    .child(
                                        PresenceDot::new(
                                            SharedString::from(format!(
                                                "world-center-role-dot-{}",
                                                role.id()
                                            )),
                                            role_dot,
                                        )
                                        .diameter(8.0),
                                    )
                                    .child(
                                        div()
                                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(to_rgba(theme.text_primary))
                                            .child(bokka_role_node_label(role)),
                                    )
                                    .child(
                                        div()
                                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                            .text_color(to_rgba(theme.text_tertiary))
                                            .child(role.label_ja()),
                                    )
                                    .child(
                                        CreoPill::new(status_label)
                                            .variant(status_variant)
                                            .size(CreoPillSize::S),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(logical_px(tokens::SPACING_S))
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                    .text_color(to_rgba(theme.text_secondary))
                                    .child(SharedString::from(format!("model: {model_label}")))
                                    .child(SharedString::from("·"))
                                    .child(SharedString::from(latest_line)),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_S))
                            .child(
                                CreoSwitch::new(switch_id, checked)
                                    .size(CreoSwitchSize::S)
                                    .disabled(switch_disabled)
                                    .on_change(move |next, _win, cx| {
                                        let next_val = *next;
                                        let _ = weak.update(cx, |shell, cx| {
                                            shell.toggle_bokka_role(role, next_val, cx);
                                        });
                                    }),
                            )
                            .child(
                                div()
                                    .id(chevron_id)
                                    .p(logical_px(4.0))
                                    .rounded(logical_px(tokens::RADIUS_S))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(hover_bg))
                                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                        shell.select_world_target(
                                            WorldSelection::BokkaRole(role),
                                            cx,
                                        );
                                    }))
                                    .child(
                                        CreoIcon::new(CreoIconName::ChevronRight)
                                            .size(CreoIconSize::Xs)
                                            .color(to_hsla(theme.text_tertiary)),
                                    ),
                            ),
                    );
                roles_grid = roles_grid.child(role_card);
            }

            let roles_section = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child("配下のボッカ"),
                )
                .child(roles_grid);

            let models_summary_card = CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::M)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap(logical_px(tokens::SPACING_S))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoIcon::new(CreoIconName::Cpu)
                                .size(CreoIconSize::S)
                                .color(to_hsla(theme.text_secondary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(format!(
                                    "モデル一覧（チャット / Embedding） ({model_count})"
                                ))),
                        )
                        .child(
                            CreoPill::new(if overview.pins_synced {
                                "同期済み"
                            } else {
                                "未同期あり"
                            })
                            .variant(if overview.pins_synced {
                                CreoPillVariant::Success
                            } else {
                                CreoPillVariant::Warning
                            })
                            .size(CreoPillSize::S),
                        ),
                )
                .child(
                    CreoButton::new("world-center-open-models-tab", "モデル一覧を開く")
                        .variant(CreoButtonVariant::Primary)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.select_bokka_base_tab(
                                super::bokka_models::BokkaBaseTab::Models,
                                cx,
                            );
                        })),
                );

            super::bokka_models::render_bokka_tab_scroll(
                "world-center-bokka-base-scroll",
                &shell.world_center.base_scroll,
                vec![
                    summary_card.into_any_element(),
                    roles_section.into_any_element(),
                    models_summary_card.into_any_element(),
                ],
            )
        }
        super::bokka_models::BokkaBaseTab::Models => {
            let items = super::bokka_models::render_bokka_models_tab(shell, &overview, &theme, cx);
            super::bokka_models::render_bokka_tab_scroll(
                "world-center-bokka-models-scroll",
                &shell.bokka_models.models_scroll,
                items,
            )
        }
        super::bokka_models::BokkaBaseTab::Lab => {
            let items = super::bokka_models::render_bokka_lab_tab(shell, &overview, &theme, cx);
            super::bokka_models::render_bokka_tab_scroll(
                "world-center-bokka-lab-scroll",
                &shell.bokka_models.lab_scroll,
                items,
            )
        }
    };

    world_center_page_shell()
        .child(header_block)
        .child(world_center_scroll_body_host().child(body))
        .into_any_element()
}

fn render_session_brain_card(
    brain: SessionNamingBrain,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let selected = SessionNamingBrain::ALL
        .iter()
        .position(|b| *b == brain)
        .unwrap_or(0);
    let selector = CreoSegmented::new(
        "world-center-session-brain",
        session_brain_segment_labels(),
        selected,
    )
    .size(CreoSegmentedSize::S)
    .full_width(true)
    .aria_label("命名の頭脳")
    .on_select(cx.listener(|shell, idx, _win, cx| {
        if let Some(next) = SessionNamingBrain::ALL.get(*idx) {
            shell.select_session_naming_brain(*next, cx);
        }
    }));
    CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_S))
        })
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .text_color(to_rgba(theme.text_primary))
                        .child("命名の頭脳"),
                )
                .child(
                    CreoPill::new(session_brain_disclosure(brain))
                        .variant(if brain.is_cloud() {
                            CreoPillVariant::Warning
                        } else {
                            CreoPillVariant::Success
                        })
                        .size(CreoPillSize::S),
                ),
        )
        .child(selector)
        .into_any_element()
}

fn render_bokka_role_page(
    shell: &mut VpShell,
    role: BokkaRole,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let role_scroll = shell.world_center.role_scroll(role);
    let theme = shell.creo_theme(cx);
    let overview = ensure_bokka_overview_fresh(shell, cx);
    ensure_title_outcomes(shell, cx);
    if role == BokkaRole::SessionNaming {
        super::world_panel::ensure_title_history_outcomes(shell, cx);
    }

    let role_states = overview.role_states();
    let naming_enabled = role_states.is_enabled(BokkaRole::SessionNaming);
    let checked = role_states.is_enabled(role);
    let switch_disabled = role == BokkaRole::TopicShift && !naming_enabled;
    let status_label = bokka_role_status_label(role, role_states);
    let status_variant = bokka_role_status_variant(role, role_states);
    let resident = overview.resident.as_ref();
    let role_dot = bokka_role_presence(role, role_states, resident);
    let model_label = bokka_role_model_label(role, role_states, resident).unwrap_or("未割当");
    // 常駐の計測値はクラウドの命名には当たらない。
    let latency_label = resident
        .filter(|_| {
            role != BokkaRole::SessionNaming || !role_states.session_naming_brain.is_cloud()
        })
        .and_then(|s| s.latency_ms)
        .map_or_else(|| "—".to_string(), |ms| format!("{ms}ms"));

    let (avatar, bubble) =
        render_bokka_avatar_with_bubble("world-center-role-avatar", shell, &overview, &theme, cx);

    let breadcrumb = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .child(
            div()
                .id("world-center-breadcrumb-base")
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(logical_px(3.0))
                .text_color(to_rgba(theme.text_secondary))
                .hover(move |s| s.text_color(to_rgba(theme.text_primary)))
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.select_world_target(WorldSelection::BokkaBase, cx);
                }))
                .child(
                    CreoIcon::new(CreoIconName::ArrowLeft)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_secondary)),
                )
                .child(super::world_panel::BOKKA_NODE_LABEL),
        )
        .child(
            CreoIcon::new(CreoIconName::ChevronRight)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_tertiary)),
        )
        .child(
            div()
                .text_color(to_rgba(theme.text_primary))
                .font_weight(gpui::FontWeight::MEDIUM)
                .child(bokka_role_node_label(role)),
        );

    let weak = cx.weak_entity();
    let switch_id = SharedString::from(format!("world-center-detail-switch-{}", role.id()));
    let header = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_M))
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_S))
                .min_w_0()
                .child(avatar)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap(logical_px(2.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(logical_px(tokens::SPACING_XS))
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_L))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(to_rgba(theme.text_primary))
                                        .child(bokka_role_node_label(role)),
                                )
                                .child(
                                    PresenceDot::new("world-center-detail-dot", role_dot)
                                        .diameter(8.0),
                                )
                                .child(
                                    CreoPill::new(status_label)
                                        .variant(status_variant)
                                        .size(CreoPillSize::S),
                                ),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(role.label_ja()),
                        )
                        .child(bubble),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .child(if checked { "有効" } else { "無効" }),
                )
                .child(
                    CreoSwitch::new(switch_id, checked)
                        .size(CreoSwitchSize::S)
                        .disabled(switch_disabled)
                        .on_change(move |next, _win, cx| {
                            let next_val = *next;
                            let _ = weak.update(cx, |shell, cx| {
                                shell.toggle_bokka_role(role, next_val, cx);
                            });
                        }),
                ),
        );

    let mut info_card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_S))
        })
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .text_color(to_rgba(theme.text_secondary))
                .child(bokka_role_description(role)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap(logical_px(tokens::SPACING_M))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            div()
                                .text_color(to_rgba(theme.text_tertiary))
                                .child("担当モデル:"),
                        )
                        .child(
                            div()
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(model_label.to_string())),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            div()
                                .text_color(to_rgba(theme.text_tertiary))
                                .child("レイテンシ:"),
                        )
                        .child(
                            div()
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(latency_label)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            div()
                                .text_color(to_rgba(theme.text_tertiary))
                                .child("常駐状態:"),
                        )
                        .child(
                            div()
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(bokka_resident_summary(resident))),
                        ),
                ),
        );

    if checked && !role_states.is_effective(role) {
        info_card = info_card.child(
            div()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_S))
                .bg(to_rgba(theme.surface_bg_subtle))
                .border_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child("セッションの命名（Session Title）が OFF のため、現在は休止中です。"),
        );
    }

    let brain_card = (role == BokkaRole::SessionNaming)
        .then(|| render_session_brain_card(role_states.session_naming_brain, &theme, cx));

    let body_section = match role {
        BokkaRole::SessionNaming => render_session_title_history_card(shell, &theme, cx),
        BokkaRole::TopicShift => render_topic_watch_standby_card(role_states, resident, &theme),
    };

    let scroll = super::bokka_models::render_bokka_tab_scroll(
        "world-center-bokka-role-scroll",
        &role_scroll,
        [
            Some(breadcrumb.into_any_element()),
            Some(header.into_any_element()),
            Some(info_card.into_any_element()),
            brain_card,
            Some(body_section),
        ]
        .into_iter()
        .flatten()
        .collect(),
    );
    world_center_page_shell()
        .child(world_center_scroll_body_host().child(scroll))
        .into_any_element()
}

fn render_session_title_history_card(
    shell: &VpShell,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let now_ms = vp_chains::run::now_ms();
    let runs = filter_session_title_runs(&shell.rrail_ui.chains.runs);
    let shown: Vec<&ChainRun> = runs.into_iter().take(30).collect();

    let mut list = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    if shown.is_empty() {
        list = list.child(
            div()
                .py(logical_px(tokens::SPACING_M))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("session:title の実行履歴はまだありません。"),
        );
    } else {
        for (idx, run) in shown.iter().enumerate() {
            let (state_label, state_variant) = format_chain_state_label(&run.state);
            let target = clean_title_run_target(&run.label).to_string();
            let outcome_text = match shell.world_panel.title_outcome(&run.run_id) {
                Some(TitleOutcome::Applied(t)) => format!("→ {t}"),
                Some(TitleOutcome::NotApplied) => "変更なし / スキップ".to_string(),
                None => match run.state {
                    ChainRunState::Running { .. } => "命名中…".to_string(),
                    ChainRunState::Reborn { .. } => "一時停止中".to_string(),
                    ChainRunState::Queued => "待機中".to_string(),
                    ChainRunState::Failed { ref error, .. } => error.clone(),
                    _ => "—".to_string(),
                },
            };
            let duration_text = format_run_duration_ms(run).unwrap_or_else(|| "—".to_string());
            let age_text = format_run_age(run, now_ms);

            list = list.child(
                div()
                    .id(SharedString::from(format!("bokka-title-run-{idx}")))
                    .w_full()
                    .px(logical_px(tokens::SPACING_S))
                    .py(logical_px(tokens::SPACING_XS))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .bg(to_rgba(theme.surface_surface))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_S))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_XS))
                            .min_w_0()
                            .child(
                                CreoPill::new(state_label)
                                    .variant(state_variant)
                                    .size(CreoPillSize::S),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .gap(logical_px(1.0))
                                    .child(
                                        div()
                                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(to_rgba(theme.text_primary))
                                            .truncate()
                                            .child(SharedString::from(target)),
                                    )
                                    .child(
                                        div()
                                            .text_size(logical_px(10.0))
                                            .text_color(to_rgba(theme.text_secondary))
                                            .truncate()
                                            .child(SharedString::from(outcome_text)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_S))
                            .text_size(logical_px(10.0))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(SharedString::from(duration_text))
                            .child(SharedString::from(age_text)),
                    ),
            );
        }
    }

    CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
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
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(format!(
                            "稼働ログ / 実行履歴 ({})",
                            shown.len()
                        ))),
                )
                .child(
                    CreoButton::new("world-center-title-refresh", "更新")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.refresh_chain_runs(cx);
                            cx.notify();
                        })),
                ),
        )
        .child(list)
        .into_any_element()
}

fn render_topic_watch_standby_card(
    role_states: RoleStates,
    resident: Option<&ResidentStatus>,
    theme: &CreoTheme,
) -> AnyElement {
    let message = if !role_states.is_enabled(BokkaRole::TopicShift) {
        "Topic Watch は OFF です。右上のスイッチを ON にすると、会話の話題変化の監視待機に戻ります。"
    } else if !role_states.is_effective(BokkaRole::TopicShift) {
        "Session Title が OFF のため、Topic Watch は現在休止中です。"
    } else if resident.is_some_and(|s| s.state == ResidentState::Ready) {
        "常駐推論が Ready です。会話の流れが大きく変わったタイミングで Session Title と連携します。"
    } else {
        "常駐推論の起動・準備待ちです。Bokka Base の Sync / 起動状態を確認してください。"
    };

    let embed_note = bokka_role_assigned_model(BokkaRole::TopicShift, resident).map_or_else(
        || "埋め込みモデル: 未割当（Bokka Base のモデル一覧で確認できます）".to_string(),
        |m| format!("埋め込みモデル: {m}"),
    );

    CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoIcon::new(CreoIconName::Compass)
                        .size(CreoIconSize::S)
                        .color(to_hsla(theme.text_secondary)),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child("待機ステータス"),
                ),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .text_color(to_rgba(theme.text_secondary))
                .child(message),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(embed_note)),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;

    fn make_lane(repo: &str, name: &str) -> LaneInfo {
        serde_json::from_value(serde_json::json!({
            "address": {"repo": repo, "name": name, "key": format!("{repo}/lane/{name}")}
        }))
        .unwrap()
    }

    fn make_repo(path: &str, name: &str, status: &str) -> crate::pane::RepoPaneState {
        let mut proc = crate::pane::RepoPaneState::new(path, name);
        proc.state = Some(status.into());
        proc
    }

    fn make_state_with_world_and_repo() -> SidebarState {
        let mut state = SidebarState::default();
        state.activity.world_path = Some("/world".into());
        state
            .processes
            .push(make_repo("/repo-a", "repo-a", "running"));
        state.lanes_by_repo.insert(
            "/world".into(),
            vec![make_lane("world", "lead"), make_lane("world", "scout")],
        );
        state.lanes_by_repo.insert(
            "/repo-a".into(),
            vec![make_lane("repo-a", "lead"), make_lane("repo-a", "feat")],
        );
        state
    }

    fn make_run(
        id: &str,
        chain_id: &str,
        state: ChainRunState,
        started: u64,
        finished: u64,
    ) -> ChainRun {
        ChainRun {
            version: 1,
            run_id: id.into(),
            chain_id: chain_id.into(),
            label: "Session Title · repo/lane/feat#1".into(),
            repo_root: std::path::PathBuf::from("/repo"),
            slot: "s".into(),
            detached: false,
            phases: Vec::new(),
            state,
            created_at_ms: started,
            started_at_ms: Some(started),
            phase_started_at_ms: Some(started),
            finished_at_ms: Some(finished),
            worker_pid: None,
            launchd_label: None,
            log_path: None,
            notify_to: None,
            lease_until_ms: None,
            links: Vec::new(),
            resume_at: None,
            resumed_at_ms: None,
            link_depth: 0,
            trace: Vec::new(),
        }
    }

    #[test]
    fn world_selection_defaults_to_world_agent_and_role_labels_match_spec() {
        assert_eq!(WorldSelection::default(), WorldSelection::WorldAgent);
        assert_eq!(
            bokka_role_node_label(BokkaRole::SessionNaming),
            "Session Title"
        );
        assert_eq!(bokka_role_node_label(BokkaRole::TopicShift), "Topic Watch");
    }

    #[test]
    fn is_world_lane_and_matching_prevent_repo_lane_leakage_into_world_center() {
        let mut state = make_state_with_world_and_repo();
        assert!(is_world_lane_in(&state, "/world", "world/lane/lead"));
        assert!(is_world_lane_in(&state, "/world", "world/lane/scout"));
        assert!(!is_world_lane_in(&state, "/repo-a", "repo-a/lane/feat"));

        // Repo lane が active のまま WorldAgent を描いてはいけない
        state.active_lane_address = Some("repo-a/lane/feat".into());
        assert!(!world_center_matches_active_lane(
            &state,
            &WorldSelection::WorldAgent
        ));

        // World root が active なら WorldAgent と一致、sub-lane とは不一致
        state.active_lane_address = Some("world/lane/lead".into());
        assert!(world_center_matches_active_lane(
            &state,
            &WorldSelection::WorldAgent
        ));
        assert!(!world_center_matches_active_lane(
            &state,
            &WorldSelection::WorldSubLane("world/lane/scout".into())
        ));
        assert!(!world_center_matches_active_lane(
            &state,
            &WorldSelection::BokkaBase
        ));
        assert!(!world_center_matches_active_lane(
            &state,
            &WorldSelection::BokkaChat
        ));
        assert!(!world_center_matches_active_lane(
            &state,
            &WorldSelection::BokkaRole(BokkaRole::SessionNaming)
        ));

        // World sub-lane が active ならその WorldSubLane とだけ一致
        state.active_lane_address = Some("world/lane/scout".into());
        assert!(world_center_matches_active_lane(
            &state,
            &WorldSelection::WorldSubLane("world/lane/scout".into())
        ));
        assert!(!world_center_matches_active_lane(
            &state,
            &WorldSelection::WorldAgent
        ));
    }

    #[test]
    fn custom_bokka_never_touches_lanes_or_chain_runs() {
        let state = make_state_with_world_and_repo();
        let selection = WorldSelection::CustomBokka("mina".into());
        assert_eq!(resolve_world_target_lane(&state, &selection), (None, None));
        assert!(!world_center_matches_active_lane(&state, &selection));
        let plan = plan_world_section_transition(
            NavSection::Lanes,
            NavSection::World,
            &state,
            &selection,
            None,
        );
        assert_eq!(plan.select_lane, None);
        assert_eq!(plan.corrected_selection, None);
        assert!(!plan.refresh_chains);
        assert_eq!(
            reconcile_lanes_after_load(NavSection::World, &state, &selection, None),
            WorldTransitionPlan::default()
        );
    }

    #[test]
    fn world_section_transition_separates_lanes_and_world_selections() {
        let mut state = make_state_with_world_and_repo();
        state.active_lane_address = Some("repo-a/lane/feat".into());

        // Lanes -> World (WorldAgent): Repo lane を記憶し、World root を選択
        let enter_agent = plan_world_section_transition(
            NavSection::Lanes,
            NavSection::World,
            &state,
            &WorldSelection::WorldAgent,
            None,
        );
        let saved_repo = PinLaneTarget {
            path: "/repo-a".into(),
            address: "repo-a/lane/feat".into(),
        };
        assert_eq!(enter_agent.save_last_repo_lane, Some(saved_repo.clone()));
        assert_eq!(
            enter_agent.select_lane,
            Some(PinLaneTarget {
                path: "/world".into(),
                address: "world/lane/lead".into(),
            })
        );
        assert!(enter_agent.corrected_selection.is_none());

        // Lanes -> World (BokkaBase): Repo lane を記憶し、lane:select は送らない
        let enter_base = plan_world_section_transition(
            NavSection::Lanes,
            NavSection::World,
            &state,
            &WorldSelection::BokkaBase,
            None,
        );
        assert_eq!(enter_base.save_last_repo_lane, Some(saved_repo.clone()));
        assert!(enter_base.select_lane.is_none());
        assert!(enter_base.refresh_chains);

        // Lanes -> World (BokkaChat): Repo lane を記憶し、lane:select も refresh_chains も送らない
        let enter_chat = plan_world_section_transition(
            NavSection::Lanes,
            NavSection::World,
            &state,
            &WorldSelection::BokkaChat,
            None,
        );
        assert_eq!(enter_chat.save_last_repo_lane, Some(saved_repo.clone()));
        assert!(enter_chat.select_lane.is_none());
        assert!(!enter_chat.refresh_chains);
        assert!(
            resolve_world_target_lane(&state, &WorldSelection::BokkaChat)
                .0
                .is_none()
        );

        // 消えた sub-lane を指していた場合は WorldAgent へ補正
        let enter_stale_sub = plan_world_section_transition(
            NavSection::Lanes,
            NavSection::World,
            &state,
            &WorldSelection::WorldSubLane("world/lane/gone".into()),
            None,
        );
        assert_eq!(
            enter_stale_sub.corrected_selection,
            Some(WorldSelection::WorldAgent)
        );
        assert_eq!(
            enter_stale_sub.select_lane,
            Some(PinLaneTarget {
                path: "/world".into(),
                address: "world/lane/lead".into(),
            })
        );

        // World -> Lanes: 記憶していた Repo lane に戻す
        state.active_lane_address = Some("world/lane/lead".into());
        let back_lanes = plan_world_section_transition(
            NavSection::World,
            NavSection::Lanes,
            &state,
            &WorldSelection::WorldAgent,
            Some(&saved_repo),
        );
        assert_eq!(back_lanes.select_lane, Some(saved_repo.clone()));

        // World -> Actions: World lane を漏らさず Repo lane に戻す
        let back_actions = plan_world_section_transition(
            NavSection::World,
            NavSection::Actions,
            &state,
            &WorldSelection::WorldAgent,
            Some(&saved_repo),
        );
        assert_eq!(back_actions.select_lane, Some(saved_repo.clone()));

        // Devices -> World: active_lane_address が空でも記憶を上書きしない
        state.active_lane_address = None;
        let from_devices_to_world = plan_world_section_transition(
            NavSection::Devices,
            NavSection::World,
            &state,
            &WorldSelection::BokkaBase,
            Some(&saved_repo),
        );
        assert!(from_devices_to_world.save_last_repo_lane.is_none());

        // World -> Devices -> Lanes: Devices 離脱時にも Repo lane へ復帰
        let back_from_devices = plan_world_section_transition(
            NavSection::Devices,
            NavSection::Lanes,
            &state,
            &WorldSelection::WorldAgent,
            Some(&saved_repo),
        );
        assert_eq!(back_from_devices.select_lane, Some(saved_repo.clone()));

        // 記憶が失効/None でも World lane が active なら最初の非 World lane にフォールバック
        state.active_lane_address = Some("world/lane/lead".into());
        let stale_repo = PinLaneTarget {
            path: "/repo-deleted".into(),
            address: "repo-deleted/lane/lead".into(),
        };
        let fallback = plan_world_section_transition(
            NavSection::World,
            NavSection::Lanes,
            &state,
            &WorldSelection::WorldAgent,
            Some(&stale_repo),
        );
        assert_eq!(
            fallback.select_lane,
            Some(PinLaneTarget {
                path: "/repo-a".into(),
                address: "repo-a/lane/lead".into(),
            })
        );

        // 起動直後 auto-select → Devices → World → Lanes
        let mut boot_state = make_state_with_world_and_repo();
        boot_state.active_lane_address = Some("repo-a/lane/feat".into());
        // auto-select 後に Devices へ入る時点で非 World lane が保存されている想定
        let saved_boot = PinLaneTarget {
            path: "/repo-a".into(),
            address: "repo-a/lane/feat".into(),
        };
        boot_state.active_lane_address = None;
        let devices_to_world = plan_world_section_transition(
            NavSection::Devices,
            NavSection::World,
            &boot_state,
            &WorldSelection::WorldAgent,
            Some(&saved_boot),
        );
        assert!(devices_to_world.save_last_repo_lane.is_none());
        assert_eq!(
            devices_to_world.select_lane,
            Some(PinLaneTarget {
                path: "/world".into(),
                address: "world/lane/lead".into(),
            })
        );
        boot_state.active_lane_address = Some("world/lane/lead".into());
        let world_back_to_lanes = plan_world_section_transition(
            NavSection::World,
            NavSection::Lanes,
            &boot_state,
            &WorldSelection::WorldAgent,
            Some(&saved_boot),
        );
        assert_eq!(world_back_to_lanes.select_lane, Some(saved_boot));
    }

    #[test]
    fn reconcile_lanes_after_load_handles_delayed_world_deleted_sub_and_persisted_world() {
        let mut state = SidebarState::default();
        state.activity.world_path = Some("/world".into());
        state
            .processes
            .push(make_repo("/repo-a", "repo-a", "running"));
        state.lanes_by_repo.insert(
            "/repo-a".into(),
            vec![make_lane("repo-a", "lead"), make_lane("repo-a", "feat")],
        );
        state.active_lane_address = Some("repo-a/lane/feat".into());

        // World lane 到着前は何もしない
        let before = reconcile_lanes_after_load(
            NavSection::World,
            &state,
            &WorldSelection::WorldAgent,
            None,
        );
        assert!(before.select_lane.is_none());

        // 遅延到着したら自動で WorldAgent に同期
        state.lanes_by_repo.insert(
            "/world".into(),
            vec![make_lane("world", "lead"), make_lane("world", "scout")],
        );
        let arrived = reconcile_lanes_after_load(
            NavSection::World,
            &state,
            &WorldSelection::WorldAgent,
            None,
        );
        assert_eq!(
            arrived.select_lane,
            Some(PinLaneTarget {
                path: "/world".into(),
                address: "world/lane/lead".into(),
            })
        );

        // 既に一致していれば送らない
        state.active_lane_address = Some("world/lane/lead".into());
        let matched = reconcile_lanes_after_load(
            NavSection::World,
            &state,
            &WorldSelection::WorldAgent,
            None,
        );
        assert!(matched.select_lane.is_none());

        // sub-lane が消失したら WorldAgent に戻して同期
        state.active_lane_address = Some("world/lane/gone".into());
        let removed = reconcile_lanes_after_load(
            NavSection::World,
            &state,
            &WorldSelection::WorldSubLane("world/lane/gone".into()),
            None,
        );
        assert_eq!(
            removed.corrected_selection,
            Some(WorldSelection::WorldAgent)
        );
        assert_eq!(
            removed.select_lane,
            Some(PinLaneTarget {
                path: "/world".into(),
                address: "world/lane/lead".into(),
            })
        );

        // 起動直後に Persist から World lane が復元されても Lanes 表示中なら非 World lane へ戻す
        state.active_lane_address = Some("world/lane/lead".into());
        let persisted_world = reconcile_lanes_after_load(
            NavSection::Lanes,
            &state,
            &WorldSelection::WorldAgent,
            None,
        );
        assert_eq!(
            persisted_world.select_lane,
            Some(PinLaneTarget {
                path: "/repo-a".into(),
                address: "repo-a/lane/lead".into(),
            })
        );
    }

    #[test]
    fn restore_skips_stopped_and_deleted_repos_and_returns_none_when_all_stopped() {
        let mut state = SidebarState::default();
        state.activity.world_path = Some("/world".into());
        state
            .processes
            .push(make_repo("/repo-stopped", "repo-stopped", "stopped"));
        state
            .processes
            .push(make_repo("/repo-live", "repo-live", "running"));
        state
            .lanes_by_repo
            .insert("/world".into(), vec![make_lane("world", "lead")]);
        // 削除済み Repo（processes に無いが lanes_by_repo にキャッシュが残る）
        state.lanes_by_repo.insert(
            "/repo-deleted".into(),
            vec![make_lane("repo-deleted", "lead")],
        );
        state.lanes_by_repo.insert(
            "/repo-stopped".into(),
            vec![make_lane("repo-stopped", "lead")],
        );
        state
            .lanes_by_repo
            .insert("/repo-live".into(), vec![make_lane("repo-live", "lead")]);

        let stopped_last = PinLaneTarget {
            path: "/repo-stopped".into(),
            address: "repo-stopped/lane/lead".into(),
        };
        assert_eq!(
            resolve_repo_restore_lane(&state, Some(&stopped_last)),
            Some(PinLaneTarget {
                path: "/repo-live".into(),
                address: "repo-live/lane/lead".into(),
            })
        );

        let deleted_last = PinLaneTarget {
            path: "/repo-deleted".into(),
            address: "repo-deleted/lane/lead".into(),
        };
        assert_eq!(
            resolve_repo_restore_lane(&state, Some(&deleted_last)),
            Some(PinLaneTarget {
                path: "/repo-live".into(),
                address: "repo-live/lane/lead".into(),
            })
        );

        // 全 Repo が停止中になれば None（lanes_by_repo のキャッシュを拾わない）
        state.processes[1].state = Some("stopped".into());
        assert_eq!(resolve_repo_restore_lane(&state, Some(&stopped_last)), None);
        assert_eq!(first_available_non_world_lane(&state), None);
    }

    #[test]
    fn world_exit_clears_active_lane_when_no_repo_is_running() {
        let mut state = SidebarState::default();
        state.activity.world_path = Some("/world".into());
        state
            .processes
            .push(make_repo("/repo-a", "repo-a", "stopped"));
        state
            .lanes_by_repo
            .insert("/world".into(), vec![make_lane("world", "lead")]);
        state
            .lanes_by_repo
            .insert("/repo-a".into(), vec![make_lane("repo-a", "lead")]);
        state.active_lane_address = Some("world/lane/lead".into());

        let saved = PinLaneTarget {
            path: "/repo-a".into(),
            address: "repo-a/lane/lead".into(),
        };

        let to_lanes = plan_world_section_transition(
            NavSection::World,
            NavSection::Lanes,
            &state,
            &WorldSelection::WorldAgent,
            Some(&saved),
        );
        assert!(to_lanes.select_lane.is_none());
        assert!(to_lanes.clear_active_lane);

        let to_actions = plan_world_section_transition(
            NavSection::World,
            NavSection::Actions,
            &state,
            &WorldSelection::WorldAgent,
            Some(&saved),
        );
        assert!(to_actions.select_lane.is_none());
        assert!(to_actions.clear_active_lane);

        let rec_lanes = reconcile_lanes_after_load(
            NavSection::Lanes,
            &state,
            &WorldSelection::WorldAgent,
            Some(&saved),
        );
        assert!(rec_lanes.select_lane.is_none());
        assert!(rec_lanes.clear_active_lane);
    }

    #[test]
    fn role_status_and_presence_reflect_dependency_and_resident_state() {
        let mut ready = ResidentStatus::new(ResidentState::Ready, "llama-server", "ok");
        ready.chat_model = Some("plamo-2-1b".into());
        ready.embed_model = Some("plamo-embed-1b".into());

        let all_on = RoleStates::default();
        assert_eq!(
            bokka_role_status_label(BokkaRole::SessionNaming, all_on),
            "ON"
        );
        assert_eq!(bokka_role_status_label(BokkaRole::TopicShift, all_on), "ON");
        assert_eq!(
            bokka_role_presence(BokkaRole::SessionNaming, all_on, Some(&ready)),
            PresenceState::Online
        );
        assert_eq!(
            bokka_role_assigned_model(BokkaRole::SessionNaming, Some(&ready)),
            Some("plamo-2-1b")
        );
        assert_eq!(
            bokka_role_assigned_model(BokkaRole::TopicShift, Some(&ready)),
            Some("plamo-embed-1b")
        );

        let naming_off = RoleStates {
            session_naming: false,
            topic_shift: true,
            ..Default::default()
        };
        assert_eq!(
            bokka_role_status_label(BokkaRole::SessionNaming, naming_off),
            "OFF"
        );
        assert_eq!(
            bokka_role_status_label(BokkaRole::TopicShift, naming_off),
            "休止"
        );
        assert_eq!(
            bokka_role_presence(BokkaRole::TopicShift, naming_off, Some(&ready)),
            PresenceState::Offline
        );
    }

    #[test]
    fn cloud_brain_is_disclosed_and_does_not_depend_on_the_resident() {
        use vp_bokka::SessionNamingBrain::{Haiku, Hydrogen, Local};
        assert_eq!(session_brain_disclosure(Local), "完全ローカル");
        for brain in [Haiku, Hydrogen] {
            assert_eq!(
                session_brain_disclosure(brain),
                "外部送信あり（会話断片を送信）"
            );
        }
        assert_eq!(
            session_brain_segment_labels(),
            ["Local（既定）", "Haiku", "Hydrogen"]
        );

        let mut ready = ResidentStatus::new(ResidentState::Ready, "llama-server", "ok");
        ready.chat_model = Some("plamo-2-1b".into());
        ready.embed_model = Some("plamo-embed-1b".into());
        let cloud = RoleStates {
            session_naming_brain: Haiku,
            ..Default::default()
        };
        let model = |role, states| bokka_role_model_label(role, states, Some(&ready));
        assert_eq!(
            model(BokkaRole::SessionNaming, RoleStates::default()),
            Some("plamo-2-1b")
        );
        assert_eq!(
            model(BokkaRole::SessionNaming, cloud),
            Some("Claude Haiku（外部送信）")
        );
        assert_eq!(model(BokkaRole::TopicShift, cloud), Some("plamo-embed-1b"));

        assert_eq!(
            bokka_role_presence(BokkaRole::SessionNaming, cloud, None),
            PresenceState::Online
        );
        assert_eq!(
            bokka_role_presence(BokkaRole::TopicShift, cloud, None),
            bokka_role_presence(BokkaRole::TopicShift, RoleStates::default(), None)
        );
        let off = RoleStates {
            session_naming: false,
            ..cloud
        };
        assert_eq!(
            bokka_role_presence(BokkaRole::SessionNaming, off, None),
            PresenceState::Offline
        );
    }

    #[test]
    fn split_models_and_session_title_history_helpers_work_cleanly() {
        use vp_bokka::overview::ModelPill;
        let models = vec![
            ModelRow {
                name: "pfnet/plamo-2-1b".into(),
                repo_id: Some("pfnet/plamo-2-1b".into()),
                pill: ModelPill::Active,
                bytes: 1_000,
                source: "pin".into(),
            },
            ModelRow {
                name: "pfnet/plamo-embedding-1b".into(),
                repo_id: Some("pfnet/plamo-embedding-1b".into()),
                pill: ModelPill::Synced,
                bytes: 2_000,
                source: "pin".into(),
            },
            ModelRow {
                name: "BAAI/bge-m3".into(),
                repo_id: Some("BAAI/bge-m3".into()),
                pill: ModelPill::Synced,
                bytes: 3_000,
                source: "pin".into(),
            },
            ModelRow {
                name: "intfloat/e5-small".into(),
                repo_id: Some("intfloat/e5-small".into()),
                pill: ModelPill::Synced,
                bytes: 4_000,
                source: "pin".into(),
            },
            ModelRow {
                name: "BAAI/bge-reranker-base".into(),
                repo_id: Some("BAAI/bge-reranker-base".into()),
                pill: ModelPill::Synced,
                bytes: 5_000,
                source: "pin".into(),
            },
            ModelRow {
                name: "mmproj-Qwen3-VL-4B.gguf".into(),
                repo_id: None,
                pill: ModelPill::Active,
                bytes: 6_000,
                source: "server".into(),
            },
            ModelRow {
                name: "plamo-2-translate".into(),
                repo_id: None,
                pill: ModelPill::Active,
                bytes: 7_000,
                source: "server".into(),
            },
            ModelRow {
                name: "pfnet/plamo-3-translate-2b".into(),
                repo_id: Some("pfnet/plamo-3-translate-2b".into()),
                pill: ModelPill::Synced,
                bytes: 8_000,
                source: "pin".into(),
            },
        ];
        let (chat, embed) = split_models_by_kind(&models);
        assert_eq!(chat.len(), 3);
        assert_eq!(embed.len(), 4);
        assert_eq!(chat[0].name, "pfnet/plamo-2-1b");
        assert!(chat.iter().any(|r| r.name == "plamo-2-translate"));
        assert!(chat.iter().any(|r| r.name == "pfnet/plamo-3-translate-2b"));
        assert!(!chat.iter().any(|r| r.name == "mmproj-Qwen3-VL-4B.gguf"));
        assert!(embed.iter().any(|r| r.name == "pfnet/plamo-embedding-1b"));
        assert!(embed.iter().any(|r| r.name == "BAAI/bge-m3"));
        assert!(embed.iter().any(|r| r.name == "intfloat/e5-small"));
        assert!(embed.iter().any(|r| r.name == "BAAI/bge-reranker-base"));

        let runs = vec![
            make_run(
                "old",
                bokka_bot::TITLE_CHAIN_ID,
                ChainRunState::Succeeded,
                1_000,
                2_250,
            ),
            make_run("other", "app:swap", ChainRunState::Succeeded, 5_000, 6_000),
            make_run(
                "new",
                bokka_bot::TITLE_CHAIN_ID,
                ChainRunState::Succeeded,
                10_000,
                10_420,
            ),
        ];
        let filtered = filter_session_title_runs(&runs);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].run_id, "new");
        assert_eq!(filtered[1].run_id, "old");
        assert_eq!(format_run_duration_ms(filtered[0]), Some("420ms".into()));
        assert_eq!(format_run_duration_ms(filtered[1]), Some("1.3s".into()));
        assert_eq!(format_run_age(filtered[0], 10_420), "now");
        assert_eq!(format_run_age(filtered[0], 70_420), "1m 前");
        assert_eq!(
            clean_title_run_target("Session Title · vp/lane/lead#1"),
            "vp/lane/lead#1"
        );
    }

    #[test]
    fn world_center_scroll_containers_enforce_flex_col_and_min_h_zero() {
        let mut page = world_center_page_shell();
        let page_style = page.style();
        assert_eq!(page_style.display, Some(gpui::Display::Flex));
        assert_eq!(page_style.flex_direction, Some(gpui::FlexDirection::Column));
        assert_eq!(page_style.flex_grow, Some(1.0));
        assert_eq!(page_style.min_size.height, Some(gpui::px(0.0).into()));
        assert_eq!(page_style.min_size.width, Some(gpui::px(0.0).into()));
        assert_eq!(page_style.overflow.y, Some(gpui::Overflow::Hidden));

        let mut host = world_center_scroll_body_host();
        let host_style = host.style();
        assert_eq!(host_style.display, Some(gpui::Display::Flex));
        assert_eq!(host_style.flex_direction, Some(gpui::FlexDirection::Column));
        assert_eq!(host_style.flex_grow, Some(1.0));
        assert_eq!(host_style.min_size.height, Some(gpui::px(0.0).into()));
        assert_eq!(host_style.min_size.width, Some(gpui::px(0.0).into()));
        assert_eq!(host_style.overflow.y, Some(gpui::Overflow::Hidden));
    }
}
