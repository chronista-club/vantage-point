use std::sync::Arc;

use tokio::sync::{RwLock, broadcast};

use crate::daemon::pty_slot::PtySlot;
use crate::lane::session_registry::{self, SessionKey, SessionMode};
use crate::repo::lane::{LaneAddress, LanePool, LaneState};
use crate::repo::terminal_pump::TerminalPumps;
use crate::repo::topic_router::TopicRouter;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct LaneReconcile {
    pub spawned: usize,
    pub dropped_slots: usize,
    pub dropped_engines: usize,
    pub failed: usize,
    pub last_error: Option<String>,
}

impl LaneReconcile {
    fn is_noop(&self) -> bool {
        *self == Self::default()
    }
}

/// intent（registry）から導いた、あるべき実体。**1 回の読み**から両方を出す — slot と engine の
/// 判断が別々の読みに乗ると、間に動詞が intent を動かした時に食い違う。
struct Desired {
    slot: Vec<SessionKey>,
    chat: Vec<SessionKey>,
}

fn desired(addr: &LaneAddress, lane_component: &str) -> Desired {
    let lane_label = crate::repo::agent_spawner::lane_label(addr);
    let registry = session_registry::load(&addr.repo, lane_label, lane_component);
    let of = |mode: SessionMode| {
        registry
            .sessions
            .iter()
            .filter(|s| s.mode == mode)
            .map(|s| s.key)
            .collect()
    };
    Desired {
        slot: of(SessionMode::Tui),
        chat: of(SessionMode::Gui),
    }
}

pub(crate) struct SpawnPlan {
    pub(crate) session: SessionKey,
    pub(crate) lane_component: String,
    pub(crate) cwd: String,
}

type SpawnedSlot = (PtySlot, broadcast::Receiver<Vec<u8>>);
type SpawnFn = dyn Fn(&LaneAddress, &SpawnPlan) -> anyhow::Result<SpawnedSlot> + Send + Sync;

#[derive(Clone)]
pub(crate) struct ReconcileHooks {
    /// console の slot を 1 枚立てる。`spawn_blocking` の中で呼ぶ（800ms の sync sleep を含む）。
    pub(crate) spawn: Arc<SpawnFn>,
    pub(crate) alive: fn(u32) -> bool,
    pub(crate) stop_wait: std::time::Duration,
}

/// 止めた engine の終了待ちの上限。回収が遅れても console を立てるための歯止め。
const ENGINE_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
const ENGINE_STOP_POLL: std::time::Duration = std::time::Duration::from_millis(10);

impl ReconcileHooks {
    fn real() -> Self {
        Self {
            spawn: Arc::new(|addr, plan| {
                let cmd = crate::repo::agent_spawner::build_agent_command_for_session(
                    &plan.lane_component,
                    addr,
                    std::path::Path::new(&plan.cwd),
                    Some(plan.session),
                );
                crate::repo::agent_spawner::spawn_agent(&cmd, 120, 48)
            }),
            alive: crate::platform::process_alive,
            stop_wait: ENGINE_STOP_WAIT,
        }
    }
}

/// lane が pool に居なければ何もしない（削除 race）。registry が読めない時は `load_in` が単一 session に
/// 解決するので、それ以外の session の実体は畳まれる。
pub async fn reconcile_lane(
    lane_pool: &Arc<RwLock<LanePool>>,
    terminal_pumps: &RwLock<TerminalPumps>,
    topic_router: &Arc<TopicRouter>,
    addr: &LaneAddress,
) -> LaneReconcile {
    reconcile_lane_with(
        lane_pool,
        terminal_pumps,
        topic_router,
        addr,
        &ReconcileHooks::real(),
    )
    .await
}

pub(crate) async fn reconcile_lane_with(
    lane_pool: &Arc<RwLock<LanePool>>,
    terminal_pumps: &RwLock<TerminalPumps>,
    topic_router: &Arc<TopicRouter>,
    addr: &LaneAddress,
    hooks: &ReconcileHooks,
) -> LaneReconcile {
    let mut result = LaneReconcile::default();

    // 移る前の engine を止めてから移る先の slot を立てる（同じ会話を 2 process が同時に持たない）。
    // 止める判断と適用は同じ lock 内で行う（間に動詞が intent を動かすと古い判断で畳むため）。
    let (plans, stopped_pids): (Vec<SpawnPlan>, Vec<u32>) = {
        let mut pool = lane_pool.write().await;
        let Some(info) = pool.get(addr) else {
            return result;
        };
        let lane_component = info.agent.clone();
        let cwd = info.cwd.clone();
        let want = desired(addr, &lane_component);
        let live_slots = pool.slot_sessions(addr);
        let plans: Vec<SpawnPlan> = want
            .slot
            .iter()
            .filter(|k| !live_slots.contains(k))
            .map(|session| SpawnPlan {
                session: *session,
                lane_component: lane_component.clone(),
                cwd: cwd.clone(),
            })
            .collect();
        let stopped = if plans.is_empty() {
            Vec::new()
        } else {
            drop_engines_outside(&mut pool, addr, &want.chat, &mut result)
        };
        (plans, stopped)
    };
    // `process_alive` は回収されるまで「居る」と答えるので、ここで待つのは回収まで。
    wait_until_gone(addr, &stopped_pids, hooks).await;

    // spawn は lock の外で回す（1 枚 800ms の sync sleep を lock 下に置かない）。
    let mut spawned = Vec::new();
    for plan in plans {
        let addr_for_spawn = addr.clone();
        let spawn = Arc::clone(&hooks.spawn);
        let built = tokio::task::spawn_blocking(move || {
            spawn(&addr_for_spawn, &plan).map(|s| (plan.session, s))
        })
        .await;
        match built {
            Ok(Ok((session, (slot, term_rx)))) => spawned.push((session, slot, term_rx)),
            Ok(Err(e)) => {
                // intent は残す（次の reconcile 契機で再試行される）。
                tracing::warn!("reconcile: slot spawn 失敗（intent は残す）: addr={addr}: {e}");
                result.failed += 1;
                result.last_error = Some(e.to_string());
            }
            Err(join) => {
                tracing::warn!("reconcile: spawn task が落ちた: addr={addr}: {join}");
                result.failed += 1;
                result.last_error = Some(join.to_string());
            }
        }
    }

    {
        let mut pool = lane_pool.write().await;
        let Some(info) = pool.get(addr) else {
            return result;
        };
        let Desired {
            slot: want_slot,
            chat: want_chat,
        } = desired(addr, &info.agent.clone());

        for (session, slot, term_rx) in spawned {
            // spawn 中に intent が変わったら入れずに捨てる（Drop が child を kill する）。
            if !want_slot.contains(&session) {
                tracing::debug!(
                    "reconcile: spawn 済 slot を破棄（intent が変わった）: {addr} s={session}"
                );
                continue;
            }
            // `insert_pty_slot` は黙って replace するので、先に立った走行中の console を殺さないよう捨てる。
            if pool.slot_sessions(addr).contains(&session) {
                tracing::debug!("reconcile: race lost（既に slot あり）: addr={addr} s={session}");
                continue;
            }
            pool.insert_pty_slot(addr.clone(), Some(session), slot, term_rx);
            result.spawned += 1;
        }

        for session in pool
            .slot_sessions(addr)
            .into_iter()
            .filter(|k| !want_slot.contains(k))
            .collect::<Vec<_>>()
        {
            if pool.drop_slot_public(addr, session) {
                result.dropped_slots += 1;
            }
        }
        drop_engines_outside(&mut pool, addr, &want_chat, &mut result);
        pool.refresh_lane_representation(addr);
    }

    crate::repo::terminal_pump::reconcile_lane_pumps(
        lane_pool,
        terminal_pumps,
        topic_router,
        &addr.to_string(),
    )
    .await;

    if !result.is_noop() {
        tracing::info!(
            "lane reconcile (addr={addr}, spawned={}, dropped_slots={}, dropped_engines={}, failed={})",
            result.spawned,
            result.dropped_slots,
            result.dropped_engines,
            result.failed
        );
    }
    result
}

/// `drop_chat_engine` は registry を引くので消えた session を畳めない。ここでは registry を経ずに畳む。
/// state は動かさない（slot が立つ前に導出し直すと root が Dead と出る）。
fn drop_engines_outside(
    pool: &mut LanePool,
    addr: &LaneAddress,
    want_chat: &[SessionKey],
    result: &mut LaneReconcile,
) -> Vec<u32> {
    let mut stopped = Vec::new();
    for session in pool
        .chat_engine_sessions(addr)
        .into_iter()
        .filter(|k| !want_chat.contains(k))
        .collect::<Vec<_>>()
    {
        let pid = pool.chat_engine_pid(addr, session);
        if pool.drop_chat_engine_by_key(addr, session) {
            result.dropped_engines += 1;
            stopped.extend(pid);
        }
    }
    if !stopped.is_empty() {
        pool.clear_lane_pid_if(addr, &stopped);
    }
    stopped
}

async fn wait_until_gone(addr: &LaneAddress, pids: &[u32], hooks: &ReconcileHooks) {
    if pids.is_empty() {
        return;
    }
    let started = tokio::time::Instant::now();
    loop {
        let left: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|pid| (hooks.alive)(*pid))
            .collect();
        if left.is_empty() {
            tracing::debug!(
                "reconcile: chat engine の終了を確かめた: addr={addr} pids={pids:?} ({:?})",
                started.elapsed()
            );
            return;
        }
        if started.elapsed() >= hooks.stop_wait {
            tracing::warn!(
                "reconcile: chat engine の終了を {:?} 待っても確かめられない（console は立てる）: addr={addr} pids={left:?}",
                hooks.stop_wait
            );
            return;
        }
        tokio::time::sleep(ENGINE_STOP_POLL).await;
    }
}

/// chat の lane は pid 無しで Running が正常形（engine は lazy spawn）。tui は root slot の有無が生死。
pub fn lane_state_of(
    root_mode: SessionMode,
    root_slot_pid: Option<u32>,
) -> (LaneState, Option<u32>) {
    match (root_mode, root_slot_pid) {
        (SessionMode::Gui, _) => (LaneState::Running, None),
        (SessionMode::Tui, Some(pid)) => (LaneState::Running, Some(pid)),
        (SessionMode::Tui, None) => (LaneState::Dead, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_state_is_derived_from_root() {
        assert_eq!(
            lane_state_of(SessionMode::Gui, None),
            (LaneState::Running, None)
        );
        assert_eq!(
            lane_state_of(SessionMode::Gui, Some(42)),
            (LaneState::Running, None)
        );
        assert_eq!(
            lane_state_of(SessionMode::Tui, Some(42)),
            (LaneState::Running, Some(42))
        );
        assert_eq!(
            lane_state_of(SessionMode::Tui, None),
            (LaneState::Dead, None)
        );
    }

    #[tokio::test]
    async fn engine_of_removed_session_is_dropped() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vptest-reconcile-drop");
        let lane_label = crate::repo::agent_spawner::lane_label(&addr);

        session_registry::set_root_mode(&addr.repo, lane_label, "claude", SessionMode::Gui)
            .expect("root を chat に");

        let Desired {
            slot: want_slot,
            chat: want_chat,
        } = desired(&addr, "claude");
        assert_eq!(want_chat, vec![1], "registry に居る Chat は root だけ");
        assert!(want_slot.is_empty(), "mode=Tui の session は居ない");

        assert!(
            !want_chat.contains(&2) && !want_slot.contains(&2),
            "registry に居ない session の実体は残さない（1 session 2 エンジンの法）"
        );
    }

    use crate::conversation::acp_host::testing::{FakeAgent, Script};
    use crate::conversation::acp_host::{AcpAgentHost, AcpEngine, AcpHostConfig};
    use crate::conversation::{ChatEngineSlot, ChatHost};
    use crate::repo::state::{RepoState, build_test_app_state, insert_test_lane};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    async fn insert_fake_engine(
        state: &RepoState,
        addr: &LaneAddress,
        key: SessionKey,
    ) -> FakeAgent {
        let (agent, connector) = FakeAgent::new(Script::default());
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Agy,
                cwd: "/tmp/vp-acp".into(),
                repo: addr.repo.clone(),
                lane: format!("lead#{key}"),
                lane_label: "lead".into(),
                session_key: key,
                session_id: None,
                config_intent: Vec::new(),
                additional_directories: Vec::new(),
            },
            connector,
        )
        .expect("起動");
        state.lane_pool.write().await.insert_chat_engine_for_test(
            addr,
            key,
            ChatEngineSlot {
                host: ChatHost::Agy(host),
                pump: tokio::spawn(async {}),
                last_event_at: Default::default(),
                turn_active: Default::default(),
            },
        );
        agent
    }

    type Seen = Arc<Mutex<Vec<(SessionKey, Vec<SessionKey>, Option<u32>, Option<LaneState>)>>>;
    fn recording_spawn(state: &RepoState, seen: &Seen) -> Arc<SpawnFn> {
        let pool = Arc::clone(&state.lane_pool);
        let seen = Arc::clone(seen);
        Arc::new(move |addr, plan| {
            let pool = pool.blocking_read();
            seen.lock().unwrap().push((
                plan.session,
                pool.chat_engine_sessions(addr),
                pool.get(addr).and_then(|lane| lane.pid),
                pool.get(addr).map(|lane| lane.state),
            ));
            anyhow::bail!("test では slot を立てない")
        })
    }

    async fn run(state: &RepoState, addr: &LaneAddress, hooks: &ReconcileHooks) -> LaneReconcile {
        reconcile_lane_with(
            &state.lane_pool,
            &state.terminal_pumps,
            &state.topic_router,
            addr,
            hooks,
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_engine_is_gone_before_the_console_slot_starts_to_spawn() {
        let _state = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-handover-order", SessionMode::Gui).await;
        let root = desired(&addr, "claude").chat[0];
        let _agent = insert_fake_engine(&state, &addr, root).await;
        {
            let mut pool = state.lane_pool.write().await;
            let mut lane = pool.get(&addr).unwrap().clone();
            lane.pid = Some(4242);
            pool.insert(lane);
        }

        session_registry::set_root_mode(&addr.repo, "lead", "claude", SessionMode::Tui)
            .expect("root を tui に");
        let seen = Seen::default();
        let hooks = ReconcileHooks {
            spawn: recording_spawn(&state, &seen),
            alive: |_| false,
            stop_wait: Duration::from_secs(2),
        };
        let result = run(&state, &addr, &hooks).await;

        assert_eq!(
            *seen.lock().unwrap(),
            [(root, Vec::new(), None, Some(LaneState::Running))],
            "slot を立て始める時点で、chat の engine も、その pid も残っていない。\
             state は slot が立つまで動かさない（導出し直すと「tui で slot 無し」= Dead と出る）"
        );
        assert_eq!(result.dropped_engines, 1);
        assert_eq!(result.failed, 1);
        assert_eq!(desired(&addr, "claude").slot, [root]);
        assert_eq!(run(&state, &addr, &hooks).await.failed, 1);
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "次の reconcile で立て直しに行く"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slot_spawn_waits_until_the_stopped_engine_process_is_gone() {
        static PROBES: AtomicUsize = AtomicUsize::new(0);
        static PROBES_AT_SPAWN: AtomicUsize = AtomicUsize::new(usize::MAX);
        fn alive(pid: u32) -> bool {
            assert_eq!(pid, 4242, "待つのは畳んだ engine の pid");
            PROBES.fetch_add(1, Ordering::SeqCst) < 3
        }

        let _state = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-handover-wait", SessionMode::Gui).await;
        let root = desired(&addr, "claude").chat[0];
        let _agent = insert_fake_engine(&state, &addr, root).await;
        session_registry::set_root_mode(&addr.repo, "lead", "claude", SessionMode::Tui)
            .expect("root を tui に");

        let hooks = ReconcileHooks {
            spawn: Arc::new(|_, _| {
                PROBES_AT_SPAWN.store(PROBES.load(Ordering::SeqCst), Ordering::SeqCst);
                anyhow::bail!("test では slot を立てない")
            }),
            alive,
            stop_wait: Duration::from_secs(2),
        };
        run(&state, &addr, &hooks).await;

        assert_eq!(
            PROBES_AT_SPAWN.load(Ordering::SeqCst),
            4,
            "「もう居ない」と分かった確認（4 回目）の後に spawn が始まる"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slot_spawn_proceeds_after_the_wait_limit() {
        let _state = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-handover-limit", SessionMode::Gui).await;
        let root = desired(&addr, "claude").chat[0];
        let _agent = insert_fake_engine(&state, &addr, root).await;
        session_registry::set_root_mode(&addr.repo, "lead", "claude", SessionMode::Tui)
            .expect("root を tui に");

        let seen = Seen::default();
        let hooks = ReconcileHooks {
            spawn: recording_spawn(&state, &seen),
            alive: |_| true,
            stop_wait: Duration::from_millis(60),
        };
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(5), run(&state, &addr, &hooks))
            .await
            .expect("上限で待ちをやめる");

        assert!(
            started.elapsed() >= Duration::from_millis(60),
            "上限までは待つ"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "待つのは hooks の上限まで（本番の 2 秒ではない）"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "上限の後に slot を立てに行く"
        );
        assert_eq!(result.dropped_engines, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn engine_of_a_session_that_stays_chat_survives_the_handover() {
        let _state = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-handover-other", SessionMode::Gui).await;
        let root = desired(&addr, "claude").chat[0];
        let other = state
            .lane_pool
            .write()
            .await
            .create_chat_session(&addr, Some("agy"), false)
            .expect("2 つ目の session");
        let _a = insert_fake_engine(&state, &addr, root).await;
        let _b = insert_fake_engine(&state, &addr, other).await;
        session_registry::set_root_mode(&addr.repo, "lead", "claude", SessionMode::Tui)
            .expect("root を tui に");

        let seen = Seen::default();
        let hooks = ReconcileHooks {
            spawn: recording_spawn(&state, &seen),
            alive: |_| false,
            stop_wait: Duration::from_secs(2),
        };
        let result = run(&state, &addr, &hooks).await;

        assert_eq!(
            seen.lock().unwrap()[0].1,
            [other],
            "spawn の時点で居るのは chat のままの方"
        );
        assert_eq!(result.dropped_engines, 1);
        assert_eq!(
            state.lane_pool.read().await.chat_engine_sessions(&addr),
            [other]
        );
    }
}
