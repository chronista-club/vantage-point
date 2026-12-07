//! singleton infra 用 `Service` trait と、actor の scope を表す `LayerScope`（VP-159 PR-1 の受け皿）。
//!
//! VP-159 では actor を **Agent**（ECS entity bound）と **Service**（singleton infra）の 2 trait に
//! 分ける計画だった（design-decision: creo-memories `mem_1CatjVq5NUsjn1EHjRcaPG` §E）。
//! Service 側は `SpawnableService` まで育ち `ActorRegistry` が spawn / 停止を担うが、Agent 側
//! （旧 `Component` trait）は本番 impl ゼロのまま残っていたため slim Step 3 で撤去した。
//!
//! ## 関連
//!
//! - parent: VP-156 (Mailbox routing 統一 + 永続化 first-class、 epic)
//! - VP-24 (Mailbox core 2026-03-18) — original ECS 意図
//! - roadmap memory: creo-memories `mem_1CatuBTFNcEHgC3nfJJMke`

use std::any::Any;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// actor の lifecycle / address 範囲を表現する layer enum (LSCM 公理: Daemon / Repo / Lane)。
///
/// VP の 3 層 architecture (`docs/design/12-stand-architecture.md` LSCM):
/// - **Daemon**: machine-wide singleton (daemon scope、 例: `devices@machine`)
/// - **Repo**: repo 起動単位 (= 1 Process per repo、 例: `agent` / `protocol` / `notify`)
/// - **Lane**: Repo 内 Lane 単位 (例: `board`)
///
/// 既存 code は dev discipline 任せで scope を表現していたが、 本 enum で trait 内に
/// 明示的に持たせる事で supervisor (PR-4) が scope 検証可能になる。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayerScope {
    /// machine-wide singleton (daemon scope)。
    Machine,
    /// repo 起動単位 (= 1 Process per repo)。
    Repo,
    /// Repo 内 Lane 単位。
    Lane,
}

/// singleton infra actor の **minimal marker trait** (PR-1 受け皿)。
///
/// `Service` は ECS entity に紐づかない **infra-side actor** (= 通信 / lifecycle / external
/// integration の専属担当)。
///
/// 分類対象 (PR-3 で migrate 予定):
/// - `notify` (= DistributedNotification bridge、 Repo scope)
/// - `lane-spawn` (= Lane spawn lifecycle infra、 Repo scope)
/// - `repo-bootstrap` (= repo startup bootstrap、 Repo scope)
/// - `devices@machine` (= MIDI / external control、 machine scope)
///
/// `Any` super-trait で downcast を支援する。
pub trait Service: Any + Send + Sync + 'static {
    /// service 名 (例: `"notify"` / `"devices"`)。 mailbox address の actor 部分と一致する。
    ///
    /// `name` ではなく `actor_name` なのは、既存 `Capability::name()` との衝突回避のため。
    fn actor_name(&self) -> &str;

    /// service の lifecycle / address scope。 多くは `Repo`、 `devices` のみ `Daemon`。
    fn layer_scope(&self) -> LayerScope;

    /// `&dyn Any` への型強制 (downcast 用)。
    fn as_any(&self) -> &dyn Any;
}

/// 持続的 recv loop を起動できる `Service` の super-trait (VP-159 PR-4b)。
///
/// `Service` の中で **`tokio::spawn` で background recv loop を起動できる** actor が impl する:
/// - `NotificationActor` (= `notify` mailbox の Notification msg 処理)
/// - `LaneSpawnActor` (= `lane-spawn` mailbox の `LaneCmd::SpawnLane` 処理)
///
/// 一方、 `DeviceRegistry` 🧲 のような「**instance hold + 内部 `monitor_task`
/// field**」 pattern の Service は本 trait を impl **しない** (= consume pattern に fit しない、
/// `MachineCapabilities.devices` で instance を保持する必要があるため)。 MIDI の正しい abstraction
/// は dynamic routing vision 確定後に再設計 (= design-spark `mem_1CavFi5D1aMSpEkas89SvQ` 参照)。
///
/// `ActorRegistry::spawn_service<S: SpawnableService>` が spawn 統合 + JoinHandle 保持する際の
/// trait bound。 保持した `JoinHandle` は `actor_registry::stop_all` が回収する（棚卸し 9-2 段階 3 PR-S3b）。
pub trait SpawnableService: Service {
    /// recv loop を `tokio::spawn` で起動し、 `JoinHandle<()>` を返す。 `self` は consume される。
    ///
    /// `shutdown_token.cancelled()` で loop 終了、 channel close (= recv が None) でも終了。
    /// 返り値の `JoinHandle` を `ActorRegistry` が保持し、 停止時に `stop_all` が await
    /// （待ちきれなければ abort）する。
    fn spawn_loop(self, shutdown: CancellationToken) -> JoinHandle<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// test fixture: minimal `Service` impl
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
        // 3 variant が PartialEq で区別される事 (supervisor PR-4 で scope 検証に使う)
        assert_ne!(LayerScope::Machine, LayerScope::Repo);
        assert_ne!(LayerScope::Repo, LayerScope::Lane);
        assert_ne!(LayerScope::Machine, LayerScope::Lane);
    }

    #[test]
    fn layer_scope_is_copy() {
        // Copy trait で値渡し可能な事 (= trait method の戻り値として軽量に扱える)
        let scope = LayerScope::Repo;
        let copy = scope;
        assert_eq!(scope, copy);
    }

    #[test]
    fn n_distinct_services_coexist_in_collection() {
        // PR-3 invariant (PR-2 同型): 異なる name / scope の N 個 Service impl が同じ
        // Vec<Box<dyn Service>> で共存できる事 (= PR-4 supervisor 統一の foundation)。
        // 実 impl (DeviceRegistry / NotificationActor / LaneSpawnActor) を fixture で代理、
        // 3 actor の actor_name + layer_scope を 1 collection で host できる pattern を検証。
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

        // actor_name が distinct で取り出せる (= repo-bootstrap は actor じゃないので含めない)
        let names: Vec<&str> = services.iter().map(|s| s.actor_name()).collect();
        assert_eq!(names, vec!["notify", "lane-spawn", "devices"]);

        // layer_scope で filter できる (= PR-4 supervisor が scope 別に dispatch する pattern)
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
