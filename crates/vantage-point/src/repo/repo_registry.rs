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
    canvas_routers: super::topic_router::CanvasRouters,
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
            canvas_routers,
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
        let router = self.router_for(&key).await;
        let state = match super::server::start_repo(
            repo_dir.to_string(),
            shutdown.clone(),
            self.node_lanes.clone(),
            self.daemon_db.clone(),
            self.lane_change_tx.clone(),
            router,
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
        publish(guard, key, RepoRuntime { state, shutdown });
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) async fn publish_for_test(&self, key: &str, state: Arc<super::state::RepoState>) {
        let shutdown = CancellationToken::new();
        let runtime = RepoRuntime { state, shutdown };
        publish(self.inner.write().await, key.to_string(), runtime);
    }

    /// その repo の router。gui の購読と repo の起動はどちらが先でも同じ個体を使う
    /// （別々に作ると、先に来た購読者へ event が届かず、表示中かどうかも repo から見えない）。
    async fn router_for(&self, key: &str) -> Arc<super::topic_router::TopicRouter> {
        super::topic_router::shared_router(&self.canvas_routers, key).await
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

/// repo を引けるようにしてから、起動の間に張られた購読の demand を撃ち直す（それまでの分は「未起動」で捨てられている）。
fn publish(
    mut runtimes: tokio::sync::RwLockWriteGuard<'_, HashMap<String, RepoRuntime>>,
    key: String,
    runtime: RepoRuntime,
) {
    let router = runtime.state.topic_router.clone();
    runtimes.insert(key, runtime);
    drop(runtimes);
    router.refire_active_demands();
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

    /// 購読と起動がどう交錯しても、repo の router は 1 個。
    #[tokio::test]
    async fn a_repo_shares_the_router_of_the_windows_that_came_first() {
        use crate::repo::topic_router::shared_router;
        let (tx, _) = tokio::sync::broadcast::channel::<String>(4);
        let routers = crate::repo::topic_router::CanvasRouters::default();
        let runtimes = RepoRuntimes::for_daemon(Default::default(), None, tx, routers.clone());
        let window = shared_router(&routers, "/tmp/a").await;
        assert!(Arc::ptr_eq(&window, &runtimes.router_for("/tmp/a").await));
        let repo = runtimes.router_for("/tmp/b").await;
        assert!(Arc::ptr_eq(&repo, &shared_router(&routers, "/tmp/b").await));
        assert!(!Arc::ptr_eq(&window, &repo));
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
