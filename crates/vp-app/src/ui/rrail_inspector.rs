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
//!
//! 1 ライナーの LNX Select（`[● LNX] [コントローラ ▾] [接続/解除]`）と `InspectRack`
//! （ROTO ⇄ LPD8、1U 折りたたみ、LPD8 感圧 Pad）は pane が描く。VP は faceplate の役割名 `INSPECT` と
//! 幅追従の配置 `Auto`（[`vp_inspect_rack_layout`]）を明示して渡す（上流の既定値も同じだが、VP の語彙と
//! 配置を上流の既定の変更から切り離すため）。機材ごとの lease（Select で選ぶ・「接続/解除」）は pane が
//! `GearBridge` へ直接送る。VP の hardware toggle handler に届くのは `[● LNX]` バッジと、bridge が無い時の
//! ON スイッチだけ。bridge の起動と、終了時の同期解放（`SharedGearShutdownSlot`）は VP 側のまま。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use creo_ui_gpui::{
    CreoAppThemeExt, EditorMode as VpEditorMode, InspectRackColumns, logical_px, to_rgba,
};
use creo_ui_inspector::{
    ExternalTargetCandidate, ExternalTargetKind, InspectorPane, InspectorPaneConfig,
    ReviewTargetCandidate,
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
/// `lane-local-urls.json`（`vp-local-urls` SSOT）の非同期ディスク読込 + HTTP probe から組み立てる。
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

/// Review 送信先ピッカーの候補を、全 Repo / lane から組み立てる（calculation）。
///
/// - `group` = Repo 表示名（`display_repo_name`）。wire address は、稼働中 lane は `lane.address.key()`、待機 Repo は slug の `repo.name` から作る、
///   `short_label` = `session_short_address` の `<engine>@<3文字>`（id 未確定は engine 名、engine も空なら lane 名 / `Lead`）、
///   `detail` = 利用者が付けた session 名 → lane 名 / `Lead`
/// - 稼働中 Repo は lane 1 件ずつ（ラベルは UI の focus session）で `running = true`。待機中 Repo は Lead 1 件（`running = false`）
/// - wire address に解決できない lane（`<unnamed>` 等）は落とす。並びは `processes` 順 → Lead 先頭 → lane 名
#[must_use]
pub(crate) fn build_review_targets(
    state: &crate::pane::SidebarState,
    ui_focused: &HashMap<String, u32>,
) -> Vec<ReviewTargetCandidate> {
    use crate::ui::workspace::{session_custom_title, ui_focus_for_lane};
    use crate::ui::workspace_panes::session_short_address;

    let is_lead = |name: &str| {
        name == crate::lane_address::ROOT_LANE_NAME
            || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&name)
    };
    let mut out = Vec::new();
    for repo in &state.processes {
        let group = crate::ui::lanes_layers::display_repo_name(&repo.name);
        let running = repo.state.as_deref().is_none_or(|s| s == "running");
        if !running {
            if let Some(wire) = lane_key_to_wire_address(&repo.name) {
                out.push(ReviewTargetCandidate {
                    group,
                    short_label: "Lead".into(),
                    detail: Some("Lead".into()),
                    wire_address: wire,
                    focused: false,
                    running: false,
                });
            }
            continue;
        }
        let mut lanes: Vec<&crate::daemon_wire::LaneInfo> = state
            .lanes_by_repo
            .get(&repo.path)
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        lanes.sort_by(|a, b| {
            (!is_lead(&a.address.name), a.address.name.as_str())
                .cmp(&(!is_lead(&b.address.name), b.address.name.as_str()))
        });
        for lane in lanes {
            let key = lane.address.key();
            let Some(wire) = lane_key_to_wire_address(&key) else {
                continue;
            };
            let lane_focused = state.active_lane_address.as_deref() == Some(key.as_str());
            let lane_title = if is_lead(&lane.address.name) {
                "Lead".to_string()
            } else {
                lane.address.name.clone()
            };
            // wire address は lane 単位で session を区別できない（creo-ui は選択を wire_address で照合する）。
            // よって候補は lane 1 件とし、ラベルは UI が今見ている session（`ui_focus_for_lane`）から取る。
            let focus_key = ui_focus_for_lane(ui_focused, lane);
            let entry = lane
                .sessions
                .as_ref()
                .and_then(|r| r.sessions.iter().find(|s| s.key == focus_key));
            let engine = entry.map_or(lane.agent.trim(), |e| e.agent.trim());
            let short_label = entry.and_then(session_short_address).unwrap_or_else(|| {
                if engine.is_empty() {
                    lane_title.clone()
                } else {
                    engine.to_string()
                }
            });
            let detail =
                session_custom_title(lane, focus_key, &state.session_titles).unwrap_or(lane_title);
            out.push(ReviewTargetCandidate {
                group: group.clone(),
                short_label,
                detail: Some(detail),
                wire_address: wire,
                focused: lane_focused,
                running: true,
            });
        }
    }
    out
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

/// `lane-local-urls.json`（`vp-local-urls` SSOT）に対する単一キャッシュ + 世代付き非キャンセル probe 状態機械。
#[derive(Debug, Clone, Default)]
pub(crate) struct DiskProbeState {
    pub(crate) live_lanes: Vec<LiveLaneTarget>,
    pub(crate) probed_urls: HashMap<(String, String), Vec<LaneLocalUrl>>,
    pub(crate) probed_lanes: HashSet<(String, String)>,
    pub(crate) in_flight_epochs: HashMap<(String, String), u64>,
    pub(crate) lane_epochs: HashMap<(String, String), u64>,
    next_epoch: u64,
}

impl DiskProbeState {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 稼働中 lane 集合を同期し、停止・削除された lane のキャッシュと世代・in-flight 状態を掃除する。
    pub(crate) fn sync_live_lanes(&mut self, mut live_lanes: Vec<LiveLaneTarget>) {
        live_lanes.sort();
        live_lanes.dedup();
        let is_live = |rp: &str, addr: &str| {
            live_lanes
                .iter()
                .any(|l| l.repo_path == rp && l.address == addr)
        };
        self.probed_urls.retain(|(rp, addr), _| is_live(rp, addr));
        self.probed_lanes.retain(|(rp, addr)| is_live(rp, addr));
        self.in_flight_epochs
            .retain(|(rp, addr), _| is_live(rp, addr));
        self.lane_epochs.retain(|(rp, addr), _| is_live(rp, addr));
        self.live_lanes = live_lanes;
    }

    /// 次回 probe すべき lane バッチと単調増加の `batch_epoch` を決定する。
    /// - `force_all = true`: 全稼働中 lane を対象にし、各 lane の `lane_epochs` を更新する。
    /// - `force_lane = Some(key)`: 指定 lane（および未 probe かつ非 in-flight の新規 lane）を対象にする。
    /// - それ以外: まだ `probed_lanes` に無く `in_flight_epochs` にも無い新規 lane のみを対象にし、
    ///   先行バッチはキャンセルせず並行完走させる。
    #[must_use]
    pub(crate) fn plan_probe_batch(
        &mut self,
        force_all: bool,
        force_lane: Option<&(String, String)>,
    ) -> Option<(u64, Vec<LiveLaneTarget>)> {
        let targets: Vec<LiveLaneTarget> = self
            .live_lanes
            .iter()
            .filter(|l| {
                if force_all {
                    return true;
                }
                let key = (l.repo_path.clone(), l.address.clone());
                if force_lane == Some(&key) {
                    return true;
                }
                !self.probed_lanes.contains(&key) && !self.in_flight_epochs.contains_key(&key)
            })
            .cloned()
            .collect();
        if targets.is_empty() {
            return None;
        }
        self.next_epoch = self.next_epoch.wrapping_add(1);
        let epoch = self.next_epoch;
        for t in &targets {
            let key = (t.repo_path.clone(), t.address.clone());
            self.lane_epochs.insert(key.clone(), epoch);
            self.in_flight_epochs.insert(key, epoch);
        }
        Some((epoch, targets))
    }

    /// 非同期 probe バッチ完了時に結果をマージする。
    /// - `lane_epochs[key] == Some(batch_epoch)` の最新世代のみ適用し、後着した古い世代や停止済み lane は無視する。
    /// - `probed` に結果が存在する lane のみ `probed_lanes` へ完了記録し、空ベクタなら旧キャッシュを破棄する。
    /// - 一時的な読込失敗（`probed` 欠落）は `in_flight_epochs` のみ解除して次回リトライ可能にする。
    pub(crate) fn complete_probe_batch(
        &mut self,
        batch_epoch: u64,
        batch_targets: &[(String, String)],
        probed: HashMap<(String, String), Vec<LaneLocalUrl>>,
    ) {
        for key in batch_targets {
            if self.lane_epochs.get(key) != Some(&batch_epoch) {
                continue;
            }
            self.in_flight_epochs.remove(key);
            if let Some(urls) = probed.get(key) {
                self.probed_lanes.insert(key.clone());
                if urls.is_empty() {
                    self.probed_urls.remove(key);
                } else {
                    self.probed_urls.insert(key.clone(), urls.clone());
                }
            }
        }
    }

    /// 現在稼働中 lane に対する確定済み URL 一覧を返す。
    #[must_use]
    pub(crate) fn active_urls(&self) -> Vec<LaneLocalUrl> {
        let mut out = Vec::new();
        for lane in &self.live_lanes {
            let key = (lane.repo_path.clone(), lane.address.clone());
            if let Some(entries) = self.probed_urls.get(&key) {
                out.extend(entries.iter().cloned());
            }
        }
        out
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
        // Rack（ROTO / LPD8）を最上部 ROOT に固定し、対象アプリは R-Peek のセクションヘッダへ寄せる。
        show_embedded_header: false,
        decks_dir: None,
    }
}

/// R-Peek `Inspect` セクションヘッダに出す対象アプリチップ（`[● app ▾]`）の表示内容（data）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InspectTargetChip {
    pub(crate) label: String,
    /// Live（編集 On）の surface があるか。ドットの色に使う。
    pub(crate) live: bool,
    /// クリックで picker を開けるか。`false` のとき chevron も出さない。
    pub(crate) clickable: bool,
    pub(crate) picker_open: bool,
}

/// 未接続時のチップ文言。
pub(crate) const INSPECT_TARGET_STANDBY_LABEL: &str = "待機中";

/// 対象アプリ名・Live・picker 可否からチップを組む（calculation）。
/// 接続数は pane が公開しないため、呼び出し側は「active surface がある = 1」で数える。
#[must_use]
pub(crate) fn inspect_target_chip(
    app: Option<&str>,
    live: bool,
    connected_count: usize,
    external_count: usize,
    picker_open: bool,
) -> InspectTargetChip {
    let app = app.map(str::trim).filter(|a| !a.is_empty());
    let clickable = creo_ui_inspector::can_open_target_picker(connected_count, external_count);
    InspectTargetChip {
        label: app.unwrap_or(INSPECT_TARGET_STANDBY_LABEL).to_string(),
        live: live && app.is_some(),
        clickable,
        picker_open: clickable && picker_open,
    }
}

/// R-Peek に埋め込む `InspectRack`（ROTO ⇄ LPD8）の VP 側の見せ方（calculation）。
/// faceplate の役割名は VP 語彙の `INSPECT`（上流の既定値と同じ値を、VP の契約として明示する）。
/// ノブの列数は上流の `Auto`（実幅が 268px 未満で `4×2`、600px 以上で `1×8`、その間は `2×4`）に任せる。
/// drawer 幅は 320〜560px なので、今の R-Peek では `2×4` になる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VpInspectRackLayout {
    pub(crate) role_label: &'static str,
    pub(crate) columns: InspectRackColumns,
}

#[must_use]
pub(crate) const fn vp_inspect_rack_layout() -> VpInspectRackLayout {
    VpInspectRackLayout {
        role_label: VP_INSPECT_RACK_ROLE,
        columns: InspectRackColumns::Auto,
    }
}

/// `InspectRack` の faceplate に出す役割名（VP の語彙は `Inspect`。上流の別名 `TuneRack` の語は出さない）。
pub(crate) const VP_INSPECT_RACK_ROLE: &str = "INSPECT";

/// Embedded R-Peek Inspector GPUI view (thin host around [`InspectorPane`]).
pub struct RrailInspectorView {
    lifecycle: InspectorLifecycleState,
    /// hub は起こしたが、pane（Window が要る）をまだ作っていない間だけ持つ。
    pending_hub: Option<HubHandle>,
    pane: Option<Entity<InspectorPane>>,
    _pane_observation: Option<Subscription>,
    external_targets: Vec<ExternalTargetCandidate>,
    review_targets: Vec<ReviewTargetCandidate>,
    probe_state: DiskProbeState,
    probe_tasks: HashMap<u64, Task<()>>,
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
            review_targets: Vec::new(),
            probe_state: DiskProbeState::new(),
            probe_tasks: HashMap::new(),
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

    /// `VpShell` の稼働中 lane 一覧を同期し、Inspector 起動済みなら `lane-local-urls.json`（単一 SSOT）を
    /// 完了時記録・世代付き非キャンセル方式で非同期 probe する（0 Idle CPU）。
    pub(crate) fn sync_live_lane_targets(
        &mut self,
        live_lanes: Vec<LiveLaneTarget>,
        force_all: bool,
        force_lane: Option<&(String, String)>,
        cx: &mut Context<Self>,
    ) {
        self.probe_state.sync_live_lanes(live_lanes);
        self.recompute_external_targets(cx);
        if self.lifecycle.hub_started {
            self.trigger_disk_local_url_probe(force_all, force_lane, cx);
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

    /// Review 送信先ピッカーの候補（全 Repo / lane）を差し替える（同じなら何もしない）。
    pub(crate) fn sync_review_targets(
        &mut self,
        next: Vec<ReviewTargetCandidate>,
        cx: &mut Context<Self>,
    ) {
        if next == self.review_targets {
            return;
        }
        self.review_targets = next.clone();
        if let Some(pane) = self.pane.clone() {
            pane.update(cx, |pane, cx| pane.set_review_targets(next, cx));
        }
    }

    fn recompute_external_targets(&mut self, cx: &mut Context<Self>) {
        let urls = self.probe_state.active_urls();
        self.sync_external_targets(&urls, cx);
    }

    fn trigger_disk_local_url_probe(
        &mut self,
        force_all: bool,
        force_lane: Option<&(String, String)>,
        cx: &mut Context<Self>,
    ) {
        if !self.lifecycle.hub_started {
            return;
        }
        let Some(rt) = self.rt_handle.clone() else {
            return;
        };
        let Some((batch_epoch, targets)) = self.probe_state.plan_probe_batch(force_all, force_lane)
        else {
            return;
        };
        let target_keys: Vec<(String, String)> = targets
            .iter()
            .map(|t| (t.repo_path.clone(), t.address.clone()))
            .collect();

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

        let task = cx.spawn(async move |this, cx| {
            let probed = rx.recv().await.unwrap_or_default();
            let _ = this.update(cx, |view, cx| {
                view.probe_tasks.remove(&batch_epoch);
                view.probe_state
                    .complete_probe_batch(batch_epoch, &target_keys, probed);
                view.recompute_external_targets(cx);
            });
        });
        self.probe_tasks.insert(batch_epoch, task);
    }

    #[must_use]
    pub(crate) fn total_change_count(&self, cx: &App) -> usize {
        self.pane
            .as_ref()
            .map_or(0, |pane| pane.read(cx).total_change_count())
    }

    /// R-Peek セクションヘッダ用の対象アプリチップ。pane 未作成なら「待機中」。
    pub(crate) fn target_chip(&self, cx: &mut Context<Self>) -> InspectTargetChip {
        let external = self.external_targets.len();
        let Some(pane) = self.pane.clone() else {
            return inspect_target_chip(None, false, 0, external, false);
        };
        pane.update(cx, |pane, _| {
            let snap = pane.active_surface_snapshot();
            let live = pane.is_any_surface_live();
            let open = pane.surface_picker_open();
            let connected = usize::from(snap.is_some());
            inspect_target_chip(
                snap.as_ref().map(|s| s.app.as_str()),
                live,
                connected,
                external,
                open,
            )
        })
    }

    /// 対象アプリ picker（`InspectorPane` の up_stack 内）を開閉する。
    pub(crate) fn toggle_surface_picker(&mut self, cx: &mut Context<Self>) {
        if let Some(pane) = self.pane.clone() {
            pane.update(cx, |pane, cx| pane.toggle_surface_picker(cx));
        }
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
        let review_targets = self.review_targets.clone();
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
            // 1 ライナー LNX Select と InspectRack は pane が描く。VP は語彙と縦 Peek の配置を明示する。
            let rack = vp_inspect_rack_layout();
            pane.set_inspect_rack_role_label(rack.role_label, cx);
            pane.set_inspect_rack_columns(rack.columns, cx);
            pane.set_external_targets(targets, cx);
            pane.set_review_targets(review_targets, cx);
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

    fn review_state() -> crate::pane::SidebarState {
        serde_json::from_value(serde_json::json!({
            "processes": [
                {"path": "/r/vp", "name": "vantage-point", "state": "running"},
                {"path": "/r/old", "name": "old", "state": "stopped"}
            ],
            "active_lane_address": "vp/lane/docs",
            "lanes_by_repo": {
                "/r/vp": [
                    {"address": {"repo": "vp", "name": "docs", "key": "vp/lane/docs"},
                     "agent": "claude",
                     "sessions": {"root": 1, "focused": 2, "sessions": [
                        {"id": "ses_1CXK2Q8WPAUUueD7jdRJCt", "key": 1, "agent": "claude"},
                        {"key": 2, "agent": "agy", "title": "Chat画像プレビュー"}
                     ]}},
                    {"address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
                     "agent": "claude"},
                    {"address": {"repo": "vp", "name": "<unnamed>", "key": "vp/lane/<unnamed>"},
                     "agent": "claude"}
                ]
            }
        }))
        .expect("sidebar state")
    }

    #[test]
    fn review_targets_one_per_lane_labelled_by_ui_focused_session_and_idle_repo_lead() {
        let state = review_state();
        let summarize = |ts: &[ReviewTargetCandidate]| {
            ts.iter()
                .map(|t| {
                    (
                        t.short_label.clone(),
                        t.wire_address.clone(),
                        t.focused,
                        t.running,
                    )
                })
                .collect::<Vec<_>>()
        };
        // Lead 先頭 → docs（session が 2 つでも 1 件）→ 待機 Repo の Lead。<unnamed> は落ちる。
        let targets = build_review_targets(&state, &HashMap::new());
        let s = summarize(&targets);
        assert_eq!(s.len(), 3, "{s:?}");
        assert_eq!(targets[0].group, "Vantage Point");
        assert_eq!(s[0], ("claude".into(), "agent@vp".into(), false, true));
        assert_eq!(targets[0].detail.as_deref(), Some("Lead"));
        // UI の focus 未設定なら daemon の focused（key=2 = agy）に倒れる
        assert_eq!(
            (s[1].0.as_str(), s[1].1.as_str(), s[1].2),
            ("agy", "agent@vp/docs", true)
        );
        assert_eq!(targets[1].detail.as_deref(), Some("Chat画像プレビュー"));
        assert_eq!(s[2], ("Lead".into(), "agent@old".into(), false, false));
        assert_eq!(targets[2].group, "Old");

        // UI が key=1 を見ているなら、ラベルはそちらへ追随する
        let ui_focus = HashMap::from([("vp/lane/docs".to_string(), 1u32)]);
        let targets = build_review_targets(&state, &ui_focus);
        assert_eq!(targets[1].short_label, "claude@JCt");
        assert_eq!(targets[1].detail.as_deref(), Some("docs"));
    }

    #[test]
    fn review_targets_are_deterministic_and_empty_for_empty_state() {
        let s = review_state();
        assert_eq!(
            build_review_targets(&s, &HashMap::new()),
            build_review_targets(&s, &HashMap::new())
        );
        assert!(
            build_review_targets(&crate::pane::SidebarState::default(), &HashMap::new()).is_empty()
        );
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
    fn inspect_rack_uses_vp_vocabulary_and_width_adaptive_grid() {
        let layout = vp_inspect_rack_layout();
        assert_eq!(layout.role_label, "INSPECT");
        assert_eq!(layout.columns, InspectRackColumns::Auto);
        assert!(!layout.role_label.to_ascii_lowercase().contains("tune"));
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
            !cfg.show_embedded_header,
            "Rack を最上部に固定するため pane 自身の Target bar は出さない"
        );
        assert!(
            cfg.decks_dir.is_none(),
            "既定の ~/.config/creo/decks を使う"
        );
    }

    #[test]
    fn target_chip_standby_when_no_app() {
        let c = inspect_target_chip(None, true, 0, 0, true);
        assert_eq!(c.label, INSPECT_TARGET_STANDBY_LABEL);
        assert!(!c.live, "app が無いなら Live ドットは点けない");
        assert!(!c.clickable && !c.picker_open);
        assert_eq!(
            inspect_target_chip(Some("  "), false, 0, 0, false).label,
            "待機中"
        );
    }

    #[test]
    fn target_chip_single_target_is_static() {
        let c = inspect_target_chip(Some("Vantage Point"), true, 1, 0, true);
        assert_eq!(c.label, "Vantage Point");
        assert!(c.live);
        assert!(!c.clickable, "単一ターゲットは空 dropdown を開かない");
        assert!(!c.picker_open);
    }

    #[test]
    fn target_chip_clickable_with_external_or_multiple() {
        assert!(inspect_target_chip(Some("VP"), false, 1, 1, false).clickable);
        assert!(inspect_target_chip(Some("VP"), false, 2, 0, false).clickable);
        assert!(inspect_target_chip(None, false, 0, 1, true).picker_open);
    }

    #[test]
    fn disk_probe_state_merges_overlapping_batches_and_records_probed_only_on_completion() {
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
        let lane_c = LiveLaneTarget {
            repo_path: "/repos/other".into(),
            address: "other/lane/c".into(),
            lane_name: "c".into(),
        };
        let key_a = (lane_a.repo_path.clone(), lane_a.address.clone());
        let key_b = (lane_b.repo_path.clone(), lane_b.address.clone());
        let key_c = (lane_c.repo_path.clone(), lane_c.address.clone());

        let mut state = DiskProbeState::new();
        state.sync_live_lanes(vec![lane_a.clone(), lane_b.clone()]);

        // Batch 1 plans [lane_a, lane_b] -> marked in_flight, NOT prematurely in probed_lanes.
        let (epoch1, batch1) = state
            .plan_probe_batch(false, None)
            .expect("batch 1 planned");
        assert_eq!(batch1, vec![lane_a.clone(), lane_b.clone()]);
        assert!(
            state.probed_lanes.is_empty(),
            "probed_lanes must remain empty until completion"
        );
        assert!(state.plan_probe_batch(false, None).is_none());

        // While Batch 1 is still in flight, another repo's LanesLoaded adds lane_c.
        state.sync_live_lanes(vec![lane_a.clone(), lane_b.clone(), lane_c.clone()]);
        let (epoch2, batch2) = state
            .plan_probe_batch(false, None)
            .expect("batch 2 planned for new lane_c only");
        assert!(epoch2 > epoch1);
        assert_eq!(batch2, vec![lane_c.clone()]);

        // Batch 2 finishes first, then Batch 1 finishes -> BOTH merge cleanly without cancelling Batch 1!
        let mut res2 = HashMap::new();
        res2.insert(
            key_c.clone(),
            vec![url(
                "other/lane/c",
                "app",
                "App",
                "http://127.0.0.1:4000",
                true,
            )],
        );
        state.complete_probe_batch(epoch2, std::slice::from_ref(&key_c), res2);
        assert!(state.probed_lanes.contains(&key_c));
        assert!(!state.probed_lanes.contains(&key_a));

        let mut res1 = HashMap::new();
        res1.insert(
            key_a.clone(),
            vec![url(
                "vp/lane/a",
                "vite",
                "Vite",
                "http://127.0.0.1:5173",
                true,
            )],
        );
        res1.insert(key_b.clone(), Vec::new());
        state.complete_probe_batch(epoch1, &[key_a.clone(), key_b.clone()], res1);

        assert!(state.in_flight_epochs.is_empty());
        assert_eq!(state.probed_lanes.len(), 3);
        let targets = build_external_targets(&state.active_urls());
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].id, "lane:other/lane/c:app");
        assert_eq!(targets[1].id, "lane:vp/lane/a:vite");
    }

    #[test]
    fn disk_probe_state_evicts_deleted_disk_urls_and_rejects_late_stale_epoch_results() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join("lane-local-urls.json");
        let lane = LiveLaneTarget {
            repo_path: "/repos/vp".into(),
            address: "vp/lane/web".into(),
            lane_name: "web".into(),
        };
        let key = (lane.repo_path.clone(), lane.address.clone());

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
            std::slice::from_ref(&entry),
        )
        .expect("save initial url");

        let mut state = DiskProbeState::new();
        state.sync_live_lanes(vec![lane.clone()]);

        // Epoch 1 starts while URL exists on disk.
        let (epoch1, targets1) = state.plan_probe_batch(false, None).expect("epoch 1");
        let loaded1 = load_disk_entries_for_targets(&state_path, &targets1);
        assert_eq!(loaded1.len(), 1);
        assert_eq!(loaded1[0].1.len(), 1);

        // Before slow Epoch 1 finishes HTTP probe, URL is deleted on disk and force_lane triggers Epoch 2.
        crate::local_urls::save(&state_path, &lane.repo_path, &lane.lane_name, &[entry], &[])
            .expect("delete url on disk");
        let (epoch2, targets2) = state
            .plan_probe_batch(false, Some(&key))
            .expect("epoch 2 for force_lane");
        assert!(epoch2 > epoch1);
        let loaded2 = load_disk_entries_for_targets(&state_path, &targets2);
        let mut probed2: HashMap<(String, String), Vec<LaneLocalUrl>> = HashMap::new();
        for (t, entries) in loaded2 {
            let slot = probed2.entry((t.repo_path, t.address.clone())).or_default();
            for e in entries {
                slot.push(url(&t.address, &e.id, &e.label, &e.url, true));
            }
        }

        // Fast Epoch 2 finishes first (0 HTTP calls) -> evicts URL.
        state.complete_probe_batch(epoch2, std::slice::from_ref(&key), probed2);
        assert!(build_external_targets(&state.active_urls()).is_empty());

        // Late Epoch 1 arrives with stale responding=true -> MUST be ignored by epoch guard!
        let mut stale_probed1 = HashMap::new();
        stale_probed1.insert(
            key.clone(),
            vec![url(
                "vp/lane/web",
                "dev",
                "Vite",
                "http://127.0.0.1:5173",
                true,
            )],
        );
        state.complete_probe_batch(epoch1, std::slice::from_ref(&key), stale_probed1);
        assert!(
            build_external_targets(&state.active_urls()).is_empty(),
            "late stale epoch must not resurrect deleted URLs"
        );
    }

    #[test]
    fn disk_probe_state_retries_transient_failure_and_prunes_stopped_or_restarted_lanes() {
        let lane = LiveLaneTarget {
            repo_path: "/repos/vp".into(),
            address: "vp/lane/a".into(),
            lane_name: "a".into(),
        };
        let key = (lane.repo_path.clone(), lane.address.clone());

        let mut state = DiskProbeState::new();
        state.sync_live_lanes(vec![lane.clone()]);

        // Simulate transient load failure / dropped channel (`probed` map omits `key`).
        let (epoch1, _) = state.plan_probe_batch(false, None).expect("epoch 1");
        state.complete_probe_batch(epoch1, std::slice::from_ref(&key), HashMap::new());
        assert!(state.in_flight_epochs.is_empty());
        assert!(
            !state.probed_lanes.contains(&key),
            "failed load must not mark lane as probed"
        );

        // Next non-force check retries `lane` cleanly.
        let (epoch2, _) = state
            .plan_probe_batch(false, None)
            .expect("retry planned after transient failure");

        // Lane stops while epoch2 is in flight, then restarts -> gets epoch3 and ignores late epoch2.
        state.sync_live_lanes(Vec::new());
        assert!(state.active_urls().is_empty());
        state.sync_live_lanes(vec![lane]);
        let (epoch3, _) = state
            .plan_probe_batch(false, None)
            .expect("epoch 3 after restart");
        assert!(epoch3 > epoch2);

        let mut stale2 = HashMap::new();
        stale2.insert(
            key.clone(),
            vec![url(
                "vp/lane/a",
                "old",
                "Old",
                "http://127.0.0.1:9999",
                true,
            )],
        );
        state.complete_probe_batch(epoch2, std::slice::from_ref(&key), stale2);
        assert!(state.active_urls().is_empty());

        let mut fresh3 = HashMap::new();
        fresh3.insert(
            key.clone(),
            vec![url(
                "vp/lane/a",
                "new",
                "New",
                "http://127.0.0.1:3000",
                true,
            )],
        );
        state.complete_probe_batch(epoch3, std::slice::from_ref(&key), fresh3);
        assert_eq!(build_external_targets(&state.active_urls()).len(), 1);
    }
}
