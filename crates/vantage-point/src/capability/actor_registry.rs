use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::component_service::{LayerScope, Service, SpawnableService};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActorKind {
    Service,
    Task,
}

pub struct ActorRegistryEntry {
    pub name: String,
    pub scope: LayerScope,
    pub kind: ActorKind,
    pub task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ActorRegistryEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActorRegistryEntry")
            .field("name", &self.name)
            .field("scope", &self.scope)
            .field("kind", &self.kind)
            .field("task_attached", &self.task.is_some())
            .finish()
    }
}

#[derive(Default)]
pub struct ActorRegistry {
    entries: HashMap<String, ActorRegistryEntry>,
    /// handle の取り出しと同じ lock 内で立てるので、取り出し後に新しい task が滑り込む窓が無い。
    closing: bool,
}

pub const STOP_ALL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(8);

impl ActorRegistry {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            closing: false,
        }
    }

    pub fn register_service<S: Service>(&mut self, service: &S) {
        let name = service.actor_name().to_string();
        let entry = ActorRegistryEntry {
            name: name.clone(),
            scope: service.layer_scope(),
            kind: ActorKind::Service,
            task: None,
        };
        self.entries.insert(name, entry);
    }

    pub fn spawn_service<S: SpawnableService>(
        &mut self,
        service: S,
        shutdown: CancellationToken,
    ) -> Result<(), String> {
        let name = service.actor_name().to_string();
        let scope = service.layer_scope();
        if self.closing {
            return Err(format!("actor registry は停止済み: {name} は起動しない"));
        }
        let task = service.spawn_loop(shutdown);
        let entry = ActorRegistryEntry {
            name: name.clone(),
            scope,
            kind: ActorKind::Service,
            task: Some(task),
        };
        self.entries.insert(name, entry);
        Ok(())
    }

    pub fn spawn_task<F>(&mut self, name: &str, scope: LayerScope, fut: F) -> Result<(), String>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if self.closing {
            return Err(format!("actor registry は停止済み: {name} は起動しない"));
        }
        let entry = ActorRegistryEntry {
            name: name.to_string(),
            scope,
            kind: ActorKind::Task,
            task: Some(tokio::spawn(fut)),
        };
        self.entries.insert(name.to_string(), entry);
        Ok(())
    }

    /// lock を持ったまま handle を await すると、task 側が同じ lock を取る経路で行き詰まるので、
    /// 取り出しだけを lock 内で行い、待つのは [`stop_all`] が lock 外で行う。
    pub fn close_and_take_tasks(&mut self) -> Vec<(String, JoinHandle<()>)> {
        self.closing = true;
        self.entries
            .values_mut()
            .filter_map(|e| e.task.take().map(|t| (e.name.clone(), t)))
            .collect()
    }

    pub fn entries(&self) -> impl Iterator<Item = &ActorRegistryEntry> {
        self.entries.values()
    }

    pub fn list_by_scope(&self, scope: LayerScope) -> Vec<&ActorRegistryEntry> {
        self.entries.values().filter(|e| e.scope == scope).collect()
    }

    pub fn list_by_kind(&self, kind: ActorKind) -> Vec<&ActorRegistryEntry> {
        self.entries.values().filter(|e| e.kind == kind).collect()
    }

    pub fn get(&self, name: &str) -> Option<&ActorRegistryEntry> {
        self.entries.get(name)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 呼び手が先に shutdown token を cancel しておくこと（本関数は cancel しない）。
pub async fn stop_all(registry: &Arc<RwLock<ActorRegistry>>) -> usize {
    stop_all_with(registry, STOP_ALL_CONFIRM_TIMEOUT).await
}

/// 並行に待つ — daemon 停止は repo を直列に畳むので、ここが直列だと詰まった task の数だけ秒が積む。
pub(crate) async fn stop_all_with(
    registry: &Arc<RwLock<ActorRegistry>>,
    timeout: Duration,
) -> usize {
    let tasks = registry.write().await.close_and_take_tasks();
    let waits = tasks.into_iter().map(|(name, task)| async move {
        // `timeout` は JoinHandle を消費する（Elapsed で drop = detach）ので abort 用 handle を先に控える。
        let abort = task.abort_handle();
        match tokio::time::timeout(timeout, task).await {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                tracing::warn!("actor task {name} が異常終了: {e}");
                false
            }
            Err(_) => {
                tracing::warn!("actor task {name} が {timeout:?} 以内に終わらない — abort");
                abort.abort();
                false
            }
        }
    });
    futures::future::join_all(waits)
        .await
        .into_iter()
        .filter(|ok| *ok)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::any::Any;

    struct FixtureService {
        name: &'static str,
        scope: LayerScope,
    }

    impl Service for FixtureService {
        fn actor_name(&self) -> &str {
            self.name
        }
        fn layer_scope(&self) -> LayerScope {
            self.scope
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[test]
    fn registry_new_is_empty() {
        let r = ActorRegistry::new();
        assert!(r.is_empty());
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn registry_default_is_empty() {
        let r = ActorRegistry::default();
        assert!(r.is_empty());
    }

    #[test]
    fn register_service_adds_entry() {
        let mut r = ActorRegistry::new();
        let s = FixtureService {
            name: "notify",
            scope: LayerScope::Repo,
        };
        r.register_service(&s);
        assert_eq!(r.len(), 1);
        let entry = r.get("notify").expect("notify entry exists");
        assert_eq!(entry.name, "notify");
        assert_eq!(entry.scope, LayerScope::Repo);
        assert_eq!(entry.kind, ActorKind::Service);
        assert!(entry.task.is_none(), "PR-4a では task は常に None");
    }

    #[test]
    fn register_same_name_overwrites() {
        let mut r = ActorRegistry::new();
        r.register_service(&FixtureService {
            name: "notify",
            scope: LayerScope::Repo,
        });
        r.register_service(&FixtureService {
            name: "notify",
            scope: LayerScope::Machine,
        });
        assert_eq!(r.len(), 1, "同 name は 1 entry");
        assert_eq!(
            r.get("notify").unwrap().scope,
            LayerScope::Machine,
            "上書き済"
        );
    }

    #[test]
    fn list_by_scope_filters_correctly() {
        let mut r = ActorRegistry::new();
        r.register_service(&FixtureService {
            name: "notify",
            scope: LayerScope::Repo,
        });
        r.register_service(&FixtureService {
            name: "lane-spawn",
            scope: LayerScope::Repo,
        });
        r.register_service(&FixtureService {
            name: "devices",
            scope: LayerScope::Machine,
        });

        let repo_entries = r.list_by_scope(LayerScope::Repo);
        let daemon_entries = r.list_by_scope(LayerScope::Machine);
        let lane_entries = r.list_by_scope(LayerScope::Lane);
        assert_eq!(repo_entries.len(), 2, "Repo scope は 2 個");
        assert_eq!(daemon_entries.len(), 1, "machine scope は 1 個");
        assert_eq!(lane_entries.len(), 0, "Lane scope は 0 個");
    }

    #[tokio::test]
    async fn list_by_kind_filters_correctly() {
        let mut r = ActorRegistry::new();
        let shutdown = CancellationToken::new();
        r.register_service(&FixtureService {
            name: "notify",
            scope: LayerScope::Repo,
        });
        let token = shutdown.clone();
        r.spawn_task("sweep", LayerScope::Repo, async move {
            token.cancelled().await;
        })
        .expect("停止前の spawn_task は成功する");

        let services = r.list_by_kind(ActorKind::Service);
        let tasks = r.list_by_kind(ActorKind::Task);
        assert_eq!(services.len(), 1);
        assert_eq!(tasks.len(), 1);
        assert_eq!(services[0].name, "notify");
        assert_eq!(tasks[0].name, "sweep");
        shutdown.cancel();
    }

    #[tokio::test]
    async fn coexist_5_actors_in_registry() {
        let mut r = ActorRegistry::new();
        let shutdown = CancellationToken::new();
        r.register_service(&FixtureService {
            name: "delivery",
            scope: LayerScope::Repo,
        });
        r.register_service(&FixtureService {
            name: "notify",
            scope: LayerScope::Repo,
        });
        r.register_service(&FixtureService {
            name: "lane-spawn",
            scope: LayerScope::Repo,
        });
        r.register_service(&FixtureService {
            name: "devices",
            scope: LayerScope::Machine,
        });
        let token = shutdown.clone();
        r.spawn_task("bridge", LayerScope::Repo, async move {
            token.cancelled().await;
        })
        .expect("停止前の spawn_task は成功する");

        assert_eq!(r.len(), 5);
        assert_eq!(r.list_by_kind(ActorKind::Service).len(), 4);
        assert_eq!(r.list_by_kind(ActorKind::Task).len(), 1);
        assert_eq!(r.list_by_scope(LayerScope::Repo).len(), 4);
        assert_eq!(r.list_by_scope(LayerScope::Machine).len(), 1);
        assert_eq!(r.list_by_scope(LayerScope::Lane).len(), 0);
        shutdown.cancel();
    }

    #[test]
    fn actor_kind_variants_are_distinct() {
        assert_ne!(ActorKind::Task, ActorKind::Service);
    }

    #[test]
    fn entries_iter_returns_all() {
        let mut r = ActorRegistry::new();
        r.register_service(&FixtureService {
            name: "devices",
            scope: LayerScope::Machine,
        });
        r.register_service(&FixtureService {
            name: "notify",
            scope: LayerScope::Repo,
        });

        let all: Vec<&ActorRegistryEntry> = r.entries().collect();
        assert_eq!(all.len(), 2);
    }

    struct FixtureSpawnableService {
        name: &'static str,
        scope: LayerScope,
    }

    impl Service for FixtureSpawnableService {
        fn actor_name(&self) -> &str {
            self.name
        }
        fn layer_scope(&self) -> LayerScope {
            self.scope
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    impl SpawnableService for FixtureSpawnableService {
        fn spawn_loop(self, shutdown: CancellationToken) -> JoinHandle<()> {
            tokio::spawn(async move {
                shutdown.cancelled().await;
            })
        }
    }

    #[tokio::test]
    async fn spawn_service_registers_with_task() {
        let mut r = ActorRegistry::new();
        let shutdown = CancellationToken::new();
        r.spawn_service(
            FixtureSpawnableService {
                name: "notify",
                scope: LayerScope::Repo,
            },
            shutdown.clone(),
        )
        .expect("停止前の spawn_service は成功する");
        assert_eq!(r.len(), 1);
        let entry = r.get("notify").expect("notify entry exists");
        assert_eq!(entry.name, "notify");
        assert_eq!(entry.kind, ActorKind::Service);
        assert!(
            entry.task.is_some(),
            "spawn_service で task が attach される"
        );
        shutdown.cancel();
    }

    #[tokio::test]
    async fn spawned_and_registered_services_coexist() {
        let mut r = ActorRegistry::new();
        let shutdown = CancellationToken::new();
        r.register_service(&FixtureService {
            name: "devices",
            scope: LayerScope::Machine,
        });
        r.spawn_service(
            FixtureSpawnableService {
                name: "notify",
                scope: LayerScope::Repo,
            },
            shutdown.clone(),
        )
        .expect("停止前の spawn_service は成功する");
        assert_eq!(r.len(), 2);
        assert!(
            r.get("devices").unwrap().task.is_none(),
            "register_service は task なし"
        );
        assert!(
            r.get("notify").unwrap().task.is_some(),
            "spawned Service は task あり"
        );
        shutdown.cancel();
    }

    #[tokio::test]
    async fn stop_all_waits_for_every_task_and_closes_the_registry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let finished = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(RwLock::new(ActorRegistry::new()));
        let shutdown = CancellationToken::new();

        registry
            .write()
            .await
            .spawn_service(
                FixtureSpawnableService {
                    name: "notify",
                    scope: LayerScope::Repo,
                },
                shutdown.clone(),
            )
            .expect("停止前は起動できる");
        for name in ["sweep", "bridge"] {
            let done = finished.clone();
            let token = shutdown.clone();
            registry
                .write()
                .await
                .spawn_task(name, LayerScope::Repo, async move {
                    token.cancelled().await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    done.fetch_add(1, Ordering::SeqCst);
                })
                .expect("停止前は起動できる");
        }
        assert_eq!(registry.read().await.len(), 3);

        shutdown.cancel();
        let confirmed = stop_all(&registry).await;
        assert_eq!(confirmed, 3, "3 本すべての終了を確認する");
        assert_eq!(
            finished.load(Ordering::SeqCst),
            2,
            "stop_all が返った時点で task の末尾まで到達している"
        );

        let mut guard = registry.write().await;
        assert!(
            guard
                .spawn_task("late", LayerScope::Repo, async {})
                .is_err(),
            "停止後の spawn_task は拒否"
        );
        assert!(
            guard
                .spawn_service(
                    FixtureSpawnableService {
                        name: "late-service",
                        scope: LayerScope::Repo,
                    },
                    CancellationToken::new(),
                )
                .is_err(),
            "停止後の spawn_service は拒否"
        );
        assert_eq!(guard.len(), 3, "拒否した分は catalog にも載らない");
    }

    #[tokio::test]
    async fn stop_all_aborts_a_task_that_ignores_cancel() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let registry = Arc::new(RwLock::new(ActorRegistry::new()));
        let flag = DropFlag(dropped.clone());
        registry
            .write()
            .await
            .spawn_task("stubborn", LayerScope::Repo, async move {
                let _flag = flag;
                std::future::pending::<()>().await;
            })
            .expect("停止前は起動できる");

        let confirmed = stop_all_with(&registry, Duration::from_millis(50)).await;
        assert_eq!(confirmed, 0, "終了を確認できた task は無い");
        tokio::time::timeout(Duration::from_secs(1), async {
            while !dropped.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timeout した task は abort されて future が drop される");
    }
}
