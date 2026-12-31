use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use super::state::RepoState;

pub(crate) struct RepoRuntime {
    pub state: Arc<RepoState>,
    pub shutdown: CancellationToken,
}

#[derive(Default)]
pub(crate) struct RepoRuntimes {
    inner: RwLock<HashMap<String, RepoRuntime>>,
    node_lanes: Option<super::server::NodeLaneView>,
    /// daemon が開いた唯一の DB handle を全 repo で共有する（surrealkv は db dir ごとに LOCK を取るので別に開かない）。
    daemon_db: Option<crate::db::SharedVpDb>,
    lane_change_tx: Option<tokio::sync::broadcast::Sender<String>>,
    canvas_routers: Option<super::topic_router::CanvasRouters>,
    /// shutdown 後の新規登録を拒む門。drain の後に進行中の [`start`](Self::start) が insert すると、その repo の task と
    /// SurrealDB handle が残りプロセスが終了できなくなる。
    closing: AtomicBool,
}

impl RepoRuntimes {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn for_daemon(
        node_lanes: super::server::NodeLaneView,
        vpdb: Option<crate::db::SharedVpDb>,
        lane_change_tx: tokio::sync::broadcast::Sender<String>,
        canvas_routers: super::topic_router::CanvasRouters,
    ) -> Self {
        Self {
            inner: RwLock::new(HashMap::new()),
            node_lanes: Some(node_lanes),
            daemon_db: vpdb,
            lane_change_tx: Some(lane_change_tx),
            canvas_routers: Some(canvas_routers),
            closing: AtomicBool::new(false),
        }
    }

    /// shutdown 開始後は `Err`。`Ok(false)` だと caller が「既に起動済み」と解釈し、
    /// 動いていない repo を登録してしまう。
    pub async fn start(&self, repo_dir: &str) -> Result<bool> {
        let key = crate::capability::normalize_path_key(std::path::Path::new(repo_dir));

        if self.closing.load(Ordering::Acquire) {
            anyhow::bail!("daemon が shutdown 中のため repo を起動しない (key={key})");
        }

        if self.inner.read().await.contains_key(&key) {
            return Ok(false);
        }

        let shutdown = CancellationToken::new();
        let adopted_router = self.adopted_router_for(&key).await;
        if adopted_router.is_some() {
            tracing::info!("canvas placeholder router を養子縁組 (key={})", key);
        }
        let state = match super::server::start_repo(
            repo_dir.to_string(),
            shutdown.clone(),
            self.node_lanes.clone(),
            self.daemon_db.clone(),
            self.lane_change_tx.clone(),
            adopted_router,
        )
        .await
        {
            Ok(state) => state,
            Err(e) => {
                // state が返っていないので `shutdown_repo` は呼べない。途中まで spawn した task は token で畳む。
                shutdown.cancel();
                return Err(e);
            }
        };

        let mut guard = self.inner.write().await;
        if guard.contains_key(&key) {
            drop(guard);
            shutdown.cancel();
            super::server::shutdown_repo(&state).await;
            return Ok(false);
        }
        // write lock 内で closing を再確認し、drain の後に insert が滑り込む窓を閉じる。
        if self.closing.load(Ordering::Acquire) {
            drop(guard);
            shutdown.cancel();
            super::server::shutdown_repo(&state).await;
            anyhow::bail!("起動中に daemon の shutdown が始まったため巻き戻した (key={key})");
        }
        let live_router = state.topic_router.clone();
        let bridge_shutdown = shutdown.clone();
        guard.insert(key.clone(), RepoRuntime { state, shutdown });
        drop(guard);

        self.connect_waiting_subscribers(&key, &live_router, bridge_shutdown)
            .await;
        Ok(true)
    }

    /// repo の起動を待っていた購読者をつなぐ。登録（`inner` への insert）の後に呼ぶ。
    async fn connect_waiting_subscribers(
        &self,
        key: &str,
        live_router: &Arc<super::topic_router::TopicRouter>,
        shutdown: CancellationToken,
    ) {
        if let Some(routers) = &self.canvas_routers
            && bridge_orphan_placeholder(routers, key, live_router, shutdown).await
        {
            tracing::info!(
                "spawn 中に滑り込んだ canvas placeholder へ橋渡し (key={})",
                key
            );
        }
        // 起動の間に張られた購読の demand は「未起動」で捨てられている。
        live_router.refire_active_demands();
    }

    #[cfg(test)]
    pub(crate) async fn insert_for_test(&self, key: &str, state: Arc<super::state::RepoState>) {
        let shutdown = CancellationToken::new();
        self.inner
            .write()
            .await
            .insert(key.to_string(), RepoRuntime { state, shutdown });
    }

    async fn adopted_router_for(&self, key: &str) -> Option<Arc<super::topic_router::TopicRouter>> {
        let routers = self.canvas_routers.as_ref()?;
        let map = routers.read().await;
        map.get(key).cloned()
    }

    pub async fn stop(&self, path_key: &str) -> bool {
        let Some(rt) = self.inner.write().await.remove(path_key) else {
            return false;
        };
        rt.shutdown.cancel();
        super::server::shutdown_repo(&rt.state).await;
        true
    }

    pub fn close(&self) {
        self.closing.store(true, Ordering::Release);
    }

    pub async fn shutdown_all(&self) -> usize {
        // drain より先に受付を閉じる。逆順だと drain 済みの map へ進行中の start が insert できてしまう。
        self.closing.store(true, Ordering::Release);
        // 先に map を空にしてから停止する（await 中に別 caller が同じ repo を二重に畳むのを防ぐ）。
        let drained: Vec<(String, RepoRuntime)> = {
            let mut guard = self.inner.write().await;
            guard.drain().collect()
        };
        let count = drained.len();
        for (key, rt) in drained {
            rt.shutdown.cancel();
            super::server::shutdown_repo(&rt.state).await;
            tracing::info!("repo 停止 (key={})", key);
        }
        count
    }

    pub async fn get(&self, path_key: &str) -> Option<Arc<RepoState>> {
        self.inner
            .read()
            .await
            .get(path_key)
            .map(|r| r.state.clone())
    }

    pub async fn dispatch(
        &self,
        path_key: &str,
        method: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let Some(state) = self.get(path_key).await else {
            return Err(format!("repo 未起動 (key={})", path_key));
        };
        super::unison_server::dispatch_repo_method(&state, method, payload.clone())
            .await
            .map_err(|e| format!("repo dispatch 失敗 (key={}): {}", path_key, e))
    }
}

/// map は差し替えない。ここで live を先置きすると `canvas_router_for` の ptr_eq 早期 return で
/// demand hook 登録がスキップされる。
async fn bridge_orphan_placeholder(
    routers: &super::topic_router::CanvasRouters,
    key: &str,
    live_router: &Arc<super::topic_router::TopicRouter>,
    shutdown: CancellationToken,
) -> bool {
    let orphan = {
        let map = routers.read().await;
        map.get(key)
            .filter(|existing| !Arc::ptr_eq(existing, live_router))
            .cloned()
    };
    let Some(orphan) = orphan else {
        return false;
    };
    let (sub_id, mut rx) = live_router.subscribe("#").await;
    live_router.link_downstream(&orphan);
    let live = live_router.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                msg = rx.recv() => {
                    let Some((_topic, msg)) = msg else { break };
                    orphan.route(msg).await;
                }
            }
        }
        live.unsubscribe(sub_id).await;
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dispatch_on_unknown_repo_reports_not_started() {
        let runtimes = RepoRuntimes::new();
        let err = runtimes
            .dispatch("/no/such/repo", "lanes_list", &serde_json::json!({}))
            .await
            .expect_err("未起動 repo は Err");
        assert!(err.contains("repo 未起動"), "理由を含む: {err}");
    }

    #[tokio::test]
    async fn stop_on_unknown_repo_is_false() {
        let runtimes = RepoRuntimes::new();
        assert!(!runtimes.stop("/no/such/repo").await);
    }

    #[tokio::test]
    async fn empty_registry_resolves_nothing() {
        let runtimes = RepoRuntimes::new();
        assert!(runtimes.get("/anything").await.is_none());
    }

    #[tokio::test]
    async fn adoption_lookup_returns_shared_placeholder() {
        use crate::repo::topic_router::{CanvasRouters, TopicRouter};

        let canvas_routers: CanvasRouters = Default::default();
        let placeholder = Arc::new(TopicRouter::new());
        canvas_routers
            .write()
            .await
            .insert("/tmp/proj-a".to_string(), placeholder.clone());

        let (tx, _) = tokio::sync::broadcast::channel::<String>(4);
        let runtimes =
            RepoRuntimes::for_daemon(Default::default(), None, tx, canvas_routers.clone());

        let adopted = runtimes
            .adopted_router_for("/tmp/proj-a")
            .await
            .expect("placeholder が引けること");
        assert!(
            Arc::ptr_eq(&adopted, &placeholder),
            "同一 Arc であること（購読者ごと養子縁組できる個体）"
        );
        assert!(runtimes.adopted_router_for("/tmp/other").await.is_none());
        assert!(
            RepoRuntimes::new()
                .adopted_router_for("/tmp/proj-a")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn orphan_bridge_relays_live_messages() {
        use crate::protocol::RepoMessage;
        use crate::repo::topic_router::{CanvasRouters, TopicRouter};

        let canvas_routers: CanvasRouters = Default::default();
        let orphan = Arc::new(TopicRouter::new());
        let (_sub, mut orphan_rx) = orphan.subscribe("#").await;
        canvas_routers
            .write()
            .await
            .insert("/tmp/p".to_string(), orphan.clone());

        let live = Arc::new(TopicRouter::new());
        let token = CancellationToken::new();
        assert!(
            bridge_orphan_placeholder(&canvas_routers, "/tmp/p", &live, token.clone()).await,
            "別個体の placeholder が居るので橋が張られること"
        );

        live.route(RepoMessage::SwitchLane {
            lane: "lead".to_string(),
        })
        .await;
        let (topic, _) = tokio::time::timeout(std::time::Duration::from_secs(2), orphan_rx.recv())
            .await
            .expect("relay が 2s 以内に届くこと")
            .expect("channel が生きていること");
        assert_eq!(topic, "repo/board/event/switch-lane");

        // 起動の窓に開いた window の表示も、live の側から見える（見えないと表示中の engine を寝かせる）。
        let view = TopicRouter::conversation_view_topic("p/lane/lead");
        assert!(!live.demand_active(&view));
        let fired = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = fired.clone();
        let (sub, _rx) = orphan.subscribe(&view).await;
        orphan.register_demand("repo/conversation/view/+/active", move |topic, _| {
            seen.lock().unwrap().push(topic);
        });
        assert!(live.demand_active(&view));
        live.refire_active_demands();
        live.refire_demand(&view);
        assert_eq!(*fired.lock().unwrap(), [view.clone(), view.clone()]);
        orphan.unsubscribe(sub).await;
        assert!(!live.demand_active(&view));
        token.cancel();
    }

    #[tokio::test]
    async fn a_window_opened_before_the_repo_started_gets_its_demand_again() {
        use crate::repo::topic_router::{CanvasRouters, TopicRouter};
        let view = TopicRouter::conversation_view_topic("p/lane/lead");
        // 起動を始める前からの購読（引き継いだ router）と、起動の途中に来た購読（別の router）。
        for adopted in [true, false] {
            let waiting = Arc::new(TopicRouter::new());
            let live = match adopted {
                true => waiting.clone(),
                false => Arc::new(TopicRouter::new()),
            };
            let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = fired.clone();
            let (_, _rx) = waiting.subscribe(&view).await;
            waiting.register_demand("repo/conversation/view/+/active", move |_, _| {
                count.fetch_add(1, Ordering::Relaxed);
            });
            let routers: CanvasRouters = Default::default();
            routers.write().await.insert("/tmp/p".into(), waiting);
            let (tx, _) = tokio::sync::broadcast::channel::<String>(4);
            RepoRuntimes::for_daemon(Default::default(), None, tx, routers)
                .connect_waiting_subscribers("/tmp/p", &live, CancellationToken::new())
                .await;
            assert_eq!(fired.load(Ordering::Relaxed), 1, "adopted={adopted}");
            assert!(live.demand_active(&view), "adopted={adopted}");
        }
    }

    #[tokio::test]
    async fn adopted_or_absent_router_needs_no_bridge() {
        use crate::repo::topic_router::{CanvasRouters, TopicRouter};

        let canvas_routers: CanvasRouters = Default::default();
        let live = Arc::new(TopicRouter::new());
        canvas_routers
            .write()
            .await
            .insert("/tmp/p".to_string(), live.clone());
        assert!(
            !bridge_orphan_placeholder(&canvas_routers, "/tmp/p", &live, CancellationToken::new())
                .await
        );
        assert!(
            !bridge_orphan_placeholder(
                &canvas_routers,
                "/tmp/none",
                &live,
                CancellationToken::new()
            )
            .await
        );
    }

    #[tokio::test]
    async fn start_after_shutdown_is_rejected() {
        let runtimes = RepoRuntimes::new();
        assert_eq!(runtimes.shutdown_all().await, 0);

        let err = runtimes
            .start("/tmp/proj-after-shutdown")
            .await
            .expect_err("shutdown 後の start は Err であること");
        assert!(
            err.to_string().contains("shutdown"),
            "shutdown 中である旨が伝わるエラーであること: {err}"
        );
        assert!(
            runtimes.get("/tmp/proj-after-shutdown").await.is_none(),
            "拒否した repo は登録されないこと"
        );
    }
}
