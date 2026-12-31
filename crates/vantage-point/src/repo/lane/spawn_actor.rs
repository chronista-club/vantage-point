use std::any::Any;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{RwLock, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::capability::component_service::{LayerScope, Service, SpawnableService};

use super::cmd::LaneCmd;
use super::info::Diff;
use super::{LaneAddress, LaneInfo, LanePool, LaneState, SystemEvent};

pub struct LaneSpawnActor {
    lane_pool: Arc<RwLock<LanePool>>,
    system_event_tx: tokio::sync::broadcast::Sender<SystemEvent>,
    terminal_pumps: Arc<RwLock<crate::repo::terminal_pump::TerminalPumps>>,
    topic_router: Arc<crate::repo::topic_router::TopicRouter>,
    max_concurrent: usize,
    cmd_rx: tokio::sync::mpsc::UnboundedReceiver<LaneCmd>,
}

impl LaneSpawnActor {
    /// `max_concurrent=0` は `spawn_loop()` 内で 1 に丸める（`Semaphore::new(0)` の永久 block 回避）。
    pub fn new(
        lane_pool: Arc<RwLock<LanePool>>,
        system_event_tx: tokio::sync::broadcast::Sender<SystemEvent>,
        terminal_pumps: Arc<RwLock<crate::repo::terminal_pump::TerminalPumps>>,
        topic_router: Arc<crate::repo::topic_router::TopicRouter>,
        max_concurrent: usize,
        cmd_rx: tokio::sync::mpsc::UnboundedReceiver<LaneCmd>,
    ) -> Self {
        Self {
            lane_pool,
            system_event_tx,
            terminal_pumps,
            topic_router,
            max_concurrent,
            cmd_rx,
        }
    }
}

impl Service for LaneSpawnActor {
    fn actor_name(&self) -> &str {
        "lane-spawn"
    }

    fn layer_scope(&self) -> LayerScope {
        LayerScope::Repo
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl SpawnableService for LaneSpawnActor {
    /// 子 task を待ち切ってから返る（待たないと shutdown 中に lane を作る子が残り、`stop_all` は親しか確認できない）。
    fn spawn_loop(self, shutdown: CancellationToken) -> JoinHandle<()> {
        let n = if self.max_concurrent == 0 {
            tracing::warn!(
                "Lane spawn actor: max_concurrent=0 は無効、 1 に丸めます (config 確認推奨)"
            );
            1
        } else {
            self.max_concurrent
        };
        let semaphore = Arc::new(Semaphore::new(n));

        let Self {
            lane_pool,
            system_event_tx,
            terminal_pumps,
            topic_router,
            mut cmd_rx,
            ..
        } = self;

        tokio::spawn(async move {
            tracing::info!(
                "Lane spawn actor 起動 (in-process channel, max_concurrent={})",
                n
            );
            // 完了した子は随時 reap する（`join_next` を呼ばないと完了済 entry が溜まり続ける）。
            let mut children: JoinSet<()> = JoinSet::new();
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => {
                        tracing::info!("Lane spawn actor: shutdown");
                        break;
                    }
                    maybe = cmd_rx.recv() => match maybe {
                        Some(cmd) => {
                            let sem = semaphore.clone();
                            let pool = lane_pool.clone();
                            let tx = system_event_tx.clone();
                            let pumps = terminal_pumps.clone();
                            let router = topic_router.clone();
                            let token = shutdown.clone();
                            children.spawn(async move {
                                handle_cmd(cmd, pool, tx, pumps, router, sem, token).await;
                            });
                        }
                        None => {
                            // Sender drop = 投入完了で、これは正常終了（crash と誤判定しないこと）。
                            tracing::info!(
                                "Lane spawn actor: channel closed (bootstrap 投入完了・全 Cmd drain 済) → 正常終了"
                            );
                            break;
                        }
                    },
                    Some(res) = children.join_next(), if !children.is_empty() => {
                        if let Err(e) = res {
                            tracing::warn!("Lane spawn actor: 子 task が異常終了: {e}");
                        }
                    }
                }
            }
            // 進行中の spawn を待ち切る。ここで `return` すると `JoinSet` の drop が子を abort
            // し、作りかけの lane が中途半端に残る（bootstrap 完了直後の正常終了でも同じ）。
            // `JoinSet::len` は完了済みで未回収の子も数えるので、実際に join した数を数える。
            let mut drained = 0usize;
            while let Some(res) = children.join_next().await {
                drained += 1;
                if let Err(e) = res {
                    tracing::warn!("Lane spawn actor: 子 task が異常終了: {e}");
                }
            }
            if drained > 0 {
                tracing::info!("Lane spawn actor: 未回収だった子 task {drained} 本を回収");
            }
        })
    }
}

async fn handle_cmd(
    cmd: LaneCmd,
    pool: Arc<RwLock<LanePool>>,
    system_event_tx: tokio::sync::broadcast::Sender<SystemEvent>,
    terminal_pumps: Arc<RwLock<crate::repo::terminal_pump::TerminalPumps>>,
    topic_router: Arc<crate::repo::topic_router::TopicRouter>,
    semaphore: Arc<Semaphore>,
    shutdown: CancellationToken,
) {
    let LaneCmd::SpawnLane {
        repo_id,
        name,
        cwd,
        agent,
    } = cmd;

    let addr = LaneAddress::sub(&repo_id, &name);

    {
        let pool_read = pool.read().await;
        if pool_read.get(&addr).is_some() {
            tracing::debug!(
                "Lane spawn actor: 既存 entry のため skip (pre-acquire) addr={}",
                addr
            );
            return;
        }
    }

    // shutdown 後に lane を起こしても畳まれるだけなので、permit 待ちの前と登録の直前で cancel を見て降りる。
    if shutdown.is_cancelled() {
        tracing::debug!("Lane spawn actor: shutdown 中のため spawn を見送る addr={addr}");
        return;
    }

    let _permit = match semaphore.acquire_owned().await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("Lane spawn actor: semaphore closed: {}", e);
            return;
        }
    };

    // permit 待ち中に手動 create で同 addr が入った可能性があるので再 check する。
    {
        let pool_read = pool.read().await;
        if pool_read.get(&addr).is_some() {
            tracing::debug!(
                "Lane spawn actor: 既存 entry のため skip (post-acquire) addr={}",
                addr
            );
            return;
        }
    }

    if shutdown.is_cancelled() {
        tracing::debug!("Lane spawn actor: shutdown 中のため spawn を見送る addr={addr}");
        return;
    }

    tracing::info!(
        "Lane spawn requested: addr={} cwd={} agent={}",
        addr,
        cwd,
        agent
    );
    let started = Instant::now();

    // actor は登録だけ行い、実体（PtySlot / engine）は下の `reconcile_lane` が registry に従って立てる。
    let lane_id = crate::lane::lane_id::load_or_create(&addr.repo, &name);
    let info = LaneInfo {
        id: lane_id,
        address: addr.clone(),
        state: LaneState::Running,
        agent: agent.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        pid: None,
        cwd,
        sub_status: None,
        branch: None,
        cc_session_id: None,
        sessions: None,
        engine_session_id: None,
        agent_name: None,
        flow_state: None,
    };
    {
        let mut pool_write = pool.write().await;
        if pool_write.get(&addr).is_some() {
            tracing::debug!(
                "Lane spawn actor: race lost (register) addr={}、 skip",
                addr
            );
            return;
        }
        pool_write.insert(info.clone());
    }
    // 失敗しても intent は残り、次の契機で再試行される。
    let r =
        crate::repo::lane::reconcile::reconcile_lane(&pool, &terminal_pumps, &topic_router, &addr)
            .await;
    tracing::info!(
        "Lane spawn completed: addr={} spawned={} failed={} elapsed_ms={}",
        addr,
        r.spawned,
        r.failed,
        started.elapsed().as_millis() as u64
    );

    // lane が載る前に開いた window の demand は「lane なし」で空振りしている。
    topic_router.refire_demand(
        &crate::repo::topic_router::TopicRouter::conversation_view_topic(&addr.to_string()),
    );

    if let Err(e) = system_event_tx.send(SystemEvent::Lane(Diff::Add { payload: info })) {
        tracing::warn!(
            "Lane spawn actor: SystemEvent publish 失敗 addr={} err={}",
            addr,
            e
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawn_zero_concurrent_does_not_hang() {
        let pool = Arc::new(RwLock::new(LanePool::new()));
        let (tx, _rx) = tokio::sync::broadcast::channel::<SystemEvent>(8);
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<LaneCmd>();
        let shutdown = CancellationToken::new();

        let handle = LaneSpawnActor::new(
            pool,
            tx,
            Default::default(),
            std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new()),
            0,
            cmd_rx,
        )
        .spawn_loop(shutdown.clone());

        shutdown.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("actor は shutdown cancel で 1s 以内に終了するはず")
            .expect("actor task は panic せず終了するはず");
    }

    #[tokio::test]
    async fn actor_shuts_down_cleanly() {
        let pool = Arc::new(RwLock::new(LanePool::new()));
        let (tx, _rx) = tokio::sync::broadcast::channel::<SystemEvent>(8);
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<LaneCmd>();
        let shutdown = CancellationToken::new();

        let handle = LaneSpawnActor::new(
            pool.clone(),
            tx,
            Default::default(),
            std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new()),
            1,
            cmd_rx,
        )
        .spawn_loop(shutdown.clone());

        assert_eq!(pool.read().await.count(), 0);

        shutdown.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("actor は shutdown cancel で 1s 以内に終了するはず")
            .expect("actor task は panic せず終了するはず");
    }

    #[tokio::test]
    async fn actor_exits_when_channel_closes() {
        let pool = Arc::new(RwLock::new(LanePool::new()));
        let (tx, _rx) = tokio::sync::broadcast::channel::<SystemEvent>(8);
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<LaneCmd>();
        let shutdown = CancellationToken::new();

        let handle = LaneSpawnActor::new(
            pool,
            tx,
            Default::default(),
            std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new()),
            1,
            cmd_rx,
        )
        .spawn_loop(shutdown);

        drop(cmd_tx);
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("actor は Sender drop で 1s 以内に正常終了するはず")
            .expect("actor task は panic せず終了するはず");
    }

    /// 記録のある sub は repo の起動後に載る。先に開いていた window の demand は、その時に届ける。
    #[tokio::test]
    async fn a_lane_already_in_view_is_demanded_once_it_is_registered() {
        use crate::lane::session_registry::{SessionMode, set_root_mode};
        use crate::repo::topic_router::TopicRouter;
        let _state = crate::test_env::state_dir_async().await;
        set_root_mode("proj", "feat", "claude", SessionMode::Gui).unwrap();
        let router = Arc::new(TopicRouter::new());
        let view = TopicRouter::conversation_view_topic("proj/lane/feat");
        let (_, _rx) = router.subscribe(&view).await;
        let pool = Arc::new(RwLock::new(LanePool::new()));
        let (demanded, mut demands) = tokio::sync::mpsc::unbounded_channel();
        let known = pool.clone();
        router.register_demand("repo/conversation/view/+/active", move |topic, _| {
            let _ = demanded.send((topic, known.try_read().is_ok_and(|p| p.count() == 1)));
        });
        let (tx, _events) = tokio::sync::broadcast::channel::<SystemEvent>(8);
        let cmd = LaneCmd::SpawnLane {
            repo_id: "proj".into(),
            name: "feat".into(),
            cwd: "/nonexistent".into(),
            agent: "claude".into(),
        };
        let slots = Arc::new(Semaphore::new(1));
        let shutdown = CancellationToken::new();
        handle_cmd(cmd, pool, tx, Default::default(), router, slots, shutdown).await;
        assert_eq!(demands.try_recv().unwrap(), (view, true));
    }

    #[tokio::test]
    async fn buffered_cmds_are_drained_before_close() {
        let pool = Arc::new(RwLock::new(LanePool::new()));
        let (tx, _rx) = tokio::sync::broadcast::channel::<SystemEvent>(8);
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<LaneCmd>();
        let shutdown = CancellationToken::new();

        let addr = LaneAddress::sub("proj", "already-there");
        pool.write().await.insert(LaneInfo {
            id: Default::default(),
            address: addr,
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            pid: None,
            cwd: "/nonexistent".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });

        cmd_tx
            .send(LaneCmd::SpawnLane {
                repo_id: "proj".to_string(),
                name: "already-there".to_string(),
                cwd: "/nonexistent".to_string(),
                agent: "claude".to_string(),
            })
            .expect("receiver 生存中の send は成功するはず");
        drop(cmd_tx);

        let handle = LaneSpawnActor::new(
            pool.clone(),
            tx,
            Default::default(),
            std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new()),
            1,
            cmd_rx,
        )
        .spawn_loop(shutdown);

        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("actor は buffered Cmd drain 後 2s 以内に終了するはず")
            .expect("actor task は panic せず終了するはず");

        assert_eq!(pool.read().await.count(), 1);
    }

    #[tokio::test]
    async fn chat_mode_sub_boots_engine_less() {
        use crate::lane::session_registry::SessionMode;
        let state = crate::test_env::state_dir_async().await;

        crate::lane::session_registry::set_root_mode(
            "proj",
            "chat-perf",
            "claude",
            SessionMode::Gui,
        )
        .expect("record chat mode");

        let pool = Arc::new(RwLock::new(LanePool::new()));
        let (tx, _rx) = tokio::sync::broadcast::channel::<SystemEvent>(8);
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<LaneCmd>();
        let shutdown = CancellationToken::new();

        cmd_tx
            .send(LaneCmd::SpawnLane {
                repo_id: "proj".to_string(),
                name: "chat-perf".to_string(),
                cwd: state.path().to_string_lossy().to_string(),
                agent: "claude".to_string(),
            })
            .expect("send SpawnLane");
        drop(cmd_tx);

        let handle = LaneSpawnActor::new(
            pool.clone(),
            tx,
            Default::default(),
            std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new()),
            1,
            cmd_rx,
        )
        .spawn_loop(shutdown);
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("actor 終了")
            .expect("actor task panic せず");

        let addr = LaneAddress::sub("proj", "chat-perf");
        let pool_read = pool.read().await;
        let info = pool_read.get(&addr).expect("chat sub が登録されるはず");
        assert_eq!(
            pool_read.root_mode(&addr),
            SessionMode::Gui,
            "boot 後も読み手（root_mode 直読）が永続 chat mode を見る"
        );
        assert_eq!(
            info.state,
            LaneState::Running,
            "chat lane は Running が正常形"
        );
        assert_eq!(info.pid, None, "chat lane は engine-less (PTY を立てない)");
        assert!(
            pool_read.subscribe_output(&addr, None).is_none(),
            "chat lane に PtySlot は存在しないはず"
        );
        drop(pool_read);
    }

    #[tokio::test]
    async fn shutdown_waits_for_in_flight_spawns_and_stops_them() {
        use crate::lane::session_registry::SessionMode;
        let state = crate::test_env::state_dir_async().await;
        crate::lane::session_registry::set_root_mode(
            "proj",
            "in-flight",
            "claude",
            SessionMode::Gui,
        )
        .expect("record chat mode");

        let pool = Arc::new(RwLock::new(LanePool::new()));
        let (tx, _rx) = tokio::sync::broadcast::channel::<SystemEvent>(8);
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<LaneCmd>();
        let shutdown = CancellationToken::new();

        let handle = LaneSpawnActor::new(
            pool.clone(),
            tx,
            Default::default(),
            std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new()),
            1,
            cmd_rx,
        )
        .spawn_loop(shutdown.clone());

        let hold = pool.write().await;
        cmd_tx
            .send(LaneCmd::SpawnLane {
                repo_id: "proj".to_string(),
                name: "in-flight".to_string(),
                cwd: state.path().to_string_lossy().to_string(),
                agent: "claude".to_string(),
            })
            .expect("send SpawnLane");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        shutdown.cancel();
        let mut handle = handle;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut handle)
                .await
                .is_err(),
            "進行中の子 task がある間は cancel しても actor は返らない"
        );

        drop(hold);
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("lock を放せば子が完了し actor も終了する")
            .expect("actor task panic せず");
        let addr = LaneAddress::sub("proj", "in-flight");
        assert!(
            pool.read().await.get(&addr).is_none(),
            "進行中だった子は cancel を見て降り、shutdown 中に lane を作らない"
        );
        drop(cmd_tx);
    }
}
