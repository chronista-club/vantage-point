use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine;
use tokio::sync::{RwLock, broadcast};
use tokio::task::JoinHandle;

use crate::lane::session_registry::SessionKey;
use crate::protocol::RepoMessage;
use crate::repo::lane::LanePool;
use crate::repo::topic_router::TopicRouter;

/// ring buffer 上限（256KiB）を 1 message で送ると base64 で ~340KiB と大きすぎるので分割する。
const REPLAY_CHUNK: usize = 32 * 1024;

/// backend は新規 attach と reconnect を区別できず、raw replay の追記は既存 xterm に二重描画を出す。
/// 先頭で clear してから流し直すことで、どちらでも同じ最終画面に収束させる。
const REPLAY_CLEAR_PREFIX: &[u8] = b"\x1b[H\x1b[2J\x1b[3J";

pub fn spawn_lane_terminal_pump(
    lane: String,
    session: u32,
    replay: Vec<u8>,
    mut rx: broadcast::Receiver<Vec<u8>>,
    topic_router: Arc<TopicRouter>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let engine = base64::engine::general_purpose::STANDARD;
        // rx は snapshot と同時に subscribe 済みなので、replay → live の順で全バイトが exactly-once で届く。
        if !replay.is_empty() {
            tracing::info!(
                "terminal pump replay: {} bytes を先頭配送 (lane={lane}, session={session})",
                replay.len()
            );
            let mut framed = Vec::with_capacity(REPLAY_CLEAR_PREFIX.len() + replay.len());
            framed.extend_from_slice(REPLAY_CLEAR_PREFIX);
            framed.extend_from_slice(&replay);
            for chunk in framed.chunks(REPLAY_CHUNK) {
                let data = engine.encode(chunk);
                topic_router
                    .route(RepoMessage::LaneTerminalOutput {
                        lane: lane.clone(),
                        session,
                        data,
                        live: false,
                    })
                    .await;
            }
        }
        loop {
            match rx.recv().await {
                Ok(bytes) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    let data = engine.encode(&bytes);
                    topic_router
                        .route(RepoMessage::LaneTerminalOutput {
                            lane: lane.clone(),
                            session,
                            data,
                            live: true,
                        })
                        .await;
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        "lane terminal pump lagged: {n} chunks dropped (lane={lane}, session={session})"
                    );
                    // 通知の途中が落ちた場合、受信側の OSC parser を切って誤結合を防ぐ。
                    topic_router
                        .route(RepoMessage::LaneTerminalOutput {
                            lane: lane.clone(),
                            session,
                            data: String::new(),
                            live: false,
                        })
                        .await;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    tracing::debug!(
                        "lane terminal pump 終了 (PtySlot dropped, lane={lane}, session={session})"
                    );
                    break;
                }
            }
        }
    })
}

pub fn lane_topic(lane: &str) -> String {
    format!("repo/terminal/data/{}/out", lane.replace('/', "~"))
}

pub struct TerminalPump {
    pub slot_pid: u32,
    /// GUI 再起動では slot は同じまま購読者だけが入れ替わるので、pid だけでは replay の要否を答えられない。
    pub subscriber_epoch: Option<u64>,
    pub handle: JoinHandle<()>,
}

pub type TerminalPumps = HashMap<String, HashMap<SessionKey, TerminalPump>>;

type PumpAttach = (SessionKey, u32, (Vec<u8>, broadcast::Receiver<Vec<u8>>));

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PumpReconcile {
    pub attached: usize,
    pub removed: usize,
    pub kept: usize,
}

pub async fn reconcile_lane_pumps(
    lane_pool: &RwLock<LanePool>,
    terminal_pumps: &RwLock<TerminalPumps>,
    topic_router: &Arc<TopicRouter>,
    lane: &str,
) -> PumpReconcile {
    reconcile_lane_pumps_inner(lane_pool, terminal_pumps, topic_router, lane, false).await
}

/// GUI 再起動の replay は webview の JS ready 前に届いて捨てられ、server からは観測できない。
pub async fn reconcile_lane_pumps_forcing_replay(
    lane_pool: &RwLock<LanePool>,
    terminal_pumps: &RwLock<TerminalPumps>,
    topic_router: &Arc<TopicRouter>,
    lane: &str,
) -> PumpReconcile {
    reconcile_lane_pumps_inner(lane_pool, terminal_pumps, topic_router, lane, true).await
}

async fn reconcile_lane_pumps_inner(
    lane_pool: &RwLock<LanePool>,
    terminal_pumps: &RwLock<TerminalPumps>,
    topic_router: &Arc<TopicRouter>,
    lane: &str,
    force_replay: bool,
) -> PumpReconcile {
    let Some(addr) = crate::repo::lane::parse_address(lane) else {
        return PumpReconcile::default();
    };
    let demand = topic_router.demand_active(&lane_topic(lane));

    let epoch = topic_router.subscriber_epoch(&lane_topic(lane)).await;
    // finished handle は「不在」と数える（slot が生きたまま pump だけ死んだ場合も差替対象に落とす）。
    let current: HashMap<SessionKey, (u32, Option<u64>)> = {
        let pumps = terminal_pumps.read().await;
        pumps
            .get(lane)
            .map(|m| {
                m.iter()
                    .filter(|(_, p)| !p.handle.is_finished())
                    .map(|(k, p)| (*k, (p.slot_pid, p.subscriber_epoch)))
                    .collect()
            })
            .unwrap_or_default()
    };

    // 列挙と attach は同一 read guard 内で行う（間で slot が差し替わると replay と rx の境界がずれる）。
    let (live, attaches) = {
        let pool = lane_pool.read().await;
        let live = pool.slot_pids(&addr);
        let attaches: Vec<PumpAttach> = if demand {
            live.iter()
                // slot 差替（pid 不一致）と購読者入替（epoch 不一致）の両方で張り直す。GUI 再起動は後者だけが動く。
                .filter(|(s, pid)| force_replay || current.get(s) != Some(&(*pid, epoch)))
                .filter_map(|&(s, pid)| pool.attach_output(&addr, Some(s)).map(|a| (s, pid, a)))
                .collect()
        } else {
            Vec::new()
        };
        (live, attaches)
    };

    // abort は lock を手放してから。
    let mut result = PumpReconcile::default();
    let mut removed = Vec::new();
    {
        let mut pumps = terminal_pumps.write().await;
        let lane_pumps = pumps.entry(lane.to_string()).or_default();
        for (session, pid, (replay, rx)) in attaches {
            let handle = spawn_lane_terminal_pump(
                lane.to_string(),
                session,
                replay,
                rx,
                topic_router.clone(),
            );
            result.attached += 1;
            if let Some(old) = lane_pumps.insert(
                session,
                TerminalPump {
                    subscriber_epoch: epoch,
                    slot_pid: pid,
                    handle,
                },
            ) {
                removed.push(old.handle);
            }
        }
        let stale: Vec<SessionKey> = lane_pumps
            .keys()
            .copied()
            .filter(|k| !demand || !live.iter().any(|(s, _)| s == k))
            .collect();
        for k in stale {
            if let Some(p) = lane_pumps.remove(&k) {
                removed.push(p.handle);
            }
        }
        result.kept = lane_pumps.len() - result.attached;
        if lane_pumps.is_empty() {
            pumps.remove(lane);
        }
    }
    result.removed = removed.len();
    for h in removed {
        h.abort();
    }
    if result != PumpReconcile::default() {
        tracing::info!(
            "terminal pump reconcile (lane={lane}, demand={demand}, attached={}, removed={}, kept={})",
            result.attached,
            result.removed,
            result.kept
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn terminal_notifications_distinguish_replay_from_live() {
        let router = Arc::new(TopicRouter::new());
        let (tx, rx) = broadcast::channel::<Vec<u8>>(16);
        let (_id, mut received) = router.subscribe("repo/terminal/data/vp~root/out").await;
        let notification = b"\x1b]9;done\x07".to_vec();
        tx.send(notification.clone()).unwrap();
        let task = spawn_lane_terminal_pump("vp/root".into(), 2, notification, rx, router);
        for expected in [false, true] {
            let (_, message) = tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap()
                .unwrap();
            let json = serde_json::to_value(message).unwrap();
            assert_eq!(
                json["live"], expected,
                "only fresh output can trigger a deferred handoff"
            );
        }
        task.abort();
    }

    #[tokio::test]
    async fn test_pump_routes_to_per_lane_topic() {
        let router = Arc::new(TopicRouter::new());
        let (tx, rx) = broadcast::channel::<Vec<u8>>(16);

        let (_id, mut srx) = router.subscribe("repo/terminal/data/vp~root/out").await;

        let _h = spawn_lane_terminal_pump("vp/root".to_string(), 5, Vec::new(), rx, router.clone());

        tx.send(b"hello".to_vec()).expect("send");

        let (topic, msg) = tokio::time::timeout(Duration::from_secs(1), srx.recv())
            .await
            .expect("timeout")
            .expect("recv");
        assert_eq!(topic, "repo/terminal/data/vp~root/out");
        match msg {
            RepoMessage::LaneTerminalOutput {
                lane,
                session,
                data,
                ..
            } => {
                assert_eq!(lane, "vp/root");
                assert_eq!(session, 5, "pump は担当 session を message に stamp する");
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .expect("base64");
                assert_eq!(decoded, b"hello");
            }
            other => panic!("想定外の message: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_pump_replays_before_live() {
        let router = Arc::new(TopicRouter::new());
        let (tx, rx) = broadcast::channel::<Vec<u8>>(16);
        let (_id, mut srx) = router.subscribe("repo/terminal/data/vp~root/out").await;

        tx.send(b"live".to_vec()).expect("send live");
        let _h = spawn_lane_terminal_pump(
            "vp/root".to_string(),
            1,
            b"replayed-screen".to_vec(),
            rx,
            router.clone(),
        );

        let mut received = Vec::new();
        for _ in 0..2 {
            let (_topic, msg) = tokio::time::timeout(Duration::from_secs(1), srx.recv())
                .await
                .expect("timeout")
                .expect("recv");
            if let RepoMessage::LaneTerminalOutput { data, .. } = msg {
                received.push(
                    base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .expect("base64"),
                );
            }
        }
        let mut expected_replay = REPLAY_CLEAR_PREFIX.to_vec();
        expected_replay.extend_from_slice(b"replayed-screen");
        assert_eq!(received[0], expected_replay);
        assert_eq!(received[1], b"live");
    }

    #[tokio::test]
    async fn test_pump_replay_starts_with_clear_prefix() {
        let router = Arc::new(TopicRouter::new());
        let (_tx, rx) = broadcast::channel::<Vec<u8>>(16);
        let (_id, mut srx) = router.subscribe("repo/terminal/data/vp~root/out").await;
        let _h = spawn_lane_terminal_pump(
            "vp/root".to_string(),
            1,
            b"screen".to_vec(),
            rx,
            router.clone(),
        );

        let (_topic, msg) = tokio::time::timeout(Duration::from_secs(1), srx.recv())
            .await
            .expect("timeout")
            .expect("recv");
        if let RepoMessage::LaneTerminalOutput { data, .. } = msg {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(data)
                .expect("base64");
            assert!(
                decoded.starts_with(REPLAY_CLEAR_PREFIX),
                "replay の先頭は clear prefix で冪等化されるはず"
            );
        } else {
            panic!("想定外の message");
        }
    }

    #[tokio::test]
    async fn test_pump_replay_chunked() {
        let router = Arc::new(TopicRouter::new());
        let (_tx, rx) = broadcast::channel::<Vec<u8>>(16);
        let (_id, mut srx) = router.subscribe("repo/terminal/data/vp~root/out").await;

        let replay: Vec<u8> = (0..(REPLAY_CHUNK + REPLAY_CHUNK / 2))
            .map(|i| (i % 251) as u8)
            .collect();
        let _h =
            spawn_lane_terminal_pump("vp/root".to_string(), 1, replay.clone(), rx, router.clone());

        let mut reassembled = Vec::new();
        for _ in 0..2 {
            let (_topic, msg) = tokio::time::timeout(Duration::from_secs(1), srx.recv())
                .await
                .expect("timeout")
                .expect("recv");
            if let RepoMessage::LaneTerminalOutput { data, .. } = msg {
                reassembled.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .expect("base64"),
                );
            }
        }
        let mut expected = REPLAY_CLEAR_PREFIX.to_vec();
        expected.extend_from_slice(&replay);
        assert_eq!(reassembled, expected);
    }

    #[tokio::test]
    async fn test_pump_skips_empty() {
        let router = Arc::new(TopicRouter::new());
        let (tx, rx) = broadcast::channel::<Vec<u8>>(16);
        let (_id, mut srx) = router.subscribe("repo/terminal/data/vp~root/out").await;
        let _h = spawn_lane_terminal_pump("vp/root".to_string(), 1, Vec::new(), rx, router.clone());

        tx.send(Vec::new()).expect("send empty");
        tx.send(b"x".to_vec()).expect("send x");

        let (_topic, msg) = tokio::time::timeout(Duration::from_secs(1), srx.recv())
            .await
            .expect("timeout")
            .expect("recv");
        match msg {
            RepoMessage::LaneTerminalOutput { data, .. } => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .expect("base64");
                assert_eq!(decoded, b"x");
            }
            other => panic!("想定外: {other:?}"),
        }
    }
}
