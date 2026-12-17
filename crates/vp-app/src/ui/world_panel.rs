//! World sidebar panel (`NavSection::World` / `⇧⌘W`) — 3-section ground layout:
//! 1. **`World Agent`**: `PresenceDot` + 18px Phosphor `Robot` `CreoIcon` + `agent@world`,
//!    with the World root session's configured model badge on the right, and 1-click focus/start.
//! 2. **`Bokka Base`**: Role-first toggles (`セッションの命名` / `話題の変化を検知`) over `bokka.kdl`,
//!    resident runtime health, and a collapsible model drawer (`Active` / `Synced` /
//!    `Not Installed` / `Unmanaged` pills, byte capacity, and `Sync` trigger wired to `ChainStore`).
//! 3. **`Hub`**: Header right `接続数/総数` counter and a collapsible `@組織 → #場所 → 接続ノード`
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
    CreoSurface, CreoSwitch, CreoSwitchSize, CreoTheme, PresenceDot, PresenceState,
    SurfaceElevation, SurfacePadding, logical_px, readable_brand_text, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, div,
};
use vp_bokka::overview::{BokkaOverview, ModelPill, ModelRow, role_views};
use vp_bokka::resident::{ResidentState, ResidentStatus};
use vp_bokka::{BokkaRole, RoleStates, format_bytes};

use super::VpShell;
use super::lanes_panel::{
    is_sub_lane, lane_now_text, lane_presence, resolve_lane_model_label,
    resolve_lane_representative_session,
};
use crate::chat::model::ChatState;
use crate::daemon_wire::LaneInfo;
use crate::pane::{ActivitySnapshot, HubNode, SidebarState};

/// Canonical 3-section headings in World Peek (Memory: `mem_1Ci2rYxzLAiSW61o1UQz6p`).
pub(crate) const SECTION_WORLD_AGENT: &str = "World Agent";
pub(crate) const SECTION_BOKKA_BASE: &str = "Bokka Base";
pub(crate) const SECTION_HUB: &str = "Hub";
#[cfg(test)]
pub(crate) const WORLD_PANEL_SECTIONS: [&str; 3] =
    [SECTION_WORLD_AGENT, SECTION_BOKKA_BASE, SECTION_HUB];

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

pub(crate) struct WorldPanelState {
    pub(crate) scroll: ScrollHandle,
    pub(crate) models_expanded: bool,
    pub(crate) sync_in_flight: bool,
    pub(crate) last_bokka_error: Option<String>,
    pub(crate) collapsed_orgs: HashSet<String>,
    pub(crate) collapsed_places: HashSet<(String, String)>,
    overview_cache: RefCell<BokkaOverviewCache>,
    refresh_in_flight: Arc<AtomicBool>,
}

impl Default for WorldPanelState {
    fn default() -> Self {
        Self {
            scroll: ScrollHandle::new(),
            models_expanded: false,
            sync_in_flight: false,
            last_bokka_error: None,
            collapsed_orgs: HashSet::new(),
            collapsed_places: HashSet::new(),
            overview_cache: RefCell::new(BokkaOverviewCache::default()),
            refresh_in_flight: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl WorldPanelState {
    pub(crate) fn set_overview(&self, overview: BokkaOverview) {
        let mut guard = self.overview_cache.borrow_mut();
        guard.snapshot = Some(overview);
        guard.fetched_at = Some(Instant::now());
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

#[must_use]
pub(crate) const fn bokka_model_pill_variant(pill: ModelPill) -> CreoPillVariant {
    match pill {
        ModelPill::Active => CreoPillVariant::Success,
        ModelPill::Synced => CreoPillVariant::Info,
        ModelPill::NotInstalled => CreoPillVariant::Warning,
        ModelPill::Unmanaged => CreoPillVariant::Neutral,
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

fn ensure_bokka_overview_fresh(shell: &VpShell, cx: &mut Context<VpShell>) -> BokkaOverview {
    let (cached, needs_refresh) = {
        let guard = shell.world_panel.overview_cache.borrow();
        let fresh = guard
            .fetched_at
            .is_some_and(|at| at.elapsed() < BOKKA_OVERVIEW_TTL);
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

fn render_world_agent_section(
    shell: &VpShell,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let state = &shell.ui.sidebar_state;
    let act = &state.activity;
    let active_addr = state.active_lane_address.as_deref();

    let world_card: AnyElement = match resolve_world_root_lane(state) {
        Some((world_path, root_lane)) => {
            let root_addr = root_lane.address.key();
            let is_active = active_addr == Some(root_addr.as_str());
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

            let click_path = world_path.to_string();
            let click_addr = root_addr.clone();
            let start_path = world_path.to_string();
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
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.select_lane(click_path.clone(), click_addr.clone(), cx);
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
                                .child(PresenceDot::new("world-agent-dot", dot_state).diameter(9.0))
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
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(if is_active {
                                            readable_brand_text(theme, theme.brand_primary_subtle)
                                        } else {
                                            to_rgba(theme.text_primary)
                                        })
                                        .truncate()
                                        .child("agent@world"),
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

            if let Some(now) = now_line {
                card = card.child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .truncate()
                        .child(SharedString::from(now)),
                );
            }

            let focus_path = world_path.to_string();
            let focus_addr = root_addr.clone();
            let mut btn_row = div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoButton::new(
                        "world-focus-root",
                        if is_active {
                            "フォーカス中"
                        } else {
                            "開く"
                        },
                    )
                    .variant(if is_active {
                        CreoButtonVariant::Secondary
                    } else {
                        CreoButtonVariant::Primary
                    })
                    .size(CreoButtonSize::S)
                    .selected(is_active)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.select_lane(focus_path.clone(), focus_addr.clone(), cx);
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
                    d.w_full()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    div()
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
                                        .diameter(8.0),
                                )
                                .child(
                                    CreoIcon::new(CreoIconName::Robot)
                                        .size(CreoIconSize::Custom(logical_px(18.0)))
                                        .color(to_hsla(theme.text_tertiary)),
                                )
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(to_rgba(theme.text_primary))
                                        .child("agent@world"),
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

    let mut section = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_S))
        .child(render_section_heading(SECTION_WORLD_AGENT, None, theme))
        .child(world_card);

    if let Some(world_path) = act.world_path.as_deref()
        && let Some(lanes) = state.lanes_by_repo.get(world_path)
    {
        let mut extra_world_lanes = div().flex().flex_col().gap(logical_px(tokens::SPACING_XS));
        let mut has_sub = false;
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        for (lane_idx, lane) in lanes.iter().filter(|l| is_sub_lane(l)).enumerate() {
            has_sub = true;
            let addr = lane.address.key();
            let is_active = active_addr == Some(addr.as_str());
            let awaiting = state.awaiting_input.get(&addr).copied().unwrap_or(false);
            let click_path = world_path.to_string();
            let click_addr = addr.clone();
            extra_world_lanes = extra_world_lanes.child(
                div()
                    .id(SharedString::from(format!("world-sub-{lane_idx}-{addr}")))
                    .w_full()
                    .px(logical_px(tokens::SPACING_S))
                    .py(logical_px(tokens::SPACING_XS))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .bg(if is_active {
                        to_rgba(theme.brand_primary_subtle)
                    } else {
                        to_rgba(theme.surface_surface).alpha(0.0)
                    })
                    .cursor_pointer()
                    .hover(move |s| if is_active { s } else { s.bg(hover_bg) })
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.select_lane(click_path.clone(), click_addr.clone(), cx);
                    }))
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        PresenceDot::new(
                            SharedString::from(format!("world-sub-dot-{lane_idx}-{addr}")),
                            lane_presence(lane, awaiting),
                        )
                        .diameter(7.0),
                    )
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_primary))
                            .truncate()
                            .child(SharedString::from(lane.address.name.clone())),
                    ),
            );
        }
        if has_sub {
            section = section.child(extra_world_lanes);
        }
    }

    section.into_any_element()
}

fn render_bokka_model_row(idx: usize, row: &ModelRow, theme: &CreoTheme) -> AnyElement {
    let size_text = if row.bytes > 0 {
        format_bytes(row.bytes)
    } else {
        "—".to_string()
    };
    div()
        .id(SharedString::from(format!("bokka-model-row-{idx}")))
        .w_full()
        .py(logical_px(3.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_primary))
                        .truncate()
                        .child(SharedString::from(row.name.clone())),
                )
                .child(
                    div()
                        .text_size(logical_px(10.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(size_text)),
                ),
        )
        .child(
            div().flex_shrink_0().child(
                CreoPill::new(row.pill.label())
                    .variant(bokka_model_pill_variant(row.pill))
                    .size(CreoPillSize::S),
            ),
        )
        .into_any_element()
}

fn render_bokka_base_section(
    shell: &VpShell,
    overview: &BokkaOverview,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let resident_dot = bokka_resident_presence(overview.resident.as_ref());
    let resident_summary = bokka_resident_summary(overview.resident.as_ref());

    let heading_right = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(PresenceDot::new("world-bokka-dot", resident_dot).diameter(8.0))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(resident_summary)),
        )
        .into_any_element();

    let role_states = overview.role_states();
    let naming_enabled = role_states.is_enabled(BokkaRole::SessionNaming);

    let mut roles_col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    for role in BokkaRole::ALL {
        let checked = role_states.is_enabled(role);
        let effective = role_states.is_effective(role);
        let switch_disabled = role == BokkaRole::TopicShift && !naming_enabled;
        let weak = cx.weak_entity();
        let switch_id = SharedString::from(format!("bokka-role-switch-{}", role.id()));

        let mut label_col = div().flex().flex_col().min_w_0().child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(if effective {
                    theme.text_primary
                } else {
                    theme.text_secondary
                }))
                .truncate()
                .child(role.label_ja()),
        );
        if checked && !effective {
            label_col = label_col.child(
                div()
                    .text_size(logical_px(10.0))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("セッションの命名が OFF のため休止中"),
            );
        }

        roles_col = roles_col.child(
            div()
                .w_full()
                .py(logical_px(2.0))
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(label_col)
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
    }

    let models_expanded = shell.world_panel.models_expanded;
    let sync_in_flight = shell.world_panel.sync_in_flight;
    let model_count = overview.models.len();
    let chevron_icon = if models_expanded {
        CreoIconName::ChevronDown
    } else {
        CreoIconName::ChevronRight
    };

    let fold_header = div()
        .w_full()
        .pt(logical_px(tokens::SPACING_XS))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .id("bokka-models-fold-toggle")
                .cursor_pointer()
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.world_panel.models_expanded = !shell.world_panel.models_expanded;
                    cx.notify();
                }))
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .min_w_0()
                .child(
                    CreoIcon::new(chevron_icon)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_tertiary)),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_secondary))
                        .child(SharedString::from(format!("モデル一覧 ({model_count})"))),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(4.0))
                .child(
                    CreoIcon::new(CreoIconName::ArrowsClockwise)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_tertiary)),
                )
                .child(
                    CreoButton::new(
                        "bokka-sync-trigger",
                        if sync_in_flight { "Sync…" } else { "Sync" },
                    )
                    .variant(if overview.pins_synced {
                        CreoButtonVariant::Ghost
                    } else {
                        CreoButtonVariant::Secondary
                    })
                    .size(CreoButtonSize::S)
                    .disabled(sync_in_flight)
                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                        shell.trigger_bokka_sync(cx);
                    })),
                ),
        );

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(roles_col)
        .child(fold_header);

    if models_expanded {
        let mut models_col = div()
            .w_full()
            .pt(logical_px(tokens::SPACING_XS))
            .flex()
            .flex_col()
            .gap(logical_px(2.0));
        if overview.models.is_empty() {
            models_col = models_col.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("モデルが未配置です（Sync で既定モデルを荷揚げします）"),
            );
        } else {
            for (idx, row) in overview.models.iter().enumerate() {
                models_col = models_col.child(render_bokka_model_row(idx, row, theme));
            }
        }
        card = card.child(models_col);
    }

    if let Some(err) = shell
        .world_panel
        .last_bokka_error
        .as_deref()
        .or(overview.config_error.as_deref())
    {
        card = card.child(
            div()
                .text_size(logical_px(10.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(err.to_string())),
        );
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
            SECTION_BOKKA_BASE,
            Some(heading_right),
            theme,
        ))
        .child(card)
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
                        .child("World"),
                ),
        )
        .child(
            CreoPill::new(SharedString::from(format!("{world_lanes_count} lanes")))
                .variant(CreoPillVariant::Info)
                .size(CreoPillSize::S),
        );

    let sections = vec![
        render_world_agent_section(shell, &theme, cx),
        render_bokka_base_section(shell, &bokka_overview, &theme, cx),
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

    #[test]
    fn canonical_three_sections_are_world_agent_bokka_base_and_hub() {
        assert_eq!(WORLD_PANEL_SECTIONS, ["World Agent", "Bokka Base", "Hub"]);
    }

    #[test]
    fn world_lane_count_and_root_resolution_handle_configured_world() {
        let mut state = SidebarState::default();
        assert_eq!(world_lane_count(&state), 0);
        assert!(resolve_world_root_lane(&state).is_none());

        state.activity.world_path = Some("/world".into());
        let sub: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "probe", "key": "world/lane/probe"}
        }))
        .unwrap();
        let root: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "lead", "key": "world/lane/lead"}
        }))
        .unwrap();
        state.lanes_by_repo.insert("/world".into(), vec![sub, root]);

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

        assert_eq!(
            bokka_model_pill_variant(ModelPill::Active),
            CreoPillVariant::Success
        );
        assert_eq!(
            bokka_model_pill_variant(ModelPill::Synced),
            CreoPillVariant::Info
        );
        assert_eq!(
            bokka_model_pill_variant(ModelPill::NotInstalled),
            CreoPillVariant::Warning
        );
        assert_eq!(
            bokka_model_pill_variant(ModelPill::Unmanaged),
            CreoPillVariant::Neutral
        );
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
