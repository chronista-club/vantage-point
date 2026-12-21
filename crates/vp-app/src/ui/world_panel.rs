//! World sidebar panel (`NavSection::World` / `⇧⌘W`) — Lanes と同じガイド線ベースの 3 段ツリー + Hub:
//! 1. **`World` ツリー**:
//!    - 第 1 段: **`World Agent`**（Lead カード。クリックで `WorldSelection::WorldAgent`）
//!    - 第 2 段:
//!      - **`Bokka Base`**（歩荷くんアバター + 常駐状態 + 展開シェブロン。クリックで `WorldSelection::BokkaBase`）
//!      - **World の sub-lane**（あれば。クリックで `WorldSelection::WorldSubLane(addr)`）
//!    - 第 3 段（`Bokka Base` 配下）:
//!      - **`Bokka Chat`**（対話常駐型、`WorldSelection::BokkaChat`）
//!      - **`Session Title`**（`BokkaRole::SessionNaming`）
//!      - **`Topic Watch`**（`BokkaRole::TopicShift`）
//!    - モデル棚・Sync・役割トグル・実行履歴は World Center（[`super::world_center`]）へ集約し、
//!      サイドバーは軽量なナビゲーションツリーに保つ。
//! 2. **`Hub`**: Header right `接続数/総数` counter and a collapsible `@組織 → #場所 → 接続ノード`
//!    ground-tone hierarchy tree (never guessing unauthorized org/place metadata).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    CreoSurface, CreoTheme, PresenceDot, PresenceState, SurfaceElevation, SurfacePadding,
    logical_px, readable_brand_text, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, div,
};
use vp_bokka::overview::{BokkaOverview, role_views};
use vp_bokka::resident::{ResidentState, ResidentStatus};
use vp_bokka::{BokkaRole, RoleStates};

use super::VpShell;
use super::ambient_path::AmbientTuning;
use super::bokka_bot::{
    self, BokkaMood, BokkaSignals, TitleActivity, TitleOutcome, bokka_mood, bokka_pose,
    bokka_speech, next_beat_delay, parse_title_outcome, title_activity, title_runs_needing_outcome,
};
use super::lanes_panel::{
    is_sub_lane, lane_now_text, lane_presence, resolve_lane_model_label,
    resolve_lane_representative_session,
};
use super::lanes_tree::{
    BranchFlags, SizedTreeGuide, TREE_L2_TRUNK_X, TREE_LEVEL_GUTTER_PX, TreeGuide, TreeGuideStyle,
    TreeGuideStyles, render_sized_tree_gutter,
};
use super::world_center::{
    WorldSelection, bokka_role_node_label, bokka_role_presence, bokka_role_status_label,
    filter_session_title_runs,
};
use crate::chat::model::ChatState;
use crate::daemon_wire::LaneInfo;
use crate::pane::{ActivitySnapshot, HubNode, SidebarState};

/// World Peek の 2 区画（上 = World ツリー、下 = Hub。Memory: `mem_1CiCYpYw8KL1KXfWNY8Wyx`）。
/// World ツリーの見出しはパネルの見出し（`World`）が兼ねる。
pub(crate) const SECTION_WORLD: &str = "World";
pub(crate) const SECTION_HUB: &str = "Hub";
#[cfg(test)]
pub(crate) const WORLD_PANEL_SECTIONS: [&str; 2] = [SECTION_WORLD, SECTION_HUB];
/// World ツリーの Lead（親）の名前。
pub(crate) const WORLD_LEAD_LABEL: &str = "World Agent";
/// World Agent の宛先（Lead カードの補足行）。
const WORLD_AGENT_ADDRESS: &str = "agent@world";
/// World ツリーの常駐の子（常駐ローカル Agent 基地）の名前。
pub(crate) const BOKKA_NODE_LABEL: &str = "Bokka Base";
/// World ツリーの子の行の上下 padding と、行の最小の高さ（ガイド線の枝はこの行の縦中央へ折れる）。
const WORLD_CHILD_ROW_PAD_Y_PX: f32 = 3.0;
const WORLD_CHILD_BRANCH_Y_PX: f32 = WORLD_CHILD_ROW_PAD_Y_PX + bokka_bot::AVATAR_PX * 0.5;
/// 第 3 段（`Bokka Base` 配下の役割ノード）の幾何。
const WORLD_ROLE_ROW_PAD_Y_PX: f32 = 3.0;
const WORLD_ROLE_ROW_HEIGHT_PX: f32 = 22.0;
const WORLD_ROLE_BRANCH_Y_PX: f32 = WORLD_ROLE_ROW_HEIGHT_PX * 0.5;
/// 第 3 段の幹の X（`Bokka Base` 行内のアバター中心の真下）。
pub(crate) const WORLD_L3_TRUNK_X_PX: f32 = tokens::SPACING_XS + bokka_bot::AVATAR_PX * 0.5;
/// 第 3 段のガター幅。枝の長さは第 2 段 / Lanes sub-lane と同じ。
pub(crate) const WORLD_L3_GUTTER_PX: f32 =
    WORLD_L3_TRUNK_X_PX + (TREE_LEVEL_GUTTER_PX - TREE_L2_TRUNK_X);
/// 履歴テーブルでログ末尾を先読みする最大件数。
const TITLE_HISTORY_PROBE_LIMIT: usize = 30;
/// Lead カード（`CreoSurface` Card・`SurfacePadding::S`）の `PresenceDot` 直径。
const WORLD_LEAD_DOT_DIAMETER_PX: f32 = 9.0;
/// Card の枠線幅（`border_1`）。
const WORLD_LEAD_CARD_BORDER_PX: f32 = 1.0;
/// 子供の幹の X = Lead カードの `PresenceDot` 中心の真下（枠 1 + padding 8 + dot 9 の半分 = 13.5px）。
pub(crate) const WORLD_TREE_TRUNK_X_PX: f32 =
    WORLD_LEAD_CARD_BORDER_PX + SurfacePadding::S.px_value() + WORLD_LEAD_DOT_DIAMETER_PX * 0.5;
/// 子供のガター幅。枝の長さ（幹 → 子の左端）を Lanes の sub-lane（16 − 8 = 8px）と同じにする。
pub(crate) const WORLD_TREE_GUTTER_PX: f32 =
    WORLD_TREE_TRUNK_X_PX + (TREE_LEVEL_GUTTER_PX - TREE_L2_TRUNK_X);

const BOKKA_OVERVIEW_TTL: Duration = Duration::from_secs(4);
const BOKKA_SYNC_CHAIN_ID: &str = "bokka:sync";
const BOKKA_SYNC_LEASE_SECS: u64 = 600;
const UNASSIGNED_ORG_LABEL: &str = "@未設定";
const UNASSIGNED_PLACE_LABEL: &str = "#未設定";

#[derive(Debug, Default)]
struct BokkaOverviewCache {
    snapshot: Option<BokkaOverview>,
    fetched_at: Option<Instant>,
}

impl BokkaOverviewCache {
    fn is_fresh(&self, now: Instant) -> bool {
        self.fetched_at
            .is_some_and(|at| now.saturating_duration_since(at) < BOKKA_OVERVIEW_TTL)
    }

    fn record_ok(&mut self, overview: BokkaOverview, now: Instant) {
        self.snapshot = Some(overview);
        self.fetched_at = Some(now);
    }

    /// 失敗時も TTL の間は再取得を抑止し、描画ごとの無限 spawn を防ぐ。
    fn record_err(&mut self, now: Instant) {
        self.fetched_at = Some(now);
    }
}

pub(crate) struct WorldPanelState {
    pub(crate) scroll: ScrollHandle,
    /// World Center の現在の選択対象（Lanes 側とは完全分離）。
    pub(crate) selection: WorldSelection,
    pub(crate) sync_in_flight: bool,
    pub(crate) last_bokka_error: Option<String>,
    pub(crate) collapsed_orgs: HashSet<String>,
    pub(crate) collapsed_places: HashSet<(String, String)>,
    /// `Bokka Base` 配下の役割ノード（`Session Title` / `Topic Watch`）を展開しているか（既定 ON）。
    pub(crate) bokka_base_expanded: bool,
    /// つつかれて反応している期限。
    pub(crate) bokka_poked_until: Option<Instant>,
    /// つつかれた回数（ひとことの巡回に使う）。
    pub(crate) bokka_poke_count: u32,
    /// 歩荷くんの拍（表情・モーションの番号）。
    pub(crate) bokka_beat: u32,
    /// 拍の tick の世代（つつかれたら新しい世代で間合いを測り直し、古い tick は黙って止まる）。
    bokka_tick_gen: u64,
    bokka_ticking: Arc<AtomicBool>,
    /// 命名の航跡（`session:title`）が実際にタイトルを付けたか（run id → 結果。ログ末尾を 1 回だけ読む）。
    title_outcomes: RefCell<HashMap<String, TitleOutcome>>,
    title_probe_in_flight: Arc<AtomicBool>,
    overview_cache: RefCell<BokkaOverviewCache>,
    refresh_in_flight: Arc<AtomicBool>,
}

impl Default for WorldPanelState {
    fn default() -> Self {
        Self {
            scroll: ScrollHandle::new(),
            selection: WorldSelection::default(),
            sync_in_flight: false,
            last_bokka_error: None,
            collapsed_orgs: HashSet::new(),
            collapsed_places: HashSet::new(),
            bokka_base_expanded: true,
            bokka_poked_until: None,
            bokka_poke_count: 0,
            bokka_beat: 0,
            bokka_tick_gen: 0,
            bokka_ticking: Arc::new(AtomicBool::new(false)),
            title_outcomes: RefCell::new(HashMap::new()),
            title_probe_in_flight: Arc::new(AtomicBool::new(false)),
            overview_cache: RefCell::new(BokkaOverviewCache::default()),
            refresh_in_flight: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl WorldPanelState {
    pub(crate) fn set_overview(&self, overview: BokkaOverview) {
        self.overview_cache
            .borrow_mut()
            .record_ok(overview, Instant::now());
    }

    pub(crate) fn title_outcome(&self, run_id: &str) -> Option<TitleOutcome> {
        self.title_outcomes.borrow().get(run_id).cloned()
    }

    pub(crate) fn toggle_org(&mut self, org_key: &str) {
        if !self.collapsed_orgs.remove(org_key) {
            self.collapsed_orgs.insert(org_key.to_string());
        }
    }

    pub(crate) fn is_org_expanded(&self, org_key: &str) -> bool {
        !self.collapsed_orgs.contains(org_key)
    }

    pub(crate) fn toggle_place(&mut self, org_key: &str, place_key: &str) {
        let key = (org_key.to_string(), place_key.to_string());
        if !self.collapsed_places.remove(&key) {
            self.collapsed_places.insert(key);
        }
    }

    pub(crate) fn is_place_expanded(&self, org_key: &str, place_key: &str) -> bool {
        !self
            .collapsed_places
            .contains(&(org_key.to_string(), place_key.to_string()))
    }

    /// `now` の時点でつつかれて反応中か。
    #[must_use]
    pub(crate) fn is_bokka_poked(&self, now: Instant) -> bool {
        self.bokka_poked_until.is_some_and(|until| now < until)
    }

    /// 歩荷くんをつつく（反応を始め、ひとことを次の言い回しへ進め、拍を頭から数え直す）。
    pub(crate) fn poke_bokka(&mut self, now: Instant) {
        self.bokka_poked_until = Some(now + bokka_bot::REACT_DURATION);
        self.bokka_poke_count = self.bokka_poke_count.wrapping_add(1);
        self.bokka_beat = 0;
        self.bokka_tick_gen = self.bokka_tick_gen.wrapping_add(1);
        self.bokka_ticking.store(false, Ordering::Release);
    }

    /// 反応の期限が過ぎていれば待機へ戻す（戻した時 `true`）。
    pub(crate) fn settle_bokka_poke(&mut self, now: Instant) -> bool {
        if self.bokka_poked_until.is_some_and(|until| now >= until) {
            self.bokka_poked_until = None;
            self.bokka_beat = 0;
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HubTone {
    Connected,
    Pending,
    Down,
    Off,
}

#[must_use]
pub(crate) const fn hub_node_status_label(connected: bool) -> &'static str {
    if connected {
        "オンライン"
    } else {
        "オフライン"
    }
}

#[must_use]
pub(crate) const fn world_agent_status_label(is_running: bool) -> &'static str {
    if is_running { "running" } else { "stopped" }
}

/// Resolve the right-end model/agent badge for the `World Agent` row (e.g. `"agy gemini-4-carbon"`).
/// Falls back to `running` / `stopped` when neither agent nor model is configured yet.
#[must_use]
pub(crate) fn resolve_world_agent_model_badge(
    root_lane: &LaneInfo,
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
    is_running: bool,
) -> String {
    let (effective_agent, _entry) = resolve_lane_representative_session(root_lane);
    let agent = effective_agent.map(str::trim).filter(|s| !s.is_empty());
    let model = resolve_lane_model_label(root_lane, chat_models);
    match (
        agent,
        model.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(a), Some(m)) => format!("{a} {m}"),
        (Some(a), None) => a.to_string(),
        (None, Some(m)) => m.to_string(),
        (None, None) => world_agent_status_label(is_running).to_string(),
    }
}

pub(crate) fn hub_tone_and_summary(act: &ActivitySnapshot) -> (HubTone, String) {
    if !act.node_online {
        return (HubTone::Off, "Daemon 未接続".to_string());
    }
    match act.hub.as_str() {
        "" | "disabled" => (HubTone::Off, "未設定".to_string()),
        "connecting" | "reconnecting" => (HubTone::Pending, "接続中…".to_string()),
        "disconnected" => (HubTone::Down, "切断".to_string()),
        "connected" | "online" => {
            if act.hub_auth == "anonymous" {
                return (HubTone::Connected, "未連携（匿名）".to_string());
            }
            let total = act.hub_nodes.len();
            if total == 0 {
                return (HubTone::Connected, "接続中".to_string());
            }
            let online: Vec<&str> = act
                .hub_nodes
                .iter()
                .filter(|n| n.connected)
                .map(|n| n.handle.as_str())
                .collect();
            let summary = if online.len() == 1 {
                format!("{} · 1/{total}", online[0])
            } else {
                format!("{}/{total} online", online.len())
            };
            (HubTone::Connected, summary)
        }
        other => (HubTone::Pending, other.to_string()),
    }
}

#[must_use]
pub(crate) fn hub_online_and_total(nodes: &[HubNode]) -> (usize, usize) {
    let online = nodes.iter().filter(|n| n.connected).count();
    (online, nodes.len())
}

#[must_use]
pub(crate) fn hub_counts_label(nodes: &[HubNode]) -> String {
    let (online, total) = hub_online_and_total(nodes);
    format!("{online}/{total}")
}

pub(crate) fn hub_presence_state(tone: HubTone) -> PresenceState {
    match tone {
        HubTone::Connected => PresenceState::Online,
        HubTone::Pending => PresenceState::Reconnecting,
        HubTone::Down => PresenceState::Grace,
        HubTone::Off => PresenceState::Offline,
    }
}

pub(crate) fn hub_is_configured(act: &ActivitySnapshot) -> bool {
    act.node_online && !act.hub.is_empty() && act.hub != "disabled"
}

pub(crate) fn hub_auth_state(act: &ActivitySnapshot) -> &str {
    act.auth_targets
        .get("hub")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(act.hub_auth.as_str())
}

pub(crate) fn hub_is_authenticated(act: &ActivitySnapshot) -> bool {
    matches!(hub_auth_state(act), "valid" | "credentialed")
}

pub(crate) fn hub_auth_button_label(in_flight: Option<&str>, state: &str) -> &'static str {
    if in_flight == Some("hub") {
        "キャンセル"
    } else {
        match state {
            "valid" | "credentialed" => "解除",
            "expired" => "再連携",
            _ => "連携する",
        }
    }
}

pub(crate) fn hub_cta_copy(in_flight: bool, state: &str) -> (&'static str, &'static str) {
    if in_flight {
        (
            "ブラウザで Chronista Hub の連携手続きを進めています…",
            "キャンセル",
        )
    } else if state == "expired" {
        (
            "Chronista Hub の連携期限が切れています。再連携すると接続中の World ノードが表示されます。",
            "Chronista Hub と再連携",
        )
    } else {
        (
            "Chronista Hub に未連携です。連携すると接続中の World ノードが表示されます。",
            "Chronista Hub と連携する",
        )
    }
}

pub(crate) fn auth_action_ipc(in_flight: Option<&str>, target: &str, valid: bool) -> String {
    if in_flight == Some(target) {
        serde_json::json!({ "t": "auth:cancel" }).to_string()
    } else if valid {
        serde_json::json!({ "t": "auth:logout", "target": target }).to_string()
    } else {
        serde_json::json!({ "t": "auth:login", "target": target }).to_string()
    }
}

pub(crate) fn resolve_world_root_lane(state: &SidebarState) -> Option<(&str, &LaneInfo)> {
    let world_path = state
        .activity
        .world_path
        .as_deref()
        .filter(|p| !p.is_empty())?;
    let lanes = state.lanes_by_repo.get(world_path)?;
    let root = lanes
        .iter()
        .find(|l| !is_sub_lane(l))
        .or_else(|| lanes.first())?;
    Some((world_path, root))
}

pub(crate) fn world_lane_count(state: &SidebarState) -> usize {
    state
        .activity
        .world_path
        .as_deref()
        .and_then(|p| state.lanes_by_repo.get(p))
        .map_or(0, Vec::len)
}

// ── World ツリー（Lead = `World Agent` → 子供）の投影（calculation） ──────────────────────────

/// World ツリーの子の種類。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorldChildKind {
    /// 歩荷くん（常駐の最初の子。World の lane が無くても居る）。
    Bokka,
    /// World repo の sub-lane（`lanes_by_repo[world_path][lane_index]`）。
    SubLane { lane_index: usize, key: String },
}

/// World ツリーの子 1 つ（`is_last` で `├─` / `╰─` を選ぶ）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorldChildNode {
    pub(crate) kind: WorldChildKind,
    pub(crate) is_last: bool,
}

/// 第 3 段（`Bokka Base` 配下の役割ボッカ）ノード 1 つ。
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorldRoleNode {
    pub(crate) role: BokkaRole,
    pub(crate) is_last: bool,
}

/// 第 3 段（`Bokka Base` 配下）の子の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BokkaBaseChildKind {
    /// 対話常駐型チャット（先頭固定）。
    Chat,
    /// 役割常駐型ボッカ（`Session Title` / `Topic Watch`）。
    Role(BokkaRole),
}

/// 第 3 段（`Bokka Base` 配下）ノード 1 つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BokkaBaseChildNode {
    pub(crate) kind: BokkaBaseChildKind,
    pub(crate) is_last: bool,
}

/// `Bokka Base` の下にぶら下がる子を並べる（`Bokka Chat` → `Session Title` → `Topic Watch`）。
#[must_use]
pub(crate) fn project_bokka_base_children() -> Vec<BokkaBaseChildNode> {
    let mut kinds = Vec::with_capacity(1 + BokkaRole::ALL.len());
    kinds.push(BokkaBaseChildKind::Chat);
    for role in BokkaRole::ALL {
        kinds.push(BokkaBaseChildKind::Role(role));
    }
    let last = kinds.len().saturating_sub(1);
    kinds
        .into_iter()
        .enumerate()
        .map(|(i, kind)| BokkaBaseChildNode {
            kind,
            is_last: i == last,
        })
        .collect()
}

/// `Bokka Base` の下にぶら下がる役割ノードを並べる（`Session Title` → `Topic Watch`）。
#[cfg(test)]
#[must_use]
pub(crate) fn project_bokka_roles() -> Vec<WorldRoleNode> {
    let last = BokkaRole::ALL.len().saturating_sub(1);
    BokkaRole::ALL
        .into_iter()
        .enumerate()
        .map(|(i, role)| WorldRoleNode {
            role,
            is_last: i == last,
        })
        .collect()
}

/// Lead（`World Agent`）の下にぶら下げる子を並べる: 先頭に `Bokka`、続いて World の sub-lane。
#[must_use]
pub(crate) fn project_world_children(state: &SidebarState) -> Vec<WorldChildNode> {
    let mut kinds = vec![WorldChildKind::Bokka];
    if let Some(lanes) = state
        .activity
        .world_path
        .as_deref()
        .filter(|p| !p.is_empty())
        .and_then(|p| state.lanes_by_repo.get(p))
    {
        kinds.extend(
            lanes
                .iter()
                .enumerate()
                .filter(|(_, l)| is_sub_lane(l))
                .map(|(lane_index, l)| WorldChildKind::SubLane {
                    lane_index,
                    key: l.address.key(),
                }),
        );
    }
    let last = kinds.len().saturating_sub(1);
    kinds
        .into_iter()
        .enumerate()
        .map(|(i, kind)| WorldChildNode {
            kind,
            is_last: i == last,
        })
        .collect()
}

// ── Hub `@組織 → #場所 → 接続ノード` ground-tone tree (calculation) ──────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HubNodeLeaf {
    pub display_name: String,
    pub node_id: String,
    pub connected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HubPlaceGroup {
    pub label: String,
    pub online_count: usize,
    pub total_count: usize,
    pub nodes: Vec<HubNodeLeaf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HubOrgGroup {
    pub label: String,
    pub online_count: usize,
    pub total_count: usize,
    pub places: Vec<HubPlaceGroup>,
}

fn normalize_org_label(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('@').trim();
    if trimmed.is_empty() {
        UNASSIGNED_ORG_LABEL.to_string()
    } else {
        format!("@{trimmed}")
    }
}

fn normalize_place_label(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('#').trim();
    if trimmed.is_empty() {
        UNASSIGNED_PLACE_LABEL.to_string()
    } else {
        format!("#{trimmed}")
    }
}

/// Group `HubNode` entries into `@組織 → #場所 → 接続ノード` without guessing from hostnames.
/// Only explicit `node.org` / `node.place` fields from Hub are used; absent metadata falls into
/// `@未設定` / `#未設定` (Memory: `mem_1Ci4mJRs886qtVZJ777LJ9`).
#[must_use]
pub(crate) fn build_hub_tree(nodes: &[HubNode]) -> Vec<HubOrgGroup> {
    let mut tree: BTreeMap<String, BTreeMap<String, Vec<HubNodeLeaf>>> = BTreeMap::new();
    for node in nodes {
        let org = normalize_org_label(&node.org);
        let place = normalize_place_label(&node.place);
        let display_name = if !node.handle.trim().is_empty() {
            node.handle.trim().to_string()
        } else if !node.node_id.trim().is_empty() {
            node.node_id.trim().to_string()
        } else {
            "node".to_string()
        };
        tree.entry(org)
            .or_default()
            .entry(place)
            .or_default()
            .push(HubNodeLeaf {
                display_name,
                node_id: node.node_id.trim().to_string(),
                connected: node.connected,
            });
    }

    let mut orgs: Vec<HubOrgGroup> = tree
        .into_iter()
        .map(|(org_label, places_map)| {
            let mut places: Vec<HubPlaceGroup> = places_map
                .into_iter()
                .map(|(place_label, mut leaves)| {
                    leaves.sort_by(|a, b| {
                        b.connected
                            .cmp(&a.connected)
                            .then_with(|| a.display_name.cmp(&b.display_name))
                    });
                    let online_count = leaves.iter().filter(|n| n.connected).count();
                    let total_count = leaves.len();
                    HubPlaceGroup {
                        label: place_label,
                        online_count,
                        total_count,
                        nodes: leaves,
                    }
                })
                .collect();
            // Put explicit `#場所` ahead of `#未設定`.
            places.sort_by(|a, b| {
                (a.label == UNASSIGNED_PLACE_LABEL)
                    .cmp(&(b.label == UNASSIGNED_PLACE_LABEL))
                    .then_with(|| a.label.cmp(&b.label))
            });
            let online_count = places.iter().map(|p| p.online_count).sum();
            let total_count = places.iter().map(|p| p.total_count).sum();
            HubOrgGroup {
                label: org_label,
                online_count,
                total_count,
                places,
            }
        })
        .collect();
    // Put explicit `@組織` ahead of `@未設定`.
    orgs.sort_by(|a, b| {
        (a.label == UNASSIGNED_ORG_LABEL)
            .cmp(&(b.label == UNASSIGNED_ORG_LABEL))
            .then_with(|| a.label.cmp(&b.label))
    });
    orgs
}

// ── Bokka Base helpers (calculation + background actions) ───────────────────────────────────

#[must_use]
pub(crate) const fn bokka_resident_presence(status: Option<&ResidentStatus>) -> PresenceState {
    match status {
        Some(s) => match s.state {
            ResidentState::Ready => PresenceState::Online,
            ResidentState::Starting => PresenceState::Reconnecting,
            ResidentState::Unavailable => PresenceState::Grace,
            ResidentState::Disabled | ResidentState::Idle | ResidentState::Stopped => {
                PresenceState::Offline
            }
        },
        None => PresenceState::Offline,
    }
}

#[must_use]
pub(crate) fn bokka_resident_summary(status: Option<&ResidentStatus>) -> String {
    let Some(st) = status else {
        return "未起動".to_string();
    };
    match st.state {
        ResidentState::Ready => match st.latency_ms {
            Some(ms) => format!("Ready · {ms}ms"),
            None => "Ready".to_string(),
        },
        ResidentState::Starting => "起動中…".to_string(),
        ResidentState::Idle => "待機（Idle）".to_string(),
        ResidentState::Disabled => "休止".to_string(),
        ResidentState::Stopped => "停止".to_string(),
        ResidentState::Unavailable => "未準備".to_string(),
    }
}

fn placeholder_bokka_overview() -> BokkaOverview {
    BokkaOverview {
        config_path: vp_paths::vp_config_dir().join("bokka.kdl"),
        models_dir: PathBuf::new(),
        roles: role_views(RoleStates::default()),
        resident: None,
        models: Vec::new(),
        pins_synced: true,
        config_error: None,
    }
}

fn load_bokka_overview_blocking() -> Result<BokkaOverview, String> {
    let env = vp_bokka::BokkaEnv::from_env().map_err(|e| e.to_string())?;
    let state_dir = vp_paths::vp_state_dir();
    let home = dirs::home_dir();
    Ok(vp_bokka::overview::load_overview(
        &env,
        &state_dir,
        home.as_deref(),
    ))
}

pub(crate) fn ensure_bokka_overview_fresh(
    shell: &VpShell,
    cx: &mut Context<VpShell>,
) -> BokkaOverview {
    let (cached, needs_refresh) = {
        let guard = shell.world_panel.overview_cache.borrow();
        let fresh = guard.is_fresh(Instant::now());
        (guard.snapshot.clone(), !fresh)
    };

    if needs_refresh
        && shell
            .world_panel
            .refresh_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        let rt = shell.runtime.rt_handle.clone();
        let flag = Arc::clone(&shell.world_panel.refresh_in_flight);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(load_bokka_overview_blocking)
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r);
            flag.store(false, Ordering::Release);
            let _ = this.update(cx, |shell, cx| {
                match res {
                    Ok(ov) => {
                        shell.world_panel.set_overview(ov);
                    }
                    Err(e) => {
                        shell
                            .world_panel
                            .overview_cache
                            .borrow_mut()
                            .record_err(Instant::now());
                        shell.world_panel.last_bokka_error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    cached.unwrap_or_else(placeholder_bokka_overview)
}

impl VpShell {
    pub(crate) fn toggle_bokka_role(
        &mut self,
        role: BokkaRole,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let rt = self.runtime.rt_handle.clone();
        self.world_panel.last_bokka_error = None;
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || -> Result<BokkaOverview, String> {
                    let env = vp_bokka::BokkaEnv::from_env().map_err(|e| e.to_string())?;
                    vp_bokka::set_role_enabled(&env.config_path, role, enabled)
                        .map_err(|e| e.to_string())?;
                    let state_dir = vp_paths::vp_state_dir();
                    let home = dirs::home_dir();
                    Ok(vp_bokka::overview::load_overview(
                        &env,
                        &state_dir,
                        home.as_deref(),
                    ))
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r);
            let _ = this.update(cx, |shell, cx| {
                match res {
                    Ok(ov) => shell.world_panel.set_overview(ov),
                    Err(e) => shell.world_panel.last_bokka_error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn trigger_bokka_sync(&mut self, cx: &mut Context<Self>) {
        if self.world_panel.sync_in_flight {
            return;
        }
        self.world_panel.sync_in_flight = true;
        self.world_panel.last_bokka_error = None;
        let rt = self.runtime.rt_handle.clone();
        let repo_root = self
            .rrail_ui
            .chains
            .entries_repo
            .clone()
            .or_else(|| {
                self.ui
                    .sidebar_state
                    .activity
                    .world_path
                    .as_deref()
                    .map(PathBuf::from)
            })
            .unwrap_or_else(vp_paths::vp_state_dir);

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let bokka = vp_bokka::Bokka::from_env().map_err(|e| e.to_string())?;
                    // pin がまだ 1 件も無ければ既定 4 モデルを初期化する（役割の ON/OFF は保持される）。
                    let _ = bokka.init(false).map_err(|e| e.to_string())?;

                    let store = vp_chains::ChainStore::from_env();
                    let begun = vp_chains::driver::begin_external(
                        &store,
                        &repo_root,
                        vp_chains::driver::BeginRequest {
                            chain_id: BOKKA_SYNC_CHAIN_ID.to_string(),
                            label: Some("Bokka Base · Sync".to_string()),
                            phases: vec!["Check Pins".into(), "Sync Models".into()],
                            slot: Some("bokka-sync".to_string()),
                            ttl_secs: Some(BOKKA_SYNC_LEASE_SECS),
                            notify_to: None,
                            max_rounds: None,
                        },
                    )
                    .ok();

                    if let Some(ref run) = begun {
                        let _ = vp_chains::driver::step_external(
                            &store,
                            &run.run_id,
                            None,
                            Some("pin 済みモデルを Bokka Base へ同期しています"),
                            Some(BOKKA_SYNC_LEASE_SECS),
                        );
                    }

                    match bokka.sync(false).await {
                        Ok(report) => {
                            let summary = format!("{} モデル同期完了", report.models.len());
                            if let Some(ref run) = begun {
                                let _ = vp_chains::driver::finish_external(
                                    &store,
                                    &run.run_id,
                                    Some(&summary),
                                );
                            }
                            let env = bokka.env().clone();
                            let ov = tokio::task::spawn_blocking(move || {
                                let state_dir = vp_paths::vp_state_dir();
                                let home = dirs::home_dir();
                                vp_bokka::overview::load_overview(&env, &state_dir, home.as_deref())
                            })
                            .await
                            .map_err(|e| e.to_string())?;
                            Ok(ov)
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            if let Some(ref run) = begun {
                                let _ = vp_chains::driver::fail_external(
                                    &store,
                                    &run.run_id,
                                    &msg,
                                    None,
                                );
                            }
                            Err(msg)
                        }
                    }
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r);

            let _ = this.update(cx, |shell, cx| {
                shell.world_panel.sync_in_flight = false;
                match res {
                    Ok(ov) => shell.world_panel.set_overview(ov),
                    Err(e) => shell.world_panel.last_bokka_error = Some(e),
                }
                shell.refresh_chain_runs(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

// ── Rendering ───────────────────────────────────────────────────────────────────────────────

fn render_section_heading(
    title: &'static str,
    trailing: Option<AnyElement>,
    theme: &CreoTheme,
) -> AnyElement {
    let mut row = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(to_rgba(theme.text_secondary))
                .child(title),
        );
    if let Some(right) = trailing {
        row = row.child(right);
    }
    row.into_any_element()
}

fn render_world_lead_card(
    shell: &VpShell,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let state = &shell.ui.sidebar_state;
    let act = &state.activity;
    let is_selected = shell.active_section == super::NavSection::World
        && shell.world_panel.selection == WorldSelection::WorldAgent;

    let world_card: AnyElement = match resolve_world_root_lane(state) {
        Some((_world_path, root_lane)) => {
            let root_addr = root_lane.address.key();
            let is_active = is_selected;
            let is_running = root_lane.pid.is_some() || root_lane.state == "running";
            let awaiting = state
                .awaiting_input
                .get(&root_addr)
                .copied()
                .unwrap_or(false);
            let now_line = lane_now_text(root_lane);
            let dot_state = lane_presence(root_lane, awaiting);
            let model_badge =
                resolve_world_agent_model_badge(root_lane, &shell.ui.chat_models, is_running);

            let start_path = _world_path.to_string();
            let start_addr = root_addr.clone();

            let mut card = CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    let base = d
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS));
                    if is_active {
                        base.bg(to_rgba(theme.brand_primary_subtle))
                            .border_color(to_rgba(theme.brand_primary))
                    } else {
                        base
                    }
                })
                .child(
                    div()
                        .id("world-agent-card")
                        .w_full()
                        .cursor_pointer()
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.select_world_target(WorldSelection::WorldAgent, cx);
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
                                    PresenceDot::new("world-agent-dot", dot_state)
                                        .diameter(WORLD_LEAD_DOT_DIAMETER_PX),
                                )
                                .child(
                                    CreoIcon::new(CreoIconName::Robot)
                                        .size(CreoIconSize::Custom(logical_px(18.0)))
                                        .color(to_hsla(if is_active {
                                            theme.brand_primary
                                        } else {
                                            theme.text_secondary
                                        })),
                                )
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                        .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                                        .text_color(if is_active {
                                            readable_brand_text(theme, theme.brand_primary_subtle)
                                        } else {
                                            to_rgba(theme.text_primary)
                                        })
                                        .truncate()
                                        .child(WORLD_LEAD_LABEL),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .max_w(logical_px(150.0))
                                .truncate()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(if is_running {
                                    theme.text_secondary
                                } else {
                                    theme.text_tertiary
                                }))
                                .child(SharedString::from(model_badge)),
                        ),
                );

            // `now` が無い時は宛先（`agent@world`）を添えて、Lead が誰かを示す
            let (sub_text, sub_color) = match now_line {
                Some(now) => (now, theme.text_secondary),
                None => (WORLD_AGENT_ADDRESS.to_string(), theme.text_tertiary),
            };
            card = card.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(sub_color))
                    .truncate()
                    .child(SharedString::from(sub_text)),
            );

            let mut btn_row = div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoButton::new(
                        "world-focus-root",
                        if is_active { "表示中" } else { "開く" },
                    )
                    .variant(if is_active {
                        CreoButtonVariant::Secondary
                    } else {
                        CreoButtonVariant::Primary
                    })
                    .size(CreoButtonSize::S)
                    .selected(is_active)
                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                        shell.select_world_target(WorldSelection::WorldAgent, cx);
                    })),
                );

            if !is_running {
                btn_row = btn_row.child(
                    CreoButton::new("world-start-root", "起動")
                        .variant(CreoButtonVariant::Secondary)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            let msg = serde_json::json!({
                                "t": "lane:restart",
                                "path": start_path,
                                "address": start_addr,
                            })
                            .to_string();
                            shell.send_sidebar_ipc(&msg);
                            cx.notify();
                        })),
                );
            }

            card.child(btn_row).into_any_element()
        }
        None => {
            let world_path_opt = act.world_path.clone().filter(|p| !p.is_empty());
            let mut card = CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    let base = d
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS));
                    if is_selected {
                        base.bg(to_rgba(theme.brand_primary_subtle))
                            .border_color(to_rgba(theme.brand_primary))
                    } else {
                        base
                    }
                })
                .child(
                    div()
                        .id("world-agent-card-offline")
                        .cursor_pointer()
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.select_world_target(WorldSelection::WorldAgent, cx);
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
                                    PresenceDot::new("world-offline-dot", PresenceState::Offline)
                                        .diameter(WORLD_LEAD_DOT_DIAMETER_PX),
                                )
                                .child(
                                    CreoIcon::new(CreoIconName::Robot)
                                        .size(CreoIconSize::Custom(logical_px(18.0)))
                                        .color(to_hsla(theme.text_tertiary)),
                                )
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                        .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                                        .text_color(to_rgba(theme.text_primary))
                                        .child(WORLD_LEAD_LABEL),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(world_agent_status_label(false)),
                        ),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .truncate()
                        .child(SharedString::from(
                            world_path_opt
                                .clone()
                                .unwrap_or_else(|| "World の接続を待っています…".to_string()),
                        )),
                );

            if let Some(wp) = world_path_opt {
                card = card.child(
                    CreoButton::new("world-boot-request", "World 起動リクエスト")
                        .variant(CreoButtonVariant::Secondary)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            let msg = serde_json::json!({
                                "t": "lane:restart",
                                "path": wp,
                                "address": format!("world/lane/{}", vp_paths::ROOT_LANE_NAME),
                            })
                            .to_string();
                            shell.send_sidebar_ipc(&msg);
                            cx.notify();
                        })),
                );
            }
            card.into_any_element()
        }
    };

    world_card
}

// ── World ツリー: 歩荷くん（Bokka Base）と第 3 段の役割ノード ───────────────────────────

/// World 側で歩荷くんが見えているか（拍の tick はこの間だけ回す）。
fn world_peek_visible(shell: &VpShell) -> bool {
    shell.active_section == super::NavSection::World
        && (shell.sidebar_open
            || matches!(
                shell.world_panel.selection,
                WorldSelection::BokkaBase
                    | WorldSelection::BokkaChat
                    | WorldSelection::BokkaRole(_)
            ))
}

/// 直近の命名（ChainStore の `session:title`）の様子。
pub(crate) fn bokka_title_activity(shell: &VpShell) -> TitleActivity {
    title_activity(
        &shell.rrail_ui.chains.runs,
        vp_chains::run::now_ms(),
        &shell.world_panel.title_outcomes.borrow(),
    )
}

/// 窓の中で成功した命名の run のうち、結果をまだ読んでいないものの航跡ログ末尾を裏で読む（1 run 1 回）。
pub(crate) fn ensure_title_outcomes(shell: &VpShell, cx: &mut Context<VpShell>) {
    let pending: Vec<vp_chains::ChainRun> = title_runs_needing_outcome(
        &shell.rrail_ui.chains.runs,
        vp_chains::run::now_ms(),
        &shell.world_panel.title_outcomes.borrow(),
    )
    .into_iter()
    .cloned()
    .collect();
    spawn_title_outcome_probe(shell, pending, cx);
}

/// 履歴テーブル用にまだ未読の `session:title` 成功 run を抽出する（新しい順・最大 `limit` 件）。
#[must_use]
pub(crate) fn title_history_runs_needing_outcome<'a>(
    runs: &'a [vp_chains::ChainRun],
    known: &HashMap<String, TitleOutcome>,
    limit: usize,
) -> Vec<&'a vp_chains::ChainRun> {
    filter_session_title_runs(runs)
        .into_iter()
        .take(limit)
        .filter(|r| matches!(r.state, vp_chains::ChainRunState::Succeeded))
        .filter(|r| !known.contains_key(&r.run_id))
        .collect()
}

/// 消えた run のキャッシュを捨てながら新しい結果を反映するための helper。
pub(crate) fn retain_and_extend_title_outcomes(
    outcomes: &mut HashMap<String, TitleOutcome>,
    live_runs: &[vp_chains::ChainRun],
    found: Vec<(String, TitleOutcome)>,
) {
    let live: HashSet<&str> = live_runs.iter().map(|r| r.run_id.as_str()).collect();
    outcomes.retain(|id, _| live.contains(id.as_str()));
    outcomes.extend(found);
}

/// 履歴テーブル向けに、直近の `session:title` 成功 run のうち未読分のログ末尾を裏で読む。
pub(crate) fn ensure_title_history_outcomes(shell: &VpShell, cx: &mut Context<VpShell>) {
    let pending: Vec<vp_chains::ChainRun> = title_history_runs_needing_outcome(
        &shell.rrail_ui.chains.runs,
        &shell.world_panel.title_outcomes.borrow(),
        TITLE_HISTORY_PROBE_LIMIT,
    )
    .into_iter()
    .cloned()
    .collect();
    spawn_title_outcome_probe(shell, pending, cx);
}

fn spawn_title_outcome_probe(
    shell: &VpShell,
    pending: Vec<vp_chains::ChainRun>,
    cx: &mut Context<VpShell>,
) {
    if pending.is_empty()
        || shell
            .world_panel
            .title_probe_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        return;
    }
    let rt = shell.runtime.rt_handle.clone();
    let flag = Arc::clone(&shell.world_panel.title_probe_in_flight);
    cx.spawn(async move |this, cx| {
        let read = rt
            .spawn_blocking(move || {
                let store = vp_chains::ChainStore::from_env();
                pending
                    .into_iter()
                    .map(|run| {
                        let tail = store
                            .log_path_of(&run)
                            .ok()
                            .and_then(|p| vp_chains::run::tail_log(&p, 4096, 16))
                            .unwrap_or_default();
                        (run.run_id, parse_title_outcome(&tail))
                    })
                    .collect::<Vec<_>>()
            })
            .await;
        flag.store(false, Ordering::Release);
        let _ = this.update(cx, |shell, cx| {
            if let Ok(found) = read {
                let mut outcomes = shell.world_panel.title_outcomes.borrow_mut();
                retain_and_extend_title_outcomes(&mut outcomes, &shell.rrail_ui.chains.runs, found);
            }
            cx.notify();
        });
    })
    .detach();
}

/// いまの shell から歩荷くんの気分を決める（tick の中で次の間合いを測るのに使う）。
fn current_bokka_mood(shell: &VpShell, now: Instant) -> BokkaMood {
    if shell.world_panel.is_bokka_poked(now) {
        return BokkaMood::Reacting;
    }
    if shell.bokka_chat.is_generating() {
        return BokkaMood::Working;
    }
    let title = bokka_title_activity(shell);
    let guard = shell.world_panel.overview_cache.borrow();
    let resident = guard.snapshot.as_ref().and_then(|o| o.resident.as_ref());
    bokka_mood(&BokkaSignals {
        resident,
        sync_in_flight: shell.world_panel.sync_in_flight,
        title: &title,
        poked: false,
        has_error: false,
    })
}

/// 歩荷くんの拍を進める tick を（要る時だけ）回す。間合いは [`next_beat_delay`] が決め、
/// World が閉じたら止まる。reduced motion の時は、つつかれた反応を待機へ戻すためだけに回す。
pub(crate) fn ensure_bokka_tick(shell: &VpShell, mood: BokkaMood, cx: &mut Context<VpShell>) {
    if cx.creo_reduced_motion() && mood != BokkaMood::Reacting {
        return;
    }
    let wp = &shell.world_panel;
    if wp
        .bokka_ticking
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let generation = wp.bokka_tick_gen;
    let first = next_beat_delay(mood, wp.bokka_beat);
    cx.spawn(async move |this, cx| {
        let mut delay = first;
        loop {
            cx.background_executor().timer(delay).await;
            let next = this
                .update(cx, |shell, cx| -> Option<Duration> {
                    // つつかれて新しい世代が始まっていれば、こちらは黙って降りる（flag は新しい世代のもの）
                    if shell.world_panel.bokka_tick_gen != generation {
                        return None;
                    }
                    let stop = |shell: &mut VpShell| {
                        shell
                            .world_panel
                            .bokka_ticking
                            .store(false, Ordering::Release);
                        None
                    };
                    if !world_peek_visible(shell) {
                        return stop(shell);
                    }
                    let now = Instant::now();
                    if !shell.world_panel.settle_bokka_poke(now) {
                        shell.world_panel.bokka_beat = shell.world_panel.bokka_beat.wrapping_add(1);
                    }
                    let mood = current_bokka_mood(shell, now);
                    cx.notify();
                    if cx.creo_reduced_motion() && mood != BokkaMood::Reacting {
                        return stop(shell);
                    }
                    Some(next_beat_delay(mood, shell.world_panel.bokka_beat))
                })
                .ok()
                .flatten();
            match next {
                Some(d) => delay = d,
                None => break,
            }
        }
    })
    .detach();
}

/// 子ノードの左に置く 1 段ぶんのガター（Lanes の sub-lane 枝と同じ幅・太さ・地トーン）。
fn world_child_gutter(guide: TreeGuide, style: TreeGuideStyle) -> AnyElement {
    render_sized_tree_gutter(
        SizedTreeGuide {
            width_px: WORLD_TREE_GUTTER_PX,
            guide,
        },
        TreeGuideStyles::uniform(style),
    )
}

/// 枝の描き方（選択中だけ brand 色。稼働中のスイープは 60fps で描き続けるので World ツリーでは使わない）。
fn world_branch_style(theme: &CreoTheme, tuning: AmbientTuning, is_active: bool) -> TreeGuideStyle {
    TreeGuideStyle::for_branch(
        theme,
        tuning,
        BranchFlags {
            is_active,
            ..BranchFlags::default()
        },
        0.0,
    )
}

/// `Bokka Base` の第 2 段ノード + 展開時の第 3 段役割ノード群（`Session Title` / `Topic Watch`）。
fn render_bokka_child(
    shell: &VpShell,
    overview: &BokkaOverview,
    is_last: bool,
    theme: &CreoTheme,
    tuning: AmbientTuning,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    ensure_title_outcomes(shell, cx);
    let wp = &shell.world_panel;
    let now = Instant::now();
    let title = bokka_title_activity(shell);
    let has_error = wp.last_bokka_error.is_some() || overview.config_error.is_some();
    let signals = BokkaSignals {
        resident: overview.resident.as_ref(),
        sync_in_flight: wp.sync_in_flight,
        title: &title,
        poked: wp.is_bokka_poked(now),
        has_error,
    };
    let mood = bokka_mood(&signals);
    let reduced_motion = cx.creo_reduced_motion();
    // reduced motion では拍を進めず、拍 1 の姿勢で止めて描く（Reacting の跳ね = 拍 0 を避ける）
    let pose_beat = if reduced_motion { 1 } else { wp.bokka_beat };
    let pose = bokka_pose(mood, pose_beat);
    let speech = bokka_speech(&signals, wp.bokka_poke_count.saturating_sub(1));
    ensure_bokka_tick(shell, mood, cx);

    let expanded = wp.bokka_base_expanded;
    let is_selected = wp.selection == WorldSelection::BokkaBase;
    let resident_dot = bokka_resident_presence(overview.resident.as_ref());
    let resident_summary = bokka_resident_summary(overview.resident.as_ref());
    let hover_bg = to_rgba(theme.surface_bg_emphasis);

    let avatar = div()
        .id("bokka-avatar")
        .flex_shrink_0()
        .cursor_pointer()
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.world_panel.poke_bokka(Instant::now());
            cx.notify();
        }))
        .child(bokka_bot::render_bokka_avatar(mood, pose, theme));

    let chevron = div()
        .id("bokka-base-chevron")
        .flex_shrink_0()
        .p(logical_px(2.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.world_panel.bokka_base_expanded = !shell.world_panel.bokka_base_expanded;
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

    let info = div()
        .id("bokka-node-select")
        .flex_1()
        .min_w_0()
        .cursor_pointer()
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.select_world_target(WorldSelection::BokkaBase, cx);
        }))
        .flex()
        .flex_col()
        .gap(logical_px(1.5))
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
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                                .text_color(if is_selected {
                                    readable_brand_text(theme, theme.brand_primary_subtle)
                                } else {
                                    to_rgba(theme.text_primary)
                                })
                                .truncate()
                                .child(BOKKA_NODE_LABEL),
                        )
                        .child(PresenceDot::new("world-bokka-dot", resident_dot).diameter(7.0)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(resident_summary)),
                ),
        )
        .child(
            div()
                .text_size(logical_px(10.0))
                .text_color(to_rgba(if speech.event_linked {
                    theme.text_primary
                } else {
                    theme.text_tertiary
                }))
                .whitespace_nowrap()
                .truncate()
                .child(SharedString::from(speech.text)),
        );

    // ガターは行に引き伸ばされて高さを得るので、行は stretch（中身の揃えは内側の div で決める）
    let row = div()
        .w_full()
        .flex()
        .items_stretch()
        .child(world_child_gutter(
            TreeGuide::connector_to(
                is_last,
                WORLD_TREE_TRUNK_X_PX,
                WORLD_CHILD_BRANCH_Y_PX,
                WORLD_TREE_GUTTER_PX,
            ),
            world_branch_style(theme, tuning, is_selected),
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .px(logical_px(tokens::SPACING_XS))
                .py(logical_px(WORLD_CHILD_ROW_PAD_Y_PX))
                .rounded(logical_px(tokens::RADIUS_S))
                .bg(if is_selected {
                    to_rgba(theme.brand_primary_subtle)
                } else {
                    to_rgba(theme.surface_surface).alpha(0.0)
                })
                .hover(move |s| if is_selected { s } else { s.bg(hover_bg) })
                .flex()
                .items_start()
                .gap(logical_px(tokens::SPACING_XS))
                .child(avatar)
                .child(info)
                .child(chevron),
        );

    let mut node = div().w_full().flex().flex_col().child(row);
    if expanded {
        let role_states = overview.role_states();
        let chat_generating = shell.bokka_chat.is_generating();
        let chat_session_count = shell.bokka_chat.store.sessions().len();
        for child in project_bokka_base_children() {
            let child_row = match child.kind {
                BokkaBaseChildKind::Chat => {
                    let chat_selected = wp.selection == WorldSelection::BokkaChat;
                    let chat_dot = if chat_generating {
                        PresenceState::Reconnecting
                    } else {
                        resident_dot
                    };
                    let chat_badge = if chat_generating {
                        "生成中".to_string()
                    } else if chat_session_count > 0 {
                        format!("{chat_session_count}")
                    } else {
                        "対話".to_string()
                    };
                    div()
                        .w_full()
                        .flex()
                        .items_stretch()
                        .child(world_child_gutter(
                            TreeGuide::continuation(!is_last, WORLD_TREE_TRUNK_X_PX),
                            world_branch_style(theme, tuning, false),
                        ))
                        .child(render_sized_tree_gutter(
                            SizedTreeGuide {
                                width_px: WORLD_L3_GUTTER_PX,
                                guide: TreeGuide::connector_to(
                                    child.is_last,
                                    WORLD_L3_TRUNK_X_PX,
                                    WORLD_ROLE_BRANCH_Y_PX,
                                    WORLD_L3_GUTTER_PX,
                                ),
                            },
                            TreeGuideStyles::uniform(world_branch_style(
                                theme,
                                tuning,
                                chat_selected,
                            )),
                        ))
                        .child(
                            div()
                                .id("world-bokka-chat")
                                .flex_1()
                                .min_w_0()
                                .min_h(logical_px(WORLD_ROLE_ROW_HEIGHT_PX))
                                .px(logical_px(tokens::SPACING_XS))
                                .py(logical_px(WORLD_ROLE_ROW_PAD_Y_PX))
                                .rounded(logical_px(tokens::RADIUS_S))
                                .bg(if chat_selected {
                                    to_rgba(theme.brand_primary_subtle)
                                } else {
                                    to_rgba(theme.surface_surface).alpha(0.0)
                                })
                                .cursor_pointer()
                                .hover(move |s| if chat_selected { s } else { s.bg(hover_bg) })
                                .on_click(cx.listener(|shell, _ev, _win, cx| {
                                    shell.select_world_target(WorldSelection::BokkaChat, cx);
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
                                            PresenceDot::new("world-bokka-chat-dot", chat_dot)
                                                .diameter(6.5),
                                        )
                                        .child(
                                            CreoIcon::new(CreoIconName::Chat)
                                                .size(CreoIconSize::Custom(logical_px(11.0)))
                                                .color(to_hsla(if chat_selected {
                                                    theme.brand_primary
                                                } else {
                                                    theme.text_secondary
                                                })),
                                        )
                                        .child(
                                            div()
                                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                                .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                                                .text_color(if chat_selected {
                                                    readable_brand_text(
                                                        theme,
                                                        theme.brand_primary_subtle,
                                                    )
                                                } else {
                                                    to_rgba(theme.text_primary)
                                                })
                                                .truncate()
                                                .child(super::bokka_chat::BOKKA_CHAT_NODE_LABEL),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .text_size(logical_px(10.0))
                                        .text_color(to_rgba(if chat_generating {
                                            theme.text_primary
                                        } else {
                                            theme.text_tertiary
                                        }))
                                        .child(SharedString::from(chat_badge)),
                                ),
                        )
                }
                BokkaBaseChildKind::Role(role) => {
                    let role_selected = wp.selection == WorldSelection::BokkaRole(role);
                    let role_dot =
                        bokka_role_presence(role, role_states, overview.resident.as_ref());
                    let role_badge = match role {
                        BokkaRole::SessionNaming => match title {
                            TitleActivity::Naming { .. } => "命名中",
                            TitleActivity::JustNamed { .. } => "命名済",
                            TitleActivity::Quiet => bokka_role_status_label(role, role_states),
                        },
                        BokkaRole::TopicShift => bokka_role_status_label(role, role_states),
                    };
                    div()
                        .w_full()
                        .flex()
                        .items_stretch()
                        .child(world_child_gutter(
                            TreeGuide::continuation(!is_last, WORLD_TREE_TRUNK_X_PX),
                            world_branch_style(theme, tuning, false),
                        ))
                        .child(render_sized_tree_gutter(
                            SizedTreeGuide {
                                width_px: WORLD_L3_GUTTER_PX,
                                guide: TreeGuide::connector_to(
                                    child.is_last,
                                    WORLD_L3_TRUNK_X_PX,
                                    WORLD_ROLE_BRANCH_Y_PX,
                                    WORLD_L3_GUTTER_PX,
                                ),
                            },
                            TreeGuideStyles::uniform(world_branch_style(
                                theme,
                                tuning,
                                role_selected,
                            )),
                        ))
                        .child(
                            div()
                                .id(SharedString::from(format!("world-role-{}", role.id())))
                                .flex_1()
                                .min_w_0()
                                .min_h(logical_px(WORLD_ROLE_ROW_HEIGHT_PX))
                                .px(logical_px(tokens::SPACING_XS))
                                .py(logical_px(WORLD_ROLE_ROW_PAD_Y_PX))
                                .rounded(logical_px(tokens::RADIUS_S))
                                .bg(if role_selected {
                                    to_rgba(theme.brand_primary_subtle)
                                } else {
                                    to_rgba(theme.surface_surface).alpha(0.0)
                                })
                                .cursor_pointer()
                                .hover(move |s| if role_selected { s } else { s.bg(hover_bg) })
                                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                    shell.select_world_target(WorldSelection::BokkaRole(role), cx);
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
                                                    "world-role-dot-{}",
                                                    role.id()
                                                )),
                                                role_dot,
                                            )
                                            .diameter(6.5),
                                        )
                                        .child(
                                            div()
                                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                                .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                                                .text_color(if role_selected {
                                                    readable_brand_text(
                                                        theme,
                                                        theme.brand_primary_subtle,
                                                    )
                                                } else {
                                                    to_rgba(theme.text_primary)
                                                })
                                                .truncate()
                                                .child(bokka_role_node_label(role)),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .text_size(logical_px(10.0))
                                        .text_color(to_rgba(if role_states.is_effective(role) {
                                            theme.text_secondary
                                        } else {
                                            theme.text_tertiary
                                        }))
                                        .child(role_badge),
                                ),
                        )
                }
            };
            node = node.child(child_row);
        }
    }
    node.into_any_element()
}

/// World の sub-lane の子ノード（将来の World 配下エージェントの席）。
fn render_world_sub_lane_child(
    shell: &VpShell,
    world_path: &str,
    lane_index: usize,
    is_last: bool,
    theme: &CreoTheme,
    tuning: AmbientTuning,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let state = &shell.ui.sidebar_state;
    let lane = state.lanes_by_repo.get(world_path)?.get(lane_index)?;
    let addr = lane.address.key();
    let is_active = shell.world_panel.selection == WorldSelection::WorldSubLane(addr.clone());
    let awaiting = state.awaiting_input.get(&addr).copied().unwrap_or(false);
    let click_addr = addr.clone();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let row = div()
        .w_full()
        .flex()
        .child(world_child_gutter(
            TreeGuide::connector_to(
                is_last,
                WORLD_TREE_TRUNK_X_PX,
                WORLD_CHILD_BRANCH_Y_PX,
                WORLD_TREE_GUTTER_PX,
            ),
            world_branch_style(theme, tuning, is_active),
        ))
        .child(
            div()
                .id(SharedString::from(format!("world-sub-{lane_index}-{addr}")))
                .flex_1()
                .min_w_0()
                .min_h(logical_px(
                    bokka_bot::AVATAR_PX + WORLD_CHILD_ROW_PAD_Y_PX * 2.0,
                ))
                .px(logical_px(tokens::SPACING_XS))
                .py(logical_px(WORLD_CHILD_ROW_PAD_Y_PX))
                .rounded(logical_px(tokens::RADIUS_S))
                .bg(if is_active {
                    to_rgba(theme.brand_primary_subtle)
                } else {
                    to_rgba(theme.surface_surface).alpha(0.0)
                })
                .cursor_pointer()
                .hover(move |s| if is_active { s } else { s.bg(hover_bg) })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.select_world_target(WorldSelection::WorldSubLane(click_addr.clone()), cx);
                }))
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    PresenceDot::new(
                        SharedString::from(format!("world-sub-dot-{lane_index}-{addr}")),
                        lane_presence(lane, awaiting),
                    )
                    .diameter(7.0),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                        .text_color(to_rgba(theme.text_primary))
                        .truncate()
                        .child(SharedString::from(lane.address.name.clone())),
                ),
        )
        .into_any_element();
    Some(row)
}

/// 上部の World ツリー: Lead（`World Agent`）のカードと、その下に枝でぶら下がる子供。
fn render_world_tree_section(
    shell: &VpShell,
    overview: &BokkaOverview,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let metrics = super::editor_host::read_editor_metrics(&shell.editor_host, cx);
    let tuning = AmbientTuning::from_metrics(&metrics, cx.creo_reduced_motion());
    let lead = render_world_lead_card(shell, theme, cx);
    let state = &shell.ui.sidebar_state;
    let world_path = state.activity.world_path.clone().unwrap_or_default();

    // 子供の行の間は詰めて並べる（隙間があると幹が途切れる）
    let mut children = div().w_full().flex().flex_col();
    for child in project_world_children(state) {
        let el = match child.kind {
            WorldChildKind::Bokka => {
                render_bokka_child(shell, overview, child.is_last, theme, tuning, cx)
            }
            WorldChildKind::SubLane { lane_index, .. } => {
                let Some(el) = render_world_sub_lane_child(
                    shell,
                    &world_path,
                    lane_index,
                    child.is_last,
                    theme,
                    tuning,
                    cx,
                ) else {
                    continue;
                };
                el
            }
        };
        children = children.child(el);
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(lead)
        .child(children)
        .into_any_element()
}

fn render_hub_section(shell: &VpShell, theme: &CreoTheme, cx: &mut Context<VpShell>) -> AnyElement {
    let act = &shell.ui.sidebar_state.activity;
    let (hub_tone, _hub_text) = hub_tone_and_summary(act);
    let hub_dot = hub_presence_state(hub_tone);
    let hub_configured = hub_is_configured(act);
    let hub_state = hub_auth_state(act);
    let hub_authed = hub_is_authenticated(act);
    let hub_in_flight = act.auth_in_flight.as_deref() == Some("hub");

    let counts = hub_counts_label(&act.hub_nodes);
    let hub_auth_label = hub_auth_button_label(act.auth_in_flight.as_deref(), hub_state);
    let hub_ipc = auth_action_ipc(act.auth_in_flight.as_deref(), "hub", hub_authed);

    let mut heading_right = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(PresenceDot::new("world-hub-dot", hub_dot).diameter(8.0))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(counts)),
        );

    if hub_configured {
        heading_right = heading_right.child(
            CreoButton::new("world-hub-auth-btn", hub_auth_label)
                .variant(if hub_authed || hub_in_flight {
                    CreoButtonVariant::Ghost
                } else {
                    CreoButtonVariant::Primary
                })
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.send_sidebar_ipc(&hub_ipc);
                    cx.notify();
                })),
        );
    }

    let mut body_col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    if hub_configured && !hub_authed {
        let login_ipc = auth_action_ipc(act.auth_in_flight.as_deref(), "hub", false);
        let (cta_desc, cta_btn_label) = hub_cta_copy(hub_in_flight, hub_state);
        body_col = body_col.child(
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
                        .text_color(to_rgba(theme.text_secondary))
                        .child(cta_desc),
                )
                .child(
                    CreoButton::new("world-hub-login-cta", cta_btn_label)
                        .variant(if hub_in_flight {
                            CreoButtonVariant::Secondary
                        } else {
                            CreoButtonVariant::Primary
                        })
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.send_sidebar_ipc(&login_ipc);
                            cx.notify();
                        })),
                ),
        );
    }

    if act.hub_nodes.is_empty() {
        body_col = body_col.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(if !act.node_online {
                    "Daemon に接続していません"
                } else if !hub_configured {
                    "Chronista Hub は未設定です"
                } else {
                    "接続中のリモートノードはありません"
                }),
        );
    } else {
        let tree = build_hub_tree(&act.hub_nodes);
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        for (org_idx, org) in tree.into_iter().enumerate() {
            let org_expanded = shell.world_panel.is_org_expanded(&org.label);
            let org_key_click = org.label.clone();
            let org_chevron = if org_expanded {
                CreoIconName::ChevronDown
            } else {
                CreoIconName::ChevronRight
            };

            let mut org_block = div().w_full().flex().flex_col().gap(logical_px(2.0)).child(
                div()
                    .id(SharedString::from(format!("hub-org-{org_idx}")))
                    .w_full()
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(3.0))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.world_panel.toggle_org(&org_key_click);
                        cx.notify();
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
                                CreoIcon::new(org_chevron)
                                    .size(CreoIconSize::Xs)
                                    .color(to_hsla(theme.text_tertiary)),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(to_rgba(theme.text_secondary))
                                    .truncate()
                                    .child(SharedString::from(org.label.clone())),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(logical_px(10.0))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(SharedString::from(format!(
                                "{}/{}",
                                org.online_count, org.total_count
                            ))),
                    ),
            );

            if org_expanded {
                for (place_idx, place) in org.places.into_iter().enumerate() {
                    let place_expanded = shell
                        .world_panel
                        .is_place_expanded(&org.label, &place.label);
                    let org_for_place = org.label.clone();
                    let place_for_click = place.label.clone();
                    let place_chevron = if place_expanded {
                        CreoIconName::ChevronDown
                    } else {
                        CreoIconName::ChevronRight
                    };

                    let mut place_block = div()
                        .w_full()
                        .pl(logical_px(tokens::SPACING_S))
                        .flex()
                        .flex_col()
                        .gap(logical_px(2.0))
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "hub-place-{org_idx}-{place_idx}"
                                )))
                                .w_full()
                                .px(logical_px(tokens::SPACING_XS))
                                .py(logical_px(3.0))
                                .rounded(logical_px(tokens::RADIUS_S))
                                .cursor_pointer()
                                .hover(move |s| s.bg(hover_bg))
                                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                    shell
                                        .world_panel
                                        .toggle_place(&org_for_place, &place_for_click);
                                    cx.notify();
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
                                            CreoIcon::new(place_chevron)
                                                .size(CreoIconSize::Xs)
                                                .color(to_hsla(theme.text_tertiary)),
                                        )
                                        .child(
                                            div()
                                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                                .text_color(to_rgba(theme.text_secondary))
                                                .truncate()
                                                .child(SharedString::from(place.label.clone())),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(logical_px(10.0))
                                        .text_color(to_rgba(theme.text_tertiary))
                                        .child(SharedString::from(format!(
                                            "{}/{}",
                                            place.online_count, place.total_count
                                        ))),
                                ),
                        );

                    if place_expanded {
                        for (node_idx, leaf) in place.nodes.into_iter().enumerate() {
                            let dot_state = if leaf.connected {
                                PresenceState::Online
                            } else {
                                PresenceState::Offline
                            };
                            place_block = place_block.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "hub-leaf-{org_idx}-{place_idx}-{node_idx}"
                                    )))
                                    .w_full()
                                    .pl(logical_px(tokens::SPACING_M))
                                    .pr(logical_px(tokens::SPACING_XS))
                                    .py(logical_px(3.0))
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
                                                        "world-node-{org_idx}-{place_idx}-{node_idx}-{}-{}",
                                                        leaf.display_name, leaf.node_id
                                                    )),
                                                    dot_state,
                                                )
                                                .diameter(7.5),
                                            )
                                            .child(
                                                div()
                                                    .text_size(logical_px(
                                                        tokens::TYPOGRAPHY_SIZE_XS,
                                                    ))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(to_rgba(if leaf.connected {
                                                        theme.text_primary
                                                    } else {
                                                        theme.text_secondary
                                                    }))
                                                    .truncate()
                                                    .child(SharedString::from(leaf.display_name)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .whitespace_nowrap()
                                            .text_size(logical_px(10.0))
                                            .text_color(to_rgba(if leaf.connected {
                                                theme.text_secondary
                                            } else {
                                                theme.text_tertiary
                                            }))
                                            .child(hub_node_status_label(leaf.connected)),
                                    ),
                            );
                        }
                    }

                    org_block = org_block.child(place_block);
                }
            }

            body_col = body_col.child(org_block);
        }
    }

    div()
        .w_full()
        .pt(logical_px(tokens::SPACING_XS))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_S))
        .child(render_section_heading(
            SECTION_HUB,
            Some(heading_right.into_any_element()),
            theme,
        ))
        .child(body_col)
        .into_any_element()
}

pub(crate) fn render_world_panel(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let world_lanes_count = world_lane_count(&shell.ui.sidebar_state);
    let bokka_overview = ensure_bokka_overview_fresh(shell, cx);

    let header = div()
        .px(logical_px(tokens::SPACING_M))
        .pt(logical_px(tokens::SPACING_M))
        .pb(logical_px(tokens::SPACING_XS))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoIcon::new(super::lrail::section_icon(super::NavSection::World))
                        .size(CreoIconSize::S)
                        .color(to_hsla(theme.text_secondary)),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SECTION_WORLD),
                ),
        )
        .child(
            CreoPill::new(SharedString::from(format!("{world_lanes_count} lanes")))
                .variant(CreoPillVariant::Info)
                .size(CreoPillSize::S),
        );

    let sections = vec![
        render_world_tree_section(shell, &bokka_overview, &theme, cx),
        render_hub_section(shell, &theme, cx),
    ];

    let body = CreoScrollList::new("world-panel-scroll")
        .gap(CreoListGap::M)
        .padding(SurfacePadding::M)
        .track_scroll(&shell.world_panel.scroll)
        .children(sections);

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(body)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane(name: &str) -> LaneInfo {
        serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": name, "key": format!("world/lane/{name}")}
        }))
        .unwrap()
    }

    #[test]
    fn world_peek_is_world_tree_over_hub_with_world_agent_lead() {
        assert_eq!(WORLD_PANEL_SECTIONS, ["World", "Hub"]);
        assert_eq!(WORLD_LEAD_LABEL, "World Agent");
        assert_eq!(BOKKA_NODE_LABEL, "Bokka Base");
    }

    #[test]
    fn world_panel_defaults_to_expanded_bokka_base_and_three_level_roles() {
        let wp = WorldPanelState::default();
        assert_eq!(wp.selection, WorldSelection::WorldAgent);
        assert!(wp.bokka_base_expanded);

        let roles = project_bokka_roles();
        assert_eq!(
            roles,
            vec![
                WorldRoleNode {
                    role: BokkaRole::SessionNaming,
                    is_last: false,
                },
                WorldRoleNode {
                    role: BokkaRole::TopicShift,
                    is_last: true,
                },
            ]
        );
        let children = project_bokka_base_children();
        assert_eq!(
            children,
            vec![
                BokkaBaseChildNode {
                    kind: BokkaBaseChildKind::Chat,
                    is_last: false,
                },
                BokkaBaseChildNode {
                    kind: BokkaBaseChildKind::Role(BokkaRole::SessionNaming),
                    is_last: false,
                },
                BokkaBaseChildNode {
                    kind: BokkaBaseChildKind::Role(BokkaRole::TopicShift),
                    is_last: true,
                },
            ]
        );
        // 第 3 段の枝の長さも第 2 段 / Lanes sub-lane と一致
        assert!(
            ((WORLD_L3_GUTTER_PX - WORLD_L3_TRUNK_X_PX) - (TREE_LEVEL_GUTTER_PX - TREE_L2_TRUNK_X))
                .abs()
                < 1e-3
        );
    }

    #[test]
    fn world_tree_trunk_sits_under_lead_dot_and_keeps_lanes_branch_length() {
        // 枠 1px + `SurfacePadding::S` 8px + dot 9px の半分
        assert!((WORLD_TREE_TRUNK_X_PX - 13.5).abs() < 1e-3);
        // 幹 → 子の左端の枝の長さは Lanes の sub-lane と同じ
        assert!(
            ((WORLD_TREE_GUTTER_PX - WORLD_TREE_TRUNK_X_PX)
                - (TREE_LEVEL_GUTTER_PX - TREE_L2_TRUNK_X))
                .abs()
                < 1e-3
        );
        // 枝は子の行のアバター中心へ折れる
        assert!(
            (WORLD_CHILD_BRANCH_Y_PX - (WORLD_CHILD_ROW_PAD_Y_PX + bokka_bot::AVATAR_PX / 2.0))
                .abs()
                < 1e-3
        );
    }

    #[test]
    fn world_tree_hangs_bokka_first_then_world_sub_lanes() {
        // World が未接続でも Bokka は居る（唯一の子 = 最後の子）
        let mut state = SidebarState::default();
        assert_eq!(
            project_world_children(&state),
            vec![WorldChildNode {
                kind: WorldChildKind::Bokka,
                is_last: true
            }]
        );

        // lead だけなら子は Bokka のみ
        state.activity.world_path = Some("/world".into());
        state
            .lanes_by_repo
            .insert("/world".into(), vec![lane("lead")]);
        assert_eq!(project_world_children(&state).len(), 1);

        // sub-lane は Bokka の後ろに並び、最後の 1 つだけが `╰─`
        state.lanes_by_repo.insert(
            "/world".into(),
            vec![lane("probe"), lane("lead"), lane("scout")],
        );
        let children = project_world_children(&state);
        assert_eq!(
            children,
            vec![
                WorldChildNode {
                    kind: WorldChildKind::Bokka,
                    is_last: false
                },
                WorldChildNode {
                    kind: WorldChildKind::SubLane {
                        lane_index: 0,
                        key: "world/lane/probe".into()
                    },
                    is_last: false
                },
                WorldChildNode {
                    kind: WorldChildKind::SubLane {
                        lane_index: 2,
                        key: "world/lane/scout".into()
                    },
                    is_last: true
                },
            ]
        );
    }

    #[test]
    fn bokka_poke_reacts_then_settles_back_after_react_duration() {
        let mut wp = WorldPanelState::default();
        let t0 = Instant::now();
        assert!(!wp.is_bokka_poked(t0));
        wp.bokka_beat = 7;
        wp.poke_bokka(t0);
        assert!(wp.is_bokka_poked(t0));
        assert_eq!(wp.bokka_beat, 0, "跳ねる拍から数え直す");
        assert_eq!(wp.bokka_poke_count, 1);
        let gen_after_first = wp.bokka_tick_gen;

        let mid = t0 + bokka_bot::REACT_DURATION / 2;
        assert!(!wp.settle_bokka_poke(mid));
        assert!(wp.is_bokka_poked(mid));

        wp.poke_bokka(mid);
        assert_eq!(wp.bokka_poke_count, 2, "つつくたびにひとことが巡回する");
        assert_ne!(wp.bokka_tick_gen, gen_after_first, "古い tick は降りる");

        let after = mid + bokka_bot::REACT_DURATION;
        assert!(wp.settle_bokka_poke(after));
        assert!(!wp.is_bokka_poked(after));
        assert!(!wp.settle_bokka_poke(after), "一度戻れば何もしない");
    }

    #[test]
    fn world_lane_count_and_root_resolution_handle_configured_world() {
        let mut state = SidebarState::default();
        assert_eq!(world_lane_count(&state), 0);
        assert!(resolve_world_root_lane(&state).is_none());

        state.activity.world_path = Some("/world".into());
        state
            .lanes_by_repo
            .insert("/world".into(), vec![lane("probe"), lane("lead")]);

        assert_eq!(world_lane_count(&state), 2);
        let (path, found) = resolve_world_root_lane(&state).expect("root lane found");
        assert_eq!(path, "/world");
        assert_eq!(found.address.key(), "world/lane/lead");
    }

    #[test]
    fn world_agent_model_badge_combines_agent_and_configured_model() {
        let root: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "lead", "key": "world/lane/lead"},
            "agent": "agy",
            "sessions": {
                "root": 1,
                "focused": 1,
                "sessions": [{
                    "key": 1,
                    "agent": "agy",
                    "mode": "gui",
                    "settings": {"agy": {"model": "gemini-4-carbon"}}
                }]
            }
        }))
        .unwrap();
        let chats = HashMap::new();
        assert_eq!(
            resolve_world_agent_model_badge(&root, &chats, true),
            "agy gemini-4-carbon"
        );

        let bare: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "lead", "key": "world/lane/lead"}
        }))
        .unwrap();
        assert_eq!(
            resolve_world_agent_model_badge(&bare, &chats, true),
            "running"
        );
        assert_eq!(
            resolve_world_agent_model_badge(&bare, &chats, false),
            "stopped"
        );
    }

    #[test]
    fn hub_summary_and_tone_cover_offline_anonymous_and_connected_nodes() {
        let mut act = ActivitySnapshot::default();
        assert_eq!(hub_tone_and_summary(&act).0, HubTone::Off);
        assert_eq!(hub_counts_label(&act.hub_nodes), "0/0");

        act.node_online = true;
        act.hub = "connected".into();
        act.hub_auth = "anonymous".into();
        let (tone, text) = hub_tone_and_summary(&act);
        assert_eq!(tone, HubTone::Connected);
        assert_eq!(text, "未連携（匿名）");
        assert!(!hub_is_authenticated(&act));

        act.hub_auth = "valid".into();
        act.hub_nodes.push(HubNode {
            handle: "studio-mac".into(),
            node_id: "node-1".into(),
            endpoints_count: 3,
            connected: true,
            ..Default::default()
        });
        let (tone, text) = hub_tone_and_summary(&act);
        assert_eq!(tone, HubTone::Connected);
        assert!(text.contains("studio-mac"));
        assert!(hub_is_authenticated(&act));
        assert_eq!(hub_counts_label(&act.hub_nodes), "1/1");

        act.auth_targets.insert("hub".into(), "expired".into());
        assert!(!hub_is_authenticated(&act));
        act.auth_targets.insert("hub".into(), "credentialed".into());
        assert!(hub_is_authenticated(&act));
    }

    #[test]
    fn hub_tree_groups_org_and_place_without_guessing_unattributed_nodes() {
        let nodes = vec![
            HubNode {
                handle: "studio-mac".into(),
                node_id: "n1".into(),
                connected: true,
                org: "chronista-club".into(),
                place: "studio".into(),
                ..Default::default()
            },
            HubNode {
                handle: "mba.local".into(),
                node_id: "n2".into(),
                connected: false,
                org: "@chronista-club".into(),
                place: "#studio".into(),
                ..Default::default()
            },
            // org/place 未提供のノードはホスト名から推測せず `@未設定` / `#未設定` に入る
            HubNode {
                handle: "studio-unattributed".into(),
                node_id: "n3".into(),
                connected: true,
                ..Default::default()
            },
        ];

        assert_eq!(hub_counts_label(&nodes), "2/3");
        let tree = build_hub_tree(&nodes);
        assert_eq!(tree.len(), 2);

        assert_eq!(tree[0].label, "@chronista-club");
        assert_eq!(tree[0].online_count, 1);
        assert_eq!(tree[0].total_count, 2);
        assert_eq!(tree[0].places.len(), 1);
        assert_eq!(tree[0].places[0].label, "#studio");
        assert_eq!(tree[0].places[0].nodes[0].display_name, "studio-mac");
        assert!(tree[0].places[0].nodes[0].connected);
        assert_eq!(tree[0].places[0].nodes[1].display_name, "mba.local");
        assert!(!tree[0].places[0].nodes[1].connected);

        assert_eq!(tree[1].label, "@未設定");
        assert_eq!(tree[1].places[0].label, "#未設定");
        assert_eq!(
            tree[1].places[0].nodes[0].display_name,
            "studio-unattributed"
        );

        let mut panel_state = WorldPanelState::default();
        assert!(panel_state.is_org_expanded("@chronista-club"));
        panel_state.toggle_org("@chronista-club");
        assert!(!panel_state.is_org_expanded("@chronista-club"));
        panel_state.toggle_org("@chronista-club");
        assert!(panel_state.is_org_expanded("@chronista-club"));

        assert!(panel_state.is_place_expanded("@chronista-club", "#studio"));
        panel_state.toggle_place("@chronista-club", "#studio");
        assert!(!panel_state.is_place_expanded("@chronista-club", "#studio"));
    }

    #[test]
    fn bokka_resident_presence_and_pill_variants_map_all_states() {
        assert_eq!(bokka_resident_presence(None), PresenceState::Offline);
        assert_eq!(bokka_resident_summary(None), "未起動");

        let mut ready = ResidentStatus::new(ResidentState::Ready, "llama-server", "ok");
        ready.latency_ms = Some(4);
        assert_eq!(bokka_resident_presence(Some(&ready)), PresenceState::Online);
        assert_eq!(bokka_resident_summary(Some(&ready)), "Ready · 4ms");

        let starting = ResidentStatus::new(ResidentState::Starting, "llama-server", "loading");
        assert_eq!(
            bokka_resident_presence(Some(&starting)),
            PresenceState::Reconnecting
        );
        let unavail = ResidentStatus::new(ResidentState::Unavailable, "none", "missing");
        assert_eq!(
            bokka_resident_presence(Some(&unavail)),
            PresenceState::Grace
        );
        let disabled = ResidentStatus::new(ResidentState::Disabled, "none", "off");
        assert_eq!(
            bokka_resident_presence(Some(&disabled)),
            PresenceState::Offline
        );
    }

    #[test]
    fn bokka_overview_cache_negative_caches_errors_for_ttl() {
        let mut cache = BokkaOverviewCache::default();
        let t0 = Instant::now();
        assert!(!cache.is_fresh(t0));

        cache.record_err(t0);
        assert!(cache.is_fresh(t0));
        assert!(cache.is_fresh(t0 + BOKKA_OVERVIEW_TTL / 2));
        assert!(!cache.is_fresh(t0 + BOKKA_OVERVIEW_TTL));
    }

    #[test]
    fn title_history_probe_helpers_select_recent_unread_successes_and_prune_stale() {
        let make_run = |id: &str, state: vp_chains::ChainRunState, ts: u64| vp_chains::ChainRun {
            version: 1,
            run_id: id.into(),
            chain_id: bokka_bot::TITLE_CHAIN_ID.into(),
            label: "Session Title · repo/lane/lead#1".into(),
            repo_root: PathBuf::from("/repo"),
            slot: "s".into(),
            detached: false,
            phases: Vec::new(),
            state,
            created_at_ms: ts,
            started_at_ms: Some(ts),
            phase_started_at_ms: Some(ts),
            finished_at_ms: Some(ts + 100),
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
        };
        let runs = vec![
            make_run("r1", vp_chains::ChainRunState::Succeeded, 1_000),
            make_run("r2", vp_chains::ChainRunState::Succeeded, 3_000),
            make_run("r3", vp_chains::ChainRunState::Succeeded, 2_000),
            make_run(
                "r4",
                vp_chains::ChainRunState::Failed {
                    phase_index: None,
                    round: None,
                    exit_code: Some(1),
                    error: "boom".into(),
                },
                4_000,
            ),
        ];
        let mut known = HashMap::new();
        known.insert("r2".into(), TitleOutcome::Applied("既読".into()));
        known.insert("stale".into(), TitleOutcome::NotApplied);

        let pending = title_history_runs_needing_outcome(&runs, &known, 3);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].run_id, "r3");

        retain_and_extend_title_outcomes(
            &mut known,
            &runs,
            vec![("r3".into(), TitleOutcome::Applied("新規".into()))],
        );
        assert!(!known.contains_key("stale"));
        assert_eq!(known.get("r2"), Some(&TitleOutcome::Applied("既読".into())));
        assert_eq!(known.get("r3"), Some(&TitleOutcome::Applied("新規".into())));
    }

    #[test]
    fn hub_auth_button_and_cta_use_service_integration_vocabulary() {
        assert_eq!(hub_auth_button_label(Some("hub"), "none"), "キャンセル");
        assert_eq!(hub_auth_button_label(None, "valid"), "解除");
        assert_eq!(hub_auth_button_label(None, "credentialed"), "解除");
        assert_eq!(hub_auth_button_label(None, "expired"), "再連携");
        assert_eq!(hub_auth_button_label(None, "none"), "連携する");
        assert_eq!(hub_auth_button_label(None, "anonymous"), "連携する");
        assert_eq!(hub_auth_button_label(None, ""), "連携する");

        let (desc, btn) = hub_cta_copy(false, "none");
        assert!(desc.contains("Chronista Hub") && desc.contains("未連携"));
        assert_eq!(btn, "Chronista Hub と連携する");

        let (desc_exp, btn_exp) = hub_cta_copy(false, "expired");
        assert!(desc_exp.contains("Chronista Hub") && desc_exp.contains("再連携"));
        assert_eq!(btn_exp, "Chronista Hub と再連携");

        let (desc_flight, btn_flight) = hub_cta_copy(true, "none");
        assert!(desc_flight.contains("Chronista Hub") && desc_flight.contains("連携"));
        assert_eq!(btn_flight, "キャンセル");
    }

    #[test]
    fn auth_action_ipc_switches_between_login_logout_and_cancel() {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&auth_action_ipc(None, "hub", false))
                .unwrap(),
            serde_json::json!({"t": "auth:login", "target": "hub"})
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&auth_action_ipc(None, "hub", true)).unwrap(),
            serde_json::json!({"t": "auth:logout", "target": "hub"})
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&auth_action_ipc(Some("hub"), "hub", false))
                .unwrap(),
            serde_json::json!({"t": "auth:cancel"})
        );
    }

    // Memory: mem_1Ci5oQDtSuzgAMjfjguGLZ
    #[test]
    fn presence_row_status_labels_use_ground_vocabulary_without_endpoint_jargon() {
        assert_eq!(hub_node_status_label(true), "オンライン");
        assert_eq!(hub_node_status_label(false), "オフライン");
        assert_eq!(world_agent_status_label(true), "running");
        assert_eq!(world_agent_status_label(false), "stopped");
    }
}
