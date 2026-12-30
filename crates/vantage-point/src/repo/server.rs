use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::Arc;

use anyhow::Result;
use axum::Router;
use axum::routing::{get, post};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tower_http::cors::CorsLayer;

use super::http::{health, link, update};
use super::hub::Hub;
use super::state::RepoState;
use super::topic_router::TopicRouter;
use crate::capability::component_service::LayerScope;
use crate::capability::{RepoManagerCapability, UpdateCapability};
use crate::daemon::server::DaemonState;

pub(crate) type NodeLaneView =
    Arc<RwLock<std::collections::HashMap<String, Vec<super::lane::LaneInfo>>>>;

/// 指紋は同じ内容で起こさないため（5s tick がそのまま 5s ごとの全 snapshot push になるのを防ぐ）。
pub(crate) struct LaneChangeNotifier {
    tx: Option<tokio::sync::broadcast::Sender<String>>,
    last: Option<String>,
}

impl LaneChangeNotifier {
    pub(crate) fn new(tx: Option<tokio::sync::broadcast::Sender<String>>) -> Self {
        Self { tx, last: None }
    }

    /// 指紋は vp-app に届く値そのもの（lanes + origin）から取る。一部だけだと見えている値が変わっても起こさない。
    fn notify_if_changed(&mut self, path_key: &str, fingerprint: String) -> bool {
        if self.last.as_deref() == Some(fingerprint.as_str()) {
            return false;
        }
        self.last = Some(fingerprint);
        match &self.tx {
            Some(tx) => tx.send(path_key.to_string()).is_ok(),
            None => false,
        }
    }
}

/// daemon の集約 view も必ずここで更新する。怠ると view が boot 時の db 値で固まり、
/// Unison `lanes/list` が実在しない lane を配り続ける。
async fn publish_lanes(
    state: &Arc<RepoState>,
    hub: &Hub,
    node_lanes: &Option<NodeLaneView>,
    path_key: &str,
    notifier: &mut LaneChangeNotifier,
) {
    let lanes = super::lane::lifecycle::build_lanes_snapshot(state).await;
    if let Some(view) = node_lanes {
        view.write()
            .await
            .insert(path_key.to_string(), lanes.clone());
    }
    let origin =
        crate::host::ledger::origin_name_for_lanes(state.vpdb.as_ref(), &state.repo_dir, &lanes)
            .await;
    let msg = crate::protocol::RepoMessage::LanesSnapshot {
        lanes,
        origin: Some(origin),
    };
    let fingerprint = serde_json::to_string(&msg).unwrap_or_default();
    notifier.notify_if_changed(path_key, fingerprint);
    hub.broadcast(msg);
}

pub(crate) async fn start_repo(
    repo_dir: String,
    shutdown_token: CancellationToken,
    node_lanes: Option<NodeLaneView>,
    vpdb: Option<crate::db::SharedVpDb>,
    lane_change_tx: Option<tokio::sync::broadcast::Sender<String>>,
    // 先行 subscribe の placeholder router。demand hook は生成時に登録済みなので二重登録しない。
    adopted_router: Option<Arc<TopicRouter>>,
) -> Result<Arc<RepoState>> {
    let config_for_init = crate::config::Config::load().unwrap_or_default();

    let repo_name_for_remote =
        crate::resolve::repo_name_from_path(&repo_dir, &config_for_init).to_string();

    // rustls 0.23+ は CryptoProvider の明示的な設定が必要
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let hub = Hub::new();

    let actor_registry = Arc::new(RwLock::new(crate::capability::ActorRegistry::new()));

    let topic_router = adopted_router.unwrap_or_else(|| Arc::new(TopicRouter::new()));
    {
        let router_clone = topic_router.clone();
        let mut hub_rx = hub.subscribe();
        let shutdown = shutdown_token.clone();
        actor_registry
            .write()
            .await
            .spawn_task("topic-router-bridge", LayerScope::Repo, async move {
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => {
                            tracing::info!("TopicRouter bridge: shutdown");
                            break;
                        }
                        result = hub_rx.recv() => {
                            match result {
                                Ok(msg) => router_clone.route(msg).await,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                    tracing::warn!("TopicRouter lagged: {} messages dropped", n);
                                }
                            }
                        }
                    }
                }
            })
            // `closing` は state が返った後にしか立たないので、ここで Err にはならない。
            .map_err(anyhow::Error::msg)?;
    }

    let system_event_tx = tokio::sync::broadcast::channel::<super::lane::SystemEvent>(64).0;
    let projection_notify: crate::repo::session_title_watcher::TitleUpdateNotifier = {
        let tx = system_event_tx.clone();
        Arc::new(move || {
            let _ = tx.send(super::lane::SystemEvent::LanesProjectionChanged);
        })
    };

    let state = Arc::new(RepoState {
        replay_flights: crate::repo::state::ReplayFlights::default(),
        hub,
        shutdown_token: shutdown_token.clone(),
        repo_dir: repo_dir.clone(),
        repo_name: repo_name_for_remote.clone(),
        actor_registry: actor_registry.clone(),
        topic_router: topic_router.clone(),
        vpdb: vpdb.clone(),
        lane_pool: Arc::new(RwLock::new(
            super::lane::LanePool::with_root(repo_name_for_remote.clone(), repo_dir.clone())
                .with_conversation_progress(topic_router.conversation_progress.clone())
                .with_projection_notify(projection_notify),
        )),
        system_event_tx,
        terminal_pumps: Arc::new(RwLock::new(std::collections::HashMap::new())),
        editor_pending: Default::default(),
        #[cfg(test)]
        wire_unread_override: std::sync::Mutex::new(None),
    });

    state.restore_pane_contents().await;

    {
        let max_concurrent = crate::config::Config::load()
            .unwrap_or_default()
            .startup
            .max_concurrent_lane_spawn as usize;
        let (lane_spawn_tx, lane_spawn_rx) =
            tokio::sync::mpsc::unbounded_channel::<super::lane::cmd::LaneCmd>();
        state
            .actor_registry
            .write()
            .await
            .spawn_service(
                super::lane::spawn_actor::LaneSpawnActor::new(
                    state.lane_pool.clone(),
                    state.system_event_tx.clone(),
                    state.terminal_pumps.clone(),
                    state.topic_router.clone(),
                    max_concurrent,
                    lane_spawn_rx,
                ),
                shutdown_token.clone(),
            )
            .map_err(anyhow::Error::msg)?;

        let subs_repo_id = state.repo_name.clone();
        let subs = crate::lane::commands::list_subs_for_repo(std::path::Path::new(&state.repo_dir));
        let plan = super::lane::lifecycle::startup_spawn_plan(subs, |name| {
            crate::lane::agent_store::last(&subs_repo_id, name)
        });
        if !plan.idle.is_empty() {
            tracing::info!(
                "repo startup bootstrap: engine を持たない軽量 worktree {} 本は起こさない (repo_id={}, names={:?})",
                plan.idle.len(),
                subs_repo_id,
                plan.idle
                    .iter()
                    .map(|e| e.name.as_str())
                    .collect::<Vec<_>>()
            );
        }
        if !plan.spawn.is_empty() {
            tracing::info!(
                "repo startup bootstrap: {} 本の Sub SpawnLane Cmd を投入 (repo_id={}, max_concurrent={})",
                plan.spawn.len(),
                subs_repo_id,
                max_concurrent
            );
            for (entry, agent) in plan.spawn {
                // 記録された agent で respawn する（codex/grok の sub を既定 agent に化けさせない）。
                let cmd = super::lane::cmd::LaneCmd::SpawnLane {
                    repo_id: subs_repo_id.clone(),
                    name: entry.name.clone(),
                    cwd: entry.path.clone(),
                    agent,
                };
                if lane_spawn_tx.send(cmd).is_err() {
                    tracing::warn!(
                        "repo startup bootstrap: lane-spawn channel closed (actor 未起動?) name={}",
                        entry.name
                    );
                }
            }
        } else {
            tracing::info!(
                "repo startup bootstrap: engine を起こす lane subs なし (repo_id={})",
                subs_repo_id
            );
        }

        // 養子縁組した router では demand の 0→1 edge が来ないので、level 読みの reconcile が要る。
        // repo 名は `state.repo_name` を使う（`subs_repo_id` は dir 名で登録名と異なり得る）。
        let lead_addr = super::lane::LaneAddress::root(&state.repo_name);
        super::lane::reconcile::reconcile_lane(
            &state.lane_pool,
            &state.terminal_pumps,
            &state.topic_router,
            &lead_addr,
        )
        .await;
    }

    {
        let mut sys_rx = state.system_event_tx.subscribe();
        let state_for_pub = state.clone();
        let hub = state.hub.clone();
        let shutdown = shutdown_token.clone();
        let daemon_lanes_for_pub = node_lanes.clone();
        let path_key_for_pub =
            crate::capability::normalize_path_key(std::path::Path::new(&repo_dir));
        // 供給点は全て同じ notifier を通す（指紋が 1 本でないと起床通知を取りこぼす）。
        let mut notifier = LaneChangeNotifier::new(lane_change_tx);
        publish_lanes(
            &state_for_pub,
            &hub,
            &daemon_lanes_for_pub,
            &path_key_for_pub,
            &mut notifier,
        )
        .await;
        super::board::seed_boards(state.board()).await;
        state
            .actor_registry
            .write()
            .await
            .spawn_task("lanes-publish", LayerScope::Repo, async move {
                use super::lane::SystemEvent;
                use tokio::sync::broadcast::error::RecvError;
                // `vp lane new` は SystemEvent::Lane を撃たないので、5s tick で disk-only sub を拾う。
                let mut periodic = tokio::time::interval(std::time::Duration::from_secs(5));
                periodic.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = periodic.tick() => {
                            publish_lanes(
                                &state_for_pub, &hub, &daemon_lanes_for_pub, &path_key_for_pub,
                                &mut notifier,
                            ).await;
                        }
                        ev = sys_rx.recv() => match ev {
                            Ok(SystemEvent::Lane(_) | SystemEvent::LanesProjectionChanged)
                            | Err(RecvError::Lagged(_)) => {
                                publish_lanes(
                                    &state_for_pub, &hub, &daemon_lanes_for_pub, &path_key_for_pub,
                                    &mut notifier,
                                ).await;
                            }
                            Err(RecvError::Closed) => break,
                        },
                    }
                }
            })
            .map_err(anyhow::Error::msg)?;
    }

    spawn_lane_lifecycle_monitor(&state, shutdown_token.clone()).await?;

    spawn_idle_engine_sweep(state.clone(), shutdown_token.clone()).await?;

    Ok(state)
}

/// demand hook は購読が切れた瞬間に 1 回しか撃たれず、その時点で暇でなかった engine は永久に落ちない。
/// その時間差を定期 sweep で埋める。
async fn spawn_idle_engine_sweep(state: Arc<RepoState>, shutdown: CancellationToken) -> Result<()> {
    let registry = state.actor_registry.clone();
    let task = async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = shutdown.cancelled() => {
                    tracing::debug!("idle engine sweep: shutdown");
                    return;
                }
            }
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let candidates: Vec<crate::repo::lane::LaneAddress> = {
                let pool = state.lane_pool.read().await;
                pool.lanes_with_chat_engines()
                    .into_iter()
                    .filter(|addr| {
                        let topic = format!(
                            "repo/conversation/data/{}/event",
                            addr.to_string().replace('/', "~")
                        );
                        !state.topic_router.demand_active(&topic)
                    })
                    .collect()
            };
            for addr in candidates {
                let dropped = {
                    let mut pool = state.lane_pool.write().await;
                    pool.drop_idle_chat_engines(&addr, now_ms)
                };
                if dropped.is_empty() {
                    continue;
                }
                tracing::info!(
                    "idle chat engine を寝かせた（sweep: 購読なし・turn なし・{}分無活動）: lane={addr} sessions={dropped:?}",
                    crate::repo::lane::idle_teardown_after_minutes(),
                );
                crate::repo::lane::lifecycle::emit_lane_update(&state, &addr).await;
            }
        }
    };
    registry
        .write()
        .await
        .spawn_task("idle-engine-sweep", LayerScope::Repo, task)
        .map_err(anyhow::Error::msg)
}

/// cancel は本関数が先頭で行う（冪等）。呼び手任せだと忘れた経路で `stop_all` が timeout まで待つ。
pub(crate) async fn shutdown_repo(state: &Arc<RepoState>) {
    state.shutdown_token.cancel();

    // 常駐 task は state の Arc を握るので、待たずに返すと `PtySlot::drop`（子プロセス回収）の時期が決まらない。
    let tasks = crate::capability::actor_registry::stop_all(&state.actor_registry).await;
    tracing::info!("repo stop: 常駐 task {tasks} 本の終了を確認");
}

fn build_daemon_router(daemon_state: Arc<DaemonState>) -> Router {
    Router::new()
        .route("/api/health", get(health::health_handler))
        .route("/api/shutdown", post(health::shutdown_handler))
        .route("/link", get(link::link_handler))
        .route("/api/update/check", get(update::update_check))
        .layer(CorsLayer::permissive())
        .layer(axum::middleware::from_fn(reject_non_loopback))
        .with_state(daemon_state)
}

pub async fn run_daemon(port: u16) -> Result<()> {
    use crate::capability::core::{Capability, CapabilityContext};
    use crate::daemon::process;

    let shutdown_token = CancellationToken::new();
    let shutdown_token_clone = shutdown_token.clone();

    let mut daemon_cap = RepoManagerCapability::new();
    let ctx = CapabilityContext::new();

    if let Err(e) = daemon_cap.initialize(&ctx).await {
        tracing::error!("Failed to initialize RepoManagerCapability: {}", e);
        return Err(anyhow::anyhow!(
            "RepoManagerCapability initialization failed: {}",
            e
        ));
    }

    let mut update_cap = UpdateCapability::new();
    if let Err(e) = update_cap.initialize(&ctx).await {
        tracing::warn!("Failed to initialize UpdateCapability: {}", e);
    }

    let vpdb: Option<crate::db::SharedVpDb> = {
        let data_dir = crate::db::db_data_dir_for_machine();
        match crate::db::VpDb::connect_embedded(&data_dir).await {
            Ok(db) => {
                if let Err(e) = db.define_schema().await {
                    tracing::warn!("SurrealDB スキーマ定義失敗: {}", e);
                }
                Some(std::sync::Arc::new(db))
            }
            Err(e) => {
                tracing::warn!("SurrealDB 接続失敗（DB なしで継続）: {}", e);
                None
            }
        }
    };

    if let Some(ref db) = vpdb {
        daemon_cap.set_vpdb(db.clone());
        if let Err(e) = daemon_cap.load_config().await {
            tracing::warn!("DB 付き config 再読み込み失敗: {}", e);
        }
    }

    let node_id: Option<crate::node::NodeId> = if let Some(ref db) = vpdb {
        match db.load_or_create_node_id().await {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::warn!(
                    "node_id 発行/復元に失敗 (federation routing なしで継続): {}",
                    e
                );
                None
            }
        }
    } else {
        None
    };

    let daemon_cap = Arc::new(RwLock::new(daemon_cap));
    let update_cap = Arc::new(RwLock::new(update_cap));

    #[cfg(feature = "midi")]
    let (machine_capabilities, midi_task_for_shutdown) = {
        let mut capabilities =
            crate::daemon::machine_capabilities::MachineCapabilities::with_devices(
                daemon_cap.clone(),
                update_cap.clone(),
            )
            .await;
        let task = capabilities.midi_task.take();
        (Arc::new(capabilities), task)
    };
    #[cfg(not(feature = "midi"))]
    let machine_capabilities = Arc::new(
        crate::daemon::machine_capabilities::MachineCapabilities::new(
            daemon_cap.clone(),
            update_cap.clone(),
        ),
    );

    let wiremsg_store = match vpdb.as_ref() {
        Some(db) => Some(
            crate::capability::WiremsgStore::new(std::sync::Arc::new(db.inner().clone())).await?,
        ),
        None => None,
    };

    let delegation_store = vpdb
        .as_ref()
        .map(|db| crate::capability::DelegationStore::new(std::sync::Arc::new(db.inner().clone())));

    let hub_status = crate::daemon::hub_client::HubFederationStatus::new();
    let hub_nodes = crate::daemon::hub_client::HubNodesCache::new();
    let hub_auth = crate::daemon::hub_client::HubAuthStatus::new();
    let creo_actions = crate::creo::client::CreoActionsCache::new();
    // 部品はここで 1 度だけ作り共有する（別々に new() すると wire の起床が届かない）。
    let actor_registry = Arc::new(RwLock::new(crate::capability::ActorRegistry::new()));
    let started_at = chrono::Utc::now().to_rfc3339();
    let wire_notifier = crate::capability::WireNotifier::new();
    let delivery_notify = std::sync::Arc::new(tokio::sync::Notify::new());

    // launchd daemon は shell env を持たない前提で reqwest 直（proxy 等に依存しない）。
    {
        let update_cap = update_cap.clone();
        let shutdown = shutdown_token.clone();
        let task = async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        match update_cap.write().await.check_update().await {
                            Ok(r) if r.update_available => tracing::info!(
                                current = %r.current_version,
                                latest = %r.latest_version,
                                "update check: 新しい release が利用可能"
                            ),
                            Ok(r) => tracing::debug!(
                                current = %r.current_version,
                                "update check: 最新です"
                            ),
                            Err(e) => tracing::debug!("update check 失敗（無視して次回再試行）: {}", e),
                        }
                    }
                }
            }
        };
        actor_registry
            .write()
            .await
            .spawn_task("update-check", LayerScope::Machine, task)
            .map_err(anyhow::Error::msg)?;
    }

    {
        let cache = creo_actions.clone();
        let shutdown = shutdown_token.clone();
        let task = async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        // 据え置き・連続失敗の判断とログは poll_refresh 側が持つ。
                        let _ = cache.poll_refresh().await;
                    }
                }
            }
        };
        actor_registry
            .write()
            .await
            .spawn_task("creo-actions-poll", LayerScope::Machine, task)
            .map_err(anyhow::Error::msg)?;
    }

    let process_metrics = crate::daemon::process_metrics::ProcessMetricsCache::new();
    {
        let cache = process_metrics.clone();
        let shutdown = shutdown_token.clone();
        actor_registry
            .write()
            .await
            .spawn_task(
                "process-metrics",
                LayerScope::Machine,
                crate::daemon::process_metrics::run_sampler(cache, shutdown),
            )
            .map_err(anyhow::Error::msg)?;
    }

    {
        let shutdown = shutdown_token.clone();
        let task = async move {
            let cfg = vp_bokka::resident::supervisor::SupervisorConfig::from_env(
                crate::config::vp_state_dir(),
            );
            let (tx, rx) = tokio::sync::watch::channel(false);
            tokio::join!(vp_bokka::resident::supervisor::run(cfg, rx), async move {
                shutdown.cancelled().await;
                let _ = tx.send(true);
            });
        };
        actor_registry
            .write()
            .await
            .spawn_task("bokka-resident", LayerScope::Machine, task)
            .map_err(anyhow::Error::msg)?;
    }

    // 以下は DaemonState より先に作り、repo 側と daemon 側の両方へ同じ実体を配る（分裂すると到達不能）。
    let (lane_change_tx, _) = tokio::sync::broadcast::channel::<String>(64);
    // repo 起動が先行 subscribe の placeholder を養子縁組できるよう、両方より先に作る。
    let canvas_routers: super::topic_router::CanvasRouters = Default::default();
    let control_channels: crate::daemon::server::ControlChannels =
        std::sync::Arc::new(super::repo_registry::RepoRuntimes::for_daemon(
            daemon_cap.read().await.lane_registry_ref(),
            vpdb.clone(),
            lane_change_tx.clone(),
            canvas_routers.clone(),
        ));

    daemon_cap
        .write()
        .await
        .set_repo_runtimes(control_channels.clone());

    if let Some(store) = wiremsg_store.clone() {
        let lane_registry = daemon_cap.read().await.lane_registry_ref();
        actor_registry
            .write()
            .await
            .spawn_service(
                super::delivery_actor::DeliveryActor::new(
                    store,
                    lane_registry,
                    control_channels.clone(),
                    delivery_notify.clone(),
                ),
                shutdown_token.clone(),
            )
            .map_err(anyhow::Error::msg)?;
    }

    if let Some(store) = delegation_store.clone() {
        let lane_registry = daemon_cap.read().await.lane_registry_ref();
        actor_registry
            .write()
            .await
            .spawn_task(
                "delegation-reconcile",
                LayerScope::Machine,
                super::delegation::reconcile_loop(
                    store,
                    lane_registry,
                    control_channels.clone(),
                    shutdown_token.clone(),
                ),
            )
            .map_err(anyhow::Error::msg)?;
    }

    // 衝突しても起動は止めない: 先行リスナー側が明け渡す設計とのデッドロックを避け、
    // 衝突相手が消えれば再起動なしで HTTP が復旧し、その間も vp-app は QUIC の health で動ける。
    let conflicts = detect_loopback_tcp_conflict(port).await;
    if !conflicts.is_empty() {
        tracing::error!(
            "loopback TCP :{port} を別プロセスが LISTEN 中: {conflicts:?}。\
             `[::]:{port}` + SO_REUSEADDR で二重 LISTEN すると loopback の HTTP `/api/health` は先行リスナー\
             （単体 creo-inspector 等）に横取りされ得ます（QUIC 経由の health で vp-app は動作継続）。\
             確認: lsof -nP -iTCP:{port} -sTCP:LISTEN"
        );
    }
    let listener = bind_dual_stack(port).await?;
    tracing::info!("⚙️ daemon 起動 http://[::]:{port} (dual-stack)");

    // bind 成功後に書く（前に書くと失敗時に既存 daemon の PID を上書きし制御不能になる）。
    process::write_pid_file()?;

    let daemon_for_shutdown = daemon_cap.clone();

    // assemble には上で作った同じ実体を渡す。ここで `new()` すると別実体になる。
    let usage = std::sync::Arc::new(crate::usage::UsageService::new(
        std::sync::Arc::new(crate::usage::probe::CliProbe::new()),
        Some(crate::usage::UsageService::default_persist_path()),
    ));
    crate::usage::passive::install(&usage);
    tokio::spawn(usage.clone().run(shutdown_token.clone()));
    let daemon_state = std::sync::Arc::new(
        crate::daemon::server::DaemonState::assemble(crate::daemon::server::DaemonAssembly {
            machine_capabilities: machine_capabilities.clone(),
            hub_status: hub_status.clone(),
            hub_nodes: hub_nodes.clone(),
            hub_auth: hub_auth.clone(),
            creo_actions: creo_actions.clone(),
            shutdown_token: shutdown_token.clone(),
            actor_registry: actor_registry.clone(),
            started_at: started_at.clone(),
            vpdb: vpdb.clone(),
            control_channels: control_channels.clone(),
            canvas_routers: canvas_routers.clone(),
            lane_change_tx: lane_change_tx.clone(),
            wiremsg_store: wiremsg_store.clone(),
            wire_notifier: wire_notifier.clone(),
            delivery_notify: delivery_notify.clone(),
            delegation_store: delegation_store.clone(),
            usage,
            process_metrics,
        })
        .await,
    );
    // DaemonState と同一の Sender を共有しないと process.up/down が生産者ゼロで永久沈黙する。
    daemon_cap
        .write()
        .await
        .set_process_lifecycle_tx(daemon_state.process_lifecycle_tx.clone());
    let app = build_daemon_router(daemon_state.clone());
    // disk state の整えは repo 起動前に同期で行う。spawn 側に置くと autostart と並走し、
    // 先に起動した repo の会話 id を置き去りにする。
    crate::daemon::server::prepare_state_dir_on_boot();
    // World は組み込み runtime。repos.kdl / RepoManager の登録名簿には加えない。
    let world_dir = crate::resolve::world_dir();
    crate::world::seed_context(std::path::Path::new(&world_dir))?;
    control_channels.start(&world_dir).await?;
    let remote_listener = crate::daemon::remote::start(&daemon_state, port).await;
    let daemon_handle = tokio::spawn(crate::daemon::server::start_daemon_server(
        daemon_state,
        port,
    ));
    tracing::info!(
        "Daemon QUIC サーバー統合起動 (port: {}, registry チャネル有効)",
        port
    );

    if let Some(hub_addr) = crate::daemon::hub_client::hub_addr() {
        let handle = crate::daemon::hub_client::resolve_handle(None);
        let name = format!("VP Daemon ({handle})");
        let node_id = node_id
            .as_ref()
            .map(|w| w.as_str().to_string())
            .unwrap_or_default();
        // local port は loopback 専用なので、外から届く Remote listener の port だけを広告する。
        let endpoints = remote_listener
            .as_ref()
            .map(|r| crate::node::endpoint::local_advertised_endpoints(r.info.port))
            .unwrap_or_default();

        // Hub Room の `@` 宛てに Machine Agent で返信する bridge（design 105）。wire store が無ければ起動しない。
        let room_bridge = wiremsg_store
            .clone()
            .filter(|_| !node_id.is_empty())
            .map(|store| {
                std::sync::Arc::new(crate::daemon::hub_rooms::RoomBridgeDeps::new(
                    node_id.clone(),
                    &handle,
                    store,
                    wire_notifier.clone(),
                    delivery_notify.clone(),
                    crate::daemon::hub_rooms::default_cursor_path(),
                ))
            });
        let wire_store = wiremsg_store.clone();
        let wire_notifier = wire_notifier.clone();
        let wire_notify = delivery_notify.clone();
        let fed_lane_registry = daemon_cap.read().await.lane_registry_ref();
        let fed_hub_addr = hub_addr.clone();
        let on_relay = move |inbound: crate::daemon::hub_client::RelayInbound| {
            let store = wire_store.clone();
            let notifier = wire_notifier.clone();
            let notify = wire_notify.clone();
            let lane_registry = fed_lane_registry.clone();
            let hub_addr = fed_hub_addr.clone();
            async move {
                let kind = inbound
                    .payload
                    .get("kind")
                    .and_then(|k| k.as_str())
                    .unwrap_or("wire");
                if kind == "lanes-query" {
                    let Some(reply_to) = inbound.payload.get("reply_to").and_then(|v| v.as_str())
                    else {
                        tracing::warn!("lanes-query に reply_to が無い — drop");
                        return;
                    };
                    let request_id = inbound
                        .payload
                        .get("request_id")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    // 未認証の相手にも返り得るので {address, kind, name, state} の allow-list に絞る。
                    let lanes: Vec<serde_json::Value> = {
                        let reg = lane_registry.read().await;
                        reg.values()
                            .flatten()
                            .filter_map(|l| serde_json::to_value(l).ok())
                            .map(|v| {
                                serde_json::json!({
                                    "address": v.get("address"),
                                    "kind": v.get("kind"),
                                    "name": v.get("name"),
                                    "state": v.get("state"),
                                })
                            })
                            .collect()
                    };
                    let n = lanes.len();
                    let reply = serde_json::json!({
                        "kind": "lanes-reply",
                        "request_id": request_id,
                        "lanes": lanes,
                    });
                    let from_label = crate::daemon::hub_client::resolve_handle(None);
                    match crate::daemon::hub_client::relay_send_to_node(
                        &hub_addr,
                        reply_to,
                        &from_label,
                        &reply,
                    )
                    .await
                    {
                        Ok(_) => tracing::info!("lanes-query に応答: {n} lanes → {reply_to}"),
                        Err(e) => tracing::warn!("lanes-reply 返信に失敗（to={reply_to}）: {e}"),
                    }
                    return;
                }
                let Some(store) = store else {
                    tracing::warn!(
                        from = %inbound.from,
                        "federation relay 受信したが wire store 不在（db なし）— drop"
                    );
                    return;
                };
                match crate::daemon::wire_ops::dispatch_relay(&store, &notifier, &notify, &inbound)
                    .await
                {
                    Ok(_) => tracing::info!(
                        from = %inbound.from,
                        "federation relay → VP wire 配送成功"
                    ),
                    Err(e) => tracing::warn!(
                        from = %inbound.from,
                        "federation relay → VP wire 配送失敗: {}", e
                    ),
                }
            }
        };

        actor_registry
            .write()
            .await
            .spawn_task(
                "hub-federation",
                LayerScope::Machine,
                crate::daemon::hub_client::run_hub_federation(
                    hub_addr,
                    node_id,
                    endpoints,
                    handle,
                    name,
                    hub_status,
                    hub_nodes,
                    hub_auth,
                    shutdown_token.clone(),
                    on_relay,
                    room_bridge,
                ),
            )
            .map_err(anyhow::Error::msg)?;
    } else {
        tracing::debug!(
            "chronista-hub federation 無効 (env {} / config.kdl hub-addr とも未設定) — machine-local 動作",
            crate::daemon::hub_client::HUB_ADDR_ENV
        );
    }

    // 1 回限りだが registry に載せる（停止時に起動途中の repo を作りかけで残さないため）。
    actor_registry
        .write()
        .await
        .spawn_task(
            "autostart-repos",
            LayerScope::Machine,
            RepoManagerCapability::autostart_enabled_repos(
                daemon_cap.clone(),
                shutdown_token.clone(),
            ),
        )
        .map_err(anyhow::Error::msg)?;

    actor_registry
        .write()
        .await
        .spawn_task(
            "lane-watcher",
            LayerScope::Machine,
            RepoManagerCapability::run_lane_watcher(daemon_cap.clone(), shutdown_token.clone()),
        )
        .map_err(anyhow::Error::msg)?;

    let shutdown_for_signal = shutdown_token.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("SIGINT (Ctrl-C) 受信、シャットダウン開始");
            }
            _ = crate::platform::wait_for_terminate_signal() => {
                tracing::info!("SIGTERM 受信、シャットダウン開始");
            }
        }
        shutdown_for_signal.cancel();
    });

    serve_with_cleanup(listener, app, shutdown_token_clone, async move {
        // HTTP の受付・drain が終わってから MIDI を解放し、遅い actor/repo cleanup に進む。
        daemon_handle.abort();
        if let Some(remote) = remote_listener {
            remote.shutdown().await;
        }
        #[cfg(feature = "midi")]
        if let Some(task) = midi_task_for_shutdown {
            task.shutdown().await;
        }
    })
    .await?;

    // repo を畳む前に常駐 task を待つ（lane watcher が drain 中の repo に `lane_delete` を撃たない・
    // autostart が `shutdown_all` の後に repo を差し込まない）。先に受付を閉じておく。
    control_channels.close();
    let daemon_tasks = crate::capability::actor_registry::stop_all_with(
        &actor_registry,
        std::time::Duration::from_secs(2),
    )
    .await;
    tracing::info!("Daemon shutdown: 常駐 task {daemon_tasks} 本の終了を確認");

    tracing::info!("Shutting down Daemon...");
    let stopped_repos = control_channels.shutdown_all().await;
    if stopped_repos > 0 {
        tracing::info!("Daemon shutdown: {} repo を停止", stopped_repos);
    }
    if let Err(e) = daemon_for_shutdown.write().await.shutdown().await {
        tracing::warn!("Error during daemon shutdown: {}", e);
    }
    {
        let mut update = update_cap.write().await;
        if let Err(e) = update.shutdown().await {
            tracing::warn!("Error during update shutdown: {}", e);
        }
    }

    process::remove_pid_file();
    tracing::info!("Daemon stopped");
    Ok(())
}

/// loopback の `port` に今アクティブに LISTEN している別プロセスのアドレスを返す。
/// connect が成立したものだけを数える（TIME_WAIT は ECONNREFUSED になり誤検知しない）。`port == 0` はテスト用で常に空。
pub(crate) async fn detect_loopback_tcp_conflict(port: u16) -> Vec<std::net::SocketAddr> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    if port == 0 {
        return Vec::new();
    }
    let candidates = [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
    ];
    let mut busy = Vec::new();
    for addr in candidates {
        let probe = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            tokio::net::TcpStream::connect(addr),
        )
        .await;
        if matches!(probe, Ok(Ok(_))) {
            busy.push(addr);
        }
    }
    busy
}

/// Windows は既定で `IPV6_V6ONLY=true` なので、明示的に false にしないと IPv4 client が繋がらない。
async fn bind_dual_stack(port: u16) -> Result<tokio::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};

    let addr = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0);
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    socket.set_nonblocking(true)?;
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    let std_listener: std::net::TcpListener = socket.into();
    Ok(tokio::net::TcpListener::from_std(std_listener)?)
}

async fn spawn_lane_lifecycle_monitor(
    state: &Arc<RepoState>,
    shutdown: CancellationToken,
) -> Result<()> {
    let lane_pool = state.lane_pool.clone();
    let task = async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        tick.tick().await;

        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = shutdown.cancelled() => {
                    tracing::debug!("Lane lifecycle monitor: shutdown");
                    return;
                }
            }

            let mut pool = lane_pool.write().await;
            let transitioned = pool.detect_and_mark_dead();
            drop(pool);

            if transitioned > 0 {
                tracing::info!(
                    "Lane lifecycle monitor: {} lane(s) marked Dead this tick",
                    transitioned
                );
            }
        }
    };
    state
        .actor_registry
        .write()
        .await
        .spawn_task("lane-lifecycle-monitor", LayerScope::Repo, task)
        .map_err(anyhow::Error::msg)
}

/// credential なしの HTTP（health は ACTIONS の本文を含み、shutdown は daemon を止める）を LAN に見せない。
/// bind を loopback に絞ると、先に loopback を取った別プロセスがいるだけで daemon が起動できなくなるので、peer で断る。
async fn reject_non_loopback(
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !crate::daemon::link::is_loopback(peer.ip()) {
        tracing::warn!("loopback 以外からの HTTP を拒否: {peer}");
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

/// cleanup の待機中に新しい HTTP 操作を受け付けないよう、serve の終了を先に待つ。
async fn serve_with_cleanup(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: CancellationToken,
    cleanup: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    // `/link` が peer address で loopback を判定するため ConnectInfo を全 route に載せる
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.cancelled().await;
        tracing::info!("Daemon graceful shutdown initiated");
    })
    .await?;
    cleanup.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loopback_conflict_is_detected_while_listening_and_clears_after_drop() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let busy = detect_loopback_tcp_conflict(port).await;
        assert!(
            busy.iter().any(|a| a.is_ipv4() && a.port() == port),
            "LISTEN 中の 127.0.0.1:{port} を検知できない: {busy:?}"
        );
        drop(listener);
        assert!(detect_loopback_tcp_conflict(port).await.is_empty());
    }

    #[tokio::test]
    async fn loopback_conflict_ignores_ephemeral_port_zero() {
        assert!(detect_loopback_tcp_conflict(0).await.is_empty());
    }

    #[tokio::test]
    async fn shutdown_closes_http_listener_before_waiting_for_cleanup() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let finish_cleanup = Arc::new(tokio::sync::Notify::new());
        let (started, finish) = (cleanup_started.clone(), finish_cleanup.clone());
        let server = tokio::spawn(serve_with_cleanup(
            listener,
            Router::new().route("/health", get(|| async { "ok" })),
            shutdown.clone(),
            async move {
                started.notify_one();
                finish.notified().await;
            },
        ));
        shutdown.cancel();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            cleanup_started.notified(),
        )
        .await
        .expect("cleanup must start");
        // cleanup が止まっていても、停止中の daemon は新しい health/RPC 接続を受け付けない。
        let accepted_during_cleanup = tokio::net::TcpStream::connect(addr).await.is_ok();
        finish_cleanup.notify_one();
        server.await.unwrap().unwrap();
        assert!(
            !accepted_during_cleanup,
            "HTTP listener stayed open while MIDI cleanup was pending"
        );
    }

    #[tokio::test]
    async fn shutdown_repo_waits_for_registered_tasks_and_closes_the_registry() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let state = crate::repo::state::build_test_app_state().await;
        let finished = Arc::new(AtomicBool::new(false));
        {
            let token = state.shutdown_token.clone();
            let done = finished.clone();
            state
                .actor_registry
                .write()
                .await
                .spawn_task("slow-stopper", LayerScope::Repo, async move {
                    token.cancelled().await;
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    done.store(true, Ordering::SeqCst);
                })
                .expect("停止前は起動できる");
        }

        tokio::time::timeout(std::time::Duration::from_secs(5), shutdown_repo(&state))
            .await
            .expect("shutdown_repo が返る");

        assert!(
            finished.load(Ordering::SeqCst),
            "shutdown_repo が返った時点で task は末尾まで走り終えている"
        );
        assert!(
            state
                .actor_registry
                .write()
                .await
                .spawn_task("late", LayerScope::Repo, async {})
                .is_err(),
            "停止後の spawn は拒否される"
        );
    }

    #[tokio::test]
    async fn publish_lanes_updates_daemon_view() {
        let state = crate::repo::state::build_test_app_state().await;
        let hub = state.hub.clone();
        let view: NodeLaneView = Arc::new(RwLock::new(std::collections::HashMap::new()));
        let key = "/tmp/proj-publish-lanes";

        publish_lanes(
            &state,
            &hub,
            &Some(view.clone()),
            key,
            &mut LaneChangeNotifier::new(None),
        )
        .await;

        // 空 Vec の entry が boot 時に db から載った stale 行を上書きして消す。
        assert!(
            view.read().await.contains_key(key),
            "publish 後、Daemon view に当該 repo の entry が存在すること"
        );
    }

    #[tokio::test]
    async fn publish_lanes_without_daemon_view_is_noop() {
        let state = crate::repo::state::build_test_app_state().await;
        let hub = state.hub.clone();

        publish_lanes(
            &state,
            &hub,
            &None,
            "/tmp/proj-no-view",
            &mut LaneChangeNotifier::new(None),
        )
        .await;
    }

    #[tokio::test]
    async fn publish_lanes_wakes_vp_app_push_loop() {
        let state = crate::repo::state::build_test_app_state().await;
        let hub = state.hub.clone();
        let key = "/tmp/proj-wakeup";
        let (tx, mut rx) = tokio::sync::broadcast::channel::<String>(8);
        let mut notifier = LaneChangeNotifier::new(Some(tx));

        publish_lanes(&state, &hub, &None, key, &mut notifier).await;
        assert_eq!(
            rx.try_recv().ok().as_deref(),
            Some(key),
            "初回 publish は push loop を起こす"
        );
    }

    #[tokio::test]
    async fn publish_lanes_does_not_wake_on_unchanged_snapshot() {
        let state = crate::repo::state::build_test_app_state().await;
        let hub = state.hub.clone();
        let key = "/tmp/proj-unchanged";
        let (tx, mut rx) = tokio::sync::broadcast::channel::<String>(8);
        let mut notifier = LaneChangeNotifier::new(Some(tx));

        publish_lanes(&state, &hub, &None, key, &mut notifier).await;
        assert!(rx.try_recv().is_ok(), "初回は起こす");

        publish_lanes(&state, &hub, &None, key, &mut notifier).await;
        assert!(
            rx.try_recv().is_err(),
            "内容が同じなら起こさない（5s tick が push 源にならない）"
        );
    }

    #[tokio::test]
    async fn notifier_wakes_when_only_origin_changes() {
        let key = "/tmp/proj-origin-only";
        let (tx, mut rx) = tokio::sync::broadcast::channel::<String>(8);
        let mut notifier = LaneChangeNotifier::new(Some(tx));

        let snapshot = |origin: &str| {
            serde_json::to_string(&crate::protocol::RepoMessage::LanesSnapshot {
                lanes: vec![],
                origin: Some(origin.to_string()),
            })
            .unwrap()
        };

        assert!(notifier.notify_if_changed(key, snapshot("root")));
        assert!(rx.try_recv().is_ok());
        assert!(
            notifier.notify_if_changed(key, snapshot("feat-x")),
            "origin だけの変化でも起こす"
        );
        assert!(rx.try_recv().is_ok());
    }

    async fn daemon_router() -> Router {
        loopback_router(crate::daemon::server::build_test_daemon_state().await)
    }

    fn loopback_router(state: Arc<DaemonState>) -> Router {
        // peer を指定しない test は loopback からの接続として扱う（明示した ConnectInfo が優先される）。
        build_daemon_router(state).layer(axum::extract::connect_info::MockConnectInfo(
            SocketAddr::from(([127, 0, 0, 1], 50000)),
        ))
    }

    async fn route_status(uri: &str, method: &str) -> axum::http::StatusCode {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .body(axum::body::Body::empty())
            .expect("request");
        daemon_router()
            .await
            .oneshot(req)
            .await
            .expect("oneshot")
            .status()
    }

    /// `Json<Value>` extractor は content-type が無いと handler に入る前に 415 を返す。
    async fn route_json(
        router: Router,
        uri: &str,
        method: &str,
        body: serde_json::Value,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .expect("request");
        let resp = router.oneshot(req).await.expect("oneshot");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn daemon_router_keeps_health_and_shutdown() {
        assert_eq!(
            route_status("/api/health", "GET").await,
            axum::http::StatusCode::OK,
            "GET /api/health は HTTP に残す（doc 45 §2）"
        );
        assert_eq!(
            route_status("/api/shutdown", "POST").await,
            axum::http::StatusCode::OK,
            "POST /api/shutdown は HTTP に残す（doc 45 §2）"
        );
    }

    #[tokio::test]
    async fn daemon_router_guards_link_before_upgrade() {
        use axum::extract::connect_info::ConnectInfo;
        use axum::http::StatusCode;
        use tower::ServiceExt;
        async fn status(peer: &str, origin: Option<&str>) -> StatusCode {
            let mut builder = axum::http::Request::builder().method("GET").uri("/link");
            if let Some(origin) = origin {
                builder = builder.header("origin", origin);
            }
            let mut req = builder.body(axum::body::Body::empty()).expect("request");
            req.extensions_mut()
                .insert(ConnectInfo::<SocketAddr>(peer.parse().expect("peer")));
            daemon_router()
                .await
                .oneshot(req)
                .await
                .expect("oneshot")
                .status()
        }
        let lo = status("127.0.0.1:50000", None).await;
        assert!(
            lo.is_client_error() && lo != StatusCode::NOT_FOUND && lo != StatusCode::FORBIDDEN,
            "loopback の素の GET は upgrade の段で弾かれるはず: {lo}"
        );
        assert_eq!(
            status("192.168.1.9:50000", None).await,
            StatusCode::FORBIDDEN,
            "LAN peer は 403"
        );
        assert_eq!(
            status("127.0.0.1:50000", Some("https://evil.example")).await,
            StatusCode::FORBIDDEN,
            "allowlist 外の Origin は 403"
        );
        assert_eq!(
            status("127.0.0.1:50000", Some("null")).await,
            StatusCode::FORBIDDEN,
            "opaque origin は 403"
        );
        assert_eq!(
            route_status("/link-nope", "GET").await,
            StatusCode::NOT_FOUND,
            "無い route は 404 のまま"
        );
    }

    #[tokio::test]
    async fn http_is_refused_for_non_loopback_peers() {
        use axum::extract::connect_info::ConnectInfo;
        use tower::ServiceExt;
        for (peer, refused) in [
            ("127.0.0.1:50000", false),
            ("[::1]:50000", false),
            ("[::ffff:127.0.0.1]:50000", false),
            ("192.168.1.9:50000", true),
            ("[::ffff:192.168.1.9]:50000", true),
            ("100.100.1.2:50000", true),
            ("[2001:db8::1]:50000", true),
        ] {
            for (method, uri) in [("GET", "/api/health"), ("POST", "/api/shutdown")] {
                let mut req = axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(axum::body::Body::empty())
                    .unwrap();
                req.extensions_mut()
                    .insert(ConnectInfo::<SocketAddr>(peer.parse().unwrap()));
                let status = daemon_router().await.oneshot(req).await.unwrap().status();
                assert_eq!(
                    status == axum::http::StatusCode::FORBIDDEN,
                    refused,
                    "{peer} {uri}: {status}"
                );
            }
        }
    }

    #[tokio::test]
    async fn world_health_path_is_separate_from_registered_processes() {
        use tower::ServiceExt;
        let request = axum::http::Request::builder()
            .uri("/api/health")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = daemon_router().await.oneshot(request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["world_path"], crate::resolve::world_dir());
        assert!(
            json["processes"]
                .as_array()
                .is_none_or(|items| items.is_empty())
        );
    }

    #[tokio::test]
    async fn health_reports_link_service() {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .uri("/api/health")
            .body(axum::body::Body::empty())
            .expect("request");
        let resp = daemon_router().await.oneshot(req).await.expect("oneshot");
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let json: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(json["services"]["link"]["status"], "idle", "{json}");
        assert_eq!(
            json["services"]["link"]["detail"]["surfaces"],
            serde_json::json!([]),
            "{json}"
        );
    }

    #[tokio::test]
    async fn daemon_router_drops_removed_control_routes() {
        for (uri, method) in [
            ("/api/daemon/repos", "GET"),
            ("/api/daemon/repos", "POST"),
            ("/api/daemon/repos/reorder", "POST"),
            ("/api/daemon/repos/update", "POST"),
            ("/api/daemon/repos/remove", "POST"),
            ("/api/daemon/repos/reload", "POST"),
            ("/api/daemon/repos/sync", "POST"),
            ("/api/daemon/processes", "GET"),
            ("/api/daemon/lanes", "GET"),
            ("/api/daemon/lanes", "POST"),
            ("/api/daemon/lanes/active", "POST"),
            ("/api/daemon/processes/vp/start", "POST"),
            ("/api/daemon/processes/vp/stop", "POST"),
            ("/api/daemon/processes/vp/restart", "POST"),
            ("/api/daemon/processes/vp/pointview", "POST"),
            ("/api/canvas/switch_lane", "POST"),
            ("/api/canvas/layout", "GET"),
            ("/api/canvas/layout", "POST"),
        ] {
            assert_eq!(
                route_status(uri, method).await,
                axum::http::StatusCode::NOT_FOUND,
                "{method} {uri} は Unison daemon-control に移設済み（doc 45 段 4）"
            );
        }
    }

    #[tokio::test]
    async fn daemon_router_keeps_update_check_only() {
        let without_update = loopback_router(std::sync::Arc::new(
            crate::daemon::server::DaemonState::new(),
        ));
        let (status, body) = route_json(
            without_update,
            "/api/update/check",
            "GET",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(
            (status, body["error"].as_str()),
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                Some("Update capability not available")
            ),
            "GET /api/update/check: update 不在は 503"
        );

        for (uri, method) in [
            ("/api/update/apply", "POST"),
            ("/api/update/rollback", "POST"),
            ("/api/update/restart", "POST"),
            ("/api/update/mac/check", "GET"),
            ("/api/update/mac/apply", "POST"),
            ("/api/update/mac/rollback", "POST"),
        ] {
            assert_eq!(
                route_status(uri, method).await,
                axum::http::StatusCode::NOT_FOUND,
                "{method} {uri} は撤去済み（呼び手ゼロ）"
            );
        }
    }

    #[tokio::test]
    async fn manual_update_check_requires_the_calling_app_version() {
        let (status, body) = route_json(
            daemon_router().await,
            "/api/update/check?force=true",
            "GET",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(
            body["error"],
            "current_version is required for a forced check"
        );
    }

    #[tokio::test]
    async fn daemon_router_applies_cors_to_every_route() {
        use tower::ServiceExt;
        for (uri, method) in [("/api/health", "GET"), ("/api/update/check", "GET")] {
            let req = axum::http::Request::builder()
                .method("OPTIONS")
                .uri(uri)
                .header("origin", "http://localhost:5173")
                .header("access-control-request-method", method)
                .body(axum::body::Body::empty())
                .expect("request");
            let resp = daemon_router().await.oneshot(req).await.expect("oneshot");
            assert_eq!(
                resp.status(),
                axum::http::StatusCode::OK,
                "preflight {uri} は 200"
            );
            assert_eq!(
                resp.headers()
                    .get("access-control-allow-origin")
                    .and_then(|v| v.to_str().ok()),
                Some("*"),
                "{uri}: permissive CORS が全 route に掛かっている"
            );
        }
    }
}
