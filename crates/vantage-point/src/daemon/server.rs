//! Daemon の Unison QUIC サーバー
//!
//! daemon の live channel（daemon-repo / events / wire / registry / device 等）を提供。
//! repo の自己登録を受け付け、process lifecycle / wire / event log を中継する。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;
use unison::network::quic::QuicServer;
use unison::network::{
    CertSource, MessageType, NetworkError, ProtocolServer, channel::UnisonChannel,
};

use super::protocol::{ChannelMessage, ProcessLifecycleEvent, ProcessSnapshot};
use crate::capability::{RepoPresenceState, RunningRepo};

/// repo control channel registry（key = `path_key`、 value = repo の live control channel）。
///
/// daemon server の repo-proxy / registry handler が populate し、 canvas/terminal_write の
/// reverse-routing に使う。 tmux decoupling PR1: Daemon-side の nudge loop（delivery_actor /
/// delegation reconcile）も同一 map を引いて `lane_nudge` を所有 repo に forward する（SSOT はここ）。
/// doc 44 P1 (fold-in): 旧 SP control channel registry (`path_key` → QUIC channel) の後継。
///
/// repo プロセスが消えたので「どう話すか」は QUIC channel ではなく **Daemon 内の
/// `Arc<RepoState>` を引くこと**になった。型名は呼び出し側の意味 (= repo へ話す口) を
/// 保つため据え置き、指す先だけを差し替えている。
pub(crate) type ControlChannels = Arc<crate::repo::repo_registry::RepoRuntimes>;

/// Daemon の共有状態
pub struct DaemonState {
    /// Daemon 起動時刻（RFC 3339）。`/api/health` の `started_at` に**そのまま**投影する値。
    ///
    /// 構築時に 1 度確定して以後不変。`Instant` から `Utc::now() - elapsed()` で再計算する形は
    /// 取らない — sleep をまたぐと wall clock とずれ、5s 周期の health から起動時刻が動いて
    /// 見える（doc 63 §7）。9-2 PR-1 で `Instant` を置換した（production の読み手は 0 で、
    /// test だけが `elapsed()` を見ていた）。
    pub started_at: String,
    /// 稼働中 Process 一覧（Registry チャネル経由で repo が自己登録）
    /// RepoManagerCapability と共有される
    pub running_repos: Option<Arc<RwLock<HashMap<String, RunningRepo>>>>,
    /// repo情報（RepoManagerCapability と共有、状態更新用）
    pub repos: Option<Arc<RwLock<HashMap<String, crate::capability::RepoInfo>>>>,
    /// Phase 1b: 各 Repo の Lane registry（RepoManagerCapability と共有）
    /// repo が register payload に lanes を載せて push、 disconnect で全 Lane drop。
    /// agent (Conversation on Claude CLI) が `GET /api/lanes` で resolve するための cache。
    #[allow(clippy::type_complexity)]
    pub lane_registry: Option<Arc<RwLock<HashMap<String, Vec<crate::repo::lane::LaneInfo>>>>>,
    /// L1 lifecycle (Phase C): repo の接続 presence（RepoManagerCapability と Arc 共有）。
    /// registry channel handler が register→Connected / unregister→Unregistered / 切断→Disconnected
    /// を書き、`/api/health` の `processes[]` が同一 Arc を読んで vp-app に expose する（doc 27 §3.2）。
    pub process_presence: Option<Arc<RwLock<HashMap<String, RepoPresenceState>>>>,
    /// VP-154 PR-2: Process lifecycle event broadcast bus (= "daemon-repo" channel の data plane)
    ///
    /// registry channel handler が repo register/unregister を受信したタイミングで `send` し、
    /// "daemon-repo" subscribe handler の broadcast::Receiver が pump して client に
    /// `send_event` で push する経路。 capacity 64 = repo 同時 register が短時間に集中しても
    /// drop しない buffer (= 既存 system_event_tx と同サイズ)。
    pub process_lifecycle_tx: tokio::sync::broadcast::Sender<ProcessLifecycleEvent>,
    /// L0 SP-portless (lanes slice): lane_registry が変化した repo の path_key を載せる
    /// broadcast bus。 registry channel handler が lane_registry を mutate した直後
    /// (register / lanes/add / lanes/remove / lanes/update) に `send(path_key)` し、
    /// per-repo "lanes" channel の subscriber がこれを購読して当該 repo の現 snapshot を
    /// vp-app に再 push する経路 (= repo "lanes" channel 直結の Daemon 集約版)。
    ///
    /// `process_lifecycle_tx` (process Add/Remove) と相補: あちらは repo の up/down、 こちらは
    /// repo 内 lane (Sub 等) の add/remove/update を realtime 配信する。 capacity 64 は
    /// 同上 (短時間に lane diff が集中しても drop しない buffer)。
    ///
    /// fold-in 後は **repo 側の `publish_lanes` が生産者**（doc 44 §11）なので、`run_daemon` が
    /// 先に channel を作って `RepoRuntimes` とここの両方へ配る。別々に作ると生産者ゼロで
    /// 永久沈黙する（`process_lifecycle_tx` を capability と共有しているのと同じ構図）。
    pub lane_change_tx: tokio::sync::broadcast::Sender<String>,
    /// L0 SP-portless (canvas slice): repo ごとの Canvas (Board) TopicRouter。
    ///
    /// 各 repo が "canvas-ingest" channel で board の RepoMessage を push し、 daemon は
    /// それを repo の TopicRouter に `route()` する。 vp-app 向け "canvas" channel はこの
    /// TopicRouter を `subscribe("repo/board/#")` して retained 初期配信 + live delta を
    /// 配る。 repo の "canvas" channel (`repo/unison_server.rs`) と **同じ TopicRouter 型を再利用**
    /// することで、 retained/delta/atomicity を daemon 側で再実装せず委譲する (lanes の lane_registry
    /// に相当する canvas 版の per-repo store)。 repo_path (path_key) → TopicRouter。
    /// 初出 repo は ingest / subscribe のどちらか早い方が get-or-create する。
    ///
    /// ライフサイクル: lane_registry と同じく **repo 切断では drop しない** (= retained canvas を
    /// repo restart 越しに保持 = 「前回の続き」)。 entry の回収は repo remove (namespace ごと撤去)
    /// のタイミングが正で、 現状は未実装の follow-up (control_channels が repo 切断で remove するのと
    /// 非対称なのは意図的: control_channels は live 接続 handle、 canvas_routers は durable state)。
    /// daemon は long-lived なので repo 数が大きく増える運用に入る前に repo-remove cleanup を
    /// 入れる (現 dogfooding 規模では bounded growth 実害なし)。
    ///
    /// `RepoRuntimes` と**同一の** map（boot 窓の根治）: repo 起動が先行 subscribe の placeholder
    /// router を養子縁組するため、別々に `new()` すると map が分裂して placeholder の購読者が
    /// 永遠に取り残される。
    #[allow(clippy::type_complexity)]
    pub canvas_routers: Arc<RwLock<HashMap<String, Arc<crate::repo::topic_router::TopicRouter>>>>,
    /// repo ごとの実行状態 registry（旧「repo control channel handle」の後継）。
    ///
    /// doc 44 P1 (fold-in) 以前: 各 repo が起動時に "control" channel で daemon に outbound 接続し、
    /// daemon はその `UnisonChannel` を path_key で保持していた。"repo-proxy" 経由で来た外部
    /// client (MCP/CLI) の process 操作は、この handle を**逆用**して当該 repo に forward していた
    /// (= Daemon→repo reverse-routing)。repo 切断で handle を除去 = reverse 不能、という寿命だった。
    ///
    /// fold-in 後: repo は daemon と同一プロセスの `Arc<RepoState>` なので、forward ではなく
    /// `RepoRuntimes::dispatch` → `dispatch_repo_method` の直呼びになる。「切断」という
    /// 状態が存在せず、map に居るか居ないかだけになった。
    ///
    /// `run_daemon` が hoist した `RepoRuntimes` と**同一 Arc**。Daemon-side の nudge loop
    /// （delivery actor / delegation reconcile）も同じ map を引いて `lane_nudge` を所有 repo に
    /// forward するので、別々に `new()` すると map が分裂して forward 不能になる。
    pub(crate) control_channels: ControlChannels,
    /// repos 操作の権威 (= CLI → Daemon 直接 Unison "daemon-control" channel の data plane)。
    ///
    /// HTTP `daemon/control_ops.rs` と同一の `RepoManagerCapability` 実体を Arc 共有し、
    /// add/remove/rename/set_enabled/reorder/list を Unison 経由でも受ける。
    /// control plane 一元化 (creo `mem_1CbmWjCGNi9z49s3r21TwQ`): repos は daemon 権威なので
    /// CLI は repo を経由せず daemon に直接 Unison RPC する (= repos.kdl 共有メモリの置換)。
    pub daemon_cap: Option<Arc<RwLock<crate::capability::RepoManagerCapability>>>,
    /// doc 24 §10 Phase 2: lane descriptor の durable 永続先 (daemon-canonical 化)。
    ///
    /// registry channel handler が repo push (register snapshot / lanes diff) を受けた時、
    /// in-memory `lane_registry` への反映と並行して db に永続する。 これにより repo disconnect /
    /// daemon 再起動を越えて descriptor が生き残る (§3.3 re-animate / §4.1 喪失ゼロ)。
    pub vpdb: Option<crate::db::SharedVpDb>,
    /// DeviceRegistry 🧲 EventBus の参照 — "daemon-device" Unison channel の data plane。
    ///
    /// `MachineCapabilities.devices` が Some (= feature = "midi" + DeviceRegistry 稼働) のときのみ注入される。
    /// daemon-device channel handler がこれを subscribe して `devices.*` event (device 接続/切断/
    /// 操作入力) を `DeviceEvent` に変換し、 vp-app に push する。
    pub devices_event_bus: Option<Arc<crate::capability::eventbus::EventBus>>,
    /// DeviceRegistry 🧲 registry 本体の参照 — "device" Unison channel (agent → daemon) の data plane。
    ///
    /// M2 / doc 26 §2: macOS menu bar agent (Swift `CoreMIDIWatcher`) が hot-plug を `ReportDevice`
    /// で報告する。`device` channel handler がこの handle 越しに `report_device_*` を呼び、registry
    /// 更新 + `devices.*` emit を行う (emit は daemon-device bridge 経由で vp-app に届く)。
    #[cfg(feature = "midi")]
    pub devices: Option<Arc<RwLock<crate::devices::DeviceRegistry>>>,
    /// L0 portless B-4 (wire-unison): daemon 中央 wire store の参照 — "wire" Unison channel の data plane。
    ///
    /// 旧 `daemon_wire::call` の HTTP relay 先 (`POST /api/wire/*`) を unison channel に移行 (doc 27 §62
    /// 「全通信 unison」)。run_daemon が `assemble` で plumb する（delivery actor / federation relay も
    /// **同一 Arc** を capture）。`wire` channel handler がこれを使って wire の send/recv/thread/unread/latest/ack を
    /// 中央 store に直結する。DB 接続失敗時は None (= 当該 method は error を返す)。
    pub wiremsg_store: Option<crate::capability::WiremsgStore>,
    /// wire long-poll (`wire_recv`) の起床通知器 — `wiremsg_store` と対で plumb される。
    pub wire_notifier: Option<crate::capability::WireNotifier>,
    /// command 着信時に delivery loop を即 wake する Notify — `wire/send` で category=command を検出して叩く。
    pub delivery_notify: Option<Arc<tokio::sync::Notify>>,
    /// 委譲 (delegation) の daemon 中央 store — "wire" channel の `delegation/*` method の data plane (doc 28 §6)。
    ///
    /// `daemon_wire::call("/api/delegation/*")` は wire と同じ transport を共有するため、unison 移行も同 channel に
    /// 相乗りする (path 分岐で dispatch)。run_daemon が `assemble` で plumb する（reconcile loop と同一 Arc）。
    /// (`DelegationStore` は pub(crate) なので本 field も crate 可視に揃える)
    pub(crate) delegation_store: Option<crate::capability::DelegationStore>,
    /// L2 (doc 27 §5-3): event log（agent の episodic memory）。always-on daemon が in-memory ring で
    /// 保持し、"events" channel の emit/query と auto-feed task（process lifecycle → event）が共有する。
    pub event_log: super::event_log::EventLog,
    /// ACTIONS の cache（doc 57）— `run_daemon` の 30s poller が温める実体と**同一 Arc**。
    ///
    /// 読み（30s poller）と書き（`daemon-control.actions/save`）が同じ実体を触るために plumb する。
    /// 別々に作ると「書いたのに `/api/health` に出ない」= 入口ごとに別の真実になる。
    pub creo_actions: crate::creo::client::CreoActionsCache,
    /// in-app update の capability — `MachineCapabilities.update` と**同一 Arc**。
    ///
    /// `/api/health` の `update_available` / `latest_version` と `/api/update/*` の供給元
    /// （9-2 PR-2a / PR-2c で handler をここへ載せ替えた）。
    pub update: Option<Arc<RwLock<crate::capability::UpdateCapability>>>,
    /// chronista-hub federation の接続状態（writer = `run_hub_federation`、reader = `/api/health` の `hub`）。
    pub hub_status: crate::daemon::hub_client::HubFederationStatus,
    /// hub registry の available nodes cache（writer = 定期 discover、reader = `/api/health` の `hub_nodes`）。
    pub hub_nodes: crate::daemon::hub_client::HubNodesCache,
    /// hub 接続の auth 状態（writer = `run_hub_federation`、reader = `/api/health` の `hub_auth`）。
    pub hub_auth: crate::daemon::hub_client::HubAuthStatus,
    /// daemon 全体の停止 signal。`POST /api/shutdown` が cancel し、poller / actor / federation が購読する。
    ///
    /// `run_daemon` が作った**その 1 本**を受け取る。handler 内で新設した token を cancel しても
    /// 誰も止まらない（9-2 PR-2b の完了条件はこの token が cancel されること、doc 63 §5）。
    pub shutdown_token: tokio_util::sync::CancellationToken,
    /// machine scope の actor registry（delivery actor 等の常駐 service を spawn する所有側）。
    ///
    /// handler の依存ではない。`run_daemon` が delivery actor を spawn するのと同じ実体。
    /// 最終的には段階 3 の task 所有側へ動かす（doc 63 §5.1）。
    pub actor_registry: Arc<RwLock<crate::capability::ActorRegistry>>,
    /// Editor Link hub（doc 86）— `/link` WS に繋いだ面（creo-ui site / vp-app webview）の registry と調停。
    ///
    /// writer = `repo/http/link.rs` の接続 task（hello / fields / values …）、reader = "link" channel
    /// （MCP editor_* の着地点）と `/api/health` の `services.link`。daemon に 1 つ、外部の結線は無い。
    pub(crate) link: Arc<crate::daemon::link::LinkHub>,
    /// engine usage meter（5 エンジンのサブスク usage、machine scope）— "daemon-usage" channel の data plane。
    ///
    /// writer = `UsageService::run`（周期 loop）/ 手動 refresh / 会話 host の受動通知
    /// （`usage::passive`）、reader = "daemon-usage" channel の購読者（vp-app）。`run_daemon` が作った
    /// **その 1 本**を受け取る（passive の install 先と同一 Arc）。test は何も起動しない `inert()`。
    pub usage: Arc<crate::usage::UsageService>,
}

impl Default for DaemonState {
    fn default() -> Self {
        let (process_lifecycle_tx, _) = tokio::sync::broadcast::channel(64);
        let (lane_change_tx, _) = tokio::sync::broadcast::channel(64);
        Self {
            started_at: chrono::Utc::now().to_rfc3339(),
            running_repos: None,
            repos: None,
            lane_registry: None,
            process_presence: None,
            process_lifecycle_tx,
            lane_change_tx,
            canvas_routers: Arc::new(RwLock::new(HashMap::new())),
            control_channels: Arc::new(crate::repo::repo_registry::RepoRuntimes::new()),
            daemon_cap: None,
            vpdb: None,
            devices_event_bus: None,
            #[cfg(feature = "midi")]
            devices: None,
            wiremsg_store: None,
            wire_notifier: None,
            delivery_notify: None,
            delegation_store: None,
            event_log: super::event_log::EventLog::new(),
            creo_actions: crate::creo::client::CreoActionsCache::new(),
            update: None,
            hub_status: crate::daemon::hub_client::HubFederationStatus::new(),
            hub_nodes: crate::daemon::hub_client::HubNodesCache::new(),
            hub_auth: crate::daemon::hub_client::HubAuthStatus::new(),
            shutdown_token: tokio_util::sync::CancellationToken::new(),
            actor_registry: Arc::new(RwLock::new(crate::capability::ActorRegistry::new())),
            link: Arc::new(crate::daemon::link::LinkHub::new()),
            usage: Arc::new(crate::usage::UsageService::inert()),
        }
    }
}

/// [`DaemonState::assemble`] の入力 — daemon の結線に要る部品を**全部必須**で渡す。
///
/// doc 63 §5.1「組み立て口を 1 つに」。旧 builder（`Default` + `with_*` 10 本）は「渡し忘れた
/// field が既定の別実体で静かに埋まる」経路だった — health が初期値を永遠に返す / 書いたのに
/// 戻る / 生産者ゼロで永久沈黙、はどれもこの形で起きうる（各 field の doc に理由として残っている）。
/// struct literal は field を 1 つ欠くと compile が落ちる。
///
/// 関連 handle は**既存の所有元から一括で**受け取る:
/// - `machine_capabilities` から `repo_manager` / `update` / `devices` を取り出す（別々の引数として再選択させない）
/// - repo の各 view（running / repos / lanes / presence）は `repo_manager` の `*_ref()` から取り出す（空 map で埋めない）
///
/// `process_lifecycle_tx` / `event_log` は daemon が所有する側なのでここでは受けず `assemble` が作る
/// （capability は組み立て後に `set_process_lifecycle_tx` で同じ Sender を受け取る）。
pub(crate) struct DaemonAssembly {
    pub machine_capabilities: Arc<crate::daemon::machine_capabilities::MachineCapabilities>,
    pub hub_status: crate::daemon::hub_client::HubFederationStatus,
    pub hub_nodes: crate::daemon::hub_client::HubNodesCache,
    pub hub_auth: crate::daemon::hub_client::HubAuthStatus,
    pub creo_actions: crate::creo::client::CreoActionsCache,
    pub shutdown_token: tokio_util::sync::CancellationToken,
    pub actor_registry: Arc<RwLock<crate::capability::ActorRegistry>>,
    /// 起動時刻（RFC 3339）。呼び手が 1 度だけ確定させて渡す（health はこの値をそのまま返す）。
    pub started_at: String,
    pub vpdb: Option<crate::db::SharedVpDb>,
    pub control_channels: ControlChannels,
    pub canvas_routers: crate::repo::topic_router::CanvasRouters,
    pub lane_change_tx: tokio::sync::broadcast::Sender<String>,
    pub wiremsg_store: Option<crate::capability::WiremsgStore>,
    pub wire_notifier: crate::capability::WireNotifier,
    pub delivery_notify: Arc<tokio::sync::Notify>,
    pub delegation_store: Option<crate::capability::DelegationStore>,
    /// engine usage meter の集約点（`run_daemon` が probe 付きで作り、周期 loop と passive に渡したもの）。
    pub usage: Arc<crate::usage::UsageService>,
}

impl DaemonState {
    /// 空の DaemonState（test 用。旧 `daemon/process.rs::run_daemon` は呼び手が無く 9-2 PR-3 で削除）。
    ///
    /// production の daemon は [`assemble`](Self::assemble) で組む — `new()` の後に field を
    /// 個別に埋める経路は 9-2 PR-1 で撤去した（別実体が静かに混ざる余地を残さないため）。
    pub fn new() -> Self {
        Self::default()
    }

    /// daemon の結線を **1 箇所で**済ませる（doc 63 §5.1）。
    ///
    /// 副作用なし — socket / device / poller は起動しない。だから test が実物の結線を
    /// そのまま通せる（`assemble_projects_the_given_instances`）。`Default` で穴を埋めない:
    /// [`DaemonAssembly`] の全 field が必須で、`Option` になるのは「DB 接続失敗で無い」もの
    /// （`vpdb` / `wiremsg_store` / `delegation_store`）だけ。
    pub(crate) async fn assemble(a: DaemonAssembly) -> Self {
        // repo の各 view は同じ RepoManagerCapability から取り出す（空 map で補わない）
        let (running_repos, repos, lane_registry, process_presence) = {
            let rm = a.machine_capabilities.repo_manager.read().await;
            (
                rm.running_processes_ref(),
                rm.repos_ref(),
                rm.lane_registry_ref(),
                rm.process_presence_ref(),
            )
        };
        // DeviceRegistry 🧲 は MachineCapabilities が host している実体をそのまま共有する
        // （event_bus は registry 内蔵 — 別に new() すると device event が vp-app に届かない）
        #[cfg(feature = "midi")]
        let (devices, devices_event_bus) = match a.machine_capabilities.devices.as_ref() {
            Some(d) => (Some(d.clone()), Some(d.read().await.event_bus().clone())),
            None => (None, None),
        };
        // ROTO surface（needs-you → LED、design 84 §LED）が lane の状態を読めるよう、lane_registry の
        // 購読 handle を渡す。SSOT は repo_manager のまま（devices は読むだけ）
        #[cfg(feature = "midi")]
        if let Some(d) = devices.as_ref() {
            d.write().await.set_lane_registry(lane_registry.clone());
        }
        #[cfg(not(feature = "midi"))]
        let devices_event_bus = None;
        // daemon が所有する側の bus（capability は組み立て後に同じ Sender を受け取る）
        let (process_lifecycle_tx, _) = tokio::sync::broadcast::channel(64);

        Self {
            started_at: a.started_at,
            running_repos: Some(running_repos),
            repos: Some(repos),
            lane_registry: Some(lane_registry),
            process_presence: Some(process_presence),
            process_lifecycle_tx,
            lane_change_tx: a.lane_change_tx,
            canvas_routers: a.canvas_routers,
            control_channels: a.control_channels,
            daemon_cap: Some(a.machine_capabilities.repo_manager.clone()),
            vpdb: a.vpdb,
            devices_event_bus,
            #[cfg(feature = "midi")]
            devices,
            wiremsg_store: a.wiremsg_store,
            wire_notifier: Some(a.wire_notifier),
            delivery_notify: Some(a.delivery_notify),
            delegation_store: a.delegation_store,
            event_log: super::event_log::EventLog::new(),
            creo_actions: a.creo_actions,
            update: Some(a.machine_capabilities.update.clone()),
            hub_status: a.hub_status,
            hub_nodes: a.hub_nodes,
            hub_auth: a.hub_auth,
            shutdown_token: a.shutdown_token,
            actor_registry: a.actor_registry,
            link: Arc::new(crate::daemon::link::LinkHub::new()),
            usage: a.usage,
        }
    }
}

/// test 用の daemon 役 `DaemonState`（棚卸し 9-2 PR-2a）。
///
/// production と同じ [`assemble`](DaemonState::assemble) を通す — fixture だけ別経路で組むと、
/// 結線の変更が test に映らない。router / health / shutdown の test が共有する
/// （旧 `build_test_daemon_app_state`（`RepoState` 版）は PR-2c で削除）。
///
/// - `update` は `Some(new_for_test())`（`new()` は `gh auth token` を subprocess で叩く）。
///   network に出る handler（check / apply）や restart を `Some` のまま叩かないこと
/// - devices（feature = "midi"）は registry を手で置く。`with_devices` は `attach_fleet_inputs`
///   が実機 MIDI を開けるので使わない
/// - DB 系（`vpdb` / `wiremsg_store` / `delegation_store`）は `None`
#[cfg(test)]
pub(crate) async fn build_test_daemon_state() -> Arc<DaemonState> {
    build_test_daemon_state_with_wire_store(None).await
}

/// [`build_test_daemon_state`] に中央 wire store だけを差し込む版。
///
/// `wire` channel の handler を store 込みで動かす test 用（`send_error_tests`）。
/// store は呼び手が kv-mem の `VpDb` の上に作って渡す。
#[cfg(test)]
pub(crate) async fn build_test_daemon_state_with_wire_store(
    wiremsg_store: Option<crate::capability::WiremsgStore>,
) -> Arc<DaemonState> {
    use crate::capability::{ActorRegistry, RepoManagerCapability, UpdateCapability};

    let repo_manager = Arc::new(RwLock::new(RepoManagerCapability::new()));
    let update = Arc::new(RwLock::new(UpdateCapability::new_for_test()));
    #[allow(unused_mut)]
    let mut machine_capabilities =
        crate::daemon::machine_capabilities::MachineCapabilities::new(repo_manager, update);
    #[cfg(feature = "midi")]
    {
        machine_capabilities.devices =
            Some(Arc::new(RwLock::new(crate::devices::DeviceRegistry::new(
                Arc::new(crate::capability::eventbus::EventBus::new()),
            ))));
    }
    let (lane_change_tx, _) = tokio::sync::broadcast::channel::<String>(64);
    Arc::new(
        DaemonState::assemble(DaemonAssembly {
            machine_capabilities: Arc::new(machine_capabilities),
            hub_status: crate::daemon::hub_client::HubFederationStatus::new(),
            hub_nodes: crate::daemon::hub_client::HubNodesCache::new(),
            hub_auth: crate::daemon::hub_client::HubAuthStatus::new(),
            creo_actions: crate::creo::client::CreoActionsCache::new(),
            shutdown_token: tokio_util::sync::CancellationToken::new(),
            actor_registry: Arc::new(RwLock::new(ActorRegistry::new())),
            started_at: chrono::Utc::now().to_rfc3339(),
            vpdb: None,
            control_channels: Arc::new(crate::repo::repo_registry::RepoRuntimes::new()),
            canvas_routers: Default::default(),
            lane_change_tx,
            wiremsg_store,
            wire_notifier: crate::capability::WireNotifier::new(),
            delivery_notify: Arc::new(tokio::sync::Notify::new()),
            delegation_store: None,
            // 本物の CLI を起動しない（spec の副作用ガード 6）
            usage: Arc::new(crate::usage::UsageService::inert()),
        })
        .await,
    )
}

/// `registry.list` の応答 body（稼働中 repo の snapshot）。
///
/// ## doc 45 — processes 一覧の唯一の面
///
/// 旧 HTTP `GET /api/daemon/processes` は段 4 で撤去し、稼働中 repo を配るのはここだけに
/// なった（vp-app は段 3、CLI は段 2 で移設済み）。map を JSON にする写し方は手書き object を
/// やめて `RunningRepo` の Serialize をそのまま使う —— field を足した時に写し漏れる、が
/// 構造的に起きない。振る舞いテスト: `registry_list_snapshot_carries_name_and_port`。
pub(crate) async fn registry_process_snapshot(
    running_repos: &Arc<RwLock<HashMap<String, RunningRepo>>>,
) -> Vec<serde_json::Value> {
    let procs = running_repos.read().await;
    procs
        .values()
        .map(|p| serde_json::to_value(p).unwrap_or_default())
        .collect()
}

// =========================================================================
// daemon control Channel ハンドラー（repos mutation: CLI → Daemon 直接 Unison）
// =========================================================================

/// "daemon-control" channel の method を `RepoManagerCapability` に dispatch する。
///
/// 戻り値は成功時 result JSON、失敗時は `Err(String)`。 caller は [`send_result`] で返す
/// （失敗は Error frame、doc 27 §3.4.7）。
///
/// ## doc 45 — control plane の唯一の入口
///
/// 段 1 で `daemon/control_ops.rs`（旧 HTTP）にしか無かった操作をここへ出し
/// （`repos/update` `repos/reload` `repos/sync` `repos/restart` `repos/pointview`
/// `lanes/create` `lanes/set_active`、および `lanes/list` の filter/sort）、段 2 で CLI・
/// 段 3 で vp-app を移設、**段 4 で HTTP route を撤去**した。repos CRUD / lifecycle / lanes を
/// 触れる面は現在ここだけで、HTTP に残るのは `/api/health` `/api/shutdown` の 2 本のみ（§2）。
///
/// route 層にしか無かった orchestration は `daemon::control_ops` の `pub(crate)` 関数に括り出して
/// ある（`apply_repo_update` / `collect_lanes` / `resolve_create_lane_args`）。段 1 で
/// 1 実装に畳んであったので、段 4 の撤去は handler の殻を剥がすだけで済んだ。
///
/// `pub(crate)` なのは同 crate のテストから直接叩くため（Unison 経路を実際に張らずに
/// dispatch の振る舞いを固定する）。
/// `handle_daemon_control` に渡す DeviceRegistry handle。
///
/// ⚠️ **cfg を呼び手へ漏らさないための alias**。`midi` feature 無しの build でも同じ arity で
/// 呼べるようにしてある（呼び手が `#[cfg]` で分岐すると、test helper まで二重化する）。
#[cfg(feature = "midi")]
pub(crate) type MidiDevices = Option<Arc<RwLock<crate::devices::DeviceRegistry>>>;
/// midi 無し build では中身を持たない（常に `None`）。
#[cfg(not(feature = "midi"))]
pub(crate) type MidiDevices = Option<()>;

/// `settings/get` / `settings/set` の応答（doc 59）。**未設定の key は field ごと省略**する。
///
/// `null` を載せずに省略するのは「未設定」と「明示的に空」を wire 上でも区別するため —
/// 呼び手（GUI の入力欄 / CLI の表示）は「書かれていない = 既定に従う」を素直に扱える。
fn user_settings_json(s: &crate::settings_file::SettingsFile) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if let Some(level) = &s.log_level {
        out.insert("log_level".into(), serde_json::json!(level));
    }
    if let Some(minutes) = s.idle_timeout_minutes {
        out.insert("idle_timeout_minutes".into(), serde_json::json!(minutes));
    }
    // doc 59 P4: 既定 agent × model は **組で**返す。片方だけ返すと受け手が
    // 「agent は codex なのに model は claude」を再構成できてしまう。
    if let Some(lane) = &s.default_lane {
        if let Some(agent) = &lane.agent {
            out.insert("default_agent".into(), serde_json::json!(agent));
        }
        if let Some(model) = &lane.model {
            out.insert("default_model".into(), serde_json::json!(model));
        }
    }
    // ⚠️ **能力の判定は daemon 側でやって結果だけ返す**。vp-app は engine の能力表明
    // （`EngineKind::takes_model_intent`）を知らない（重量 dep を持ち込まない方針で
    // vantage-point crate に依存していない）ので、client 側に一覧を複製すると
    // engine が model を受けるようになった時に片方だけ古くなる。
    let effective_agent = s
        .default_lane
        .clone()
        .unwrap_or_default()
        .agent_effective()
        .to_string();
    out.insert(
        "default_agent_takes_model".into(),
        serde_json::json!(crate::settings_file::agent_accepts_model(&effective_agent)),
    );
    serde_json::Value::Object(out)
}

/// `settings/set` の更新を純粋に適用する（テスト時は `~/.config/vp/settings.kdl` に依存しない）。
///
/// 途中で検証エラーになった場合は元の `settings` を一切変更しない。
fn apply_settings_set(
    settings: &mut crate::settings_file::SettingsFile,
    payload: &serde_json::Value,
) -> Result<(), String> {
    let mut next = settings.clone();
    if let Some(raw) = payload.get("log_level").filter(|v| !v.is_null()) {
        let v = raw
            .as_str()
            .ok_or_else(|| format!("log_level が不正です: {raw}（文字列で指定してください）"))?
            .trim();
        if v.is_empty() {
            // 空文字 = 未設定に戻す（消し方を別 method にしない）。
            next.log_level = None;
        } else {
            // 綴り違いは**エラーで返す**。黙って捨てると「設定したのに効かない」に
            // なり、user は file を見ても自分の値が入っていて原因に辿り着けない。
            let candidate = crate::settings_file::SettingsFile {
                log_level: Some(v.to_string()),
                ..Default::default()
            };
            if candidate.log_level_valid().is_none() {
                return Err(format!(
                    "log_level が不正です: {v:?}（trace|debug|info|warn|error）"
                ));
            }
            next.log_level = Some(v.to_ascii_lowercase());
        }
    }
    if let Some(raw) = payload.get("idle_timeout_minutes") {
        // 空文字 / null = 未設定に戻す（log_level と同じ消し方に揃える）。
        if raw.is_null() || raw.as_str().is_some_and(|s| s.trim().is_empty()) {
            next.idle_timeout_minutes = None;
        } else {
            // ⚠️ 0 はエラー。「無効化」の意味を持たせないため（1 つの値に時間と
            // 有効/無効の 2 性質を兼ねさせない — 後から意味を思い出す必要が出る）。
            let minutes = raw
                .as_u64()
                .filter(|m| *m > 0)
                .ok_or_else(|| format!("idle_timeout_minutes が不正です: {raw}（1 以上の整数）"))?;
            next.idle_timeout_minutes = Some(minutes);
        }
    }
    // doc 59 P4: 既定 agent × model。**agent を先に確定してから model を検証する** —
    // 順序が逆だと「codex / grok に claude の model」を弾けない。
    let mut lane = next.default_lane.clone().unwrap_or_default();
    let prev_effective_agent = lane.agent_effective().to_string();
    let mut agent_updated = false;
    let mut cleared_agent = false;
    if let Some(raw) = payload.get("default_agent").filter(|v| !v.is_null()) {
        let v = raw
            .as_str()
            .ok_or_else(|| format!("default_agent が不正です: {raw}（文字列で指定してください）"))?
            .trim();
        agent_updated = true;
        if v.is_empty() {
            lane.agent = None;
            cleared_agent = true;
        } else if crate::settings_file::SELECTABLE_AGENTS.contains(&v) {
            lane.agent = Some(v.to_string());
        } else {
            return Err(format!(
                "default_agent が不正です: {v:?}（{}）",
                crate::settings_file::SELECTABLE_AGENTS.join(" | ")
            ));
        }
    }
    if let Some(raw) = payload.get("default_model").filter(|v| !v.is_null()) {
        let v = raw
            .as_str()
            .ok_or_else(|| format!("default_model が不正です: {raw}（文字列で指定してください）"))?
            .trim();
        if v.is_empty() {
            lane.model = None;
        } else {
            // ⚠️ **その agent が model を受け付けるか**を先に見る。受け付けないなら
            // 保存しても無視されるだけなので、黙って書かずエラーで返す
            // （「設定したのに効かない」を作らない）。
            let agent = lane.agent_effective().to_string();
            if !crate::settings_file::agent_accepts_model(&agent) {
                return Err(format!(
                    "{agent} は VP から model を指定できません（model は {agent} 側で選択します）"
                ));
            }
            if !crate::lane::engine_model::is_valid_model(v) {
                return Err(format!("default_model の形式が不正です: {v:?}"));
            }
            lane.model = Some(v.to_string());
        }
    } else if agent_updated && (cleared_agent || lane.agent_effective() != prev_effective_agent) {
        // クロスハーネス汚染防止: `default_model` を明示せずに実効 agent を変更した場合
        // （または `default_agent` を空文字で未設定に戻した場合）、旧 agent の model が残ると
        // `claude` の `opus` が `agy` の `AgySettings { model: Some("opus") }` に漏れるためクリアする。
        lane.model = None;
    }
    next.default_lane = (lane != crate::settings_file::DefaultLane::default()).then_some(lane);
    *settings = next;
    Ok(())
}

pub(crate) async fn handle_daemon_control(
    daemon_cap: &Arc<RwLock<crate::capability::RepoManagerCapability>>,
    creo_actions: &crate::creo::client::CreoActionsCache,
    machine_devices: &MidiDevices,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    // Moody Blues PR-D review #2: read guard を arm ごとに取り直し、 mutation の await 完了後に
    // 即解放する (= 複数 Unison/HTTP リクエストが outer read guard を長時間共有しない)。
    // 内部 mutation は RepoManagerCapability の Arc<RwLock> field で直列化される。
    match method {
        "repos/list" => {
            let list = daemon_cap.read().await.list_repos().await;
            serde_json::to_value(&list).map_err(|e| e.to_string())
        }
        "repos/add" => {
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let info = daemon_cap
                .read()
                .await
                .add_repo(name, path)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(&info).map_err(|e| e.to_string())
        }
        "repos/remove" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            daemon_cap
                .read()
                .await
                .remove_repo(path)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "removed", "path": path}))
        }
        "repos/rename" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            daemon_cap
                .read()
                .await
                .rename_repo(path, name)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "renamed", "path": path, "name": name}))
        }
        "repos/set_enabled" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let enabled = payload["enabled"]
                .as_bool()
                .ok_or_else(|| "enabled is required".to_string())?;
            daemon_cap
                .read()
                .await
                .set_repo_enabled(path, enabled)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "ok", "path": path, "enabled": enabled}))
        }
        // doc 45 段 1: HTTP `POST /api/daemon/repos/update` の Unison 版。
        // rename と set_enabled をまとめて適用する部分更新（vp-app の編集 dialog が使う形）。
        // 個別の `repos/rename` / `repos/set_enabled` と実体は同じで、こちらは
        // 「1 往復で両方直す」ための合成入口（HTTP と同じ `apply_repo_update` を共有）。
        "repos/update" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let name = payload["name"].as_str();
            let enabled = payload["enabled"].as_bool();
            let cap = daemon_cap.read().await;
            crate::daemon::control_ops::apply_repo_update(&cap, path, name, enabled).await?;
            Ok(serde_json::json!({"status": "updated", "path": path}))
        }
        // doc 45 段 1: HTTP `POST /api/daemon/repos/sync` の Unison 版。
        // repos.kdl / db から ghost repo（dir が実在しない登録）を除去する。
        // `vp sync` / `vp app start` が叩く（daemon 不在時は CLI 側が kdl 直操作に落ちる）。
        "repos/sync" => {
            let outcome = daemon_cap
                .read()
                .await
                .sync_repos()
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({ "removed": outcome.removed }))
        }
        // doc 45 段 1: HTTP `POST /api/daemon/repos/reload` の Unison 版。
        // repos.kdl を読み直して in-memory repos に反映する（VP-189）。
        // CLI が repos.kdl を書き換えた後に稼働 daemon の乖離を解消する best-effort 通知。
        "repos/reload" => {
            daemon_cap.read().await.reload_config().await;
            Ok(serde_json::json!({"status": "reloaded"}))
        }
        "repos/reorder" => {
            let paths: Vec<String> = serde_json::from_value(payload["paths"].clone())
                .map_err(|e| format!("paths is required (string array): {}", e))?;
            daemon_cap
                .read()
                .await
                .reorder_repos(&paths)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "reordered", "count": paths.len()}))
        }
        // doc 44 P1 (fold-in): 単一 repo の lifecycle 制御。旧 `vp sp start/stop` の後継で、
        // 名詞を「repo（プロセス）」から「repo」へ移した（D2: repo はプロセスではなく
        // daemon が抱える map のエントリ）。旧 `vp sp start` は repo を daemon の外で
        // 二重に走らせる口だったが、本 RPC は Daemon 内の registry を操作するため
        // 二重起動が原理的に表現できない（既に居れば `start` は no-op になる）。
        "repos/start" => {
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            let proc = daemon_cap
                .read()
                .await
                .start_process(name)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({
                "status": "started",
                "name": proc.repo_name,
                "path": proc.repo_path.to_string_lossy(),
            }))
        }
        "repos/stop" => {
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            daemon_cap
                .read()
                .await
                .stop_process(name)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "stopped", "name": name}))
        }
        // doc 45 段 1: HTTP `POST /api/daemon/processes/{name}/restart` の Unison 版。
        // stop + start を daemon 側で atomically に繋ぐ（MCP の `restart` tool が唯一の消費者）。
        //
        // 内部に grace sleep + 起動確認が入るので、HTTP handler と同じく **read guard を
        // 保持したまま await しない**（capability を clone してから解放する）。ここを guard 越しに
        // すると restart 中の数秒、他の daemon-control / HTTP リクエストが全部待たされる。
        "repos/restart" => {
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            let cap = {
                let guard = daemon_cap.read().await;
                guard.clone()
            };
            let proc = cap.restart_process(name).await.map_err(|e| e.to_string())?;
            serde_json::to_value(&proc).map_err(|e| e.to_string())
        }
        // doc 45 段 1: HTTP `POST /api/daemon/processes/{name}/pointview` の Unison 版。
        // repo の PointView を開く（未起動なら内部で start_process する）。
        // restart と同じ理由で capability を clone してから await する。
        "repos/pointview" => {
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            let cap = {
                let guard = daemon_cap.read().await;
                guard.clone()
            };
            cap.open_pointview(name).await.map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "opened", "name": name}))
        }
        // 全 repo 横断の lane 一覧（read-only）。
        //
        // 従来この面は HTTP `GET /api/daemon/lanes` にしか無く、CLI は Unison で繋いだ後に
        // わざわざ HTTP を叩く必要があった。control plane は Unison に寄せる方針（KDL schema +
        // drift テスト + MCP tool 合成が付いてくる）なので、read 面をここに置く。
        // repo 単位の詳細は repo-proxy の `lanes_list` が持つ。
        //
        // doc 45 段 1: HTTP 版の query filter (repo / lane / agent) と表示順を取り込んだ。
        // ここが素の flatten のままだと、CLI を Unison に移した瞬間に一覧の並びが静かに変わる。
        // filter/sort は `daemon::control_ops::collect_lanes` を HTTP と共有する。
        "lanes/list" => {
            let query: crate::daemon::control_ops::LanesQuery =
                serde_json::from_value(payload).unwrap_or_default();
            let cap = daemon_cap.read().await;
            let lanes = crate::daemon::control_ops::collect_lanes(&cap, &query).await;
            Ok(serde_json::json!({ "count": lanes.len(), "lanes": lanes }))
        }
        // doc 45 段 1: HTTP `POST /api/daemon/lanes` の Unison 版（doc 24 §10 Phase 2 B-create）。
        // doc 44 §9.4: 実体は repo runtime の lane 作成 core（`create_sub_orchestrated`）
        // 1 本で、`create_lane` はそこへの adapter。ここに残るのは「省略時 default の導出」だけ
        // （data/calc は route の責務 = `resolve_create_lane_args` を CLI/GUI と共有）。
        "lanes/create" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            let (branch, agent) = crate::daemon::control_ops::resolve_create_lane_args(
                name,
                payload["branch"].as_str(),
                payload["agent"].as_str(),
            );
            let info = daemon_cap
                .read()
                .await
                .create_lane(path, name, &branch, &agent)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(&info).map_err(|e| e.to_string())
        }
        // doc 45 段 1: HTTP `POST /api/daemon/lanes/active` の Unison 版。
        // repo の active lane (presence、Model Q) を daemon-canonical に設定する。
        "lanes/set_active" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let address = payload["address"]
                .as_str()
                .ok_or_else(|| "address is required".to_string())?;
            daemon_cap
                .read()
                .await
                .set_active_lane(path, address)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "active_lane set", "path": path, "address": address}))
        }
        // doc 44 §7.5: Repo Host の帳簿（見送りの記録）を CLI から触る 3 面。
        //
        // 帳簿は db/machine にあり surrealkv の OS 排他ロックで daemon が専有するので、
        // `vp lane cleanup` / `vp lane history` は直接読み書きできない（§8.4 と同じ理由）。
        //
        // ⚠️ **名前 → id の解決はここでしない**。CLI が観測と一緒に `lane_id` を送る。
        // 見送りの対象には「daemon が一度も見たことのない lane」（disk にだけ在る worktree）が
        // 含まれ、daemon の registry から引くとそれらが黙って記録から落ちるため — 落ちるのは
        // まさに放置されて溜まった lane なので、追いたいものだけが追えなくなる。
        // id の SSOT は lane_ids state file で、両プロセスが同じ derivation で引く。
        "host/farewell_observe" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let observations: Vec<crate::host::ledger::FarewellObservation> =
                serde_json::from_value(payload["observations"].clone())
                    .map_err(|e| format!("observations が不正: {e}"))?;
            let db = daemon_cap.read().await.vpdb().cloned();
            let now = chrono::Utc::now().to_rfc3339();
            let pending = crate::host::ledger::record_farewell_observations(
                db.as_ref(),
                path,
                &observations,
                &now,
            )
            .await;
            Ok(serde_json::json!({ "pending": pending }))
        }
        "host/farewell_reclaimed" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let lanes: Vec<crate::host::ledger::FarewellObservation> =
                serde_json::from_value(payload["lanes"].clone())
                    .map_err(|e| format!("lanes が不正: {e}"))?;
            let db = daemon_cap.read().await.vpdb().cloned();
            let now = chrono::Utc::now().to_rfc3339();
            let recorded =
                crate::host::ledger::record_farewell_reclaimed(db.as_ref(), path, &lanes, &now)
                    .await;
            Ok(serde_json::json!({ "recorded": recorded }))
        }
        // user の「好み」設定（doc 59）。環境（config.kdl）ではなく settings.kdl の担当で、
        // キーは重複しない。read は file を都度引く — daemon が唯一の書き手なので、
        // memory に cache を持って「書いたのに古い値が返る」窓を作る必要がない。
        // doc 82: lane の repo の open PR 一覧（R sidebar の中央の節）。read-only。
        //
        // 裏は当面 `gh pr list`（「許容 ≠ 依存」— 不在は `available:false`、失敗は `error`
        // で返し、どちらも Err にしない = GUI は失敗を表示の一形態として扱える）。
        // 引数は lane の cwd（path）— repo-proxy を経ずに済む read で、`host/farewell_log` と同じ流儀。
        "lane/prs" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let prs = crate::lane::prs::list_open_prs(std::path::Path::new(path)).await;
            serde_json::to_value(&prs).map_err(|e| e.to_string())
        }
        "settings/get" => Ok(user_settings_json(
            &crate::settings_file::SettingsFile::load(),
        )),
        // ⚠️ **書き手はここだけ**（GUI / CLI はこの RPC に頼む）。同時書き込みで壊れる余地を
        // 構造的に消すのが目的で、file 自体は人が手で編集してもよい。
        "settings/set" => {
            let mut settings = crate::settings_file::SettingsFile::load();
            apply_settings_set(&mut settings, &payload)?;
            settings.save().map_err(|e| e.to_string())?;
            // 書き込み後の確定値を返す = 呼び手は楽観更新をしなくてよい。
            Ok(user_settings_json(&settings))
        }
        "host/farewell_log" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let limit = payload["limit"].as_u64().unwrap_or(0) as usize;
            let db = daemon_cap.read().await.vpdb().cloned();
            let entries = crate::host::ledger::farewell_history(db.as_ref(), path, limit).await;
            Ok(serde_json::json!({ "entries": entries }))
        }
        // chronista-hub federation: hub registry に居る daemon 一覧を取得する。
        // SSOT 原則により hub と話すのは daemon のみ。CLI / プログラム経路はこの RPC を叩く
        // (= 直接 hub に接続しない)。hub addr（env > config.kdl）未設定なら federation 無効を返す。
        "hub/discover" => {
            let Some(addr) = crate::daemon::hub_client::hub_addr() else {
                return Err(format!(
                    "hub addr 未設定（env {} / config.kdl hub-addr）— hub federation 無効",
                    crate::daemon::hub_client::HUB_ADDR_ENV
                ));
            };
            let client = crate::daemon::hub_client::HubClient::connect(&addr, 3)
                .await
                .map_err(|e| e.to_string())?;
            let nodes = client.discover().await.map_err(|e| e.to_string())?;
            // channel 慣習 (registry.list={processes} / events.query={events}) に合わせ
            // object で包む。unison-mcp synthesized tool の returns 記述 (vp-daemon.kdl) と一致。
            Ok(serde_json::json!({ "nodes": nodes }))
        }
        // hub federation の即時再接続要求 (vp-app の auth:login/logout 後の credential 反映)。
        // 常駐ループ ([`run_hub_federation`]) へ Notify を積むだけの fire-and-forget — 次の
        // connect で `~/.vp/credentials.json` が読み直され、新しい auth 状態が `/api/health` の
        // `hub_auth` に現れる。hub 未設定 (常駐ループ不在) でも成功を返す (permit が積まれるだけ)。
        "hub/reconnect" => {
            crate::daemon::hub_client::request_hub_reconnect();
            Ok(serde_json::json!({ "ok": true }))
        }
        // 艦隊スイッチ（MIDI hold switch）— VP が機材を握るか、他アプリへ譲るか。
        //
        // CoreMIDI の物理 port は単一 owner なので、daemon が握っている間は ladyland 等が
        // 同じ機材を開けない。`enabled` 省略 = 現状の読み取りだけ（status）。
        //
        // ⚠️ registry（device 一覧）は OFF でも保つ。**握らなくなるだけで、見えなくならない**。
        "devices/midi-use" => {
            #[cfg(feature = "midi")]
            {
                let devices = machine_devices
                    .as_ref()
                    .ok_or("MIDI registry unavailable")?;
                if let Some(request) = payload.get("set") {
                    let request: lnx_client::SetEnabled =
                        serde_json::from_value(request.clone()).map_err(|e| e.to_string())?;
                    crate::midi_use::set_device(devices, request)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(devices.read().await.midi_service_status())
            }
            #[cfg(not(feature = "midi"))]
            {
                Err("MIDI feature is unavailable".into())
            }
        }
        // KORG nanoKONTROL2 の LNX 経由 SysEx 操作（status 読み出し / LED Mode 書き換え）。
        // 物理 CoreMIDI ポートは開かず、daemon が lease している Lnx/vp/... 仮想ポート経由のみで対話する。
        "devices/midi-nanokontrol" => {
            #[cfg(feature = "midi")]
            {
                let devices = machine_devices
                    .as_ref()
                    .ok_or("MIDI registry unavailable")?;
                crate::devices::run_nanokontrol_sysex(devices, &payload)
                    .await
                    .map_err(|e| e.to_string())
            }
            #[cfg(not(feature = "midi"))]
            {
                let _ = payload;
                Err("MIDI feature is unavailable".into())
            }
        }
        "devices/midi" => {
            #[cfg(feature = "midi")]
            {
                let Some(devices) = machine_devices.as_ref() else {
                    return Err("devices/midi: DeviceRegistry 不在（daemon mode のみ）".to_string());
                };
                if let Some(enabled) = payload.get("enabled").and_then(|v| v.as_bool()) {
                    devices.write().await.set_midi_enabled(enabled).await;
                }
                let reg = devices.read().await;
                Ok(serde_json::json!({
                    "enabled": reg.midi_enabled(),
                    "devices": reg.device_count().await,
                }))
            }
            #[cfg(not(feature = "midi"))]
            {
                let _ = payload;
                // midi 抜きの build は最初から握っていない = 常に「譲っている」と等価。
                Ok(serde_json::json!({ "enabled": false, "devices": 0, "feature": false }))
            }
        }
        // Startup, poll, and manual reload share the same cache refresh boundary.
        "actions/refresh" => {
            creo_actions.refresh().await.map_err(|e| e.to_string())?;
            let snapshot = creo_actions.get();
            if snapshot.scope.is_empty() {
                return Err("Creo にログインしてください".into());
            }
            if !snapshot.error.is_empty() {
                return Err(snapshot.error);
            }
            Ok(serde_json::json!({"ok":true}))
        }
        // ACTIONS の永続化（doc 57 Phase 4）。sidebar の編集を creo-memories へ書く。
        //
        // **書き手が cache の持ち主である**ことが要点 — vp-app が creo を直に叩くと、daemon の
        // cache が最大 30s 古いまま push を続けて「書いたのに戻る」が起きる。ここで書けば
        // write-through で cache も同時に進む。
        //
        // ⚠️ `removed` に**明示された id だけ**が消える。`items` の不在からは決して削除しない
        // （webview の一覧は push 到着前に短く見えることがあり、推論すると全消しになる）。
        "actions/save" => {
            let write: crate::creo::client::ActionsWrite = serde_json::from_value(payload)
                .map_err(|e| format!("actions/save の payload: {e}"))?;
            let saved = creo_actions.save(&write).await.map_err(|e| e.to_string())?;
            // `saved: false` = creo 未ログイン。error ではない（sidebar は local のまま動く）。
            Ok(serde_json::json!({ "ok": true, "saved": saved }))
        }
        // F1b heartbeat: surface (vp-app) の共有 connection liveness probe。 client→server の
        // 一方向で、 server は応答するだけ (世界状態に触れない no-op)。 vp-app の
        // `spawn_daemon_conn_manager` が 15s ごとに送り、 応答が来なければ connection 死と判断して
        // 再接続する (passive subscriber だけだと dead 検知が QUIC idle timeout 60s 任せになる対策)。
        "ping" => Ok(serde_json::json!({ "pong": true })),
        other => Err(format!("不明なメソッド: daemon-control.{}", other)),
    }
}

// =========================================================================
// チャネルレスポンス送信ヘルパー
// =========================================================================

/// handler の結果を client に返す。成功は Response、失敗は Error frame（[`send_refusal`]）。
///
/// daemon の channel handler は、失敗をすべてここ（か [`send_refusal`]）で返す。失敗を成功の
/// frame に `{"error": …}` で詰める旧形式は使わない — 受け取る側は成功の形として decode しようと
/// して理由を取りこぼす（doc 27 §3.4.7）。
pub(crate) async fn send_result(
    channel: &UnisonChannel,
    request_id: u64,
    method: &str,
    result: Result<serde_json::Value, String>,
) -> Result<(), NetworkError> {
    match result {
        Ok(value) => channel.send_response(request_id, method, &value).await,
        Err(reason) => send_refusal(channel, request_id, method, &reason).await,
    }
}

/// request を理由付きで断る（`UnisonChannel::send_error`）。
///
/// payload は `{"error": 理由}`。旧形式の成功の frame と同じ JSON で、unison 自身の Error
/// （`channel-not-found`、受信 loop が合成する `connection closed`）と同じく `error` key を持つ。client の
/// `request()` は `NetworkError::Protocol("Request error: {\"error\":…}")` で理由を受ける。
pub(crate) async fn send_refusal(
    channel: &UnisonChannel,
    request_id: u64,
    method: &str,
    reason: &str,
) -> Result<(), NetworkError> {
    channel
        .send_error(request_id, method, &serde_json::json!({ "error": reason }))
        .await
}

/// device.report_device: agent (Swift menu bar) からの CoreMIDI hot-plug 報告を DeviceRegistry registry に反映する。
///
/// doc 26 §2 `ReportDevice` request。`state` = "connected" | "disconnected" で分岐し、
/// `DeviceRegistry::report_device_*` が registry 更新 + `devices.*` emit を行う (emit は既存 daemon-device
/// bridge 経由で vp-app に届く)。
#[cfg(feature = "midi")]
async fn handle_device_report(
    devices: &Arc<RwLock<crate::devices::DeviceRegistry>>,
    id: u64,
    payload: serde_json::Value,
) -> ChannelMessage {
    let req: super::protocol::ReportDeviceRequest = match serde_json::from_value(payload) {
        Ok(r) => r,
        Err(e) => return ChannelMessage::err(id, format!("Invalid payload: {}", e)),
    };

    let b = devices.read().await;
    match req.state.as_str() {
        "connected" => {
            b.report_device_connected(&req.port_name, req.has_input, req.has_output)
                .await;
        }
        "disconnected" => {
            b.report_device_disconnected(&req.port_name).await;
        }
        other => return ChannelMessage::err(id, format!("不明な device state: {}", other)),
    }

    ChannelMessage::ok(id, serde_json::json!({ "ok": true }))
}

/// ChannelMessage を UnisonChannel 経由で送信する（device channel）。
///
/// `ChannelMessage::Response` は Response、`ChannelMessage::Error` は Error frame（[`send_refusal`]）。
async fn send_channel_response(
    channel: &UnisonChannel,
    method: &str,
    response: ChannelMessage,
) -> Result<(), NetworkError> {
    match response {
        ChannelMessage::Response { id, payload } => {
            channel.send_response(id, method, &payload).await
        }
        ChannelMessage::Error { id, message } => send_refusal(channel, id, method, &message).await,
        // Event やその他の型はそのまま送信
        _ => Ok(()),
    }
}

/// `list_all_lanes` の cross-project join を純粋化した共有関数。
///
/// `running_repos`（port/name の SSOT）と `lane_registry` を repo ごとに join し、
/// `daemon_cap` の repo_order で安定ソートした repos 配列（`Vec<serde_json::Value>`）を返す。
/// "daemon-repo" channel の `list_all_lanes` handler と、DeviceRegistry 常駐 ROTO loop の
/// `InProcessLaneSource`（in-process 直読み）が **同一ロジックを共有**することで、
/// CLI（QUIC 経由）と daemon（直読み）で lane 並びが完全一致する（doc 23 の重複回避）。
///
/// ロック順序: running_repos → lane_registry（register と同順、deadlock 回避）。
#[allow(clippy::type_complexity)]
pub(crate) async fn build_node_lanes(
    running_repos: &Arc<RwLock<HashMap<String, RunningRepo>>>,
    lane_registry: &Option<Arc<RwLock<HashMap<String, Vec<crate::repo::lane::LaneInfo>>>>>,
    daemon_cap: &Option<Arc<RwLock<crate::capability::RepoManagerCapability>>>,
) -> Vec<serde_json::Value> {
    // 並び順は sidebar と一致させる（= repo_order）。物理 controller は位置 = 意味なので、
    // track button N の位置が sidebar の N 番目と対応する必要がある。
    let order: Vec<String> = match daemon_cap {
        Some(w) => w
            .read()
            .await
            .list_repos()
            .await
            .into_iter()
            .map(|p| p.name)
            .collect(),
        None => Vec::new(),
    };
    // ロック順序統一: running_repos → lane_registry（register と同順）。
    let mut entries: Vec<(usize, serde_json::Value)> = Vec::new();
    {
        let procs = running_repos.read().await;
        let lanes_map = match lane_registry {
            Some(lr) => Some(lr.read().await),
            None => None,
        };
        for (key, p) in procs.iter() {
            let lanes = lanes_map
                .as_ref()
                .and_then(|m| m.get(key))
                .cloned()
                .unwrap_or_default();
            // repo_order 内の位置。未登録は末尾（usize::MAX）。
            let idx = order
                .iter()
                .position(|n| n == &p.repo_name)
                .unwrap_or(usize::MAX);
            entries.push((
                idx,
                serde_json::json!({
                    "repo_name": p.repo_name,
                    "repo_path": p.repo_path.to_string_lossy(),
                    "port": p.port,
                    "lanes": lanes,
                }),
            ));
        }
    }
    // repo_order 順に整列（= sidebar 順）。同 idx は安定ソートで維持。
    entries.sort_by_key(|(idx, _)| *idx);
    entries.into_iter().map(|(_, v)| v).collect()
}

/// L0 SP-portless (lanes slice): per-repo "lanes" channel に現 lane snapshot を 1 回 push する。
///
/// `lane_registry[path_key]` の現値を `RepoMessage::LanesSnapshot` に包み、 repo "lanes" channel と
/// **同一の event 形** (`method="snapshot"`、 payload = `{"type":"lanes_snapshot","lanes":[...]}`) で
/// 送る。 これにより vp-app の consumer (`run_lanes_session`) は接続先が repo→daemon に変わっても無改造。
/// 登録が無い repo は空 Vec を送る (repo 未登録/lane 無しを「空」として正しく表現)。
///
/// FSM 投影 (2026-07-11): 送信直前に sub LaneInfo へ `flow_state` を enrich する
/// ([`enrich_lanes_flow_state`])。 送信時 derive であり `lane_registry` / db には書き戻さない。
#[allow(clippy::type_complexity)]
async fn send_lanes_snapshot(
    channel: &UnisonChannel,
    lane_registry: &Arc<RwLock<HashMap<String, Vec<crate::repo::lane::LaneInfo>>>>,
    path_key: &str,
    wiremsg_store: &Option<crate::capability::WiremsgStore>,
    running_repos: &Option<Arc<RwLock<HashMap<String, RunningRepo>>>>,
    vpdb: &Option<crate::db::SharedVpDb>,
) -> Result<(), NetworkError> {
    let mut lanes = lane_registry
        .read()
        .await
        .get(path_key)
        .cloned()
        .unwrap_or_default();
    if let Some(store) = wiremsg_store {
        // wire address の `<repo>` は registry 登録名 (= repo の config 登録名) が SSOT
        // (`resolve::repo_name_from_path` と同値)。 repo 未接続の窓は lane address の
        // repo (basename 由来) で代用する (両者は通常一致)。
        let repo_name = match running_repos {
            Some(rp) => rp.read().await.get(path_key).map(|p| p.repo_name.clone()),
            None => None,
        }
        .or_else(|| lanes.first().map(|l| l.address.repo.clone()));
        if let Some(repo_name) = repo_name {
            enrich_lanes_flow_state(&mut lanes, store, &repo_name).await;
        }
    }
    // doc 44 D4: 開発起点を帳簿から解決して添える。repo runtime 側の publish
    // (`process::server::publish_lanes`) と**同じ解決**を通す — 片方だけだと受け手が
    // 接続経路によって起点の有無で flicker する。
    let origin = crate::host::ledger::origin_name_for_lanes(vpdb.as_ref(), path_key, &lanes).await;
    let snapshot = crate::protocol::RepoMessage::LanesSnapshot {
        lanes,
        origin: Some(origin),
    };
    let json = serde_json::to_value(&snapshot).unwrap_or_default();
    channel.send_event("snapshot", &json).await
}

/// FSM 投影 (2026-07-11): sub LaneInfo へ dev-flow FSM の現在 state を enrich する。
///
/// source は `vp flow progress` / MCP `flow_progress` と同一判定 (`flow::derive_flow_state`):
/// wire store の latest msg + 未 ack needs_user + `LaneInfo.sub_status`。 daemon は
/// wire store を in-process に持つため hop なしで derive できる (= 計算点を daemon に置く理由)。
/// main は dev-flow FSM の対象外 (spine の頭) で `None` のまま。 store クエリ失敗は
/// 当該 lane を `None` に留めて degrade (client 側は pid heuristic に fallback)。
async fn enrich_lanes_flow_state(
    lanes: &mut [crate::repo::lane::LaneInfo],
    store: &crate::capability::WiremsgStore,
    repo_name: &str,
) {
    for lane in lanes.iter_mut() {
        if lane.address.is_root() {
            continue;
        }
        let agent_addr = format!("agent@{}/{}", repo_name, lane.address.name);
        let latest = store
            .latest_msg_for_agent(&agent_addr)
            .await
            .unwrap_or_default();
        let needs_user = store
            .pending_needs_user(&agent_addr)
            .await
            .unwrap_or_default();
        // sub_status は repo push の LaneInfo に埋まっている typed 値をそのまま view 化
        // (SubStatusView::from_json と同じ判定規則)。
        let ps_view = lane
            .sub_status
            .as_ref()
            .map(|ps| crate::flow::SubStatusView {
                dirty: ps.dirty_count > 0,
                has_commit: !ps.last_commit.is_empty() && ps.last_commit != "-",
            })
            .unwrap_or_default();
        let latest_view = latest.as_ref().map(wire_msg_view);
        let needs_view = needs_user.as_ref().map(wire_msg_view);
        let fsm = crate::flow::derive_flow_state(
            latest_view.as_ref(),
            ps_view,
            &agent_addr,
            needs_view.as_ref(),
        );
        lane.flow_state = Some(fsm.state);
    }
}

/// `WireMessage` (typed、 Daemon in-process) → `LatestMsgView`。 JSON round-trip 不要の直変換。
fn wire_msg_view(m: &crate::capability::WireMessage) -> crate::flow::LatestMsgView {
    crate::flow::LatestMsgView {
        from_addr: m.from.clone(),
        body_kind: m
            .body
            .get("kind")
            .and_then(|v| v.as_str())
            .map(String::from),
        created_at_ms: m.created_at as i64,
    }
}

/// FSM 投影: wire payload から関与 repo 名を抽出する (純関数)。
///
/// `wire/send` (from + to[]) / `wire/ack` (agent) の payload に現れる agent address
/// (`<actor>@<repo>[/<lane>]`) から `<repo>` を集める。 flow_state は wire 活動で
/// 変わるため、 send/ack 成功後にこれらの repo の "lanes" subscriber へ再 push を促す。
fn collect_wire_repos(payload: &serde_json::Value) -> Vec<String> {
    let mut repos = std::collections::BTreeSet::new();
    let mut push_addr = |addr: &str| {
        if let Some((_, rest)) = addr.split_once('@') {
            let repo = rest.split('/').next().unwrap_or("");
            if !repo.is_empty() {
                repos.insert(repo.to_string());
            }
        }
    };
    for key in ["from", "agent"] {
        if let Some(a) = payload.get(key).and_then(|v| v.as_str()) {
            push_addr(a);
        }
    }
    if let Some(to) = payload.get("to").and_then(|v| v.as_array()) {
        for a in to.iter().filter_map(|v| v.as_str()) {
            push_addr(a);
        }
    }
    repos.into_iter().collect()
}

/// FSM 投影: wire 活動 (send/ack) 後に、 関与 repo の "lanes" subscriber へ snapshot
/// 再 push を促す。 flow_state は送信時 derive のため wire 活動がそのまま sidebar の
/// 更新トリガになる (= event-driven、 polling 無し)。 未登録 repo は黙って skip (best-effort)。
async fn notify_lane_change_for_repos(state: &DaemonState, repos: &[String]) {
    let Some(rp) = &state.running_repos else {
        return;
    };
    if repos.is_empty() {
        return;
    }
    let procs = rp.read().await;
    for (path_key, proc) in procs.iter() {
        if repos.iter().any(|p| p == &proc.repo_name) {
            // receiver 不在 (subscriber 0) の SendError は無害なので無視
            let _ = state.lane_change_tx.send(path_key.clone());
        }
    }
}

/// L0 SP-portless (canvas slice): repo の Canvas TopicRouter を get-or-create する。
///
/// "canvas-ingest" (repo push) と "canvas" (vp-app subscribe) のどちらが先でも、 同じ repo の
/// TopicRouter を共有する (= repo push が router に route し、 vp-app subscribe が同 router を購読)。
///
/// S2 (doc 27 §4.1): router 新規作成時に terminal demand hook を登録する。 surface が
/// `repo/terminal/data/{lane}/out` を購読した瞬間 (0→1) / 最後に離れた瞬間 (1→0) に、
/// 当該 repo の control channel を逆用して `terminal_demand_start/stop {lane}` を撃つ
/// (= 購読者が居る間だけ repo pump を回す demand-driven production)。
#[allow(clippy::type_complexity)]
async fn canvas_router_for(
    canvas_routers: &Arc<RwLock<HashMap<String, Arc<crate::repo::topic_router::TopicRouter>>>>,
    control_channels: &ControlChannels,
    path_key: &str,
) -> Arc<crate::repo::topic_router::TopicRouter> {
    // doc 44 P1 (fold-in): repo が起動していれば **その RepoState の router が唯一の正**。
    // pump が route する先と surface が購読する先を同一にするため、cache に別 router が
    // 載っていたら差し替える（repo 起動前に surface が subscribe して placeholder が
    // 作られていた場合の是正。placeholder には元々データが流れないので失うものは無い）。
    if let Some(state) = control_channels.get(path_key).await {
        let live = state.topic_router.clone();
        {
            let routers = canvas_routers.read().await;
            if let Some(existing) = routers.get(path_key)
                && Arc::ptr_eq(existing, &live)
            {
                return live;
            }
        }
        let mut routers = canvas_routers.write().await;
        // race recheck（他 task が先に差し替えていたらそれを使う）
        if let Some(existing) = routers.get(path_key)
            && Arc::ptr_eq(existing, &live)
        {
            return live;
        }
        tracing::info!(
            "canvas router を repo の実 router に結線 (key={})",
            path_key
        );
        register_terminal_demand(&live, control_channels.clone(), path_key.to_string());
        register_conversation_demand(&live, control_channels.clone(), path_key.to_string());
        routers.insert(path_key.to_string(), live.clone());
        return live;
    }

    // fast path: 既存 router を read lock で取得（repo 未起動時の placeholder 経路）
    if let Some(router) = canvas_routers.read().await.get(path_key) {
        return router.clone();
    }
    // slow path: write lock で get-or-create。 race recheck で 2 重作成を防ぐ
    // (entry().or_insert_with() は async な demand 登録を挟めないため手動 double-check)。
    let mut routers = canvas_routers.write().await;
    if let Some(router) = routers.get(path_key) {
        return router.clone();
    }
    // repo 未起動時の placeholder。 起動後に上のブロックが実 router へ差し替える。
    let router = Arc::new(crate::repo::topic_router::TopicRouter::new());
    register_terminal_demand(&router, control_channels.clone(), path_key.to_string());
    // gui: chat lane の transcript replay-on-attach（terminal と対称）。
    register_conversation_demand(&router, control_channels.clone(), path_key.to_string());
    routers.insert(path_key.to_string(), router.clone());
    router
}

/// S2 (doc 27 §4.1 Cap2): repo canvas router に terminal demand hook を登録する。
///
/// `repo/terminal/data/+/out` の購読者増減 0↔1 で `terminal_demand_start/stop {lane}` を
/// 当該 repo に control reverse-route で撃つ（tui: PtySlot の replay + live pump 起動）。
fn register_terminal_demand(
    router: &Arc<crate::repo::topic_router::TopicRouter>,
    control_channels: ControlChannels,
    path_key: String,
) {
    register_lane_demand(
        router,
        control_channels,
        path_key,
        "repo/terminal/data/+/out",
        "terminal_demand_start",
        "terminal_demand_stop",
    );
}

/// gui replay-on-attach: repo canvas router に conversation demand hook を登録する。
///
/// `repo/conversation/data/+/event` の購読者 0↔1 で `conversation_demand_start/stop {lane}` を撃つ。
/// start を受けた repo は chat lane の transcript を `ConversationEvent` に起こして replay する
/// （非 retained topic なので、 これが無いと app 再起動後の ChatView が空になる）。
fn register_conversation_demand(
    router: &Arc<crate::repo::topic_router::TopicRouter>,
    control_channels: ControlChannels,
    path_key: String,
) {
    register_lane_demand(
        router,
        control_channels,
        path_key,
        "repo/conversation/data/+/event",
        "conversation_demand_start",
        "conversation_demand_stop",
    );
}

/// per-lane topic の demand hook を登録する共通実装（terminal / conversation で共有）。
///
/// `pattern` は `repo/<x>/data/+/<y>` 形（lane key は segment 3）。 購読者の増減のたびに
/// **その時点の level**（`demand_active`）を読んで `start_method` / `stop_method` を当該
/// repo に撃つ。 cb は sync で呼ばれるため、 reverse-route (async I/O) は `tokio::spawn` に逃がす。
///
/// ⚠️ **cb の第 2 引数（増減方向）で分岐しない**（doc 53 §2.3 — edge → level）。GUI が死んでも
/// daemon は QUIC の idle timeout（~60s）まで気づかないので、**新購読が先・旧購読の掃除が後**に
/// なる順序逆転が起きる。方向で分岐すると「count=2 の増加」を start と読んで撃つべきときに
/// 撃たない / 「count=1 に減っただけ」を stop と読んで撃つ、が起きうる。level を読めば
/// 順序に依存しない（受け手の reconcile は冪等なので、同じ結論に何度到達しても構わない）。
fn register_lane_demand(
    router: &Arc<crate::repo::topic_router::TopicRouter>,
    control_channels: ControlChannels,
    path_key: String,
    pattern: &str,
    start_method: &'static str,
    stop_method: &'static str,
) {
    let router_for_level = Arc::downgrade(router);
    router.register_demand(pattern, move |topic, _added| {
        // topic = `repo/<x>/data/{lanekey}/<y>` → lane address を復元
        // (topic key は LaneAddress の '/' を '~' に encode したもの。 逆変換する)。
        let Some(lane_key) = topic.split('/').nth(3) else {
            return;
        };
        let lane = lane_key.replace('~', "/");
        // **今 購読者が居るか**で決める（増減方向は見ない — 上記 ⚠️）。router が既に落ちて
        // いる場合は撃たない（level を読めない = 判断材料が無い）。
        let Some(router) = router_for_level.upgrade() else {
            return;
        };
        let method = if router.demand_active(&topic) {
            start_method
        } else {
            stop_method
        };
        let control_channels = control_channels.clone();
        let path_key = path_key.clone();
        // doc 44 P1 (fold-in): 旧実装は repo の control channel を逆引きして request を
        // 撃っていた。 channel 不在（repo 起動前に surface が subscribe した等）は無言で
        // 捨てられ、 救済は `refire_active_demands` 頼み — この取りこぼしが #817 の
        // 「gui が復活しない」の根本原因 1 だった。
        //
        // 同一プロセスになった今、 demand は当該 repo の dispatch を直接叩く。
        // 「購読が立った時点で repo が居るか」だけが条件になり、 channel 接続状態と
        // 購読状態が別々に揺れることによるレースが構造的に消える。
        tokio::spawn(async move {
            if let Err(err) = control_channels
                .dispatch(&path_key, method, &serde_json::json!({ "lane": lane }))
                .await
            {
                tracing::warn!(
                    "lane demand dispatch 失敗 (key={}, lane={}, {}): {}",
                    path_key,
                    lane,
                    method,
                    err
                );
            }
        });
    });
}

/// L0 SP-portless: repo 単位 channel 共通の subscribe handshake を待つ。
///
/// lanes / gui / gui-ingest の client は接続後に
/// `request("subscribe", {repo_path})` を送る。 repo_path を path_key に正規化して返す。
/// repo-proxy は最初の method request でも bind できる専用 handler に分離している。
/// 接続断で `None`。
async fn recv_subscribe_handshake(channel: &UnisonChannel) -> Option<String> {
    recv_subscribe_handshake_with_pattern(channel)
        .await
        .map(|(path_key, _pattern)| path_key)
}

/// `recv_subscribe_handshake` の pattern 付き版 (S2 / doc 27 §4.1 step 1)。
///
/// subscribe payload に任意の `pattern` field を許す。 canvas channel は購読対象 topic を
/// この pattern で指定する (例: terminal surface は `repo/terminal/data/{lane}/out`)。
/// 既存 vp-app は `pattern` を送らないので `None` を返し、 caller 側で board default に
/// フォールバックする (= 既存 canvas 購読は無改造で動く)。
async fn recv_subscribe_handshake_with_pattern(
    channel: &UnisonChannel,
) -> Option<(String, Option<String>)> {
    loop {
        let msg = channel.recv().await.ok()?;
        if msg.msg_type != MessageType::Request || msg.method != "subscribe" {
            continue;
        }
        let payload = msg.payload_as_value().unwrap_or_default();
        let repo_path = payload
            .get("repo_path")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let pattern = payload
            .get("pattern")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let path_key = crate::capability::normalize_path_key(std::path::Path::new(repo_path));
        let _ = channel
            .send_response(msg.id, "subscribe", &serde_json::json!({"status": "ok"}))
            .await;
        return Some((path_key, pattern));
    }
}

/// 明示 subscribe、または最初の method の repo_path で宛先を固定する。
/// gui/lanes と異なり、単発の呼び手は subscribe の往復が不要。
async fn handle_repo_proxy(channel: &UnisonChannel, control_channels: &ControlChannels) {
    let mut path_key = None;

    loop {
        let msg = match channel.recv().await {
            Ok(m) => m,
            Err(_) => break, // client 切断
        };
        if msg.msg_type != MessageType::Request {
            continue;
        }
        let id = msg.id;
        let method = msg.method.clone();
        let payload = msg.payload_as_value().unwrap_or_default();

        if path_key.is_none() {
            let repo_path = payload
                .get("repo_path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // 明示 subscribe の入力解釈は既存の契約を維持する。
            // 新しい暗黙 bind だけ、宛先を決める前に空でない文字列を要求する。
            if method != "subscribe" && repo_path.is_empty() {
                let _ = send_refusal(
                    channel,
                    id,
                    &method,
                    "repo-proxy: non-empty repo_path required on first request",
                )
                .await;
                break;
            }
            path_key = Some(crate::capability::normalize_path_key(std::path::Path::new(
                repo_path,
            )));
            if method == "subscribe" {
                if channel
                    .send_response(id, &method, &serde_json::json!({"status": "ok"}))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        }

        // repo_path を含む元の payload を保つ。引数検証は repo handler が所有し、
        // この channel の宛先は最初の値に固定する。
        let result = forward_to_sp_control(
            control_channels,
            path_key.as_deref().unwrap(),
            &method,
            &payload,
        )
        .await;
        if send_result(channel, id, &method, result).await.is_err() {
            break;
        }
    }
}

/// L0 SP-portless: 外部 client の process method を当該 repo の control channel を逆用して forward する。
///
/// "repo-proxy" channel (MCP/CLI) と bidirectional "canvas" channel の upstream request
/// (S3 terminal_write/terminal_resize) が共有する。 repo 未起動 / dispatch 失敗は `Err(理由)` で
/// 返し、channel の caller は [`send_result`] で Error frame にして client に relay する。
/// in-process の caller（`lane/session-changed` / wire の配送 / delegation）は `Ok` / `Err` で
/// 分岐する（lane demand は [`RepoRuntimes::dispatch`] を直接呼ぶ）。
///
/// [`RepoRuntimes::dispatch`]: crate::repo::repo_registry::RepoRuntimes::dispatch
pub(crate) async fn forward_to_sp_control(
    runtimes: &ControlChannels,
    path_key: &str,
    method: &str,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    // doc 44 P1 (fold-in): 旧実装は path_key で repo の QUIC control channel を逆引きし
    // request を投げていた。repo プロセスが daemon に畳み込まれた今、同じ dispatch
    // (`dispatch_repo_method`) を **同一プロセス内で直接呼ぶ**。
    // これで reverse-route の取りこぼし (repo 未接続の無言破棄 / refire の空振りレース /
    // start・stop の到着順非保証) というバグクラスが発生源ごと消える。
    runtimes.dispatch(path_key, method, payload).await
}

/// L0 portless B-4 (wire-unison): "wire" channel の method dispatch。
///
/// `daemon_wire::call` が path `"/api/<rest>"` を method=`"<rest>"` (= `"wire/send"` /
/// `"delegation/create"` 等) にして本 channel に投げてくる。prefix で wire / delegation を切り分け、
/// `daemon::{wire_ops,delegation_ops}::dispatch_*` に委譲する。store は `assemble` で plumb された
/// daemon 中央 store の Arc。未初期化 (test の `DaemonState::new()` / DB 接続失敗) は Err を返し、channel
/// handler が Error frame で断る（[`send_result`]、doc 27 §3.4.7）。
///
/// ⚠️ `wire/send` の Err は「保存していない」時だけにする。federation の古い相手（v0.88 以前）は
/// 断られると同じ envelope を relay でもう一度送るので、保存の後に Err を返す段を足すと二重配送に
/// なる。`send_error_tests::refused_wire_send_leaves_nothing_in_the_store` が固定するのは 4 種類の
/// 拒否（bare な from / to、from 欠落、返信先の不在）だけで、保存の後に条件付きで失敗する段は
/// 捕まえられない。段を足す時はここを読み直すこと。
async fn handle_wire_channel(
    state: &DaemonState,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    // 供給 push 根治（session chip 凍結、2026-07-17）: claude UserPromptSubmit hook が
    // cc_session pointer を動かした時の変化通知。repo は portless で hook は Daemon しか
    // 知らないため、ここで repo 名 → path_key を lane_registry から逆引きし、当該 repo の
    // control channel に `lane_session_changed` を forward する。repo が真値を re-enrich して
    // `Diff::Update` を push → 本 daemon の "lanes/update" 受信 → registry replace +
    // lanes snapshot 再 push、という既存経路に乗る（daemon は routing のみ、真実源は repo）。
    // repo 不在 / 未接続は Err（hook 側は fail-open で握る）。
    if method == "lane/session-changed" {
        let repo = payload
            .get("repo")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "lane/session-changed: 'repo' (repo 名) required".to_string())?;
        let label = payload
            .get("lane")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "lane/session-changed: 'lane' (lane label) required".to_string())?;
        let lr = state
            .lane_registry
            .as_ref()
            .ok_or_else(|| "lane registry not initialized".to_string())?;
        let path_key = {
            let registry = lr.read().await;
            registry
                .iter()
                .find(|(_k, lanes)| lanes.iter().any(|l| l.address.repo == repo))
                .map(|(k, _)| k.clone())
        }
        .ok_or_else(|| format!("lane/session-changed: repo '{repo}' の repo が registry に無い"))?;
        // hook env の VP_LANE は label（"root" / sub 名）。repo method は address を取る。
        // ⚠️ 分岐は要らない — canonical は予約名を「名前の 1 つ」として扱う。旧世代の予約名
        // （conductor / root / main）だけ現予約名へ寄せる（spawn 済み agent の env は旧名のまま）。
        let label = if vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&label) {
            vp_paths::ROOT_LANE_NAME
        } else {
            label
        };
        let display = crate::repo::lane::LaneAddress::new(repo, label).canonical();
        // doc 40 §4: hook の会話報告（session_id + event + 報告者が名乗る session）を repo へ
        // 透過する。無い場合は従来の「変化通知のみ」（re-enrich + push）として振る舞う =
        // 新旧 binary 混在に安全。`session` 不在時は repo 側が engine ごとの policy で扱う
        // （daemon は routing のみ — ここで欠けた値を補完しない）。
        let fwd = forward_conversation_report(&display, &payload);
        return forward_to_sp_control(
            &state.control_channels,
            &path_key,
            "lane_session_changed",
            &fwd,
        )
        .await;
    }
    if let Some(sub) = method.strip_prefix("wire/") {
        // flow ③: federation 送信。宛先 daemon が remote なら relay 経由で送る（ローカル store は使わない）。
        // payload = `{daemon: <宛先 daemon handle>, from, to, body, reply_to?}`。SSOT 原則で hub と話すのは
        // daemon のみなので、CLI ではなくここ（daemon）が federate_wire_send を呼ぶ。
        if sub == "federate" {
            let daemon = payload
                .get("node")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "wire/federate: 'daemon' (宛先 daemon handle) required".to_string())?
                .to_string();
            let hub_addr = crate::daemon::hub_client::hub_addr().ok_or_else(|| {
                "wire/federate: hub addr 未設定（env CHRONISTA_HUB_ADDR / config.kdl hub-addr）— federation 無効"
                    .to_string()
            })?;
            let from_label = crate::daemon::hub_client::resolve_handle(None);
            // envelope = payload から `daemon`（transport 用 routing key）を除いた wire 本体。
            let mut envelope = payload;
            if let Some(obj) = envelope.as_object_mut() {
                obj.remove("node");
            }
            crate::daemon::hub_client::federate_wire_send(
                &hub_addr,
                &daemon,
                &from_label,
                &envelope,
            )
            .await
            .map_err(|e| e.to_string())?;
            return Ok(serde_json::json!({ "status": "ok", "federated": daemon }));
        }
        // discovery（flow step 2）: 遠方 node の lane 一覧を問い合わせる（relay 上の request-response）。
        // payload = `{daemon: <宛先 daemon handle>}`。「在庫確認」: 宛先を知らないときに lane を列挙する。
        if sub == "discover-lanes" {
            let daemon = payload
                .get("node")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "wire/discover-lanes: 'daemon' (宛先 daemon handle) required".to_string()
                })?
                .to_string();
            let hub_addr = crate::daemon::hub_client::hub_addr().ok_or_else(|| {
                "wire/discover-lanes: hub addr 未設定（env CHRONISTA_HUB_ADDR / config.kdl hub-addr）— federation 無効"
                    .to_string()
            })?;
            let lanes = crate::daemon::hub_client::federate_discover_lanes(&hub_addr, &daemon)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(serde_json::json!({ "status": "ok", "node": daemon, "lanes": lanes }));
        }
        let store = state.wiremsg_store.as_ref().ok_or_else(|| {
            "wire store not initialized (daemon DB 接続失敗 or repo mode)".to_string()
        })?;
        let notifier = state
            .wire_notifier
            .as_ref()
            .ok_or_else(|| "wire notifier not initialized".to_string())?;
        let delivery = state
            .delivery_notify
            .as_ref()
            .ok_or_else(|| "wire delivery_notify not initialized".to_string())?;
        // FSM 投影: send/ack は flow_state を変え得るので、 関与 repo を dispatch 前に
        // 控えておき (payload は dispatch に move される)、 成功後に lanes 再 push を促す。
        let wire_repos = if matches!(sub, "send" | "ack") {
            collect_wire_repos(&payload)
        } else {
            Vec::new()
        };
        let lanes_snapshot: Option<Vec<(String, crate::repo::lane::LaneInfo)>> = if sub == "send" {
            match state.lane_registry.as_ref() {
                Some(reg) => Some(
                    reg.read()
                        .await
                        .iter()
                        .flat_map(|(k, v)| v.iter().map(move |l| (k.clone(), l.clone())))
                        .collect(),
                ),
                None => None,
            }
        } else {
            None
        };
        let result = crate::daemon::wire_ops::dispatch_wire_with_lanes(
            store,
            notifier,
            delivery,
            lanes_snapshot.as_deref(),
            sub,
            payload,
        )
        .await;
        if result.is_ok() {
            notify_lane_change_for_repos(state, &wire_repos).await;
        }
        result
    } else if let Some(sub) = method.strip_prefix("delegation/") {
        let store = state.delegation_store.as_ref().ok_or_else(|| {
            "delegation store not initialized (daemon DB 接続失敗 or repo mode)".to_string()
        })?;
        crate::daemon::delegation_ops::dispatch_delegation(store, sub, payload).await
    } else {
        Err(format!("不明な wire channel method: {method}"))
    }
}

fn forward_conversation_report(lane: &str, payload: &serde_json::Value) -> serde_json::Value {
    let mut fwd = serde_json::json!({ "lane": lane });
    // 不正な field も保持する。欠落に変えると受信側の Claude/root 互換に化ける。
    for key in ["session_id", "event", "session", "engine"] {
        if let Some(value) = payload.get(key) {
            fwd[key] = value.clone();
        }
    }
    fwd
}

/// 起動時の disk state の整え（同期）。**repo を 1 つも起動する前に、呼び手のタスク上で**済ませる。
///
/// ⚠️ 以前は [`start_daemon_server`] の冒頭にあり、それが `tokio::spawn` で別タスクに
/// なっていたため、`autostart_enabled_repos`（repo/server.rs）と**並走**していた。先に起動した
/// repo が新予約名で空の state（`<repo>__lead` の session / lane id）を書くと、migration は
/// 「衝突時は触らない」規則で旧名を置き去りにし、その repo の会話 id / 安定 id が失われる。
/// 2026-10-09 の main → lead 実機で `plugin-chronista-style` 1 件がこれを踏んだ（#852 の conductor → root の時から
/// 潜在していた race）。
pub fn prepare_state_dir_on_boot() {
    // doc 44 P1 の後始末: fold-in で読まれなくなった旧 per-repo DB (`db/sp_*`) を回収する。
    // 撤去されたのは「開くコード」だけで、disk 上の残骸はそのままだった（実機 23 dir / 約 1.2 GB）。
    let reclaimed = crate::db::reclaim_legacy_repo_dbs();
    if reclaimed > 0 {
        tracing::info!("旧 repo DB を回収: {reclaimed} dir（doc 44 §5.2 で破棄と確認済み）");
    }

    // 予約 lane 名の改名（conductor → root → main → lead）に伴う state file の付け替え。
    // lane を spawn する前に済ませる — 先に boot すると新名で空の state を作ってしまい、
    // 旧名の会話 id / 安定 id が「衝突時は上書きしない」規則で永久に取り残される。
    let renamed = vp_paths::migrate_root_lane_state_files(&crate::config::vp_state_dir());
    if renamed > 0 {
        tracing::info!(
            "予約 lane 名 migration: state file {renamed} 件を {} へ改名",
            vp_paths::ROOT_LANE_NAME
        );
    }
}

/// Daemon の Unison QUIC サーバーを起動する
///
/// daemon-repo / events / wire / registry / device 等の live channel ハンドラーを登録し、
/// 指定ポートで QUIC 接続を待ち受ける。
///
/// ⚠️ disk state の整え（[`prepare_state_dir_on_boot`]）はここでは**やらない** — 呼び手が
/// 本関数を `tokio::spawn` するため、repo 起動と並走して race になる。
pub async fn start_daemon_server(state: Arc<DaemonState>, port: u16) {
    // [::]: dual-stack (IPv6 + IPv4) bind on all interfaces (WSL2/LAN 経由アクセス対応)
    let addr = format!("[::]:{}", port);
    let server =
        ProtocolServer::with_identity("vp-daemon", env!("CARGO_PKG_VERSION"), "vantage-point");

    // VP × unison-mcp Phase 1: daemon channel の wire protocol を KDL で記述し、unison.discovery
    // channel を有効化する。無改造の unison-mcp がこの KDL を runtime fetch し、registry / events の
    // typed tool（`unison_<channel>_<method>`）を合成できる（= VP 開発のデバッグ機）。KDL は記述的
    // スキーマで、request 名 = wire の msg.method と文字列一致する。SSOT: schema/vp-daemon.kdl、
    // drift 検出は tests/vp_daemon_kdl.rs。start_daemon_server は () 返しのため `?` は使えず、失敗は
    // log で握る（discovery 有効化の失敗は致命ではない = 既存 channel は無影響で動く。KDL 破損時に
    // 起動ログで気付ける。健全性は上記 drift テストが CI で先取りする）。
    // repo-proxy も最初の request の repo_path で bind できる。KDL に記述するのは
    // session_set_mode / lanes_list のみ（mem_1ChFcDcS19UU6vAiWpq6x8）。
    if let Err(e) = server
        .enable_discovery(include_str!("../../schema/vp-daemon.kdl"))
        .await
    {
        tracing::error!(
            "vp-daemon discovery の有効化に失敗（KDL parse エラー等、schema/vp-daemon.kdl を確認）: {e}"
        );
    }

    // L2 (doc 27 §5-3): event log auto-feed — process lifecycle を baseline event として log に流す。
    // repo register → "process.up" / unregister・切断 → "process.down"。これで `vp events` が
    // emit なしでも「repo が上がった/落ちた」を最初から持つ（build/test 等の追加 source は follow-up）。
    {
        let event_log = state.event_log.clone();
        let mut rx = state.process_lifecycle_tx.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ProcessLifecycleEvent::Add {
                        repo_path,
                        repo_name,
                        port,
                        pid,
                    }) => {
                        event_log
                            .emit(
                                "process.up",
                                Some(repo_name),
                                serde_json::json!({ "path": repo_path, "port": port, "pid": pid }),
                            )
                            .await;
                    }
                    Ok(ProcessLifecycleEvent::Remove { repo_path }) => {
                        event_log
                            .emit(
                                "process.down",
                                None,
                                serde_json::json!({ "path": repo_path }),
                            )
                            .await;
                    }
                    // 登録一覧の変化は presence でないので event log には流さない（GUI 同期用）。
                    Ok(ProcessLifecycleEvent::ReposChanged) => continue,
                    // lagged: broadcast buffer 溢れ。次の event から再開（log は best-effort）。
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    register_daemon_channels(&server, &state).await;

    // サーバー起動
    // VP-185: listen は内部で QuicServer::new() (= cert なし固定) を使うため、
    // CertSource を明示するには QuicServer::builder 経由が必須。 daemon は shutdown
    // 連携を持たない (= listen が永久 block する設計) ため start() を使う。
    // PR-3 で cert_source を InternalMeshKeypair の server 半分に差し替える。
    tracing::info!("Daemon Unison QUIC サーバー起動: {}", addr);
    let server = Arc::new(server);
    let mut quic = QuicServer::builder(server)
        .cert_source(CertSource::dev_localhost())
        .build();
    if let Err(e) = quic.bind(&addr).await {
        tracing::error!("Daemon Unison サーバー bind 失敗: {}", e);
        return;
    }
    tracing::info!("Daemon Unison QUIC listening on {:?}", quic.local_addr());
    // QUIC 面 liveness watchdog を起動 (self-heal、 mem_1CcvYA5TRF4EcFafbyKqPg)。
    // quic.start() は永久 block するため、 watchdog は別 task で並走させる。
    tokio::spawn(quic_liveness_watchdog(port));
    // vpcode の model catalog を engine endpoint から周期取得する (2026-08-26)。
    // local LLM は user が落として消すので静的表は必ず現実と乖離する — 詳細は
    // `conversation::vpcode_catalog` の module doc。endpoint 不在でも fail-open
    // (catalog が空 = 「VP から切替不可」に倒れるだけで daemon は無影響)。
    tokio::spawn(crate::conversation::vpcode_catalog::refresh_loop());
    if let Err(e) = quic.start().await {
        tracing::error!("Daemon Unison サーバーエラー: {}", e);
    }
}

// =========================================================================
// Daemon-Usage Channel（engine usage meter、spec mem_1ChMLKCMUvC73JHTLjG3xg）
// =========================================================================

/// "daemon-usage" channel を登録する。`daemon-device` と同じく **接続 = 購読**（method 分岐なし）:
///
/// - 下り: 繋いだ直後に現在の snapshot を `snapshot` event で 1 回、以後は変わるたびに**全量**を
///   送り直す（冪等 — 取りこぼしても次の 1 通で追いつく。`lanes` channel と同じ方針）
/// - 上り: client の `refresh` event（MachineStrip / tray の Refresh）で手動 refresh を起動する。
///   応答は返さない — 結果は下りの snapshot で届く。連打は service 側がまとめる（codex 30 秒 /
///   grok 60 秒）ので、ここでは数えない
///
/// 購読者がいる間だけ service の定期 poll が spawn を伴う engine を起こす（`UsageService::watched`）。
pub(crate) async fn register_usage_channel(
    server: &ProtocolServer,
    usage: Arc<crate::usage::UsageService>,
) {
    server
        .register_channel("daemon-usage", move |_ctx, stream| {
            let usage = usage.clone();
            async move {
                handle_usage_channel(Arc::new(UnisonChannel::new(stream)), usage).await;
                Ok(())
            }
        })
        .await;
}

async fn handle_usage_channel(channel: Arc<UnisonChannel>, usage: Arc<crate::usage::UsageService>) {
    let mut rx = usage.subscribe();
    let first = serde_json::to_value(&*rx.borrow_and_update()).unwrap_or_default();
    if channel.send_event("snapshot", &first).await.is_err() {
        return; // client 切断
    }
    // 下りは別 task（daemon-device と同じ full-duplex の形 — recv と send を 1 本の select に混ぜない）。
    let push_channel = channel.clone();
    let pusher = tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            let snapshot = serde_json::to_value(&*rx.borrow_and_update()).unwrap_or_default();
            if push_channel
                .send_event("snapshot", &snapshot)
                .await
                .is_err()
            {
                break; // client 切断
            }
        }
    });
    while let Ok(msg) = channel.recv().await {
        if msg.msg_type == MessageType::Event && msg.method == "refresh" {
            let usage = usage.clone();
            tokio::spawn(async move { usage.refresh(crate::usage::Trigger::Manual).await });
        }
    }
    pusher.abort();
}

/// daemon の Unison channel を `server` に全部登録する（listen はしない）。
///
/// [`start_daemon_server`] から切り出した。test が本物の handler を loopback の server に載せ、
/// 応答の形（成功 = Response / 失敗 = Error frame）を client 側から確かめるため
/// （`send_error_tests`）。切り出しそのものは挙動を変えない（登録する channel の集合と順序は同じ）。
pub(crate) async fn register_daemon_channels(server: &ProtocolServer, state: &Arc<DaemonState>) {
    // =========================================================================
    // daemon-repo Channel (VP-154 PR-2)
    //
    // Daemon 内側 hub の data plane を Unison 経由で expose。
    //   - `list`      : RPC、 現在の running_repos snapshot を JSON で返す
    //   - `subscribe` : push stream、 register/unregister/disconnect の lifecycle event を
    //                   `send_event("event", ProcessLifecycleEvent)` で client に realtime push
    //
    // 経路: start_process / stop_process (in-process 起動元) → process_lifecycle_tx broadcast
    //       → 本 channel の subscribe handler → client (vp-app / 別 Daemon / 将来 hub gateway)。
    //   doc 44 P1 (fold-in) 以前は「repo register/heartbeat (QUIC Push) → registry channel」が
    //   生産者だったが、repo 消滅で in-process の start/stop_process が daemon-canonical に引き継いだ。
    //
    // SSOT 規約: Unison-first。 既存 HTTP /api/health の agents field は legacy fallback として
    // 温存するが、 新規 control plane の主経路は本 channel に集約。
    // =========================================================================
    if let Some(ref running_repos) = state.running_repos {
        let running_processes_snapshot = running_repos.clone();
        let process_lifecycle_tx_for_channel = state.process_lifecycle_tx.clone();
        // cross-project lane view (ROTO `list_all_lanes`) のため lane_registry も capture。
        let lane_registry_for_channel = state.lane_registry.clone();
        // sidebar と同じ repo 順 (repo_order) を引くため daemon_cap も capture。
        let daemon_cap_for_channel = state.daemon_cap.clone();
        server
            .register_channel("daemon-repo", {
                move |_ctx, stream| {
                    let running_repos = running_processes_snapshot.clone();
                    let process_lifecycle_tx = process_lifecycle_tx_for_channel.clone();
                    let lane_registry = lane_registry_for_channel.clone();
                    let daemon_cap = daemon_cap_for_channel.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);
                        loop {
                            let msg = match channel.recv().await {
                                Ok(msg) => msg,
                                Err(_) => break,
                            };

                            if msg.msg_type != MessageType::Request {
                                continue;
                            }

                            let method = msg.method.clone();
                            let request_id = msg.id;

                            match method.as_str() {
                                "list" => {
                                    let snapshot: Vec<ProcessSnapshot> = running_repos
                                        .read()
                                        .await
                                        .values()
                                        .map(|p| ProcessSnapshot {
                                            repo_path: p
                                                .repo_path
                                                .to_string_lossy()
                                                .to_string(),
                                            repo_name: p.repo_name.clone(),
                                            port: p.port,
                                            pid: p.pid,
                                        })
                                        .collect();
                                    if channel
                                        .send_response(
                                            request_id,
                                            "list",
                                            &serde_json::json!({"processes": snapshot}),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                "list_all_lanes" => {
                                    // cross-project lane view: running_repos (port/name の SSOT)
                                    // と lane_registry を join し、repo ごとに lanes を束ねて返す。
                                    // ROTO の cross-project 8-slot LCD が consumer。join 本体は
                                    // build_node_lanes に抽出し、DeviceRegistry 常駐 ROTO loop の
                                    // InProcessLaneSource と共有する (lane 並び一致)。
                                    let repos =
                                        build_node_lanes(&running_repos, &lane_registry, &daemon_cap)
                                            .await;
                                    if channel
                                        .send_response(
                                            request_id,
                                            "list_all_lanes",
                                            &serde_json::json!({"repos": repos}),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                "subscribe" => {
                                    // ack 応答 (= subscribe 受け付け確認)
                                    if channel
                                        .send_response(
                                            request_id,
                                            "subscribe",
                                            &serde_json::json!({"status": "ok"}),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                    // event push loop。 client 切断 (= channel send 失敗) で break、
                                    // broadcast lag は警告のみ (= 監視 client は独自に sync 必要)。
                                    let mut rx = process_lifecycle_tx.subscribe();
                                    loop {
                                        match rx.recv().await {
                                            Ok(event) => {
                                                let payload = match serde_json::to_value(&event) {
                                                    Ok(v) => v,
                                                    Err(e) => {
                                                        tracing::warn!(
                                                            "daemon-repo event serialize 失敗: {}",
                                                            e
                                                        );
                                                        continue;
                                                    }
                                                };
                                                if channel
                                                    .send_event("event", &payload)
                                                    .await
                                                    .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                            Err(
                                                tokio::sync::broadcast::error::RecvError::Lagged(n),
                                            ) => {
                                                tracing::warn!(
                                                    "daemon-repo subscribe lagged: {} events dropped",
                                                    n
                                                );
                                                // b-7: 落とした中に ReposChanged が含まれうるので、subscriber に
                                                // 取り直しを促す 1 発を送る（受け手は中身を見ず repos/list を再 fetch）。
                                                let resync = serde_json::to_value(
                                                    ProcessLifecycleEvent::ReposChanged,
                                                )
                                                .unwrap_or(serde_json::Value::Null);
                                                if channel.send_event("event", &resync).await.is_err() {
                                                    break;
                                                }
                                            }
                                            Err(
                                                tokio::sync::broadcast::error::RecvError::Closed,
                                            ) => break,
                                        }
                                    }
                                    // subscribe loop 終了 = client 切断 → channel 自体も終わる
                                    break;
                                }
                                _ => {
                                    let _ = send_refusal(
                                        &channel,
                                        request_id,
                                        &method,
                                        &format!("不明なメソッド: daemon-repo.{}", method),
                                    )
                                    .await;
                                }
                            }
                        }
                        Ok(())
                    }
                }
            })
            .await;
    }

    // =========================================================================
    // "lanes" Channel（L0 SP-portless lanes slice — vp-app per-repo lane 購読の Daemon 集約版）
    // =========================================================================
    // 旧経路では vp-app が各 repo (:33000+) の "lanes" channel に直結して repo ごとの lane
    // snapshot を購読していた。 SP-portless 化により、 vp-app は Daemon :32000 の本 channel 1 本に
    // 集約する。
    //
    // 経路: repo register/lanes-diff (QUIC Push) → registry channel → lane_registry + lane_change_tx
    //       → 本 channel の subscriber → vp-app。
    //
    // プロトコル:
    //   1. client: open_channel("lanes") → request("subscribe", {"repo_path": "<dir>"})
    //   2. server: ack 応答後、 lane_change_tx を購読 → 当該 repo の現 snapshot を初期配信
    //      (`send_event("snapshot", LanesSnapshot)`)、 以降 lane_change のたび再 push。
    //
    // event 形は repo "lanes" channel と一致させ、 vp-app consumer を無改造に保つ (send_lanes_snapshot)。
    if let Some(ref lane_registry) = state.lane_registry {
        let lane_registry = lane_registry.clone();
        let lane_change_tx = state.lane_change_tx.clone();
        // FSM 投影: snapshot 送信時の flow_state enrich に使う (store 不在 = enrich skip)。
        let wiremsg_store = state.wiremsg_store.clone();
        let running_repos = state.running_repos.clone();
        // doc 44 D4: snapshot に添える開発起点は帳簿 (db) が真実源。
        let vpdb = state.vpdb.clone();
        server
            .register_channel("lanes", {
                move |_ctx, stream| {
                    let lane_registry = lane_registry.clone();
                    let lane_change_tx = lane_change_tx.clone();
                    let wiremsg_store = wiremsg_store.clone();
                    let running_repos = running_repos.clone();
                    let vpdb = vpdb.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);

                        // handshake: 全 repo 単位 channel 共通の subscribe ({repo_path}→path_key)。
                        // canvas / control / repo-proxy と同一 helper に統一 (bespoke 重複を排除、
                        // doc 27 §3.4.4「1 protocol」方向)。
                        let Some(path_key) = recv_subscribe_handshake(&channel).await else {
                            return Ok(()); // 接続断
                        };

                        // lane_change の購読を初期 snapshot の **前** に張る (subscribe→snapshot 順なので
                        // この間の diff を取りこぼさない。 snapshot は全置換なので diff と重複しても冪等)。
                        let mut rx = lane_change_tx.subscribe();

                        // 初期 snapshot 配信
                        if send_lanes_snapshot(&channel, &lane_registry, &path_key, &wiremsg_store, &running_repos, &vpdb)
                            .await
                            .is_err()
                        {
                            return Ok(()); // client 切断
                        }

                        // 変更 push loop: 当該 repo の lane_change のたび現 snapshot を再配信
                        loop {
                            match rx.recv().await {
                                Ok(changed_key) => {
                                    if changed_key != path_key {
                                        continue; // 別 repo の変更は無視
                                    }
                                    if send_lanes_snapshot(&channel, &lane_registry, &path_key, &wiremsg_store, &running_repos, &vpdb)
                                        .await
                                        .is_err()
                                    {
                                        break; // client 切断
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                    // lag 後は最新 snapshot を送って resync (全置換なので diff 欠落を吸収)。
                                    tracing::warn!(
                                        "lanes channel subscribe lagged: {} events dropped (resync)",
                                        n
                                    );
                                    if send_lanes_snapshot(&channel, &lane_registry, &path_key, &wiremsg_store, &running_repos, &vpdb)
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                        Ok(())
                    }
                }
            })
            .await;
    }

    // =========================================================================
    // "gui-ingest" Channel（repo → daemon の GUI-bound content push 受け口。旧名 "canvas-ingest"）
    // =========================================================================
    // doc 44 P1 (fold-in) 以前は、各 repo の pusher (`discovery::spawn_daemon_uplink`) が
    // board topic の RepoMessage をこの channel に push していた。fold-in 後は
    // repo の TopicRouter を daemon が直接購読するため、この受け口に来る push は無い
    // （`canvas_router_for` が repo 起動時に実 router へ差し替える）。channel 自体は
    // 外部からの ingest 口として残置（doc 52 §6: 対の配信 channel は "gui"）。
    //
    // プロトコル: repo が open_channel("gui-ingest") → request("subscribe", {repo_path}) →
    //   以降 send_event("pane", <RepoMessage JSON>) を流す。 daemon は route() するのみ (応答不要)。
    {
        let canvas_routers = state.canvas_routers.clone();
        let control_channels = state.control_channels.clone();
        server
            .register_channel("gui-ingest", {
                move |_ctx, stream| {
                    let canvas_routers = canvas_routers.clone();
                    let control_channels = control_channels.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);
                        let Some(path_key) = recv_subscribe_handshake(&channel).await else {
                            return Ok(());
                        };
                        let router =
                            canvas_router_for(&canvas_routers, &control_channels, &path_key).await;

                        // repo から push される board RepoMessage を router に route。
                        // event は method="pane"、 payload = RepoMessage JSON (repo の canvas
                        // channel と同形)。
                        loop {
                            let msg = match channel.recv().await {
                                Ok(m) => m,
                                Err(_) => break, // repo 切断 (canvas pusher が backoff 再接続する)
                            };
                            if msg.msg_type != MessageType::Event || msg.method != "pane" {
                                continue;
                            }
                            let value = match msg.payload_as_value() {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            match serde_json::from_value::<crate::protocol::RepoMessage>(value) {
                                Ok(pm) => router.route(pm).await,
                                Err(e) => {
                                    tracing::warn!(
                                        "canvas-ingest: RepoMessage decode 失敗 (key={}): {}",
                                        path_key,
                                        e
                                    );
                                }
                            }
                        }
                        Ok(())
                    }
                }
            })
            .await;
    }

    // =========================================================================
    // "gui" Channel（vp-app への配信バス — board / terminal / conversation / editor を一本で運ぶ）
    // =========================================================================
    // doc 52 §6: 旧名 "canvas" から改名（実態は board 専用でなく GUI への配信路の総称）。
    // vp-app は repo 直結ではなく Daemon :32000 の本 channel に集約する。 repo の TopicRouter を
    // `subscribe("repo/board/#")` し、 retained 初期配信 (最新 board 等) + live delta を
    // `send_event("pane", <RepoMessage JSON>)` 形で配る。
    // → vp-app の consumer (`run_canvas_session`) は接続先が変わっても無改造。
    {
        let canvas_routers = state.canvas_routers.clone();
        let control_channels = state.control_channels.clone();
        server
            .register_channel("gui", {
                move |_ctx, stream| {
                    let canvas_routers = canvas_routers.clone();
                    let control_channels = control_channels.clone();
                    async move {
                        // S3: canvas channel は full-duplex。 1 本の Unison channel で
                        // 下り (topic event push) と上り (terminal_write/resize request) を兼ねる
                        // (surface 視点で channel を増やさない)。 channel.recv() と send_event を
                        // 同一 task の select! で混ぜると cancel-safety が怪しいので、 下り push を
                        // 別 task に分け、 main task は上り request 専従にする (control handler +
                        // repo-proxy が実証済の並行 send/recv パターン)。
                        let channel = Arc::new(UnisonChannel::new(stream));
                        // S2: handshake で購読 pattern を受領 (省略時 board default で
                        // 既存 vp-app を無改造に保つ)。 terminal surface は
                        // `repo/terminal/data/{lane}/out` を指定して demand を立てる。
                        let Some((path_key, pattern)) =
                            recv_subscribe_handshake_with_pattern(&channel).await
                        else {
                            return Ok(());
                        };
                        let router =
                            canvas_router_for(&canvas_routers, &control_channels, &path_key).await;

                        // pattern 指定があればそれを、 無ければ board default を購読。
                        let pattern = pattern.unwrap_or_else(|| "repo/board/#".to_string());
                        let (sub_id, mut rx) = router.subscribe(&pattern).await;

                        // 下り push task: topic event → surface (`pane` event)。
                        let push_channel = channel.clone();
                        let pusher = tokio::spawn(async move {
                            while let Some((_topic, msg)) = rx.recv().await {
                                let json = serde_json::to_value(&msg).unwrap_or_default();
                                if push_channel.send_event("pane", &json).await.is_err() {
                                    break; // surface 切断
                                }
                            }
                        });

                        // 上り: surface → Daemon → repo control へ forward (S3 terminal_write/resize)。
                        // 既存 vp-app canvas は request を送らないので、 ここは切断まで block するだけ
                        // (= 従来の downstream-only と同じ lifecycle)。
                        loop {
                            let msg = match channel.recv().await {
                                Ok(m) => m,
                                Err(_) => break, // surface 切断
                            };
                            if msg.msg_type != MessageType::Request {
                                continue;
                            }
                            let id = msg.id;
                            let method = msg.method.clone();
                            let payload = msg.payload_as_value().unwrap_or_default();
                            // `subscribe` handshake と対の明示解除。**channel を閉じずに購読だけ
                            // 降りる**ための動詞（surface は 1 channel を張り続けたまま、見なく
                            // なった lane の demand を下ろす）。
                            //
                            // ⚠️ これが無いと demand は「接続が切れた時」しか下がらない。
                            // terminal は 1 lane = 1 channel なので閉じれば済むが、conversation は
                            // lane ごとに channel を張り直さない経路があり、購読解除が
                            // **到達しないまま engine が生き続けた**（2026-08-29 実測）。
                            if method == "unsubscribe" {
                                router.unsubscribe(sub_id).await;
                                let _ = channel
                                    .send_response(
                                        id,
                                        &method,
                                        &serde_json::json!({"status": "ok"}),
                                    )
                                    .await;
                                break; // 購読を降りた = この channel の役目は終わり
                            }
                            let result = forward_to_sp_control(
                                &control_channels,
                                &path_key,
                                &method,
                                &payload,
                            )
                            .await;
                            if send_result(&channel, id, &method, result).await.is_err() {
                                break;
                            }
                        }

                        pusher.abort();
                        router.unsubscribe(sub_id).await;
                        Ok(())
                    }
                }
            })
            .await;
    }

    // =========================================================================
    // "control" Channel — doc 44 P1 (fold-in) で退役
    // =========================================================================
    // 旧: 各 repo が outbound で "control" channel を張り、daemon が UnisonChannel を
    // control_channels[path_key] に保持して process 操作を reverse-route していた。
    // repo プロセスが daemon に畳み込まれたため channel 自体が不要になり、同じ dispatch を
    // `RepoRuntimes::dispatch` が in-process で直接呼ぶ。
    // これに伴い「repo 未接続で無言破棄」「refire_active_demands の空振りレース」
    // 「高速再接続で旧 handler が新 channel を clobber」の 3 バグクラスが消滅した。

    // =========================================================================
    // "repo-proxy" Channel（L0 SP-portless control slice — 外部 client → Daemon → repo reverse）
    // =========================================================================
    // MCP/CLI は subscribe {repo_path}、または最初の method payload の repo_path で bind。
    // daemon は当該 repo の dispatch_repo_method を直接呼び、応答を client に返す。
    {
        let control_channels = state.control_channels.clone();
        server
            .register_channel("repo-proxy", {
                move |_ctx, stream| {
                    let control_channels = control_channels.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);
                        handle_repo_proxy(&channel, &control_channels).await;
                        Ok(())
                    }
                }
            })
            .await;
    }

    // =========================================================================
    // Daemon-Device Channel（DeviceRegistry 🧲 device event → vp-app への bridge）
    // =========================================================================
    // EventBus の `devices.*` event (device 接続/切断/操作入力) を Unison wire の `DeviceEvent` に
    // 変換して push する単機能 channel。 daemon-repo と違い method 分岐は無く、 接続 = 購読
    // (canvas channel 方式)。 `devices_event_bus` が Some (= feature midi + DeviceRegistry 稼働) のときのみ登録。
    if let Some(ref devices_event_bus) = state.devices_event_bus {
        let devices_event_bus = devices_event_bus.clone();
        // M2 follow-up: subscribe 時の registry snapshot 送信用に registry 本体も capture (midi のみ)。
        #[cfg(feature = "midi")]
        let devices = state.devices.clone();
        server
            .register_channel("daemon-device", {
                move |_ctx, stream| {
                    let event_bus = devices_event_bus.clone();
                    #[cfg(feature = "midi")]
                    let devices = devices.clone();
                    async move {
                        // フィードバック方向（LE-19）で full-duplex 化: 下り（DeviceEvent push）を
                        // 別 task に分け、main task は上り（webview → 機材の feedback event）専従。
                        // canvas channel の並行 send/recv と同じ実証済みパターン。
                        let channel = std::sync::Arc::new(UnisonChannel::new(stream));
                        // 接続即購読: devices.* を FilteredSubscription で受け、 DeviceEvent に変換して push。
                        // subscriber id は接続ごとにユニーク化する (= 複数 vp-app instance が同時購読
                        // しても EventBus の subscriptions メタデータが last-write-wins で衝突しない。
                        // broadcast 配信自体は receiver 独立で元々壊れないが、 subscriber_count を正確に保つ)。
                        let sub_id = format!("daemon-device-bridge-{}", uuid::Uuid::new_v4());
                        let sub = event_bus.subscribe(&sub_id, "devices.*").await;
                        let mut filtered =
                            crate::capability::eventbus::FilteredSubscription::new(sub);

                        // M2 follow-up: subscribe の「後」に現 registry を device_connected として snapshot
                        // 送信する。 これで vp-app は (再)接続直後に device 一覧を即得る (従来は次の hot-plug
                        // まで空)。 順序が subscribe→snapshot なので delta の取りこぼしは無く、 snapshot と
                        // delta が重複し得るが、 vp-app の apply_device_event は port_name で retain-then-push
                        // = 冪等なので吸収される。 registry lock は collect で解放してから送る (send を跨いで
                        // 保持しない)。
                        #[cfg(feature = "midi")]
                        if let Some(devices) = devices.as_ref() {
                            let devices_arc = {
                                let b = devices.read().await;
                                std::sync::Arc::clone(b.devices())
                            };
                            let entries: Vec<(String, bool, bool)> = {
                                let devs = devices_arc.read().await;
                                devs.values()
                                    .map(|d| (d.port_name.clone(), d.has_input, d.has_output))
                                    .collect()
                            };
                            // ⚠️ hold 状態を**この snapshot にも載せる**。載せないと、GUI を開き直した
                            // 直後だけ計器が空になり、次の hot-plug まで「掴んでいるか」が出ない
                            // （delta 側にだけ足すと再接続の窓で必ず抜ける）。
                            let mut snapshot: Vec<serde_json::Value> = Vec::new();
                            for (port_name, has_input, has_output) in entries {
                                let (held, reason) =
                                    devices.read().await.hold_state(&port_name).await;
                                snapshot.push(serde_json::json!({
                                    "kind": "device_connected",
                                    "port_name": port_name,
                                    "has_input": has_input,
                                    "has_output": has_output,
                                    "held": held,
                                    "hold_reason": reason,
                                }));
                            }
                            for payload in snapshot {
                                if channel.send_event("event", &payload).await.is_err() {
                                    return Ok(()); // client 切断
                                }
                            }
                        }
                        // 下り push task。
                        // TODO(Phase 2): FilteredSubscription は lag を silent skip する (eventbus.rs:39)。
                        // ControlEvent 高頻度時に lag 警告が出ないため、 必要なら Lagged 警告付きの
                        // 購読に差し替えるか buffer_size を調整する (daemon-repo は lag を warn 可視化)。
                        let push_channel = channel.clone();
                        let pusher = tokio::spawn(async move {
                            while let Some(cap_event) = filtered.recv().await {
                                let Some(device_event) =
                                    crate::daemon::protocol::DeviceEvent::from_capability_event(
                                        &cap_event.event_type,
                                        &cap_event.payload,
                                    )
                                else {
                                    continue;
                                };
                                let payload = match serde_json::to_value(&device_event) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        tracing::warn!("DeviceEvent serialize 失敗: {}", e);
                                        continue;
                                    }
                                };
                                if push_channel.send_event("event", &payload).await.is_err() {
                                    break; // client 切断
                                }
                            }
                        });

                        // 上り: vp-app からの `feedback` event（webview の場の状態 → 機材投影）。
                        // 切断（recv Err）で handler を畳む（pusher も道連れ）。
                        loop {
                            let msg = match channel.recv().await {
                                Ok(m) => m,
                                Err(_) => break, // client 切断
                            };
                            if msg.msg_type != MessageType::Event || msg.method != "feedback" {
                                continue;
                            }
                            #[cfg(feature = "midi")]
                            if let Some(devices) = devices.as_ref() {
                                let Ok(value) = msg.payload_as_value() else {
                                    continue;
                                };
                                match serde_json::from_value::<
                                    crate::daemon::protocol::FleetFeedback,
                                >(value)
                                {
                                    Ok(fb) => devices.read().await.apply_feedback(&fb).await,
                                    Err(e) => {
                                        tracing::warn!("fleet feedback decode 失敗: {}", e);
                                    }
                                }
                            }
                        }
                        pusher.abort();
                        Ok(())
                    }
                }
            })
            .await;
    }

    // Daemon-Usage Channel（engine usage meter — 5 エンジンのサブスク usage を vp-app へ）
    register_usage_channel(server, state.usage.clone()).await;

    // =========================================================================
    // Device Channel（agent → daemon: CoreMIDI hot-plug 報告、doc 26 §2 channel_id=2）
    // =========================================================================
    // request-dispatch 型 channel。macOS menu bar agent (Swift
    // `CoreMIDIWatcher`) が `ReportDevice` を送り、DeviceRegistry registry を更新する。
    // Model D (doc 25): hot-plug authority = agent。daemon は polling を回さない。
    #[cfg(feature = "midi")]
    if let Some(ref devices) = state.devices {
        let devices = devices.clone();
        server
            .register_channel("device", {
                move |_ctx, stream| {
                    let devices = devices.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);
                        loop {
                            let msg = match channel.recv().await {
                                Ok(msg) => msg,
                                Err(_) => break,
                            };

                            if msg.msg_type != MessageType::Request {
                                continue;
                            }

                            let payload = msg.payload_as_value().unwrap_or_default();
                            let method = msg.method.clone();
                            let request_id = msg.id;

                            let response = match method.as_str() {
                                "report_device" => {
                                    handle_device_report(&devices, request_id, payload).await
                                }
                                _ => ChannelMessage::err(
                                    request_id,
                                    format!("不明なメソッド: device.{}", method),
                                ),
                            };

                            if send_channel_response(&channel, &method, response)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(())
                    }
                }
            })
            .await;
    }

    // =========================================================================
    // Registry Channel（稼働 repo の read-only 照会）
    // =========================================================================
    //
    // doc 44 P1 (fold-in) 以前は「repo 自己登録 — QUIC 永続接続による即時登録・即時死亡検出」
    // の control plane で、register / unregister / heartbeat / lanes/* を受けて daemon 側の
    // running_repos / lane_registry / process_presence を維持していた。
    //
    // fold-in で repo が daemon プロセス内に入り、自己登録しに来る repo が消滅した。
    // 上記 state の維持は起動元（`start_process` / `publish_lanes`）が直接行う daemon-canonical
    // に移ったため、repo 向け method 群と切断時の後始末は撤去した。
    //
    // channel 自体は `list`（`vp ps` 相当を MCP / 外部 client から引く read-only 面。
    // schema/vp-daemon.kdl に記述あり）のために残す。
    if let Some(ref running_repos) = state.running_repos {
        let running_repos = running_repos.clone();
        server
            .register_channel("registry", {
                move |_ctx, stream| {
                    // doc 44 P1 (fold-in): repo 向けの register / unregister / heartbeat /
                    // lanes/* は撤去した（自己登録しに来る repo プロセスが存在しない）。
                    // 残るのは read-only の `list` だけなので、依存も running_repos 1 本。
                    let running_repos = running_repos.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);

                        loop {
                            let msg = match channel.recv().await {
                                Ok(msg) => msg,
                                Err(_) => break, // 切断
                            };

                            if msg.msg_type != MessageType::Request {
                                continue;
                            }

                            let method = msg.method.clone();
                            let request_id = msg.id;

                            match method.as_str() {
                                "list" => {
                                    let list = registry_process_snapshot(&running_repos).await;
                                    if channel
                                        .send_response(
                                            request_id,
                                            "list",
                                            &serde_json::json!({"processes": list}),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                _ => {
                                    let _ = send_refusal(
                                        &channel,
                                        request_id,
                                        &method,
                                        &format!("不明なメソッド: registry.{}", method),
                                    )
                                    .await;
                                }
                            }
                        }

                        // doc 44 P1 (fold-in): repo 切断時の自動除去は撤去した。
                        // `registered_name` を立てる `register` が無くなったため到達不能で、
                        // かつ repo の生存は Daemon 自身の `RepoRuntimes` が持つ
                        // （切断という状態が存在しない = map に居るか居ないか）。

                        Ok(())
                    }
                }
            })
            .await;
    }

    // L2 (doc 27 §5-3): events channel — event log の emit / query。
    // agent の episodic memory（CLI `vp events` / 将来 agent peer / vp-app が consume）。always-on
    // daemon が in-memory ring を保持し、emit は誰でも push、query は `since` cursor 以降を古い順に返す。
    {
        let event_log = state.event_log.clone();
        server
            .register_channel("events", {
                move |_ctx, stream| {
                    let event_log = event_log.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);
                        loop {
                            let msg = match channel.recv().await {
                                Ok(msg) => msg,
                                Err(_) => break, // 切断
                            };
                            if msg.msg_type != MessageType::Request {
                                continue;
                            }
                            let payload = msg.payload_as_value().unwrap_or_default();
                            let request_id = msg.id;
                            match msg.method.as_str() {
                                "emit" => {
                                    let kind = payload["kind"].as_str().unwrap_or("").to_string();
                                    let source = payload["source"].as_str().map(|s| s.to_string());
                                    let data = payload
                                        .get("data")
                                        .cloned()
                                        .unwrap_or(serde_json::Value::Null);
                                    if kind.is_empty() {
                                        let _ = send_refusal(
                                            &channel,
                                            request_id,
                                            "emit",
                                            "kind は必須",
                                        )
                                        .await;
                                        continue;
                                    }
                                    let seq = event_log.emit(kind, source, data).await;
                                    if channel
                                        .send_response(
                                            request_id,
                                            "emit",
                                            &serde_json::json!({ "seq": seq }),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                "query" => {
                                    let since = payload["since"].as_u64().unwrap_or(0);
                                    let limit = payload["limit"].as_u64().unwrap_or(0) as usize;
                                    let events = event_log.query(since, limit).await;
                                    if channel
                                        .send_response(
                                            request_id,
                                            "query",
                                            &serde_json::json!({ "events": events }),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                other => {
                                    let _ = send_refusal(
                                        &channel,
                                        request_id,
                                        other,
                                        &format!("不明なメソッド: events.{}", other),
                                    )
                                    .await;
                                }
                            }
                        }
                        Ok(())
                    }
                }
            })
            .await;
    }

    // daemon control Channel（repos mutation: CLI → Daemon 直接 Unison）
    //
    // control plane 一元化: repos は daemon 権威 (db/machine) なので、 CLI は repo を経由せず
    // daemon に直接 Unison RPC する。 registry (repo 自己登録専用) とは責務を分離した
    // 別 channel にする。 daemon_cap 不在 (= 非 daemon mode) なら登録しない。
    if let Some(ref daemon_cap) = state.daemon_cap {
        let daemon_cap = daemon_cap.clone();
        // ACTIONS の cache は `run_daemon` の 30s poller と同一 Arc（`assemble` で plumb 済）。
        let creo_actions = state.creo_actions.clone();
        // 艦隊スイッチ（`devices/midi`）の宛先。midi 無し build では常に None。
        #[cfg(feature = "midi")]
        let machine_devices: MidiDevices = state.devices.clone();
        #[cfg(not(feature = "midi"))]
        let machine_devices: MidiDevices = None;
        server
            .register_channel("daemon-control", {
                move |_ctx, stream| {
                    let daemon_cap = daemon_cap.clone();
                    let creo_actions = creo_actions.clone();
                    let machine_devices = machine_devices.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);
                        loop {
                            let msg = match channel.recv().await {
                                Ok(msg) => msg,
                                Err(_) => break, // 切断
                            };
                            if msg.msg_type != MessageType::Request {
                                continue;
                            }
                            let payload = msg.payload_as_value().unwrap_or_default();
                            let method = msg.method.clone();
                            let request_id = msg.id;
                            // 成功時 result JSON、失敗時は Error frame（send_result、doc 27 §3.4.7）。
                            let result = handle_daemon_control(
                                &daemon_cap,
                                &creo_actions,
                                &machine_devices,
                                &method,
                                payload,
                            )
                            .await;
                            if send_result(&channel, request_id, &method, result)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(())
                    }
                }
            })
            .await;
    }

    // =========================================================================
    // Wire Channel (L0 portless B-4: 旧 daemon_wire::call の HTTP relay 先を unison 化)
    //
    // `daemon_wire::call` (repo→daemon の wire/delegation transport) を HTTP `POST /api/wire/*`
    // `/api/delegation/*` から本 channel に移行 (doc 27 §62「全通信 unison」)。method は
    // "wire/<m>" / "delegation/<m>" の prefix 分岐で各 store dispatch に振る (`handle_wire_channel`)。
    // store は `assemble` で plumb された daemon 中央 store。未初期化 (store=None) では
    // 各 method が error を返す (= 旧 HTTP handler の「store not initialized」と等価)。
    // =========================================================================
    server
        .register_channel("wire", {
            let state = state.clone();
            move |_ctx, stream| {
                let state = state.clone();
                async move {
                    // repo は永続 link の 1 channel に全 wire request を多重化する (daemon_wire.rs の
                    // fd leak 根治)。 直列 loop のままだと wire/recv long-poll (≤25s) の await 中に
                    // 同一 channel の後続 request (wire/send 等) を読めず塞ぐため、 request ごとに
                    // spawn して並行処理する。 応答は message id で対応付くので順序保証は不要、
                    // 送信は UnisonStream 内部の Mutex で frame 単位に直列化される。
                    let channel = Arc::new(UnisonChannel::new(stream));
                    loop {
                        let msg = match channel.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // 切断
                        };
                        if msg.msg_type != MessageType::Request {
                            continue;
                        }
                        let payload = msg.payload_as_value().unwrap_or_default();
                        let method = msg.method.clone();
                        let request_id = msg.id;
                        let state = state.clone();
                        let channel = Arc::clone(&channel);
                        tokio::spawn(async move {
                            // 成功時 result JSON、失敗時は Error frame（send_result、doc 27 §3.4.7）。
                            // federation の受け口でもあるが例外は作らない — 古い相手は旧形式でも
                            // Error frame でも同じく relay に回し、断る wire/send は何も保存して
                            // いない（handle_wire_channel の ⚠️）。
                            let result = handle_wire_channel(&state, &method, payload).await;
                            // 送信失敗 = 接続断。 loop 側の recv Err で channel ごと終了するため
                            // ここでは無視してよい。
                            let _ = send_result(&channel, request_id, &method, result).await;
                        });
                    }
                    Ok(())
                }
            }
        })
        .await;

    // =========================================================================
    // Link Channel (doc 86): MCP `editor_fields` / `editor_values` / `editor_set` の着地点。
    //
    // 面（creo-ui site / vp-app webview）は HTTP `/link` の WebSocket で daemon に繋がり、AI は
    // この channel から active な面（`surface` 指定も可）へ届く。data plane = `DaemonState::link`。
    // 旧経路（repo "process" channel の editor_* → EditorCommand broadcast → vp-app が JS 評価）は
    // 面が vp-app 1 つという前提の上に在ったので撤去し、layout_* だけがそこに残る。
    // =========================================================================
    server
        .register_channel("link", {
            let state = state.clone();
            move |_ctx, stream| {
                let state = state.clone();
                async move {
                    let channel = UnisonChannel::new(stream);
                    loop {
                        let msg = match channel.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // 切断
                        };
                        if msg.msg_type != MessageType::Request {
                            continue;
                        }
                        let payload = msg.payload_as_value().unwrap_or_default();
                        let method = msg.method.clone();
                        let request_id = msg.id;
                        // 成功時 result JSON、失敗時は Error frame（send_result、doc 27 §3.4.7）。
                        let result =
                            crate::daemon::link::handle_link_channel(&state.link, &method, payload)
                                .await;
                        if send_result(&channel, request_id, &method, result)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(())
                }
            }
        })
        .await;
}

/// QUIC 面 liveness watchdog + self-heal (2026-07-12、 mem_1CcvYA5TRF4EcFafbyKqPg)。
///
/// 観測された故障モード: HTTP 面は生存したまま QUIC accept が wedge し、 repo uplink /
/// wire / repo-proxy が全滅する「片肺死」。 `quic.start()` は club-unison 内で永久 block
/// するため VP 側で Err として catch できず、 HTTP ベースの health check でも検知不能だった。
///
/// この watchdog は自プロセスの QUIC :port へ周期的に fresh self-connect し、 accept path の
/// 生存を probe する。 連続 `MAX_FAILURES` 回失敗 = 片肺死と判定し、 loud log の後 process::exit
/// する。 supervisor (macOS launchd KeepAlive / systemd) が fresh 再起動して回復する
/// (「プロセスは死ぬがコンテキストは蘇る」 — repo は setsid 分離で生存、 lane claude は --resume)。
///
/// false-positive で健全な daemon を殺さないための保険:
/// - 起動直後は `STARTUP_GRACE` の猶予 (bind 完了直後の未 ready 状態を数えない)
/// - `MAX_FAILURES` **連続** 失敗のみ発火 (単発 transient は counter を reset)
/// - probe は `PROBE_TIMEOUT` で cap
/// - env `VP_DISABLE_QUIC_WATCHDOG` で無効化 (誤検知時の escape hatch)
async fn quic_liveness_watchdog(port: u16) {
    if std::env::var_os("VP_DISABLE_QUIC_WATCHDOG").is_some() {
        tracing::info!(
            "QUIC liveness watchdog は VP_DISABLE_QUIC_WATCHDOG により無効化されています"
        );
        return;
    }
    const STARTUP_GRACE: Duration = Duration::from_secs(30);
    const PROBE_INTERVAL: Duration = Duration::from_secs(30);
    const MAX_FAILURES: u32 = 3;

    tokio::time::sleep(STARTUP_GRACE).await;
    let addr = format!("[::1]:{port}");
    tracing::info!(
        "QUIC liveness watchdog 起動 (probe 先={addr}、 間隔={}s)",
        PROBE_INTERVAL.as_secs()
    );
    let mut consecutive: u32 = 0;
    loop {
        tokio::time::sleep(PROBE_INTERVAL).await;
        // probe_quic_once は内部 timeout で自己完結する (ハング時も disconnect まで到達し
        // socket を leak しない)。 ここで外側 timeout を重ねない。
        match probe_quic_once(&addr).await {
            Ok(()) => {
                if consecutive > 0 {
                    tracing::info!("QUIC liveness probe 回復 ({} 回連続失敗の後)", consecutive);
                }
                consecutive = 0;
            }
            Err(e) => {
                consecutive += 1;
                tracing::warn!("QUIC liveness probe 失敗 ({consecutive}/{MAX_FAILURES}): {e}");
            }
        }
        if consecutive >= MAX_FAILURES {
            tracing::error!(
                "QUIC 面の wedge を検知 ({MAX_FAILURES} 回連続 probe 失敗)。 self-heal: supervisor \
                 による fresh 再起動のため exit します (mem_1CcvYA5TRF4EcFafbyKqPg)"
            );
            // tracing subscriber の flush 猶予を少し与えてから exit する。
            tokio::time::sleep(Duration::from_millis(200)).await;
            std::process::exit(70); // EX_SOFTWARE — supervisor (launchd KeepAlive) が relaunch する
        }
    }
}

/// 自プロセスの QUIC `:port` へ fresh connect + channel open で accept path の生存を確認する。
///
/// 観測された故障は `client.connect()` レベルの「Failed to establish QUIC connection」だったため、
/// connect が最も忠実な liveness 信号。 加えて `open_channel` で stream accept path も exercise する
/// (registry handler は subscribe 前の切断を `Ok(())` として扱うので即 disconnect は無害)。
///
/// ⚠️ QUIC(UDP) は TCP と違い dead port への connect が即失敗せず handshake timeout まで
/// ハングする (RST が無い)。 そのため timeout は **内部** に持ち、 ハング時も必ず `disconnect()`
/// に到達させて UDP socket leak を防ぐ (drop 任せでは socket が残る、 daemon_wire.rs module doc 参照)。
async fn probe_quic_once(addr: &str) -> Result<(), String> {
    const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
    const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(3);

    // QUIC(rustls) は CryptoProvider install が前提 (install 済みなら no-op)。
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let transport = unison::network::quic::QuicClient::builder()
        .trust_anchors(unison::network::TrustAnchors::SkipVerification)
        .build()
        .map_err(|e| format!("probe client build 失敗: {e}"))?;
    let client = unison::ProtocolClient::new(transport);
    let inner = async {
        client
            .connect(addr)
            .await
            .map_err(|e| format!("connect 失敗: {e}"))?;
        client
            .open_channel("registry")
            .await
            .map_err(|e| format!("open_channel 失敗: {e}"))?;
        Ok::<(), String>(())
    };
    let result = match tokio::time::timeout(PROBE_TIMEOUT, inner).await {
        Ok(r) => r,
        Err(_) => Err(format!(
            "probe timeout ({}s 無応答)",
            PROBE_TIMEOUT.as_secs()
        )),
    };
    // 成否に関わらず接続を解放 (UDP socket leak 防止)。 disconnect 自体のハングにも上限。
    let _ = tokio::time::timeout(DISCONNECT_TIMEOUT, client.disconnect()).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    // mem_1CewV2A7phkmfC4rgi1NxC: source identity must reach the registry policy unchanged.
    #[test]
    fn codex_console_report_forwarding_preserves_identity() {
        for engine in [
            serde_json::json!("codex"),
            serde_json::json!(7),
            serde_json::Value::Null,
        ] {
            for session in [serde_json::json!(2), serde_json::json!("invalid")] {
                let original = serde_json::json!({"repo":"vp", "lane":"lead", "session_id":"thread-id", "event":"issued", "engine":engine, "session":session});
                let fwd = forward_conversation_report("vp/root", &original);
                assert_eq!(fwd["lane"], "vp/root");
                for key in ["engine", "session", "session_id", "event"] {
                    assert_eq!(
                        fwd.get(key),
                        original.get(key),
                        "relay must preserve {key}, including malformed input for the receiver to reject"
                    );
                }
            }
        }
    }
    use std::sync::Arc;

    // =====================================================================
    // daemon control Channel — repos mutation dispatch (handle_daemon_control)
    //
    // QUIC server を立てず handler 関数を直接呼ぶ Small test。 dispatch が
    // RepoManagerCapability を正しく叩き、 in-memory 状態に反映されることを検証する。
    // (DB 真実源化は PR-C、 ここでは vpdb=None なので persist は repos.kdl no-op)
    // =====================================================================

    #[cfg(feature = "midi")]
    #[tokio::test]
    async fn midi_use_reports_disconnected_and_rejects_unconfirmed_device_changes() {
        let cap = Arc::new(RwLock::new(crate::capability::RepoManagerCapability::new()));
        let registry = Arc::new(RwLock::new(crate::devices::DeviceRegistry::new(Arc::new(
            crate::capability::eventbus::EventBus::new(),
        ))));
        let devices = Some(Arc::clone(&registry));
        let actions = crate::creo::client::CreoActionsCache::new();
        let status = handle_daemon_control(
            &cap,
            &actions,
            &devices,
            "devices/midi-use",
            serde_json::json!({}),
        )
        .await
        .unwrap();
        assert_eq!(status["connected"], false);
        assert!(status["snapshot"].is_null());
        let invalid = handle_daemon_control(
            &cap,
            &actions,
            &devices,
            "devices/midi-use",
            serde_json::json!({"set":{"gear_id":"roto","enabled":true}}),
        )
        .await;
        assert!(invalid.unwrap_err().contains("expected_revision"));
        let disconnected = handle_daemon_control(&cap, &actions, &devices, "devices/midi-use", serde_json::json!({"set":{"gear_id":"roto","enabled":true,"expected_revision":3,"takeover":true}})).await;
        assert!(disconnected.is_err());
        assert!(registry.read().await.midi_snapshot.is_none());
    }

    fn new_daemon_cap() -> Arc<RwLock<crate::capability::RepoManagerCapability>> {
        Arc::new(RwLock::new(crate::capability::RepoManagerCapability::new()))
    }

    /// dispatch の薄い wrapper。ここの test は repos / lanes の面だけを見るので、
    /// ACTIONS の cache は毎回まっさらな物を渡す（`actions/save` の検証は
    /// `creo::client` 側の unit test が持つ）。
    async fn control(
        cap: &Arc<RwLock<crate::capability::RepoManagerCapability>>,
        method: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        handle_daemon_control(
            cap,
            &crate::creo::client::CreoActionsCache::new(),
            &None,
            method,
            payload,
        )
        .await
    }

    // =====================================================================
    // QUIC liveness watchdog — probe の故障検知方向 (safety-critical)
    //
    // watchdog の最悪の regression は「健全な daemon を false-positive で殺す」こと。
    // それを防ぐ根幹は「probe が本当に死んでいる時だけ Err を返す」= 死を正しく死と
    // 判定できること。 誰も listen していない port への probe が、 probe **内部** の timeout で
    // 自己完結して Err を返す (= 外側でハングしない) ことを検証する。 QUIC(UDP) は dead port へ
    // の connect が RST を返さずハングするため、 内部 timeout が効くことがこのテストの主眼。
    // 逆方向 (生きた server で Ok) は実 daemon 差替で検証する。
    // =====================================================================
    #[tokio::test]
    async fn probe_quic_fails_on_unbound_port() {
        // 誰も bind していない高位 port。 QUIC connect はハングするが probe 内部 timeout (8s) で
        // Err に落ちるはず。 外側 15s guard は「内部 timeout が効かず無限ハング」の回帰検出用。
        let addr = "[::1]:59321";
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            super::probe_quic_once(addr),
        )
        .await;
        assert!(
            result.is_ok(),
            "probe が 15s 以内に返らなかった — 内部 timeout が効いていない (socket leak / 無限ハングの回帰)"
        );
        assert!(
            result.unwrap().is_err(),
            "unbound port への probe は Err を返すべき (死を死と判定できる = self-heal の前提)"
        );
    }

    #[tokio::test]
    async fn daemon_control_add_list_remove() {
        let cap = new_daemon_cap();
        // add_repo は path.is_dir() を要求するので実在 dir (temp_dir) を使う
        let path = std::env::temp_dir().to_string_lossy().to_string();

        // add → 追加された RepoInfo が返る
        let added = control(
            &cap,
            "repos/add",
            serde_json::json!({"name": "wc-test", "path": path}),
        )
        .await
        .expect("add ok");
        assert_eq!(added["name"], "wc-test");

        // list に反映される
        let list = control(&cap, "repos/list", serde_json::json!({}))
            .await
            .expect("list ok");
        let arr = list.as_array().expect("list is array");
        assert!(
            arr.iter().any(|p| p["name"] == "wc-test"),
            "added repo が list に出る"
        );

        // remove (add と同じ path → 同じ正規化キーで削除)
        control(&cap, "repos/remove", serde_json::json!({"path": path}))
            .await
            .expect("remove ok");
        let list2 = control(&cap, "repos/list", serde_json::json!({}))
            .await
            .expect("list ok");
        assert!(list2.as_array().unwrap().is_empty(), "remove 後は空になる");
    }

    #[tokio::test]
    async fn daemon_control_unknown_method_errors() {
        let cap = new_daemon_cap();
        let r = control(&cap, "repos/bogus", serde_json::json!({})).await;
        assert!(r.is_err(), "未知 method は Err");
    }

    // =====================================================================
    // doc 45 段 4 — HTTP 撤去後の daemon-control 振る舞い固定
    //
    // 段 2 / 段 3 では「新面（Unison）が旧面（HTTP route）と同じ答えを返す」を
    // 突き合わせで担保していた。段 4 で HTTP route を落としたので、突き合わせる
    // 相手が消える。**parity テストが担保していた中身（合成 update の意味論 /
    // lanes の filter+sort / reorder の並び / snapshot の写し方）は Unison 入口に
    // 対して直接固定し直す** — 旧面が消えたからといって期待値まで消すと、
    // 移行で守ったものが黙って外れる。
    //
    // 実装は `daemon::control_ops` の共有関数（apply_repo_update / collect_lanes /
    // resolve_create_lane_args）1 本なので、ここが落ちるのは振る舞いが動いた時。
    // =====================================================================

    /// `repos/update` が rename + enabled を 1 往復で適用する（旧 HTTP の合成 update）。
    #[tokio::test]
    async fn daemon_control_repos_update_applies_rename_and_enabled() {
        let path = std::env::temp_dir().to_string_lossy().to_string();
        let cap = new_daemon_cap();
        control(
            &cap,
            "repos/add",
            serde_json::json!({"name": "update-target", "path": path}),
        )
        .await
        .expect("add ok");

        control(
            &cap,
            "repos/update",
            serde_json::json!({"path": path, "name": "renamed", "enabled": false}),
        )
        .await
        .expect("update ok");

        let after = control(&cap, "repos/list", serde_json::json!({}))
            .await
            .expect("list ok");
        assert_eq!(after[0]["name"], "renamed", "rename が効いている");
        assert_eq!(after[0]["enabled"], false, "disable が効いている");

        // 「何も指定しない update」は Err（黙って成功にしない）。旧 HTTP の 400 と同じ意味論。
        let empty = control(&cap, "repos/update", serde_json::json!({"path": path})).await;
        assert_eq!(
            empty.unwrap_err(),
            "No fields to update",
            "field 無し update は明示エラー"
        );
    }

    /// `lanes/list` の filter（repo / lane / agent）と表示順を固定する。
    ///
    /// **空 registry では filter も sort も無仕事になる**ので、複数 repo × 複数 lane を
    /// 実際に積んでから確認する。並びは repo 名昇順 → 同 repo 内は開発起点 (root) 先 →
    /// 続いて created_at 昇順。
    #[tokio::test]
    async fn daemon_control_lanes_list_filters_and_sorts() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

        let cap = new_daemon_cap();

        // registry を直接埋める（repo の publish を模す）。repo 名 / created_at / agent を
        // わざと逆順・混在で入れて、sort と filter が実際に仕事をする状態を作る。
        let mk = |repo: &str, name: &str, created_at: &str, agent: &str| LaneInfo {
            id: Default::default(),
            address: LaneAddress::new(repo, name),
            state: LaneState::Running,
            agent: agent.to_string(),
            created_at: created_at.to_string(),
            pid: Some(4321),
            cwd: "/tmp".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        {
            let registry = cap.read().await.lane_registry_ref();
            let mut registry = registry.write().await;
            registry.insert(
                "/repos/zeta".to_string(),
                vec![
                    mk("zeta", "later", "2026-07-02T00:00:00Z", "shell"),
                    mk("zeta", "lead", "2026-07-03T00:00:00Z", "claude"),
                    mk("zeta", "earlier", "2026-07-01T00:00:00Z", "claude"),
                ],
            );
            registry.insert(
                "/repos/alpha".to_string(),
                vec![mk("alpha", "lead", "2026-07-01T00:00:00Z", "claude")],
            );
        }

        // (payload, 期待する lane 名の並び)
        let cases: [(serde_json::Value, Vec<&str>); 5] = [
            (
                serde_json::json!({}),
                // alpha/main → zeta/main（開発起点先）→ earlier → later（created_at 昇順）
                vec!["lead", "lead", "earlier", "later"],
            ),
            (
                serde_json::json!({"repo": "zeta"}),
                vec!["lead", "earlier", "later"],
            ),
            (
                serde_json::json!({"agent": "claude"}),
                vec!["lead", "lead", "earlier"],
            ),
            (serde_json::json!({"lane": "lead"}), vec!["lead", "lead"]),
            (serde_json::json!({"repo": "nonexistent"}), vec![]),
        ];

        for (payload, expected) in cases {
            let resp = control(&cap, "lanes/list", payload.clone())
                .await
                .expect("lanes/list ok");
            let names: Vec<&str> = resp["lanes"]
                .as_array()
                .expect("lanes は配列")
                .iter()
                .map(|l| l["address"]["name"].as_str().unwrap_or("?"))
                .collect();
            assert_eq!(names, expected, "lanes/list {payload} の filter + 並び");
            assert_eq!(
                resp["count"],
                serde_json::json!(expected.len()),
                "count は lanes の長さと一致する"
            );
        }
    }

    /// `repos/sync` は ghost 無しなら `{removed: []}` を返す（旧 HTTP と同じ形）。
    #[tokio::test]
    async fn daemon_control_repos_sync_returns_removed_list() {
        let cap = new_daemon_cap();
        let resp = control(&cap, "repos/sync", serde_json::json!({}))
            .await
            .expect("sync ok");
        assert_eq!(resp["removed"], serde_json::json!([]), "ghost 無しなら空");
    }

    /// `registry.list` の snapshot が `RunningRepo` の Serialize をそのまま写すこと。
    ///
    /// vp-app の `list_processes`（sidebar の runtime port join + Activity の稼働数）が
    /// 依存する面。旧 HTTP route と同じ `running_repos` map / 同じ Serialize を通るので、
    /// ここが割れる時は「JSON への写し方に手が入った」場合に限られる。
    #[tokio::test]
    async fn registry_list_snapshot_carries_name_and_port() {
        let cap = new_daemon_cap();
        // capability と registry channel が共有する map に直接置く（start_process は
        // 実際に repo を起こしてしまうので、ここでは snapshot の写し方だけを見る）。
        let running = cap.read().await.running_processes_ref();
        running.write().await.insert(
            "/tmp/snapshot-proc".to_string(),
            RunningRepo {
                repo_name: "snapshot-proc".to_string(),
                port: 33000,
                pid: 4242,
                repo_path: "/tmp/snapshot-proc".into(),
            },
        );

        let snapshot = registry_process_snapshot(&running).await;
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0]["repo_name"], "snapshot-proc");
        assert_eq!(snapshot[0]["port"], 33000);
        assert_eq!(snapshot[0]["pid"], 4242);
    }

    /// `repos/reorder` が指定した順に repo を並べ替える。
    ///
    /// vp-app の sidebar D&D が通る面。`ord` は表示順の canonical なので、
    /// ここが壊れると「並べ替えたのに戻る」形で表に出る。
    #[tokio::test]
    async fn daemon_control_reorder_orders_repos() {
        // 実在 dir が 2 つ要る（add_repo は path.is_dir() を要求する）。
        // TempDir なので test 終了時に消える（固定 path にすると再実行で残骸を拾う）。
        let base = tempfile::tempdir().expect("tempdir");
        let first = base.path().join("alpha");
        let second = base.path().join("beta");
        std::fs::create_dir_all(&first).expect("mkdir alpha");
        std::fs::create_dir_all(&second).expect("mkdir beta");
        let first = first.to_string_lossy().to_string();
        let second = second.to_string_lossy().to_string();

        let cap = new_daemon_cap();
        for (name, path) in [("alpha", &first), ("beta", &second)] {
            control(
                &cap,
                "repos/add",
                serde_json::json!({"name": name, "path": path}),
            )
            .await
            .expect("add ok");
        }

        // 逆順に並べ替える。
        control(
            &cap,
            "repos/reorder",
            serde_json::json!({ "paths": [second, first] }),
        )
        .await
        .expect("reorder ok");

        let list = control(&cap, "repos/list", serde_json::json!({}))
            .await
            .expect("list ok");
        let names: Vec<&str> = list
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|p| p["name"].as_str())
            .collect();
        assert_eq!(names, ["beta", "alpha"], "指定した順に並ぶこと");
    }

    /// mutation 系 RPC の必須 field 欠落は Err（daemon の状態を触る前に弾く）。
    #[tokio::test]
    async fn daemon_control_new_methods_require_their_fields() {
        let cap = new_daemon_cap();
        for (method, payload) in [
            ("repos/update", serde_json::json!({})),
            ("repos/restart", serde_json::json!({})),
            ("repos/pointview", serde_json::json!({})),
            ("lanes/create", serde_json::json!({"path": "/tmp"})),
            ("lanes/set_active", serde_json::json!({"path": "/tmp"})),
        ] {
            assert!(
                control(&cap, method, payload).await.is_err(),
                "{method} は必須 field 欠落を Err にする"
            );
        }
    }

    /// `lanes/create` の省略時 default 導出（旧 HTTP route と共有していた calc）。
    #[test]
    fn create_lane_defaults_are_derived() {
        use crate::daemon::control_ops::resolve_create_lane_args;

        let (branch, agent) = resolve_create_lane_args("sub", None, None);
        assert_eq!(
            branch, "wip/sub",
            "branch 未指定なら `wip/<name>` を導出する（branch-step、旧 `<user>/<name>`）"
        );
        assert!(
            !agent.is_empty(),
            "agent 未指定でも default が入る: {agent}"
        );

        // 明示指定はそのまま通る。空白のみの branch は未指定と同じ扱い。
        let (branch, agent) = resolve_create_lane_args("sub", Some("feat/x"), Some("shell"));
        assert_eq!((branch.as_str(), agent.as_str()), ("feat/x", "shell"));
        let (branch, _) = resolve_create_lane_args("sub", Some("   "), None);
        assert_eq!(branch, "wip/sub", "空白 branch は導出に落ちる");
        // name の前後空白は導出前に落とす（旧 sanitize が trim していた挙動を保つ）
        let (branch, _) = resolve_create_lane_args(" foo ", None, None);
        assert_eq!(branch, "wip/foo");
    }

    #[tokio::test]
    async fn daemon_control_add_missing_field_errors() {
        let cap = new_daemon_cap();
        // name 欠落 → Err
        let r = control(&cap, "repos/add", serde_json::json!({"path": "/tmp"})).await;
        assert!(r.is_err(), "name 欠落は Err");
    }

    #[test]
    fn test_daemon_state_new() {
        let state = DaemonState::new();
        // 起動時刻は RFC 3339 の String（9-2 PR-1 で `Instant` を置換）。現在に近いことを確認
        let t = chrono::DateTime::parse_from_rfc3339(&state.started_at)
            .expect("started_at は RFC 3339")
            .with_timezone(&chrono::Utc);
        assert!(
            (chrono::Utc::now() - t).num_seconds().abs() < 5,
            "started_at が現在時刻から離れすぎている: {}",
            state.started_at
        );
    }

    /// 9-2 PR-1 の本体 — `assemble` が「渡した実体」をそのまま結線していること。
    ///
    /// doc 63 §6「共有実体」: `-D warnings` は孤児 field を検出するが**同じ型の別実体**は
    /// 検出できない。組み立て口の中で `HubFederationStatus::new()` を作り直しても compile は
    /// 通り、health は初期値を永遠に返す。だから渡した側を**非初期値へ動かして**、state 側から
    /// 同じ値が見えることで固定する（`Arc::ptr_eq` は補助）。
    ///
    /// mutation で赤を実測: `hub_status` を `new()` で作り直す / `shutdown_token` を `new()` で
    /// 作り直す / `process_presence` を空 map で埋める — いずれもここだけが落ちる。
    #[tokio::test]
    async fn assemble_projects_the_given_instances() {
        use crate::capability::{ActorRegistry, RepoManagerCapability, UpdateCapability};
        use crate::daemon::hub_client::{
            HubAuthState, HubAuthStatus, HubFederationState, HubFederationStatus, HubNodesCache,
            NodeEntry,
        };

        // ── 部品（production と同じ所有元から）────────────────────────────
        let repo_manager = Arc::new(RwLock::new(RepoManagerCapability::new()));
        // `new()` は `gh auth token` を subprocess で叩くので test 用 constructor を使う
        let update = Arc::new(RwLock::new(UpdateCapability::new_for_test()));
        let machine_capabilities = Arc::new(
            crate::daemon::machine_capabilities::MachineCapabilities::new(
                repo_manager.clone(),
                update.clone(),
            ),
        );
        let hub_status = HubFederationStatus::new();
        let hub_nodes = HubNodesCache::new();
        let hub_auth = HubAuthStatus::new();
        let creo_actions = crate::creo::client::CreoActionsCache::new();
        let shutdown_token = tokio_util::sync::CancellationToken::new();
        let actor_registry = Arc::new(RwLock::new(ActorRegistry::new()));
        let control_channels: ControlChannels =
            Arc::new(crate::repo::repo_registry::RepoRuntimes::new());
        let canvas_routers: crate::repo::topic_router::CanvasRouters = Default::default();
        let (lane_change_tx, _) = tokio::sync::broadcast::channel::<String>(64);
        let wire_notifier = crate::capability::WireNotifier::new();
        let delivery_notify = Arc::new(tokio::sync::Notify::new());
        let started_at = "2026-09-10T00:00:00+00:00".to_string();
        // DB 系は mem db で実物を渡す（`None` を渡すと「`None` に固定した」mutation を素通しする）
        let db = crate::db::VpDb::connect_mem().await.expect("connect_mem");
        db.define_schema().await.expect("define_schema");
        let vpdb: crate::db::SharedVpDb = Arc::new(db);
        let wiremsg_store = crate::capability::WiremsgStore::new(Arc::new(vpdb.inner().clone()))
            .await
            .expect("WiremsgStore::new");
        let delegation_store =
            crate::capability::DelegationStore::new(Arc::new(vpdb.inner().clone()));
        let usage = Arc::new(crate::usage::UsageService::inert());

        let state = DaemonState::assemble(DaemonAssembly {
            machine_capabilities,
            hub_status: hub_status.clone(),
            hub_nodes: hub_nodes.clone(),
            hub_auth: hub_auth.clone(),
            creo_actions: creo_actions.clone(),
            shutdown_token: shutdown_token.clone(),
            actor_registry: actor_registry.clone(),
            started_at: started_at.clone(),
            vpdb: Some(vpdb.clone()),
            control_channels: control_channels.clone(),
            canvas_routers: canvas_routers.clone(),
            lane_change_tx: lane_change_tx.clone(),
            wiremsg_store: Some(wiremsg_store.clone()),
            wire_notifier: wire_notifier.clone(),
            delivery_notify: delivery_notify.clone(),
            delegation_store: Some(delegation_store),
            usage: usage.clone(),
        })
        .await;

        // usage meter: 渡した集約点そのもの（別実体だと passive / 周期 loop の値が channel に出ない）
        assert!(Arc::ptr_eq(&state.usage, &usage), "usage");

        // ── 渡した側を非初期値へ動かし、state 側から同じ値が見える ─────────
        hub_status.set(HubFederationState::Connected);
        assert_eq!(state.hub_status.get().as_str(), "connected", "hub_status");
        hub_auth.set(HubAuthState::Credentialed);
        assert_eq!(state.hub_auth.get().as_str(), "credentialed", "hub_auth");
        hub_nodes.set(vec![NodeEntry {
            node_id: "node-1".to_string(),
            endpoints: vec!["[::1]:12879".to_string()],
            handle: "@someone".to_string(),
            name: "someone".to_string(),
            registered_at: "2026-09-10T00:00:00Z".to_string(),
            connected: true,
        }]);
        assert_eq!(state.hub_nodes.get()[0].handle, "@someone", "hub_nodes");
        creo_actions.set(vec![crate::creo::client::CreoAction {
            id: "act-1".to_string(),
            text: "棚卸し 9-2 を進める".to_string(),
            done: false,
            bucket: "today".to_string(),
            order: "a0".to_string(),
            ..Default::default()
        }]);
        let snap = state.creo_actions.get();
        assert_eq!(
            (snap.rev, snap.items[0].id.as_str()),
            (1, "act-1"),
            "creo_actions"
        );
        update.write().await.seed_cached_release_for_test("999.0.0");
        assert_eq!(
            state
                .update
                .as_ref()
                .expect("update は MachineCapabilities から取り出す")
                .read()
                .await
                .cached_update_status(),
            (true, Some("999.0.0".to_string())),
            "update は MachineCapabilities.update と同一"
        );
        shutdown_token.cancel();
        assert!(
            state.shutdown_token.is_cancelled(),
            "shutdown_token は run_daemon の 1 本（新設した token では誰も止まらない）"
        );
        // lane_change_tx: 渡した Sender で送ると state 側の subscriber に届く（同じ channel）
        let mut rx = state.lane_change_tx.subscribe();
        lane_change_tx.send("/repos/vp".to_string()).expect("send");
        assert_eq!(
            rx.recv().await.expect("recv"),
            "/repos/vp",
            "lane_change_tx"
        );
        // presence: RepoManagerCapability 側で書いた値が state の view に見える
        repo_manager
            .read()
            .await
            .set_presence("/repos/vp", crate::capability::RepoPresenceState::Connected)
            .await;
        assert!(
            state
                .process_presence
                .as_ref()
                .expect("view は repo_manager から取り出す")
                .read()
                .await
                .contains_key("/repos/vp"),
            "process_presence は repo_manager の view（空 map で補っていない）"
        );
        assert_eq!(
            state.started_at, started_at,
            "started_at は渡した値そのもの"
        );

        // ── Arc 同一性（補助）──────────────────────────────────────────
        let rm = repo_manager.read().await;
        assert!(Arc::ptr_eq(
            state.running_repos.as_ref().unwrap(),
            &rm.running_processes_ref()
        ));
        assert!(Arc::ptr_eq(state.repos.as_ref().unwrap(), &rm.repos_ref()));
        assert!(Arc::ptr_eq(
            state.lane_registry.as_ref().unwrap(),
            &rm.lane_registry_ref()
        ));
        drop(rm);
        assert!(Arc::ptr_eq(
            state.daemon_cap.as_ref().unwrap(),
            &repo_manager
        ));
        assert!(Arc::ptr_eq(&state.actor_registry, &actor_registry));
        assert!(Arc::ptr_eq(&state.control_channels, &control_channels));
        assert!(Arc::ptr_eq(&state.canvas_routers, &canvas_routers));
        assert!(Arc::ptr_eq(
            state.delivery_notify.as_ref().unwrap(),
            &delivery_notify
        ));
        assert!(Arc::ptr_eq(state.vpdb.as_ref().unwrap(), &vpdb), "vpdb");
        // wire_notifier: agent ごとの Notify handle が同じ Arc なら同じ notifier
        assert!(
            Arc::ptr_eq(
                &state.wire_notifier.as_ref().unwrap().handle("a@b").await,
                &wire_notifier.handle("a@b").await
            ),
            "wire_notifier は渡した実体（別に new() すると wire_recv が起きない）"
        );
        // wiremsg_store / delegation_store: 渡したものが落ちていない（`None` 固定の mutation を検出）。
        // 同じ db の上なら別実体でも振る舞いは同じなので、ここは「渡した store で送った物が読める」まで。
        let store = state.wiremsg_store.as_ref().expect("wiremsg_store は Some");
        wiremsg_store
            .send_root("a@b", &["c@d".to_string()], serde_json::json!({"k": "v"}))
            .await
            .expect("send_root");
        assert_eq!(
            store.fetch_unread("c@d").await.expect("fetch_unread").len(),
            1,
            "渡した store で送った物が state 側の store から読める"
        );
        assert!(state.delegation_store.is_some(), "delegation_store は Some");
    }

    /// DeviceRegistry 🧲 は `MachineCapabilities.devices` の実体をそのまま共有する（feature = "midi"）。
    ///
    /// `with_devices` は使わない — `attach_fleet_inputs` が実機 MIDI を開ける
    /// （`build_test_daemon_state` と同じ理由）。registry を手で置いて結線だけを見る。
    #[cfg(feature = "midi")]
    #[tokio::test]
    async fn assemble_shares_devices_from_machine_capabilities() {
        use crate::capability::{ActorRegistry, RepoManagerCapability, UpdateCapability};

        let repo_manager = Arc::new(RwLock::new(RepoManagerCapability::new()));
        let update = Arc::new(RwLock::new(UpdateCapability::new_for_test()));
        let mut wc =
            crate::daemon::machine_capabilities::MachineCapabilities::new(repo_manager, update);
        let devices = Arc::new(RwLock::new(crate::devices::DeviceRegistry::new(Arc::new(
            crate::capability::eventbus::EventBus::new(),
        ))));
        wc.devices = Some(devices.clone());
        let (lane_change_tx, _) = tokio::sync::broadcast::channel::<String>(64);

        let state = DaemonState::assemble(DaemonAssembly {
            machine_capabilities: Arc::new(wc),
            hub_status: Default::default(),
            hub_nodes: Default::default(),
            hub_auth: Default::default(),
            creo_actions: Default::default(),
            shutdown_token: tokio_util::sync::CancellationToken::new(),
            actor_registry: Arc::new(RwLock::new(ActorRegistry::new())),
            started_at: String::new(),
            vpdb: None,
            control_channels: Arc::new(crate::repo::repo_registry::RepoRuntimes::new()),
            canvas_routers: Default::default(),
            lane_change_tx,
            wiremsg_store: None,
            wire_notifier: Default::default(),
            delivery_notify: Arc::new(tokio::sync::Notify::new()),
            delegation_store: None,
            usage: Arc::new(crate::usage::UsageService::inert()),
        })
        .await;

        assert!(Arc::ptr_eq(state.devices.as_ref().unwrap(), &devices));
        assert!(Arc::ptr_eq(
            state.devices_event_bus.as_ref().unwrap(),
            devices.read().await.event_bus()
        ));
    }

    #[test]
    fn test_daemon_state_has_process_lifecycle_tx() {
        // VP-154 PR-2: DaemonState::new() で process_lifecycle_tx が初期化されてる (= capacity 64)
        let state = DaemonState::new();
        // subscribe できる = Sender が active
        let _rx = state.process_lifecycle_tx.subscribe();
        // 既存 receiver は 1 (= 上で作った _rx)
        assert_eq!(state.process_lifecycle_tx.receiver_count(), 1);
    }

    #[tokio::test]
    async fn test_process_lifecycle_broadcast_add_remove() {
        // VP-154 PR-2: registry channel が publish した event が subscribe で受信できる
        let state = DaemonState::new();
        let mut rx = state.process_lifecycle_tx.subscribe();

        let add = ProcessLifecycleEvent::Add {
            repo_path: "/x".to_string(),
            repo_name: "creo".to_string(),
            port: 33000,
            pid: 1,
        };
        state.process_lifecycle_tx.send(add.clone()).unwrap();

        let received = rx.recv().await.unwrap();
        assert_eq!(received, add);

        let remove = ProcessLifecycleEvent::Remove {
            repo_path: "/x".to_string(),
        };
        state.process_lifecycle_tx.send(remove.clone()).unwrap();

        let received = rx.recv().await.unwrap();
        assert_eq!(received, remove);
    }

    #[tokio::test]
    async fn test_process_lifecycle_broadcast_no_subscriber_is_ok() {
        // subscriber 不在で send しても error にならず安全 (= 既存 .send() の `let _ =` 経路と整合)
        // broadcast::Sender は no-receiver で SendError を返すが、 Sender 自体は alive。
        let state = DaemonState::new();
        let event = ProcessLifecycleEvent::Add {
            repo_path: "/x".to_string(),
            repo_name: "vp".to_string(),
            port: 33002,
            pid: 99,
        };
        // receiver 不在 → SendError (= caller 側で `let _ =` で無視されてる)
        let result = state.process_lifecycle_tx.send(event);
        assert!(
            result.is_err(),
            "subscriber 不在では SendError が想定通り返る"
        );
    }

    /// FSM 投影: wire payload からの関与 repo 抽出 (send = from + to[]、 ack = agent)
    #[test]
    fn collect_wire_repos_extracts_from_send_and_ack_payloads() {
        // wire/send: from + to[] (cross-project 宛先も拾う)
        let send = serde_json::json!({
            "from": "agent@vantage-point",
            "to": ["agent@vantage-point/fsm-projection", "notify@creo-memories"],
            "body": {"kind": "task"}
        });
        assert_eq!(
            collect_wire_repos(&send),
            vec!["creo-memories".to_string(), "vantage-point".to_string()],
            "from + to[] の repo を dedup して抽出 (BTreeSet = 辞書順)"
        );

        // wire/ack: agent のみ
        let ack = serde_json::json!({
            "message_id": "x",
            "agent": "agent@vantage-point"
        });
        assert_eq!(collect_wire_repos(&ack), vec!["vantage-point".to_string()]);

        // address 無し / 不正形は空
        assert!(collect_wire_repos(&serde_json::json!({})).is_empty());
        assert!(
            collect_wire_repos(&serde_json::json!({"from": "bare-name"})).is_empty(),
            "@ 無しの address は repo を持たない"
        );
    }

    #[test]
    fn settings_set_accepts_agy_and_grok_and_clears_stale_model_on_agent_change() {
        // 旧 settings.kdl に claude + opus が保存されていた状態から agy へ変更したとき、
        // default_model 未指定なら古い opus をクリアする（AgySettings に opus が残るのを防ぐ）。
        let mut settings = crate::settings_file::SettingsFile {
            default_lane: Some(crate::settings_file::DefaultLane {
                agent: Some("claude".into()),
                model: Some("opus".into()),
            }),
            ..Default::default()
        };
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "agy" }),
        )
        .expect("agy は受理される");
        let lane = settings.default_lane.as_ref().expect("default_lane あり");
        assert_eq!(lane.agent.as_deref(), Some("agy"));
        assert_eq!(
            lane.model, None,
            "実効 agent が変わったら旧 agent の model はクリアする"
        );
        let json = user_settings_json(&settings);
        assert_eq!(json["default_agent"], "agy");
        assert!(json.get("default_model").is_none());
        assert_eq!(json["default_agent_takes_model"], true);

        // grok への変更（+ 空文字 default_model 同時指定）も成功する。
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "grok", "default_model": "" }),
        )
        .expect("grok + empty model は受理される");
        let json = user_settings_json(&settings);
        assert_eq!(json["default_agent"], "grok");
        assert!(json.get("default_model").is_none());
        assert_eq!(json["default_agent_takes_model"], false);

        // grok に非空 model は拒否される。
        let err = apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_model": "grok-3" }),
        )
        .unwrap_err();
        assert!(err.contains("grok"), "err={err}");
    }

    #[test]
    fn settings_set_clears_model_when_agent_reset_to_empty() {
        // default_agent を "" で未設定に戻した場合も（実効 agent が claude のままでも）model をクリア。
        let mut settings = crate::settings_file::SettingsFile {
            default_lane: Some(crate::settings_file::DefaultLane {
                agent: Some("claude".into()),
                model: Some("opus".into()),
            }),
            ..Default::default()
        };
        apply_settings_set(&mut settings, &serde_json::json!({ "default_agent": "" })).unwrap();
        assert_eq!(
            settings.default_lane, None,
            "agent と model の両方が消えて default_lane 自体が None になる"
        );
    }

    #[test]
    fn settings_set_preserves_model_when_agent_unchanged_or_explicitly_paired() {
        // 1. default_agent が payload に無い（他項目だけの変更）ときは既存 model を保持。
        let mut settings = crate::settings_file::SettingsFile {
            default_lane: Some(crate::settings_file::DefaultLane {
                agent: Some("claude".into()),
                model: Some("opus".into()),
            }),
            ..Default::default()
        };
        apply_settings_set(&mut settings, &serde_json::json!({ "log_level": "debug" })).unwrap();
        assert_eq!(
            settings
                .default_lane
                .as_ref()
                .and_then(|l| l.model.as_deref()),
            Some("opus")
        );

        // 2. 実効 agent が同じ値を再指定したとき（空文字ではない）も既存 model を保持。
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "claude" }),
        )
        .unwrap();
        assert_eq!(
            settings
                .default_lane
                .as_ref()
                .and_then(|l| l.model.as_deref()),
            Some("opus")
        );

        // 3. default_agent と default_model を同時に渡す RPC 呼び出しは新しい組を保存。
        apply_settings_set(
            &mut settings,
            &serde_json::json!({
                "default_agent": "agy",
                "default_model": "gemini-3-pro"
            }),
        )
        .unwrap();
        let lane = settings.default_lane.as_ref().unwrap();
        assert_eq!(lane.agent.as_deref(), Some("agy"));
        assert_eq!(lane.model.as_deref(), Some("gemini-3-pro"));

        // 4. 対象外 agent はエラーになり既存設定を壊さない。
        let err = apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "opencode" }),
        )
        .unwrap_err();
        assert!(err.contains("agy"), "エラー文に候補一覧が出る: {err}");
        assert!(err.contains("grok"), "エラー文に候補一覧が出る: {err}");
        let lane = settings.default_lane.as_ref().unwrap();
        assert_eq!(lane.agent.as_deref(), Some("agy"));
        assert_eq!(lane.model.as_deref(), Some("gemini-3-pro"));
    }

    #[test]
    fn settings_set_rejects_type_mismatches_and_handles_boundary_inputs_atomically() {
        let initial = crate::settings_file::SettingsFile {
            log_level: Some("info".into()),
            default_lane: Some(crate::settings_file::DefaultLane {
                agent: Some("claude".into()),
                model: Some("opus".into()),
            }),
            ..Default::default()
        };

        // 1. 非文字列の型不一致は黙って無視せず Err を返し、元の設定を一切変更しない。
        for bad_payload in [
            serde_json::json!({ "log_level": 123 }),
            serde_json::json!({ "default_agent": 123 }),
            serde_json::json!({ "default_model": 123 }),
            serde_json::json!({ "default_agent": "agy", "default_model": 123 }),
        ] {
            let mut settings = initial.clone();
            assert!(
                apply_settings_set(&mut settings, &bad_payload).is_err(),
                "型不一致は Err: {bad_payload}"
            );
            assert_eq!(
                settings, initial,
                "失敗時に元の設定を壊さない: {bad_payload}"
            );
        }

        // 2. 複合 payload の後半（model 検証）で失敗しても前半（default_agent=grok）は反映されない。
        let mut settings = initial.clone();
        assert!(
            apply_settings_set(
                &mut settings,
                &serde_json::json!({ "default_agent": "grok", "default_model": "grok-3" }),
            )
            .is_err()
        );
        assert_eq!(settings, initial);

        // 3. default_agent="" と default_model="opus" の同時指定は agent=None(実効 claude) + model=Some("opus")。
        let mut settings = initial.clone();
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "", "default_model": "opus" }),
        )
        .unwrap();
        assert_eq!(
            settings.default_lane,
            Some(crate::settings_file::DefaultLane {
                agent: None,
                model: Some("opus".into()),
            })
        );

        // 4. 前後空白は trim され、空白のみの default_agent は未設定リセット＋旧 model クリアになる。
        let mut settings = initial.clone();
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "  agy  " }),
        )
        .unwrap();
        assert_eq!(
            settings.default_lane,
            Some(crate::settings_file::DefaultLane {
                agent: Some("agy".into()),
                model: None,
            })
        );

        let mut settings = initial.clone();
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "   " }),
        )
        .unwrap();
        assert_eq!(settings.default_lane, None);
    }
}

#[cfg(test)]
#[path = "repo_proxy_tests.rs"]
mod repo_proxy_tests;

#[cfg(test)]
#[path = "send_error_tests.rs"]
mod send_error_tests;

#[cfg(test)]
#[path = "usage_channel_tests.rs"]
mod usage_channel_tests;
