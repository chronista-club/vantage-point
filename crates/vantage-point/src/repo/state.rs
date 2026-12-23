use std::sync::Arc;

use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use super::hub::Hub;
use super::topic_router::TopicRouter;
use crate::capability::ActorRegistry;
use crate::protocol::{Content, RepoMessage};

/// 過去に書かれた canvas layout の reserved row。pane ではないので restore から除外する。
pub(crate) const CANVAS_LAYOUT_PANE_ID: &str = "__canvas_layout__";

type TerminalPumps = super::terminal_pump::TerminalPumps;

/// replay demand は 3 経路から重複して来る。並行 route は event 混線と channel 溢れを生むので
/// per-(lane, session) で直列化し、進行中に来た demand は完了後に 1 回だけ rerun する。
#[derive(Default)]
pub(crate) struct ReplayFlights {
    flights: std::sync::Mutex<std::collections::HashMap<(String, u32), ReplayFlight>>,
}

struct ReplayFlight {
    rerun: bool,
    started: std::time::Instant,
}

/// replay は数十 ms で終わるので、これを超えて残る entry は panic / cancel の leak。放置すると chat が二度と復元されないので奪い直す。
const REPLAY_FLIGHT_STALE: std::time::Duration = std::time::Duration::from_secs(30);

impl ReplayFlights {
    pub fn begin(&self, lane: &str, session: u32) -> bool {
        self.begin_at(lane, session, std::time::Instant::now())
    }

    fn begin_at(&self, lane: &str, session: u32, now: std::time::Instant) -> bool {
        let mut flights = self.flights.lock().expect("replay_flights poisoned");
        match flights.entry((lane.to_string(), session)) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                if now.duration_since(e.get().started) > REPLAY_FLIGHT_STALE {
                    e.insert(ReplayFlight {
                        rerun: false,
                        started: now,
                    });
                    true
                } else {
                    e.get_mut().rerun = true;
                    false
                }
            }
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(ReplayFlight {
                    rerun: false,
                    started: now,
                });
                true
            }
        }
    }

    pub fn finish(&self, lane: &str, session: u32) -> bool {
        let mut flights = self.flights.lock().expect("replay_flights poisoned");
        let key = (lane.to_string(), session);
        match flights.get_mut(&key) {
            Some(f) if f.rerun => {
                f.rerun = false;
                f.started = std::time::Instant::now();
                true
            }
            _ => {
                flights.remove(&key);
                false
            }
        }
    }

    pub fn abort(&self, lane: &str, session: u32) {
        self.flights
            .lock()
            .expect("replay_flights poisoned")
            .remove(&(lane.to_string(), session));
    }
}

#[cfg(test)]
pub(crate) type WireUnreadFetcher = Arc<
    dyn Fn(
            String,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = (u64, Option<String>)> + Send>>
        + Send
        + Sync,
>;

pub(crate) struct RepoState {
    pub replay_flights: ReplayFlights,
    pub hub: Hub,
    pub shutdown_token: CancellationToken,
    pub repo_dir: String,
    pub repo_name: String,
    pub actor_registry: Arc<RwLock<ActorRegistry>>,
    pub topic_router: Arc<TopicRouter>,
    pub vpdb: Option<crate::db::SharedVpDb>,
    pub lane_pool: Arc<RwLock<super::lane::LanePool>>,
    pub system_event_tx: tokio::sync::broadcast::Sender<super::lane::SystemEvent>,
    pub terminal_pumps: Arc<RwLock<TerminalPumps>>,
    pub editor_pending: Arc<super::editor_bridge::EditorPending>,
    #[cfg(test)]
    pub(crate) wire_unread_override: std::sync::Mutex<Option<WireUnreadFetcher>>,
}

impl RepoState {
    #[cfg(test)]
    pub(crate) fn set_test_wire_unread_fetcher(&self, fetcher: Option<WireUnreadFetcher>) {
        *self
            .wire_unread_override
            .lock()
            .expect("wire_unread_override poisoned") = fetcher;
    }

    pub(crate) fn board(&self) -> super::board::BoardContext<'_> {
        super::board::BoardContext {
            repo_dir: &self.repo_dir,
            vpdb: self.vpdb.as_ref(),
            hub: &self.hub,
        }
    }

    pub(crate) fn editor(&self) -> super::editor_bridge::EditorContext<'_> {
        super::editor_bridge::EditorContext {
            pending: &self.editor_pending,
            hub: &self.hub,
        }
    }

    pub async fn resolve_lane_address(&self, query: &str) -> Option<super::lane::LaneAddress> {
        let addr = super::lane::parse_address(query)?;
        let pool = self.lane_pool.read().await;
        let info = pool.get(&addr)?;
        if !matches!(info.state, super::lane::LaneState::Running) {
            return None;
        }
        Some(addr)
    }

    /// 解決できない場合は panic せず `false`（取りこぼしは reconcile・pull-hook が後で拾う）。
    pub async fn nudge_lane(&self, addr: &str, text: &str) -> bool {
        let query = super::delegation::lane_query_for(addr);
        let Some(lane_addr) = self.resolve_lane_address(&query).await else {
            return false;
        };
        match super::lane::deliver_nudge(&self.lane_pool, &lane_addr, None, text).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(
                    "nudge_lane: deliver_nudge 失敗 (addr={addr}, lane={lane_addr}): {e}"
                );
                false
            }
        }
    }

    pub async fn restore_pane_contents(&self) {
        let Some(vpdb) = self.vpdb.as_ref() else {
            return;
        };
        let rows = match vpdb.list_pane_contents(&self.repo_dir).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("pane_contents 読み出し失敗: {}", e);
                return;
            }
        };
        if rows.is_empty() {
            return;
        }
        let retained = self.topic_router.retained();
        let mut store = retained.write().await;
        let mut count = 0;
        for row in &rows {
            let pane_id = row.get("pane_id").and_then(|v| v.as_str()).unwrap_or("");
            let lane_name = row.get("lane_name").and_then(|v| v.as_str()).unwrap_or("");
            if pane_id.is_empty() || pane_id == CANVAS_LAYOUT_PANE_ID || !lane_name.is_empty() {
                continue;
            }
            // 未知の content_type は markdown に fallback する。
            let content_str = row
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let content = restored_pane_content(
                row.get("content_type").and_then(|v| v.as_str()),
                content_str,
            );
            let title = row
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let topic = format!("repo/board/command/show/root/{}", pane_id);
            store.set(
                &topic,
                RepoMessage::Show {
                    pane_id: pane_id.to_string(),
                    content,
                    append: false,
                    title,
                    lane: None,
                    scope: None,
                },
            );
            count += 1;
        }
        if count > 0 {
            tracing::info!(
                "ペイン状態を pane_contents から復元: {} ペイン (repo_dir={})",
                count,
                self.repo_dir
            );
        }
    }
}

#[cfg(test)]
pub(crate) async fn build_test_app_state() -> Arc<RepoState> {
    build_test_app_state_with("", None).await
}

#[cfg(test)]
pub(crate) async fn build_test_app_state_with(
    repo_dir: &str,
    vpdb: Option<crate::db::SharedVpDb>,
) -> Arc<RepoState> {
    use super::lane::LanePool;

    let topic_router = Arc::new(TopicRouter::new());
    let system_event_tx = tokio::sync::broadcast::channel::<super::lane::SystemEvent>(64).0;
    let projection_notify: crate::repo::session_title_watcher::TitleUpdateNotifier = {
        let tx = system_event_tx.clone();
        Arc::new(move || {
            let _ = tx.send(super::lane::SystemEvent::LanesProjectionChanged);
        })
    };
    Arc::new(RepoState {
        replay_flights: ReplayFlights::default(),
        hub: Hub::new(),
        shutdown_token: CancellationToken::new(),
        repo_dir: repo_dir.to_string(),
        repo_name: String::new(),
        actor_registry: Arc::new(RwLock::new(ActorRegistry::new())),
        topic_router: topic_router.clone(),
        vpdb,
        lane_pool: Arc::new(RwLock::new(
            LanePool::new()
                .with_conversation_progress(topic_router.conversation_progress.clone())
                .with_projection_notify(projection_notify),
        )),
        system_event_tx,
        terminal_pumps: Arc::new(RwLock::new(std::collections::HashMap::new())),
        editor_pending: Default::default(),
        wire_unread_override: std::sync::Mutex::new(Some(Arc::new(|_| {
            Box::pin(async { (0, None) })
        }))),
    })
}

#[cfg(test)]
pub(crate) fn default_test_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| {
        if cfg!(windows) {
            "cmd.exe".to_string()
        } else {
            "/bin/sh".to_string()
        }
    })
}

#[cfg(test)]
pub(crate) async fn insert_test_lane(
    state: &crate::repo::state::RepoState,
    repo: &str,
    mode: crate::lane::session_registry::SessionMode,
) -> crate::repo::lane::LaneAddress {
    use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
    let addr = LaneAddress::root(repo);
    crate::lane::session_registry::set_root_mode(repo, "lead", "claude", mode)
        .expect("test registry へ root mode を書けること");
    state.lane_pool.write().await.insert(LaneInfo {
        id: Default::default(),
        address: addr.clone(),
        state: LaneState::Running,
        agent: "claude".to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        pid: None,
        cwd: std::env::temp_dir().to_string_lossy().to_string(),
        sub_status: None,
        branch: None,
        cc_session_id: None,
        sessions: None,
        engine_session_id: None,
        agent_name: None,
        flow_state: None,
    });
    addr
}

#[cfg(test)]
mod lane_resolve_tests {
    use super::build_test_app_state;
    use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

    fn running_lane(addr: LaneAddress, agent: &str) -> LaneInfo {
        LaneInfo {
            id: Default::default(),
            address: addr.clone(),
            state: LaneState::Running,
            agent: agent.to_string(),
            created_at: "2026-06-16T00:00:00Z".to_string(),
            pid: Some(1234),
            cwd: "/tmp/work".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        }
    }

    #[tokio::test]
    async fn resolve_lane_address_returns_running_lane() {
        let state = build_test_app_state().await;
        {
            let mut pool = state.lane_pool.write().await;
            pool.insert(running_lane(LaneAddress::root("vantage-point"), "claude"));
            pool.insert(running_lane(
                LaneAddress::sub("vantage-point", "hub-unison-client"),
                "claude",
            ));
        }

        assert_eq!(
            state.resolve_lane_address("vantage-point/root").await,
            Some(LaneAddress::root("vantage-point"))
        );
        assert_eq!(
            state
                .resolve_lane_address("vantage-point/sub/hub-unison-client")
                .await,
            Some(LaneAddress::sub("vantage-point", "hub-unison-client"))
        );
    }

    #[tokio::test]
    async fn resolve_lane_address_none_for_non_lane_query() {
        let state = build_test_app_state().await;
        assert_eq!(state.resolve_lane_address("%3").await, None);
        assert_eq!(state.resolve_lane_address("some-label").await, None);
    }

    #[tokio::test]
    async fn resolve_lane_address_none_for_dead_lane() {
        let state = build_test_app_state().await;
        {
            let mut pool = state.lane_pool.write().await;
            let mut info = running_lane(LaneAddress::root("vp"), "claude");
            info.state = LaneState::Dead;
            pool.insert(info);
        }
        assert_eq!(state.resolve_lane_address("vp/root").await, None);
    }
}

#[cfg(test)]
mod replay_flight_tests {
    use super::{REPLAY_FLIGHT_STALE, ReplayFlights};

    #[test]
    fn serializes_and_coalesces_per_session() {
        let f = ReplayFlights::default();
        assert!(f.begin("vp/root", 1), "初回は開始");
        assert!(!f.begin("vp/root", 1), "進行中は合流");
        assert!(!f.begin("vp/root", 1), "何度合流しても予約は 1 bit");
        assert!(f.begin("vp/root", 2), "別 session は独立の flight");

        assert!(f.finish("vp/root", 1), "合流分があるので rerun");
        assert!(!f.finish("vp/root", 1), "予約は 1 回で消化 → 終了");
        assert!(
            f.begin("vp/root", 1),
            "終了後は新規 flight として開始できる"
        );
        assert!(!f.finish("vp/root", 1), "合流なしなら即終了");
        assert!(!f.finish("vp/root", 2), "session 2 も合流なしで終了");
    }

    #[test]
    fn abort_discards_reservation() {
        let f = ReplayFlights::default();
        assert!(f.begin("vp/root", 1));
        assert!(!f.begin("vp/root", 1), "予約発生");
        f.abort("vp/root", 1);
        assert!(
            f.begin("vp/root", 1),
            "abort 後は予約を持ち越さず新規 flight"
        );
    }

    #[test]
    fn steals_stale_entry() {
        let f = ReplayFlights::default();
        let past =
            std::time::Instant::now() - (REPLAY_FLIGHT_STALE + std::time::Duration::from_secs(1));
        assert!(f.begin_at("vp/root", 1, past), "（過去時刻で開始した体）");
        assert!(f.begin("vp/root", 1), "stale entry は合流でなく奪い直し");
    }
}

/// 永続化した pane 行の content_type から [`Content`] を戻す（calculation）。未知の型は markdown に fallback。
/// drawio は行に元 path を持たないので path 無しで戻す（XML を markdown として流さない）。
fn restored_pane_content(content_type: Option<&str>, content: String) -> Content {
    match content_type {
        Some("html") => Content::Html(content),
        Some("log") => Content::Log(content),
        Some("url") | Some("browser") => Content::Url(content),
        Some("drawio") => Content::Drawio {
            xml: content,
            source_path: None,
        },
        Some("image") => Content::Image {
            source_path: None,
            thumb: content,
        },
        _ => Content::Markdown(content),
    }
}

#[cfg(test)]
mod restored_pane_content_tests {
    use super::*;

    #[test]
    fn drawio_rows_are_restored_as_drawio_not_markdown() {
        match restored_pane_content(Some("drawio"), "<mxfile/>".into()) {
            Content::Drawio { xml, source_path } => {
                assert_eq!(xml, "<mxfile/>");
                assert!(source_path.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }
        match restored_pane_content(Some("image"), "data:image/png;base64,AAAA".into()) {
            Content::Image { source_path, thumb } => {
                assert!(source_path.is_none());
                assert_eq!(thumb, "data:image/png;base64,AAAA");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            restored_pane_content(Some("browser"), "http://localhost:3000".into()),
            Content::Url(_)
        ));
        assert!(matches!(
            restored_pane_content(Some("nope"), "x".into()),
            Content::Markdown(_)
        ));
        assert!(matches!(
            restored_pane_content(None, "x".into()),
            Content::Markdown(_)
        ));
    }
}
