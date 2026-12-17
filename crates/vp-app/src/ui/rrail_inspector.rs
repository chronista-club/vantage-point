//! R-Peek Inspector タブ（`RrailInspectorView`）— creo-ui 共通の埋め込み `InspectorPane` を包む薄い殻。
//!
//! Inspector の本体（Target picker / 全体・部品タブ / bank / Review dock / Deck 投影 / Theme Studio /
//! ROTO・nanoKONTROL2 の Script 処理）は `creo_ui_inspector::InspectorPane` が正本。VP 側が持つのは
//! VP にしか分からない次の 4 つだけ:
//!
//! - **Lazy hub**: `/link` controller hub は Inspector タブを開いたとき、または `vp-app#0` が
//!   `EditorMode::On` になったときに初めて起こす（0 Idle CPU）。`InspectorPane::new` は Window を要るので、
//!   hub を起こした後の最初の `render` で pane を作る。
//! - **LNX lease の所有**: 物理機材（ROTO / LNX / nanoKONTROL2）は既定 OFF。pane の Latent drawer の
//!   スイッチで ON にした時だけ `GearBridge` を起こし、`SharedGearShutdownSlot` で終了時に同期解放する。
//! - **外部ターゲット**: 稼働中 lane の Local URLs を `ExternalTargetCandidate` として `[● Target ▾]` に
//!   注入する。選ぶとブラウザで開き、次に `/link` へ繋がった surface の Review 先をその lane に結ぶ。
//! - **Review 先の既定 lane**: `VpShell` の active lane を wire address にして pane に渡す。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use creo_ui_gpui::{CreoAppThemeExt, EditorMode as VpEditorMode, logical_px, to_rgba};
use creo_ui_inspector::{
    ExternalTargetCandidate, ExternalTargetKind, InspectorPane, InspectorPaneConfig,
    gear_bridge::{GearShutdownHandle, spawn_gear_bridge_with_cleanup},
    hub::{HubHandle, spawn_hybrid_hub},
};
use gpui::{
    App, AppContext, Context, Entity, IntoElement, ParentElement, Render, Styled, Subscription,
    Task, Window, div,
};

use super::editor_host::{
    VP_APP_DECK_KDL, VP_APP_DECK_LUAU, VP_APP_DECK_STEM, VP_EDITOR_SURFACE_ID,
};
use super::rrail::RrailTab;

pub(crate) const GEAR_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(800);

/// Shared handle allowing `VpShell` and `cx.on_app_quit` to synchronously release
/// any active LNX gear leases before process exit.
pub(crate) type SharedGearShutdownSlot = Arc<Mutex<Option<GearShutdownHandle>>>;

#[must_use]
pub(crate) fn new_gear_shutdown_slot() -> SharedGearShutdownSlot {
    Arc::new(Mutex::new(None))
}

/// Idempotently take any active [`GearShutdownHandle`] from `slot` and block up to
/// [`GEAR_SHUTDOWN_TIMEOUT`] (800ms) for QUIC `set_enabled(false)` + `client.close()`.
pub(crate) fn shutdown_gear_slot_blocking(slot: &SharedGearShutdownSlot) {
    let handle = slot.lock().ok().and_then(|mut guard| guard.take());
    if let Some(h) = handle {
        h.shutdown_blocking(GEAR_SHUTDOWN_TIMEOUT);
    }
}

/// Convert a VP lane address key (`"<repo>/lane/<name>"` or legacy `"<repo>/root"`,
/// `"<repo>/sub/<name>"`), wire address (`"agent@..."`), or bare repo name into the
/// canonical wire agent address expected by daemon `/link`.
/// Delegates slash-containing lane keys to [`crate::lane_address::lane_key_to_wire_agent`]
/// so spawning `<unnamed>` placeholders and all address generations stay SSOT-aligned.
#[must_use]
pub fn lane_key_to_wire_address(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('@') {
        return Some(trimmed.to_string());
    }
    if trimmed.contains('/') {
        return crate::lane_address::lane_key_to_wire_agent(trimmed);
    }
    Some(format!("agent@{trimmed}"))
}

/// Whether the lazy `/link` controller hub should be spawned.
#[must_use]
pub const fn should_start_hub(
    rrail_open: bool,
    active_tab: RrailTab,
    vp_editor_mode: VpEditorMode,
) -> bool {
    (rrail_open && matches!(active_tab, RrailTab::Inspector))
        || matches!(vp_editor_mode, VpEditorMode::On)
}

/// Inspector の見出しの 1 行表示（「変更 N 件」/ On / Off）に使う `(変更件数, On か)` を導く。
/// `vp-app#0` が `EditorMode::On` か、接続中の surface に未送信の変更（`total_changes > 0`）があれば On。
#[must_use]
pub const fn slim_bar_inspector_indicator(
    vp_editor_mode: VpEditorMode,
    total_changes: usize,
) -> (Option<usize>, bool) {
    let badge = if total_changes > 0 {
        Some(total_changes)
    } else {
        None
    };
    let lit = matches!(vp_editor_mode, VpEditorMode::On) || total_changes > 0;
    (badge, lit)
}

/// 稼働中 repo の lane 1 件（Local URLs 読み込み・外部ターゲット解決の入力）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LiveLaneTarget {
    pub(crate) repo_path: String,
    pub(crate) address: String,
    pub(crate) lane_name: String,
}

/// `[● Target ▾]` に載せる、ある lane の Local URL 1 件（data）。
/// `VpShell` の sidebar キャッシュまたは `lane-local-urls.json` のオンデマンド probe から組み立てる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneLocalUrl {
    /// lane address（`<repo>/lane/<name>` など）。
    pub(crate) address: String,
    /// `vp-local-urls` の entry id（lane 内で一意）。
    pub(crate) entry_id: String,
    pub(crate) label: String,
    pub(crate) url: String,
    /// 最新の probe が `responding`（＝今そのポートで応答している）か。
    pub(crate) responding: bool,
}

/// ブラウザで開いてよいローカル URL か（`vp_local_urls::validate_url` と同一正本:
/// 資格情報なしの `http(s)://localhost` / `127.0.0.0/8` / `::1` のみ許可）。
#[must_use]
pub(crate) fn is_openable_local_url(url: &str) -> bool {
    crate::local_urls::validate_url(url.trim()).is_ok()
}

/// sidebar で現在開いている Links ドロワー（`open_links_lane`）の Local URLs キャッシュだけを
/// `(repo_path, address)` 単位の [`LaneLocalUrl`] に変換する（calculation）。
/// 既に閉じた過去ドロワーの `local_urls_by_lane` 履歴は再 probe されないため取り込まない。
#[must_use]
pub(crate) fn extract_sidebar_local_urls(
    live_lanes: &[LiveLaneTarget],
    open_links_lane: Option<&(String, String)>,
    sidebar_entries: &HashMap<(String, String), Vec<super::lanes_panel::LocalUrlEntryView>>,
    sidebar_probes: &HashMap<(String, String, String), super::lanes_panel::LocalUrlProbeView>,
) -> HashMap<(String, String), Vec<LaneLocalUrl>> {
    let mut out = HashMap::new();
    let Some(open_key) = open_links_lane else {
        return out;
    };
    for lane in live_lanes {
        let key = (lane.repo_path.clone(), lane.address.clone());
        if &key != open_key {
            continue;
        }
        if let Some(entries) = sidebar_entries.get(&key) {
            let mapped = entries
                .iter()
                .map(|entry| {
                    let probe_key = (
                        lane.repo_path.clone(),
                        lane.address.clone(),
                        entry.id.clone(),
                    );
                    let responding = sidebar_probes
                        .get(&probe_key)
                        .is_some_and(|p| p.state == "responding");
                    LaneLocalUrl {
                        address: lane.address.clone(),
                        entry_id: entry.id.clone(),
                        label: entry.label.clone(),
                        url: entry.url.clone(),
                        responding,
                    }
                })
                .collect();
            out.insert(key, mapped);
        }
    }
    out
}

/// 稼働中 lane 集合に対し、sidebar 側の最新キャッシュ（優先）と Inspector 側のディスク probe 結果を合成する（calculation）。
/// 停止中 repo や削除済み lane（`live_lanes` に含まれないもの）は自動的に除外される。
#[must_use]
pub(crate) fn merge_live_lane_local_urls(
    live_lanes: &[LiveLaneTarget],
    sidebar_urls: &HashMap<(String, String), Vec<LaneLocalUrl>>,
    disk_probed_urls: &HashMap<(String, String), Vec<LaneLocalUrl>>,
) -> Vec<LaneLocalUrl> {
    let mut merged = Vec::new();
    for lane in live_lanes {
        let key = (lane.repo_path.clone(), lane.address.clone());
        if let Some(entries) = sidebar_urls.get(&key) {
            merged.extend(entries.iter().cloned());
        } else if let Some(entries) = disk_probed_urls.get(&key) {
            merged.extend(entries.iter().cloned());
        }
    }
    merged
}

/// 稼働中（probe が `responding`）の lane Local URL を `ExternalTargetCandidate` に写す（calculation）。
///
/// - 応答していない URL、http(s) 以外の URL、wire address に解決できない lane（`<unnamed>` 等）は落とす
/// - 並びは `(address, label, entry_id)` の昇順で決定的にする（pane は `!=` の時だけ再描画する）
#[must_use]
pub(crate) fn build_external_targets(urls: &[LaneLocalUrl]) -> Vec<ExternalTargetCandidate> {
    let mut live: Vec<&LaneLocalUrl> = urls
        .iter()
        .filter(|u| u.responding && is_openable_local_url(&u.url))
        .collect();
    live.sort_by(|a, b| {
        (a.address.as_str(), a.label.as_str(), a.entry_id.as_str()).cmp(&(
            b.address.as_str(),
            b.label.as_str(),
            b.entry_id.as_str(),
        ))
    });
    live.into_iter()
        .filter_map(|u| {
            let wire = lane_key_to_wire_address(&u.address)?;
            let lane_name = u.address.rsplit('/').next().unwrap_or(&u.address);
            let label = if u.label.trim().is_empty() {
                lane_name.to_string()
            } else {
                format!("{lane_name} · {}", u.label.trim())
            };
            Some(
                ExternalTargetCandidate::local_url(
                    format!("lane:{}:{}", u.address, u.entry_id),
                    label,
                    u.url.trim(),
                )
                .lane_wire_address(wire),
            )
        })
        .collect()
}

/// ディスク上の `lane-local-urls.json` から probe 対象 lane の URL 定義を読み込む。
/// URL が全削除された lane（`Ok(vec![])`）も空ベクタとして返し、旧キャッシュを確実に破棄させる。
#[must_use]
pub(crate) fn load_disk_entries_for_targets(
    state_path: &std::path::Path,
    targets: &[LiveLaneTarget],
) -> Vec<(LiveLaneTarget, Vec<crate::local_urls::Entry>)> {
    let mut pairs = Vec::new();
    for lane in targets {
        if let Ok(entries) = crate::local_urls::load(state_path, &lane.repo_path, &lane.lane_name) {
            pairs.push((lane.clone(), entries));
        }
    }
    pairs
}

/// probe 対象にする稼働中 lane を選ぶ（calculation）。
/// - `force = true`（Inspector タブを開いた瞬間など）は `sidebar_urls` の有無に関わらず全 `live_lanes` を再 probe する。
/// - `force = false` はまだ probe しておらず `sidebar_urls` にも無い新規稼働 lane だけを probe する。
#[must_use]
pub(crate) fn select_disk_probe_targets(
    live_lanes: &[LiveLaneTarget],
    sidebar_urls: &HashMap<(String, String), Vec<LaneLocalUrl>>,
    probed_lanes: &HashSet<(String, String)>,
    force: bool,
) -> Vec<LiveLaneTarget> {
    if force {
        return live_lanes.to_vec();
    }
    live_lanes
        .iter()
        .filter(|l| {
            let key = (l.repo_path.clone(), l.address.clone());
            !probed_lanes.contains(&key) && !sidebar_urls.contains_key(&key)
        })
        .cloned()
        .collect()
}

/// 非同期 probe バッチの結果を `disk_probed_urls`（および `supersede_sidebar = true` 時は古い `sidebar_urls`）へ反映する。
pub(crate) fn apply_disk_probed_batch(
    disk_probed_urls: &mut HashMap<(String, String), Vec<LaneLocalUrl>>,
    sidebar_urls: &mut HashMap<(String, String), Vec<LaneLocalUrl>>,
    live_lanes: &[LiveLaneTarget],
    probed: HashMap<(String, String), Vec<LaneLocalUrl>>,
    supersede_sidebar: bool,
) {
    for (key, urls) in probed {
        if live_lanes
            .iter()
            .any(|l| l.repo_path == key.0 && l.address == key.1)
        {
            if supersede_sidebar {
                sidebar_urls.remove(&key);
            }
            if urls.is_empty() {
                disk_probed_urls.remove(&key);
            } else {
                disk_probed_urls.insert(key, urls);
            }
        }
    }
}

/// Pure state machine governing lazy hub startup, first-open `EditorMode::On` policy,
/// manual physical hardware (`ROTO / LNX`) ON/OFF lifecycle, and `VpShell` active lane
/// synchronization for the Review dock's default lane.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InspectorLifecycleState {
    pub hub_started: bool,
    /// Manual physical hardware toggle (`ROTO / LNX / nanoKONTROL2`). Always starts `false` (OFF).
    pub hardware_enabled: bool,
    pub auto_enabled_once: bool,
    pub user_disabled_vp_editor: bool,
    /// Current `VpShell` active lane normalized to wire agent address (`agent@<repo>[/<lane>]`).
    pub shell_active_lane_wire: Option<String>,
}

impl InspectorLifecycleState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluate whether opening the Inspector tab should start the hub lazily.
    /// Returns `true` on the transition from unstarted to started.
    pub fn mark_hub_started_if_needed(
        &mut self,
        rrail_open: bool,
        active_tab: RrailTab,
        vp_editor_mode: VpEditorMode,
    ) -> bool {
        if !self.hub_started && should_start_hub(rrail_open, active_tab, vp_editor_mode) {
            self.hub_started = true;
            return true;
        }
        false
    }

    /// Called when the user opens `RrailTab::Inspector` from the slim bar or drawer tab strip.
    /// Returns `true` if `vp-app#0` should automatically switch from `Off` to `On`
    /// (first open only, respecting any explicit `Off` toggle made by the user).
    pub fn on_open_inspector_tab(&mut self, vp_editor_mode: VpEditorMode) -> bool {
        if self.auto_enabled_once || self.user_disabled_vp_editor {
            return false;
        }
        self.auto_enabled_once = true;
        vp_editor_mode == VpEditorMode::Off
    }

    /// Record an explicit user toggle of `vp-app#0`'s `EditorMode` (Status Strip action,
    /// MIDI toggle, or the Inspector start/stop command).
    pub fn note_vp_editor_mode_explicit(&mut self, mode: VpEditorMode) {
        self.auto_enabled_once = true;
        self.user_disabled_vp_editor = mode == VpEditorMode::Off;
    }

    /// Toggle manual physical hardware (`GearBridge`). Returns `true` if the state changed.
    pub fn set_hardware_enabled(&mut self, enabled: bool) -> bool {
        if self.hardware_enabled == enabled {
            return false;
        }
        self.hardware_enabled = enabled;
        true
    }

    /// Sync the active lane address from `VpShell`. Returns `true` if the resolved wire
    /// address changed.
    pub fn set_shell_active_lane(&mut self, lane_key: Option<&str>) -> bool {
        let next = lane_key.and_then(lane_key_to_wire_address);
        if self.shell_active_lane_wire == next {
            return false;
        }
        self.shell_active_lane_wire = next;
        true
    }
}

/// `InspectorPane` を作るときの設定（calculation）。最初は `vp-app#0` に合わせ、Review 先は
/// `VpShell` の active lane。Deck は `~/.config/creo/decks`（`$CREO_DECKS_DIR` / `$XDG_CONFIG_HOME` 優先）。
#[must_use]
pub(crate) fn vp_inspector_pane_config(default_review_lane: Option<String>) -> InspectorPaneConfig {
    InspectorPaneConfig {
        initial_focus_surface: Some(VP_EDITOR_SURFACE_ID.to_string()),
        default_review_lane,
        show_embedded_header: true,
        decks_dir: None,
    }
}

/// Embedded R-Peek Inspector GPUI view (thin host around [`InspectorPane`]).
pub struct RrailInspectorView {
    lifecycle: InspectorLifecycleState,
    /// hub は起こしたが、pane（Window が要る）をまだ作っていない間だけ持つ。
    pending_hub: Option<HubHandle>,
    pane: Option<Entity<InspectorPane>>,
    _pane_observation: Option<Subscription>,
    external_targets: Vec<ExternalTargetCandidate>,
    live_lanes: Vec<LiveLaneTarget>,
    sidebar_urls: HashMap<(String, String), Vec<LaneLocalUrl>>,
    disk_probed_urls: HashMap<(String, String), Vec<LaneLocalUrl>>,
    probed_lanes: HashSet<(String, String)>,
    probe_gen: u64,
    _probe_task: Option<Task<()>>,
    rt_handle: Option<tokio::runtime::Handle>,
    gear_shutdown_slot: SharedGearShutdownSlot,
    #[cfg(target_os = "macos")]
    coremidi_main_anchor: Option<midir::MidiInput>,
}

impl RrailInspectorView {
    pub(crate) fn new(
        gear_shutdown_slot: SharedGearShutdownSlot,
        initial_active_lane: Option<&str>,
        rt_handle: Option<tokio::runtime::Handle>,
    ) -> Self {
        let mut lifecycle = InspectorLifecycleState::new();
        lifecycle.set_shell_active_lane(initial_active_lane);
        Self {
            lifecycle,
            pending_hub: None,
            pane: None,
            _pane_observation: None,
            external_targets: Vec::new(),
            live_lanes: Vec::new(),
            sidebar_urls: HashMap::new(),
            disk_probed_urls: HashMap::new(),
            probed_lanes: HashSet::new(),
            probe_gen: 0,
            _probe_task: None,
            rt_handle,
            gear_shutdown_slot,
            #[cfg(target_os = "macos")]
            coremidi_main_anchor: None,
        }
    }

    /// Lazily spawn the `/link` hybrid hub if Inspector is open or `EditorMode::On`.
    /// Returns `true` when the hub transitioned from unstarted to started.
    pub(crate) fn sync_lazy_hub(
        &mut self,
        rrail_open: bool,
        active_tab: RrailTab,
        vp_editor_mode: VpEditorMode,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .lifecycle
            .mark_hub_started_if_needed(rrail_open, active_tab, vp_editor_mode)
        {
            let port = crate::daemon::default_daemon_port();
            self.pending_hub = Some(spawn_hybrid_hub(port));
            cx.notify();
            return true;
        }
        false
    }

    /// Record opening the Inspector tab; returns `true` when `vp-app#0` should auto-enable `EditorMode::On`.
    pub(crate) fn on_open_inspector_tab(
        &mut self,
        vp_editor_mode: VpEditorMode,
        cx: &mut Context<Self>,
    ) -> bool {
        let _ = self.sync_lazy_hub(true, RrailTab::Inspector, vp_editor_mode, cx);
        self.lifecycle.on_open_inspector_tab(vp_editor_mode)
    }

    pub(crate) fn note_vp_editor_mode_explicit(&mut self, mode: VpEditorMode) {
        self.lifecycle.note_vp_editor_mode_explicit(mode);
    }

    pub(crate) fn sync_shell_active_lane(
        &mut self,
        lane_key: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if self.lifecycle.set_shell_active_lane(lane_key) {
            let lane = self.lifecycle.shell_active_lane_wire.clone();
            if let Some(pane) = self.pane.clone() {
                pane.update(cx, |pane, cx| pane.set_default_review_lane(lane, cx));
            }
            cx.notify();
        }
    }

    /// `VpShell` の稼働中 lane 一覧と sidebar Local URLs キャッシュを同期し、
    /// Inspector 起動済みなら未読込 lane の `lane-local-urls.json` を非同期 probe する（0 Idle CPU）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync_live_lane_targets(
        &mut self,
        mut live_lanes: Vec<LiveLaneTarget>,
        open_links_lane: Option<&(String, String)>,
        sidebar_entries: &HashMap<(String, String), Vec<super::lanes_panel::LocalUrlEntryView>>,
        sidebar_probes: &HashMap<(String, String, String), super::lanes_panel::LocalUrlProbeView>,
        refresh_from_sidebar: bool,
        force_probe: bool,
        cx: &mut Context<Self>,
    ) {
        live_lanes.sort();
        live_lanes.dedup();
        if refresh_from_sidebar {
            let extracted = extract_sidebar_local_urls(
                &live_lanes,
                open_links_lane,
                sidebar_entries,
                sidebar_probes,
            );
            for (k, urls) in &extracted {
                if urls.is_empty() {
                    self.disk_probed_urls.remove(k);
                } else {
                    self.disk_probed_urls.insert(k.clone(), urls.clone());
                }
                self.probed_lanes.insert(k.clone());
            }
            self.sidebar_urls = extracted;
        } else {
            self.sidebar_urls.retain(|k, _| {
                open_links_lane == Some(k)
                    && live_lanes
                        .iter()
                        .any(|l| l.repo_path == k.0 && l.address == k.1)
            });
        }
        self.disk_probed_urls.retain(|(rp, addr), _| {
            live_lanes
                .iter()
                .any(|l| l.repo_path == *rp && l.address == *addr)
        });
        self.probed_lanes.retain(|(rp, addr)| {
            live_lanes
                .iter()
                .any(|l| l.repo_path == *rp && l.address == *addr)
        });
        self.live_lanes = live_lanes;
        self.recompute_external_targets(cx);
        if self.lifecycle.hub_started {
            self.trigger_disk_local_url_probe(force_probe, cx);
        }
    }

    /// 稼働中 lane の Local URLs を `[● Target ▾]` の候補として差し替える（同じなら何もしない）。
    pub(crate) fn sync_external_targets(&mut self, urls: &[LaneLocalUrl], cx: &mut Context<Self>) {
        let next = build_external_targets(urls);
        if next == self.external_targets {
            return;
        }
        self.external_targets = next.clone();
        if let Some(pane) = self.pane.clone() {
            pane.update(cx, |pane, cx| pane.set_external_targets(next, cx));
        }
    }

    fn recompute_external_targets(&mut self, cx: &mut Context<Self>) {
        let merged = merge_live_lane_local_urls(
            &self.live_lanes,
            &self.sidebar_urls,
            &self.disk_probed_urls,
        );
        self.sync_external_targets(&merged, cx);
    }

    fn trigger_disk_local_url_probe(&mut self, force: bool, cx: &mut Context<Self>) {
        if !self.lifecycle.hub_started {
            return;
        }
        let Some(rt) = self.rt_handle.clone() else {
            return;
        };
        let targets = select_disk_probe_targets(
            &self.live_lanes,
            &self.sidebar_urls,
            &self.probed_lanes,
            force,
        );
        if targets.is_empty() {
            return;
        }
        for t in &targets {
            self.probed_lanes
                .insert((t.repo_path.clone(), t.address.clone()));
        }

        self.probe_gen = self.probe_gen.wrapping_add(1);
        let generation = self.probe_gen;
        let supersede_sidebar = force;
        let (tx, rx) = async_channel::bounded::<HashMap<(String, String), Vec<LaneLocalUrl>>>(1);
        let rt_inner = rt.clone();
        rt.spawn(async move {
            let state_path = vp_paths::vp_state_dir().join("lane-local-urls.json");
            let loaded = rt_inner
                .spawn_blocking(move || load_disk_entries_for_targets(&state_path, &targets))
                .await
                .unwrap_or_default();

            let mut map: HashMap<(String, String), Vec<LaneLocalUrl>> = HashMap::new();
            let mut set = tokio::task::JoinSet::new();
            for (lane, entries) in loaded {
                map.entry((lane.repo_path.clone(), lane.address.clone()))
                    .or_default();
                for entry in entries {
                    let repo_path = lane.repo_path.clone();
                    let address = lane.address.clone();
                    set.spawn(async move {
                        let responding = matches!(
                            crate::local_urls::probe(&entry.url).await,
                            crate::local_urls::Probe::Responding { .. }
                        );
                        (
                            (repo_path, address.clone()),
                            LaneLocalUrl {
                                address,
                                entry_id: entry.id,
                                label: entry.label,
                                url: entry.url,
                                responding,
                            },
                        )
                    });
                }
            }

            while let Some(res) = set.join_next().await {
                if let Ok((key, url)) = res {
                    map.entry(key).or_default().push(url);
                }
            }
            let _ = tx.send(map).await;
        });

        self._probe_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(probed) = rx.recv().await {
                let _ = this.update(cx, |view, cx| {
                    if view.probe_gen != generation {
                        return;
                    }
                    apply_disk_probed_batch(
                        &mut view.disk_probed_urls,
                        &mut view.sidebar_urls,
                        &view.live_lanes,
                        probed,
                        supersede_sidebar,
                    );
                    view.recompute_external_targets(cx);
                });
            }
        }));
    }

    #[must_use]
    pub(crate) fn total_change_count(&self, cx: &App) -> usize {
        self.pane
            .as_ref()
            .map_or(0, |pane| pane.read(cx).total_change_count())
    }

    /// Synchronously stop `GearBridge` and release all LNX leases (`shutdown_blocking(800ms)`).
    pub(crate) fn shutdown_hardware_blocking(&mut self, cx: &mut Context<Self>) {
        self.lifecycle.set_hardware_enabled(false);
        if let Some(pane) = self.pane.clone() {
            // pane から外した handle はここで drop する。lease の解放は下の shutdown slot が同期で待つ。
            let _detached = pane.update(cx, |pane, cx| pane.detach_gear_bridge(cx));
        }
        shutdown_gear_slot_blocking(&self.gear_shutdown_slot);
    }

    fn set_hardware_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if !self.lifecycle.set_hardware_enabled(enabled) {
            return;
        }
        if !enabled {
            self.shutdown_hardware_blocking(cx);
            cx.notify();
            return;
        }
        let Some(pane) = self.pane.clone() else {
            // pane が無い（= スイッチも出ていない）状態で ON は来ないが、来たら何もせず OFF に戻す。
            self.lifecycle.set_hardware_enabled(false);
            return;
        };

        // Anchor the process-first CoreMIDI `MIDIClientCreate` onto the macOS main thread
        // (`CFRunLoopGetMain`, pumped continuously by GPUI / `NSApplication::run`) BEFORE spawning
        // `GearBridge`'s background worker thread so dynamically created `Lnx/creo-inspector/...`
        // virtual MIDI ports remain visible to `midir` across SetEnabled / OFF->ON / USB hotplug.
        #[cfg(target_os = "macos")]
        if self.coremidi_main_anchor.is_none() {
            self.coremidi_main_anchor = midir::MidiInput::new("vp-app-inspector-coremidi").ok();
        }

        // Manual ON only: passing `None` skips the standalone `SingletonGuard` socket-cleanup hook.
        let gear = spawn_gear_bridge_with_cleanup(None);
        if let Ok(mut guard) = self.gear_shutdown_slot.lock() {
            *guard = Some(gear.shutdown_handle());
        }
        pane.update(cx, |pane, cx| pane.attach_gear_bridge(gear, cx));
        cx.notify();
    }

    /// hub を起こした後の最初の render で `InspectorPane` を作る（`InspectorPane::new` は Window を要る）。
    fn ensure_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pane.is_some() {
            return;
        }
        let Some(hub) = self.pending_hub.take() else {
            return;
        };
        let config = vp_inspector_pane_config(self.lifecycle.shell_active_lane_wire.clone());
        let targets = self.external_targets.clone();
        let rt_for_open = self.rt_handle.clone();
        let weak_self = cx.weak_entity();
        let pane = cx.new(|cx| {
            let mut pane = InspectorPane::new(hub, config, window, cx);
            pane.set_bundled_deck(
                VP_APP_DECK_STEM,
                VP_APP_DECK_KDL,
                Some(VP_APP_DECK_LUAU.to_string()),
                cx,
            );
            pane.set_external_targets(targets, cx);
            pane.set_external_target_handler(move |candidate, _window, cx| {
                // Review 先 lane の結び付けは pane が済ませている。VP は検証済みローカル URL をブラウザで開く。
                if candidate.kind == ExternalTargetKind::LocalUrl
                    && let Some(url) = candidate
                        .detail
                        .as_deref()
                        .map(str::trim)
                        .filter(|u| is_openable_local_url(u))
                {
                    if let Some(rt) = &rt_for_open {
                        let url_owned = url.to_string();
                        rt.spawn_blocking(move || {
                            if let Err(err) = webbrowser::open(&url_owned) {
                                tracing::warn!(
                                    url = %url_owned,
                                    error = %err,
                                    "failed to open external target URL in browser"
                                );
                            }
                        });
                    } else {
                        cx.open_url(url);
                    }
                }
            });
            pane.set_hardware_toggle_handler(move |enabled, _window, cx| {
                let _ = weak_self.update(cx, |view, cx| view.set_hardware_enabled(enabled, cx));
            });
            pane
        });
        // 未送信の変更件数（R-Peek の見出し）を VpShell に伝えるため、pane の変化をこの view の変化にする。
        self._pane_observation = Some(cx.observe(&pane, |_, _, cx| cx.notify()));
        self.pane = Some(pane);
    }
}

impl Drop for RrailInspectorView {
    fn drop(&mut self) {
        shutdown_gear_slot_blocking(&self.gear_shutdown_slot);
    }
}

impl Render for RrailInspectorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_pane(window, cx);
        match &self.pane {
            Some(pane) => div().size_full().child(pane.clone()),
            None => {
                let theme = cx.creo_theme_for_window(window);
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(logical_px(12.0))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("Inspector を起動しています…")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_defaults_to_lazy_hub_and_hardware_off() {
        let state = InspectorLifecycleState::new();
        assert!(!state.hub_started);
        assert!(!state.hardware_enabled);
        assert!(!state.auto_enabled_once);
        assert!(!state.user_disabled_vp_editor);
        assert!(state.shell_active_lane_wire.is_none());
    }

    #[test]
    fn lazy_hub_starts_only_when_inspector_open_or_editor_mode_on() {
        let mut state = InspectorLifecycleState::new();
        assert!(!state.mark_hub_started_if_needed(false, RrailTab::Prs, VpEditorMode::Off));
        assert!(!state.mark_hub_started_if_needed(true, RrailTab::Logs, VpEditorMode::Off));
        assert!(!state.mark_hub_started_if_needed(false, RrailTab::Inspector, VpEditorMode::Off));
        assert!(!state.hub_started);

        // Opening Inspector tab triggers lazy hub start exactly once.
        assert!(state.mark_hub_started_if_needed(true, RrailTab::Inspector, VpEditorMode::Off));
        assert!(state.hub_started);
        assert!(!state.mark_hub_started_if_needed(true, RrailTab::Inspector, VpEditorMode::On));

        // Fresh state: `EditorMode::On` even with drawer closed starts hub lazily.
        let mut state2 = InspectorLifecycleState::new();
        assert!(state2.mark_hub_started_if_needed(false, RrailTab::Prs, VpEditorMode::On));
        assert!(state2.hub_started);
    }

    #[test]
    fn first_open_auto_enables_editor_mode_once_and_respects_explicit_off() {
        let mut state = InspectorLifecycleState::new();
        // First open with EditorMode::Off -> auto-enable!
        assert!(state.on_open_inspector_tab(VpEditorMode::Off));
        // Second open with EditorMode::Off -> do not override.
        assert!(!state.on_open_inspector_tab(VpEditorMode::Off));

        // Explicit OFF before first open is respected.
        let mut state2 = InspectorLifecycleState::new();
        state2.note_vp_editor_mode_explicit(VpEditorMode::Off);
        assert!(!state2.on_open_inspector_tab(VpEditorMode::Off));

        // First open when already On does not trigger redundant enable, and subsequent Off stays Off.
        let mut state3 = InspectorLifecycleState::new();
        assert!(!state3.on_open_inspector_tab(VpEditorMode::On));
        assert!(!state3.on_open_inspector_tab(VpEditorMode::Off));
    }

    #[test]
    fn manual_hardware_toggle_starts_off_and_reports_transitions() {
        let mut state = InspectorLifecycleState::new();
        assert!(!state.hardware_enabled);
        assert!(!state.set_hardware_enabled(false));
        assert!(state.set_hardware_enabled(true));
        assert!(state.hardware_enabled);
        assert!(!state.set_hardware_enabled(true));
        assert!(state.set_hardware_enabled(false));
        assert!(!state.hardware_enabled);
    }

    #[test]
    fn lane_key_to_wire_address_maps_root_sub_legacy_unnamed_and_passthrough() {
        assert_eq!(lane_key_to_wire_address(""), None);
        assert_eq!(lane_key_to_wire_address("   "), None);
        assert_eq!(
            lane_key_to_wire_address("vantage-point/lane/<unnamed>"),
            None
        );
        assert_eq!(lane_key_to_wire_address("vantage-point/<unnamed>"), None);
        assert_eq!(
            lane_key_to_wire_address("vantage-point/lane/lead").as_deref(),
            Some("agent@vantage-point")
        );
        assert_eq!(
            lane_key_to_wire_address("vantage-point/lane/root").as_deref(),
            Some("agent@vantage-point")
        );
        assert_eq!(
            lane_key_to_wire_address("vantage-point/lane/main").as_deref(),
            Some("agent@vantage-point")
        );
        assert_eq!(
            lane_key_to_wire_address("vantage-point/root").as_deref(),
            Some("agent@vantage-point")
        );
        assert_eq!(
            lane_key_to_wire_address("vantage-point/sub/feat-a").as_deref(),
            Some("agent@vantage-point/feat-a")
        );
        assert_eq!(
            lane_key_to_wire_address("vantage-point/lane/rrail-inspector").as_deref(),
            Some("agent@vantage-point/rrail-inspector")
        );
        assert_eq!(
            lane_key_to_wire_address("agent@creo-ui/design").as_deref(),
            Some("agent@creo-ui/design")
        );
        assert_eq!(
            lane_key_to_wire_address("creo-ui").as_deref(),
            Some("agent@creo-ui")
        );
    }

    #[test]
    fn slim_bar_indicator_lights_up_on_editor_mode_on_or_unsent_changes() {
        assert_eq!(
            slim_bar_inspector_indicator(VpEditorMode::Off, 0),
            (None, false)
        );
        assert_eq!(
            slim_bar_inspector_indicator(VpEditorMode::On, 0),
            (None, true)
        );
        assert_eq!(
            slim_bar_inspector_indicator(VpEditorMode::Off, 3),
            (Some(3), true)
        );
        assert_eq!(
            slim_bar_inspector_indicator(VpEditorMode::On, 2),
            (Some(2), true)
        );
    }

    fn url(address: &str, id: &str, label: &str, url: &str, responding: bool) -> LaneLocalUrl {
        LaneLocalUrl {
            address: address.into(),
            entry_id: id.into(),
            label: label.into(),
            url: url.into(),
            responding,
        }
    }

    #[test]
    fn external_targets_keep_only_responding_http_urls_with_resolved_wire_lane() {
        let urls = vec![
            url(
                "vantage-point/lane/docs",
                "a",
                "Vite",
                "http://127.0.0.1:5173",
                true,
            ),
            // 応答していない URL は「稼働中」ではないので出さない
            url(
                "vantage-point/lane/docs",
                "b",
                "Storybook",
                "http://127.0.0.1:6006",
                false,
            ),
            // http(s) 以外は開かない
            url(
                "vantage-point/lane/docs",
                "c",
                "File",
                "file:///etc/hosts",
                true,
            ),
            // wire address に解決できない spawning 中の placeholder は落とす
            url(
                "vantage-point/lane/<unnamed>",
                "d",
                "Dev",
                "http://127.0.0.1:3000",
                true,
            ),
            url("creo-ui/lane/lead", "e", "", "https://localhost:4443", true),
        ];
        let targets = build_external_targets(&urls);
        assert_eq!(targets.len(), 2, "{targets:?}");

        // (address, label, entry_id) 昇順: creo-ui が先
        assert_eq!(targets[0].id, "lane:creo-ui/lane/lead:e");
        assert_eq!(targets[0].label, "lead");
        assert_eq!(targets[0].detail.as_deref(), Some("https://localhost:4443"));
        assert_eq!(
            targets[0].lane_wire_address.as_deref(),
            Some("agent@creo-ui")
        );
        assert_eq!(targets[0].kind, ExternalTargetKind::LocalUrl);

        assert_eq!(targets[1].id, "lane:vantage-point/lane/docs:a");
        assert_eq!(targets[1].label, "docs · Vite");
        assert_eq!(
            targets[1].lane_wire_address.as_deref(),
            Some("agent@vantage-point/docs")
        );
        assert!(targets[1].surface_hint.is_none());
    }

    #[test]
    fn external_targets_are_order_stable_regardless_of_input_order() {
        let a = url("r/lane/b", "1", "B", "http://127.0.0.1:2", true);
        let b = url("r/lane/a", "1", "A", "http://127.0.0.1:1", true);
        assert_eq!(
            build_external_targets(&[a.clone(), b.clone()]),
            build_external_targets(&[b, a])
        );
        assert!(build_external_targets(&[]).is_empty());
    }

    #[test]
    fn only_http_and_https_urls_are_openable() {
        assert!(is_openable_local_url("http://127.0.0.1:5173"));
        assert!(is_openable_local_url("  HTTPS://localhost  "));
        assert!(is_openable_local_url("http://[::1]:3000/app"));
        assert!(!is_openable_local_url("http://evil.example.com:5173"));
        assert!(!is_openable_local_url("http://user:pass@127.0.0.1:5173"));
        assert!(!is_openable_local_url("http://127.0.0.1:0"));
        assert!(!is_openable_local_url("file:///tmp/x"));
        assert!(!is_openable_local_url("javascript:alert(1)"));
        assert!(!is_openable_local_url(""));
    }

    #[test]
    fn merge_live_lane_local_urls_prefers_sidebar_cache_and_prunes_stopped_lanes() {
        use crate::ui::lanes_panel::{LocalUrlEntryView, LocalUrlProbeView};

        let live = vec![
            LiveLaneTarget {
                repo_path: "/repos/vp".into(),
                address: "vp/lane/a".into(),
                lane_name: "a".into(),
            },
            LiveLaneTarget {
                repo_path: "/repos/vp".into(),
                address: "vp/lane/b".into(),
                lane_name: "b".into(),
            },
        ];

        // Lane A has fresh sidebar entries/probes; Lane B only has disk-probed cache; Lane C is stopped/removed.
        let mut sidebar_entries = HashMap::new();
        sidebar_entries.insert(
            ("/repos/vp".into(), "vp/lane/a".into()),
            vec![LocalUrlEntryView {
                id: "vite".into(),
                label: "Vite".into(),
                url: "http://127.0.0.1:5173".into(),
            }],
        );
        let mut sidebar_probes = HashMap::new();
        sidebar_probes.insert(
            ("/repos/vp".into(), "vp/lane/a".into(), "vite".into()),
            LocalUrlProbeView {
                state: "responding".into(),
                message: None,
            },
        );

        let mut disk_probed = HashMap::new();
        disk_probed.insert(
            ("/repos/vp".into(), "vp/lane/a".into()),
            vec![url(
                "vp/lane/a",
                "stale",
                "Stale",
                "http://127.0.0.1:9999",
                true,
            )],
        );
        disk_probed.insert(
            ("/repos/vp".into(), "vp/lane/b".into()),
            vec![url(
                "vp/lane/b",
                "web",
                "Web",
                "http://localhost:3000",
                true,
            )],
        );
        disk_probed.insert(
            ("/repos/stopped".into(), "stopped/lane/c".into()),
            vec![url(
                "stopped/lane/c",
                "old",
                "Old",
                "http://127.0.0.1:4000",
                true,
            )],
        );

        let open_a = ("/repos/vp".to_string(), "vp/lane/a".to_string());
        let sidebar_urls =
            extract_sidebar_local_urls(&live, Some(&open_a), &sidebar_entries, &sidebar_probes);
        let merged = merge_live_lane_local_urls(&live, &sidebar_urls, &disk_probed);
        let targets = build_external_targets(&merged);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].id, "lane:vp/lane/a:vite");
        assert_eq!(targets[0].lane_wire_address.as_deref(), Some("agent@vp/a"));
        assert_eq!(targets[1].id, "lane:vp/lane/b:web");
        assert_eq!(targets[1].lane_wire_address.as_deref(), Some("agent@vp/b"));
    }

    #[test]
    fn pane_config_focuses_vp_surface_and_uses_shell_lane_for_review() {
        let cfg = vp_inspector_pane_config(Some("agent@vantage-point/docs".into()));
        assert_eq!(
            cfg.initial_focus_surface.as_deref(),
            Some(VP_EDITOR_SURFACE_ID)
        );
        assert_eq!(
            cfg.default_review_lane.as_deref(),
            Some("agent@vantage-point/docs")
        );
        assert!(
            cfg.show_embedded_header,
            "埋め込みは pane 自身の Target bar を出す"
        );
        assert!(
            cfg.decks_dir.is_none(),
            "既定の ~/.config/creo/decks を使う"
        );
    }

    #[test]
    fn disk_probe_clears_cached_urls_when_lane_entries_deleted_on_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join("lane-local-urls.json");
        let lane = LiveLaneTarget {
            repo_path: "/repos/vp".into(),
            address: "vp/lane/web".into(),
            lane_name: "web".into(),
        };
        let live = vec![lane.clone()];

        // Initially register 1 URL on disk and cache it as responding in `disk_probed_urls`.
        let entry = crate::local_urls::Entry {
            id: "dev".into(),
            label: "Vite".into(),
            url: "http://127.0.0.1:5173".into(),
        };
        crate::local_urls::save(
            &state_path,
            &lane.repo_path,
            &lane.lane_name,
            &[],
            &[entry.clone()],
        )
        .expect("save initial url");

        let mut disk_probed = HashMap::new();
        disk_probed.insert(
            (lane.repo_path.clone(), lane.address.clone()),
            vec![url(
                "vp/lane/web",
                "dev",
                "Vite",
                "http://127.0.0.1:5173",
                true,
            )],
        );
        assert_eq!(
            build_external_targets(&merge_live_lane_local_urls(
                &live,
                &HashMap::new(),
                &disk_probed
            ))
            .len(),
            1
        );

        // Delete all URLs for that running lane on disk (`save` with `&[]` removes the lane key).
        crate::local_urls::save(&state_path, &lane.repo_path, &lane.lane_name, &[entry], &[])
            .expect("delete lane urls");

        // Re-running disk load + batch apply must clear the stale cached entry rather than keeping it stuck.
        let loaded = load_disk_entries_for_targets(&state_path, &live);
        let mut probed: HashMap<(String, String), Vec<LaneLocalUrl>> = HashMap::new();
        for (target_lane, entries) in loaded {
            let slot = probed
                .entry((target_lane.repo_path, target_lane.address.clone()))
                .or_default();
            for e in entries {
                slot.push(url(&target_lane.address, &e.id, &e.label, &e.url, true));
            }
        }
        apply_disk_probed_batch(&mut disk_probed, &mut HashMap::new(), &live, probed, true);

        let merged = merge_live_lane_local_urls(&live, &HashMap::new(), &disk_probed);
        assert!(
            build_external_targets(&merged).is_empty(),
            "deleted disk URLs must be evicted from external targets: {disk_probed:?}"
        );
    }

    #[test]
    fn closed_or_stale_sidebar_links_cache_does_not_poison_external_targets_or_block_force_probe() {
        use crate::ui::lanes_panel::{LocalUrlEntryView, LocalUrlProbeView};

        let lane_a = LiveLaneTarget {
            repo_path: "/repos/vp".into(),
            address: "vp/lane/a".into(),
            lane_name: "a".into(),
        };
        let lane_b = LiveLaneTarget {
            repo_path: "/repos/vp".into(),
            address: "vp/lane/b".into(),
            lane_name: "b".into(),
        };
        let live = vec![lane_a.clone(), lane_b.clone()];

        // Both lane A (drawer now closed) and lane B (drawer left open) have historical entries in lanes_panel.
        let mut sidebar_entries = HashMap::new();
        sidebar_entries.insert(
            ("/repos/vp".into(), "vp/lane/a".into()),
            vec![LocalUrlEntryView {
                id: "closed-stale".into(),
                label: "Old Vite".into(),
                url: "http://127.0.0.1:5173".into(),
            }],
        );
        sidebar_entries.insert(
            ("/repos/vp".into(), "vp/lane/b".into()),
            vec![LocalUrlEntryView {
                id: "open-stale".into(),
                label: "Old Docs".into(),
                url: "http://127.0.0.1:4321".into(),
            }],
        );
        let mut sidebar_probes = HashMap::new();
        sidebar_probes.insert(
            (
                "/repos/vp".into(),
                "vp/lane/a".into(),
                "closed-stale".into(),
            ),
            LocalUrlProbeView {
                state: "responding".into(),
                message: None,
            },
        );
        sidebar_probes.insert(
            ("/repos/vp".into(), "vp/lane/b".into(), "open-stale".into()),
            LocalUrlProbeView {
                state: "responding".into(),
                message: None,
            },
        );

        // 1. When Links drawer is closed (`open_links_lane = None`), historical `lanes_panel` cache must be ignored.
        let closed_sidebar =
            extract_sidebar_local_urls(&live, None, &sidebar_entries, &sidebar_probes);
        assert!(
            closed_sidebar.is_empty(),
            "closed sidebar Links drawers must not leak historical URLs: {closed_sidebar:?}"
        );

        // Even when `lane_b`'s Links drawer is open, `lane_a` (closed) is excluded from `active_sidebar`.
        let open_key = ("/repos/vp".to_string(), "vp/lane/b".to_string());
        let mut active_sidebar =
            extract_sidebar_local_urls(&live, Some(&open_key), &sidebar_entries, &sidebar_probes);
        assert_eq!(active_sidebar.len(), 1);
        assert!(active_sidebar.contains_key(&open_key));

        // 2. Non-force background probe skips `lane_b` (open in sidebar) and already-probed lanes,
        // whereas opening Inspector (`force = true`) probes ALL live lanes (including `lane_b`).
        let mut probed_lanes = HashSet::new();
        assert_eq!(
            select_disk_probe_targets(&live, &active_sidebar, &probed_lanes, false),
            vec![lane_a.clone()]
        );
        probed_lanes.insert((lane_a.repo_path.clone(), lane_a.address.clone()));
        assert!(select_disk_probe_targets(&live, &active_sidebar, &probed_lanes, false).is_empty());
        let force_targets = select_disk_probe_targets(&live, &active_sidebar, &probed_lanes, true);
        assert_eq!(
            force_targets, live,
            "force probe on Inspector open must include lanes with cached sidebar URLs"
        );

        // 3. When force disk probe finds `lane_b`'s URL was deleted (`vec![]`), applying the batch evicts `active_sidebar[lane_b]` too.
        let mut disk_probed = HashMap::new();
        let mut probed_batch = HashMap::new();
        probed_batch.insert(open_key, Vec::new());
        apply_disk_probed_batch(
            &mut disk_probed,
            &mut active_sidebar,
            &live,
            probed_batch,
            true,
        );
        let merged = merge_live_lane_local_urls(&live, &active_sidebar, &disk_probed);
        assert!(
            build_external_targets(&merged).is_empty(),
            "fresh disk probe must supersede stale sidebar cache: {merged:?}"
        );
    }
}
