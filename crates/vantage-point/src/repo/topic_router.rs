use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};

use tokio::sync::{RwLock, mpsc};

use crate::protocol::RepoMessage;
use crate::repo::retained::RetainedStore;
use crate::repo::topic::{TopicPath, TopicPattern};

struct DemandHook {
    pattern: TopicPattern,
    /// sync で呼ばれるので、cb 側は重い処理を `tokio::spawn` に逃がすこと。
    cb: DemandCallback,
}

type DemandCallback = Arc<dyn Fn(String, bool) + Send + Sync>;

pub struct TopicRouter {
    pub conversation_progress: Arc<crate::conversation::progress::ConversationProgressStore>,
    retained: Arc<RwLock<RetainedStore>>,
    subscribers: Arc<RwLock<Vec<TopicSubscription>>>,
    next_id: AtomicU64,
    demands: Mutex<Vec<DemandHook>>,
    demand_counts: Mutex<HashMap<String, usize>>,
    demand_hooks: Once,
}

struct TopicSubscription {
    id: u64,
    pattern: TopicPattern,
    pattern_str: String,
    tx: mpsc::Sender<(String, RepoMessage)>,
}

/// repo ごとの router。購読と repo の起動はどちらが先でもよく、必ず [`shared_router`] で取る。
pub(crate) type CanvasRouters =
    std::sync::Arc<RwLock<std::collections::HashMap<String, Arc<TopicRouter>>>>;

pub(crate) async fn shared_router(routers: &CanvasRouters, key: &str) -> Arc<TopicRouter> {
    let mut routers = routers.write().await;
    routers.entry(key.to_string()).or_default().clone()
}

impl TopicRouter {
    pub fn new() -> Self {
        Self {
            conversation_progress: Default::default(),
            retained: Arc::new(RwLock::new(RetainedStore::new())),
            subscribers: Arc::new(RwLock::new(Vec::new())),
            next_id: AtomicU64::new(0),
            demands: Mutex::new(Vec::new()),
            demand_counts: Mutex::new(HashMap::new()),
            demand_hooks: Once::new(),
        }
    }

    pub async fn route(&self, msg: RepoMessage) {
        let topic = Self::message_to_topic(&msg);

        if TopicPath::parse(&topic).is_retained() {
            self.retained.write().await.set(&topic, msg.clone());
        }

        let subs = self.subscribers.read().await;
        for sub in subs.iter() {
            if TopicPath::parse(&topic).matches(&sub.pattern) {
                let _ = sub.tx.try_send((topic.clone(), msg.clone()));
            }
        }
    }

    fn lane_seg(lane: &Option<String>) -> &str {
        vp_paths::canonical_lane_name(lane.as_deref().unwrap_or(""))
    }

    fn terminal_lane_key(lane: &str) -> String {
        lane.replace('/', "~")
    }

    /// Main Area に出している lane が購読する topic。流れる message は無く、購読者数だけを
    /// 「見られているか」として読む。会話の event の購読（sidebar も張る）とは別に数える。
    pub(crate) fn conversation_view_topic(lane: &str) -> String {
        format!(
            "repo/conversation/view/{}/active",
            Self::terminal_lane_key(lane)
        )
    }

    fn message_to_topic(msg: &RepoMessage) -> String {
        match msg {
            RepoMessage::Show { pane_id, lane, .. } => {
                format!(
                    "repo/board/command/show/{}/{}",
                    Self::lane_seg(lane),
                    pane_id
                )
            }
            RepoMessage::Clear { pane_id, lane, .. } => {
                format!(
                    "repo/board/command/clear/{}/{}",
                    Self::lane_seg(lane),
                    pane_id
                )
            }
            RepoMessage::BoardUpdated { scope, lane, .. } => {
                format!("repo/board/state/board/{}/{}", scope, Self::lane_seg(lane))
            }
            // 非 retained。retained にすると再接続のたびに古い editor_set が再実行される。
            RepoMessage::EditorCommand { request_id, .. } => {
                format!("repo/board/event/editor/{}", request_id)
            }
            RepoMessage::LaneTerminalOutput { lane, .. } => {
                format!("repo/terminal/data/{}/out", Self::terminal_lane_key(lane))
            }
            RepoMessage::ConversationEvent { lane, .. }
            | RepoMessage::PromptSuggestion { lane, .. }
            | RepoMessage::ClaudeSendQueue { lane, .. } => {
                format!(
                    "repo/conversation/data/{}/event",
                    Self::terminal_lane_key(lane)
                )
            }

            // 非 retained。retained だと再接続のたびに最後の switch が replay され、別 lane へ強制ジャンプする。
            RepoMessage::SwitchLane { .. } => "repo/board/event/switch-lane".to_string(),
            RepoMessage::LanesSnapshot { .. } => "repo/runtime/state/lanes".to_string(),
        }
    }

    pub async fn subscribe(&self, pattern: &str) -> (u64, mpsc::Receiver<(String, RepoMessage)>) {
        let pattern_str = pattern.to_string();
        let pattern = TopicPattern::parse(pattern);
        // route() は try_send（溢れ = 無音 drop）なので、transcript replay 1 本を丸ごと buffer できる容量にする。
        let (tx, rx) = mpsc::channel(1024);

        {
            let retained = self.retained.read().await;
            for (topic, msg) in retained.get_matching(&pattern) {
                let _ = tx.try_send((topic.to_string(), msg.clone()));
            }
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut subs = self.subscribers.write().await;
            subs.push(TopicSubscription {
                id,
                pattern,
                pattern_str: pattern_str.clone(),
                tx,
            });
        }

        // demand 計上: subscriber lock を解放してから評価する (cb は spawn して即返る)。
        self.fire_demand(&pattern_str, true);

        (id, rx)
    }

    pub async fn unsubscribe(&self, id: u64) {
        let removed = {
            let mut subs = self.subscribers.write().await;
            subs.iter()
                .position(|s| s.id == id)
                .map(|pos| subs.remove(pos).pattern_str)
        };
        if let Some(pattern_str) = removed {
            self.fire_demand(&pattern_str, false);
        }
    }

    /// demand hook を 1 回だけ登録する。戻った時には、別の task が登録していても必ず終わっている
    /// （登録の途中で購読すると、その demand は誰にも届かない）。
    pub(crate) fn init_demand_hooks(&self, register: impl FnOnce()) {
        self.demand_hooks.call_once(register);
    }

    pub fn register_demand<F>(&self, pattern: &str, cb: F)
    where
        F: Fn(String, bool) + Send + Sync + 'static,
    {
        self.demands.lock().unwrap().push(DemandHook {
            pattern: TopicPattern::parse(pattern),
            cb: Arc::new(cb),
        });
    }

    pub fn demand_active(&self, topic: &str) -> bool {
        self.demand_counts
            .lock()
            .unwrap()
            .get(topic)
            .is_some_and(|c| *c > 0)
    }

    pub async fn subscriber_epoch(&self, topic: &str) -> Option<u64> {
        let path = TopicPath::parse(topic);
        self.subscribers
            .read()
            .await
            .iter()
            .filter(|s| path.matches(&s.pattern))
            .map(|s| s.id)
            .max()
    }

    /// 計上は hook の有無に依らず常に行う（`demand_active` が hook 登録順序に依存しないため）。
    /// hook は 0↔1 遷移時だけでなく増減のたびに呼ぶ。daemon は死んだ GUI に QUIC idle timeout まで
    /// 気づかず、新購読が先・旧購読の掃除が後になると count が 0 を通らず edge が落ちるため。
    /// lock は cb 呼び出し前に手放す (cb が router を再帰 lock しても deadlock しない)。
    fn fire_demand(&self, topic: &str, added: bool) {
        {
            let mut counts = self.demand_counts.lock().unwrap();
            let entry = counts.entry(topic.to_string()).or_insert(0);
            if added {
                *entry += 1;
            } else if *entry > 0 {
                *entry -= 1;
            }
            if *entry == 0 {
                counts.remove(topic);
            }
        }
        self.call_demand_hooks(topic, added);
    }

    fn call_demand_hooks(&self, topic: &str, added: bool) {
        let to_call: Vec<DemandCallback> = {
            let demands = self.demands.lock().unwrap();
            let path = TopicPath::parse(topic);
            demands
                .iter()
                .filter(|h| path.matches(&h.pattern))
                .map(|h| h.cb.clone())
                .collect()
        };
        for cb in to_call {
            cb(topic.to_string(), added);
        }
    }

    /// repo や lane がまだ無い間に撃った demand は届かず、購読は張られたままなので次の契機も来ない。
    /// 受け手が揃った時に撃ち直す。
    pub fn refire_active_demands(&self) {
        let active: Vec<String> = self.demand_counts.lock().unwrap().keys().cloned().collect();
        for topic in active {
            self.call_demand_hooks(&topic, true);
        }
    }

    /// [`Self::refire_active_demands`] の 1 topic 分。
    pub(crate) fn refire_demand(&self, topic: &str) {
        if self.demand_active(topic) {
            self.call_demand_hooks(topic, true);
        }
    }

    pub fn retained(&self) -> Arc<RwLock<RetainedStore>> {
        self.retained.clone()
    }
}

impl Default for TopicRouter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Content, RepoMessage};

    #[test]
    fn nobody_gets_past_the_demand_hooks_while_they_are_being_registered() {
        let router = TopicRouter::new();
        let (entered, registering) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let (passed, second) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let router = &router;
            scope.spawn(move || {
                router.init_demand_hooks(|| {
                    entered.send(()).unwrap();
                    finished.recv().unwrap();
                });
            });
            registering.recv().unwrap();
            scope.spawn(move || {
                router.init_demand_hooks(|| panic!("2 度目の登録"));
                passed.send(()).unwrap();
            });
            let quiet = std::time::Duration::from_millis(200);
            assert!(
                second.recv_timeout(quiet).is_err(),
                "登録の途中で先へ進んだ"
            );
            finish.send(()).unwrap();
            second.recv().unwrap();
        });
    }

    #[test]
    fn editor_command_topic_is_under_board_and_not_retained() {
        let topic = TopicRouter::message_to_topic(&RepoMessage::EditorCommand {
            request_id: "r1".to_string(),
            op: "values".to_string(),
            field_id: None,
            value: None,
        });
        assert!(
            topic.starts_with("repo/board/event/editor/"),
            "topic={topic}"
        );
        assert!(
            !crate::repo::topic::TopicPath::parse(&topic).is_retained(),
            "EditorCommand が retained になっている: {topic}"
        );
    }

    fn make_show(pane_id: &str, text: &str) -> RepoMessage {
        RepoMessage::Show {
            pane_id: pane_id.to_string(),
            content: Content::Markdown(text.to_string()),
            append: false,
            title: None,
            lane: None,
            scope: None,
        }
    }

    fn make_show_lane(pane_id: &str, text: &str, lane: &str) -> RepoMessage {
        RepoMessage::Show {
            pane_id: pane_id.to_string(),
            content: Content::Markdown(text.to_string()),
            append: false,
            title: None,
            lane: Some(lane.to_string()),
            scope: None,
        }
    }

    fn lanes_snapshot() -> RepoMessage {
        RepoMessage::LanesSnapshot {
            lanes: vec![],
            origin: None,
        }
    }

    fn switch_lane(lane: &str) -> RepoMessage {
        RepoMessage::SwitchLane {
            lane: lane.to_string(),
        }
    }

    #[test]
    fn test_message_to_topic_show() {
        let msg = make_show("lead", "# Hello");
        let topic = TopicRouter::message_to_topic(&msg);
        assert_eq!(topic, "repo/board/command/show/lead/lead");
    }

    #[test]
    fn test_message_to_topic_show_sub_lane() {
        let msg = make_show_lane("lead", "# Hi", "feat-api");
        let topic = TopicRouter::message_to_topic(&msg);
        assert_eq!(topic, "repo/board/command/show/feat-api/lead");
    }

    #[test]
    fn test_per_lane_topic_separation() {
        let main = TopicRouter::message_to_topic(&make_show("lead", "a"));
        let sub = TopicRouter::message_to_topic(&make_show_lane("lead", "b", "feat-api"));
        assert_ne!(main, sub);
        assert!(TopicPath::parse(&main).is_retained());
        assert!(TopicPath::parse(&sub).is_retained());
    }

    #[test]
    fn test_message_to_topic_clear() {
        let msg = RepoMessage::Clear {
            pane_id: "side".to_string(),
            lane: None,
            scope: None,
        };
        let topic = TopicRouter::message_to_topic(&msg);
        assert_eq!(topic, "repo/board/command/clear/lead/side");
    }

    #[test]
    fn test_message_to_topic_lane_terminal_output() {
        let msg = RepoMessage::LaneTerminalOutput {
            live: false,
            lane: "vp/sub/foo".to_string(),
            session: 1,
            data: "aGVsbG8=".to_string(),
        };
        let topic = TopicRouter::message_to_topic(&msg);
        assert_eq!(topic, "repo/terminal/data/vp~sub~foo/out");
        assert!(!TopicPath::parse(&topic).is_retained());
    }

    #[test]
    fn test_lane_terminal_topics_are_per_lane() {
        let a = TopicRouter::message_to_topic(&RepoMessage::LaneTerminalOutput {
            live: false,
            lane: "vp/root".to_string(),
            session: 1,
            data: String::new(),
        });
        let b = TopicRouter::message_to_topic(&RepoMessage::LaneTerminalOutput {
            live: false,
            lane: "vp/sub/foo".to_string(),
            session: 1,
            data: String::new(),
        });
        assert_ne!(a, b);
    }

    #[test]
    fn test_lane_terminal_topic_ignores_session() {
        let s1 = TopicRouter::message_to_topic(&RepoMessage::LaneTerminalOutput {
            live: false,
            lane: "vp/root".to_string(),
            session: 1,
            data: String::new(),
        });
        let s2 = TopicRouter::message_to_topic(&RepoMessage::LaneTerminalOutput {
            live: false,
            lane: "vp/root".to_string(),
            session: 7,
            data: String::new(),
        });
        assert_eq!(s1, s2, "session は topic を分けない（落とし穴①）");
    }

    #[test]
    fn test_message_to_topic_conversation_event() {
        let msg = RepoMessage::ConversationEvent {
            lane: "vp/sub/foo".to_string(),
            session: 2,
            event: crate::conversation::ConversationEvent::MessageChunk {
                text: "hi".to_string(),
            },
            context_breakdown: Vec::new(),
            checkpoint: None,
        };
        let topic = TopicRouter::message_to_topic(&msg);
        assert_eq!(topic, "repo/conversation/data/vp~sub~foo/event");
        assert!(!TopicPath::parse(&topic).is_retained());
    }

    #[test]
    fn test_switch_lane_is_event_not_retained() {
        let msg = RepoMessage::SwitchLane {
            lane: "feat-api".to_string(),
        };
        let topic = TopicRouter::message_to_topic(&msg);
        assert_eq!(topic, "repo/board/event/switch-lane");
        assert!(!TopicPath::parse(&topic).is_retained());
    }

    #[test]
    fn test_message_to_topic_lanes_snapshot() {
        let msg = RepoMessage::LanesSnapshot {
            lanes: vec![],
            origin: None,
        };
        let topic = TopicRouter::message_to_topic(&msg);
        assert_eq!(topic, "repo/runtime/state/lanes");
        assert!(TopicPath::parse(&topic).is_retained());
    }

    #[tokio::test]
    async fn test_route_stores_retained_for_state() {
        let router = TopicRouter::new();

        router.route(lanes_snapshot()).await;

        let retained = router.retained.read().await;
        let msg = retained.get("repo/runtime/state/lanes");
        assert!(msg.is_some());
        assert!(matches!(msg.unwrap(), RepoMessage::LanesSnapshot { .. }));
    }

    #[tokio::test]
    async fn test_route_stores_retained_for_command() {
        let router = TopicRouter::new();

        let show = make_show("lead", "# Hello");
        router.route(show).await;

        let retained = router.retained.read().await;
        let msg = retained.get("repo/board/command/show/lead/lead");
        assert!(msg.is_some());
    }

    #[tokio::test]
    async fn test_route_does_not_store_event() {
        let router = TopicRouter::new();

        router.route(switch_lane("feat-api")).await;

        let retained = router.retained.read().await;
        assert!(retained.is_empty());
    }

    #[tokio::test]
    async fn test_subscribe_receives_retained_initial() {
        let router = TopicRouter::new();

        router.route(lanes_snapshot()).await;
        router.route(make_show("lead", "# Test")).await;

        let (_id, mut rx) = router.subscribe("repo/runtime/state/#").await;

        let (topic, msg) = rx.try_recv().expect("初期配信があるはず");
        assert_eq!(topic, "repo/runtime/state/lanes");
        assert!(matches!(msg, RepoMessage::LanesSnapshot { .. }));

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_subscribe_receives_new_messages() {
        let router = TopicRouter::new();

        let (_id, mut rx) = router.subscribe("repo/board/event/#").await;

        router.route(switch_lane("feat-api")).await;

        let (topic, received) = rx.try_recv().expect("メッセージを受信できるはず");
        assert_eq!(topic, "repo/board/event/switch-lane");
        assert!(matches!(received, RepoMessage::SwitchLane { .. }));
    }

    #[tokio::test]
    async fn test_subscribe_does_not_receive_unmatched() {
        let router = TopicRouter::new();

        let (_id, mut rx) = router.subscribe("repo/terminal/#").await;

        router.route(switch_lane("feat-api")).await;

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_wildcard_subscribe_all() {
        let router = TopicRouter::new();

        let (_id, mut rx) = router.subscribe("#").await;

        router.route(switch_lane("feat-api")).await;
        router.route(lanes_snapshot()).await;

        let (topic1, _) = rx.try_recv().expect("SwitchLane を受信");
        assert_eq!(topic1, "repo/board/event/switch-lane");

        let (topic2, _) = rx.try_recv().expect("LanesSnapshot を受信");
        assert_eq!(topic2, "repo/runtime/state/lanes");
    }

    #[tokio::test]
    async fn test_single_wildcard_subscribe() {
        let router = TopicRouter::new();

        let (_id, mut rx) = router.subscribe("repo/+/state/#").await;

        router.route(lanes_snapshot()).await;
        router
            .route(RepoMessage::BoardUpdated {
                scope: "lane".to_string(),
                lane: None,
                items: vec![],
                cursor: None,
            })
            .await;
        router.route(switch_lane("feat-api")).await;

        let (t1, _) = rx.try_recv().expect("LanesSnapshot を受信");
        assert_eq!(t1, "repo/runtime/state/lanes");

        let (t2, _) = rx.try_recv().expect("BoardUpdated を受信");
        assert_eq!(t2, "repo/board/state/board/lane/lead");

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_unsubscribe_stops_delivery() {
        let router = TopicRouter::new();

        let (id, mut rx) = router.subscribe("repo/runtime/#").await;

        router.route(lanes_snapshot()).await;
        assert!(rx.try_recv().is_ok());

        router.unsubscribe(id).await;

        router.route(lanes_snapshot()).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_multiple_subscribers() {
        let router = TopicRouter::new();

        let (_id1, mut rx1) = router.subscribe("repo/runtime/#").await;
        let (_id2, mut rx2) = router.subscribe("repo/+/state/#").await;

        router.route(lanes_snapshot()).await;

        assert!(rx1.try_recv().is_ok());
        assert!(rx2.try_recv().is_ok());
    }

    #[tokio::test]
    async fn test_demand_consumer_converges_on_current_level() {
        use std::sync::Mutex as StdMutex;
        let router = Arc::new(TopicRouter::new());
        let verdict: Arc<StdMutex<Vec<bool>>> = Arc::new(StdMutex::new(Vec::new()));
        {
            let v = verdict.clone();
            let weak = Arc::downgrade(&router);
            router.register_demand("repo/terminal/data/+/out", move |topic, _added| {
                let Some(r) = weak.upgrade() else { return };
                v.lock().unwrap().push(r.demand_active(&topic));
            });
        }
        let last = || *verdict.lock().unwrap().last().expect("hook が呼ばれる");

        let (id1, _rx1) = router.subscribe("repo/terminal/data/vp~root/out").await;
        assert!(last(), "購読者が居る = start");
        let (id2, _rx2) = router.subscribe("repo/terminal/data/vp~root/out").await;
        assert!(last(), "2 本目でも結論は start（回数ではなく level）");

        router.unsubscribe(id1).await;
        assert!(last(), "残 1 なので stop に倒れない");

        router.unsubscribe(id2).await;
        assert!(!last(), "誰も居なくなったら stop");
    }

    #[tokio::test]
    async fn test_demand_survives_stale_subscriber_outliving_reconnect() {
        use std::sync::Mutex as StdMutex;
        let router = Arc::new(TopicRouter::new());
        let verdict: Arc<StdMutex<Vec<bool>>> = Arc::new(StdMutex::new(Vec::new()));
        {
            let v = verdict.clone();
            let weak = Arc::downgrade(&router);
            router.register_demand("repo/terminal/data/+/out", move |topic, _added| {
                let Some(r) = weak.upgrade() else { return };
                v.lock().unwrap().push(r.demand_active(&topic));
            });
        }
        let topic = "repo/terminal/data/vp~root/out";

        let (stale, _rx_stale) = router.subscribe(topic).await;
        let after_first = verdict.lock().unwrap().len();

        let (_fresh, _rx_fresh) = router.subscribe(topic).await;

        let (calls, verdict_now) = {
            let v = verdict.lock().unwrap();
            (v.len(), *v.last().expect("hook が呼ばれる"))
        };
        assert!(
            calls > after_first,
            "stale が残ったままの再購読でも hook が飛ぶ（旧 edge 実装はここで飛ばなかった）"
        );
        assert!(
            verdict_now,
            "結論は『購読者が居る』= start（level 直読なので count=2 でも正しい）"
        );

        let before_cleanup = verdict.lock().unwrap().len();
        router.unsubscribe(stale).await;
        let (calls, verdict_now) = {
            let v = verdict.lock().unwrap();
            (v.len(), *v.last().expect("hook が呼ばれる"))
        };
        assert!(calls > before_cleanup, "掃除でも hook は飛ぶ");
        assert!(
            verdict_now,
            "生きた購読が残っていれば stop に倒れない（方向ではなく level で決める）"
        );
    }

    #[tokio::test]
    async fn test_demand_per_lane_independent() {
        use std::sync::Mutex as StdMutex;
        let router = TopicRouter::new();
        let started: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        {
            let log = started.clone();
            router.register_demand("repo/terminal/data/+/out", move |topic, active| {
                if active {
                    log.lock().unwrap().push(topic);
                }
            });
        }

        let (_a, _ra) = router.subscribe("repo/terminal/data/vp~root/out").await;
        let (_b, _rb) = router.subscribe("repo/terminal/data/vp~sub~foo/out").await;

        let log = started.lock().unwrap();
        assert_eq!(log.len(), 2, "lane ごとに独立して start");
        assert!(log.contains(&"repo/terminal/data/vp~root/out".to_string()));
        assert!(log.contains(&"repo/terminal/data/vp~sub~foo/out".to_string()));
    }

    #[tokio::test]
    async fn test_demand_ignores_non_matching_pattern() {
        use std::sync::atomic::AtomicUsize;
        let router = TopicRouter::new();
        let fired = Arc::new(AtomicUsize::new(0));
        {
            let f = fired.clone();
            router.register_demand("repo/terminal/data/+/out", move |_t, _a| {
                f.fetch_add(1, Ordering::Relaxed);
            });
        }
        let (_id, _rx) = router.subscribe("repo/board/#").await;
        assert_eq!(fired.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn test_subscribe_without_demand_hook_is_noop() {
        let router = TopicRouter::new();
        let (id, _rx) = router.subscribe("repo/board/#").await;
        router.unsubscribe(id).await;
        assert!(!router.demand_active("repo/board/#"));
    }

    #[tokio::test]
    async fn test_demand_active_reads_current_subscribers_without_hooks() {
        let router = TopicRouter::new();
        let topic = "repo/terminal/data/vp~root/out";
        assert!(!router.demand_active(topic), "購読前は inactive");

        let (id1, _rx1) = router.subscribe(topic).await;
        assert!(router.demand_active(topic), "hook 無しでも計上される");

        let (id2, _rx2) = router.subscribe(topic).await;
        router.unsubscribe(id1).await;
        assert!(router.demand_active(topic), "残 1 本なら active");
        router.unsubscribe(id2).await;
        assert!(!router.demand_active(topic), "0 本で inactive に戻る");

        let (_id3, _rx3) = router.subscribe("repo/terminal/data/other~root/out").await;
        assert!(!router.demand_active(topic));
    }

    #[tokio::test]
    async fn test_refire_active_demands_recalls_active_starts() {
        use std::sync::atomic::AtomicUsize;
        let router = TopicRouter::new();
        let starts = Arc::new(AtomicUsize::new(0));
        {
            let s = starts.clone();
            router.register_demand("repo/terminal/data/+/out", move |_t, active| {
                if active {
                    s.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let (id, _rx) = router.subscribe("repo/terminal/data/vp~root/out").await;
        assert_eq!(starts.load(Ordering::Relaxed), 1, "初回 0→1 start");

        router.refire_active_demands();
        assert_eq!(starts.load(Ordering::Relaxed), 2, "catch-up で再発火");

        router.unsubscribe(id).await;
        router.refire_active_demands();
        assert_eq!(starts.load(Ordering::Relaxed), 2, "active 無しなら no-op");
    }

    #[test]
    fn test_default() {
        let _router = TopicRouter::default();
    }
}
