use std::any::Any;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayerScope {
    Machine,
    Repo,
    Lane,
}

pub trait Service: Any + Send + Sync + 'static {
    fn actor_name(&self) -> &str;

    fn layer_scope(&self) -> LayerScope;

    fn as_any(&self) -> &dyn Any;
}

pub trait SpawnableService: Service {
    fn spawn_loop(self, shutdown: CancellationToken) -> JoinHandle<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn service_trait_can_be_implemented() {
        let s = FixtureService {
            name: "notify",
            scope: LayerScope::Repo,
        };
        assert_eq!(s.actor_name(), "notify");
        assert_eq!(s.layer_scope(), LayerScope::Repo);
    }

    #[test]
    fn service_supports_downcast_via_any() {
        let boxed: Box<dyn Service> = Box::new(FixtureService {
            name: "devices",
            scope: LayerScope::Machine,
        });
        let downcast = boxed.as_any().downcast_ref::<FixtureService>();
        assert!(downcast.is_some());
        assert_eq!(downcast.unwrap().scope, LayerScope::Machine);
    }

    #[test]
    fn layer_scope_variants_are_distinct() {
        assert_ne!(LayerScope::Machine, LayerScope::Repo);
        assert_ne!(LayerScope::Repo, LayerScope::Lane);
        assert_ne!(LayerScope::Machine, LayerScope::Lane);
    }

    #[test]
    fn layer_scope_is_copy() {
        let scope = LayerScope::Repo;
        let copy = scope;
        assert_eq!(scope, copy);
    }

    #[test]
    fn n_distinct_services_coexist_in_collection() {
        let services: Vec<Box<dyn Service>> = vec![
            Box::new(FixtureService {
                name: "notify",
                scope: LayerScope::Repo,
            }),
            Box::new(FixtureService {
                name: "lane-spawn",
                scope: LayerScope::Repo,
            }),
            Box::new(FixtureService {
                name: "devices",
                scope: LayerScope::Machine,
            }),
        ];
        assert_eq!(services.len(), 3);

        let names: Vec<&str> = services.iter().map(|s| s.actor_name()).collect();
        assert_eq!(names, vec!["notify", "lane-spawn", "devices"]);

        let repo_count = services
            .iter()
            .filter(|s| s.layer_scope() == LayerScope::Repo)
            .count();
        let machine_count = services
            .iter()
            .filter(|s| s.layer_scope() == LayerScope::Machine)
            .count();
        assert_eq!(
            repo_count, 2,
            "Repo scope の Service は 2 個 (= notify + lane-spawn)"
        );
        assert_eq!(
            machine_count, 1,
            "machine scope の Service は 1 個 (= devices)"
        );
    }
}
