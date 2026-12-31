use crate::event_proxy::EventLoopProxy;

use crate::daemon::conn::{SharedDaemonConn, SubscriptionOutcome};
use crate::events::AppEvent;

#[derive(Debug)]
pub(crate) enum ConversationCmd {
    Submit {
        client_user_message_id: String,
        reply: tokio::sync::oneshot::Sender<crate::conversation_submission::SubmitReply>,
        prompt: String,
        session: Option<u32>,
        images: Vec<serde_json::Value>,
    },
    Respond {
        request_id: String,
        answers: Option<serde_json::Value>,
        behavior: Option<String>,
        message: Option<String>,
        session: Option<u32>,
    },
    Interrupt {
        session: Option<u32>,
    },
    SetPermissionMode {
        mode: String,
        session: Option<u32>,
    },
}

/// 停止が repo に届かなかった時に chat へ出す turn 終了 event。webview は応答中の発話を送信待ちに溜めるので、
/// 応答中が残ると停止も次の発話も効かなくなる。
pub(crate) fn interrupt_undelivered_event(reason: &str) -> serde_json::Value {
    serde_json::json!({
        "kind": "error",
        "message": format!("停止を engine に届けられませんでした（{reason}）"),
    })
}

/// `pane` envelope の event。外側に添えられた Context の内訳と、ファイルを戻せる発話の id を event の中へ移す。
/// 次の発話の候補と、Claude の中で待っている発話は、会話の event ではなく単独の message で届くので、同じ形に直す。
fn pane_event(payload: &serde_json::Value) -> Option<serde_json::Value> {
    if payload["type"] == "prompt_suggestion" {
        return Some(serde_json::json!({
            "kind": "prompt_suggestion",
            "suggestion": payload["suggestion"],
        }));
    }
    if payload["type"] == "claude_send_queue" {
        let mut event = serde_json::json!({ "kind": "claude_send_queue" });
        // 無い項目を null で足すと、項目の少ない古い daemon の一覧が丸ごと読めなくなる。
        for key in ["queued", "withdrawn", "turn_starts"] {
            if let Some(value) = payload.get(key) {
                event[key] = value.clone();
            }
        }
        return Some(event);
    }
    let mut event = payload.get("event")?.clone();
    if let Some(fields) = event.as_object_mut() {
        for key in ["context_breakdown", "checkpoint"] {
            if let Some(value) = payload.get(key) {
                fields.insert(key.into(), value.clone());
            }
        }
    }
    Some(event)
}

/// 失敗は新 daemon では Error frame（Err）、旧 daemon では成功 frame の `{"error": …}` で届く。
/// GUI だけ先に更新した場合に備えて両方を失敗として読む。
pub(crate) fn interrupt_failure<E: std::fmt::Display>(
    response: Result<serde_json::Value, E>,
) -> Option<String> {
    match response {
        Ok(value) => crate::daemon::control::rpc_error(&value),
        Err(e) => Some(e.to_string()),
    }
}

pub(crate) struct LaneConversation {
    pub(crate) cmd_tx: tokio::sync::mpsc::UnboundedSender<ConversationCmd>,
    in_view: tokio::sync::watch::Sender<bool>,
}

impl LaneConversation {
    #[cfg(test)]
    pub(crate) fn in_view(&self) -> bool {
        *self.in_view.borrow()
    }

    /// Main Area に出しているか。出している間だけ engine を起こしておく購読を持つ。
    pub(crate) fn set_in_view(&self, in_view: bool) {
        self.in_view
            .send_if_modified(|current| std::mem::replace(current, in_view) != in_view);
    }
}

pub(crate) fn spawn_conversation_session(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
    conn: SharedDaemonConn,
    repo_path: String,
    lane_key: String,
) -> LaneConversation {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (in_view, view_rx) = tokio::sync::watch::channel(false);
    rt_handle.spawn(conversation_session_loop(
        proxy, conn, repo_path, lane_key, cmd_rx, view_rx,
    ));
    LaneConversation { cmd_tx, in_view }
}

async fn conversation_session_loop(
    proxy: EventLoopProxy<AppEvent>,
    mut conn: SharedDaemonConn,
    repo_path: String,
    lane_key: String,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<ConversationCmd>,
    in_view: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let client = match conn.wait_client().await {
            Some(c) => c,
            None => return,
        };
        match run_conversation_session(
            &proxy,
            &repo_path,
            &lane_key,
            &client,
            &mut cmd_rx,
            in_view.clone(),
        )
        .await
        {
            Ok(SubscriptionOutcome::AppClosing) => return,
            Ok(SubscriptionOutcome::Disconnected) => {}
            Err(e) => {
                tracing::warn!("conversation session error: lane={}: {}", lane_key, e);
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
}

/// Main Area に出している間だけ持つ購読。daemon はこの購読の有無で engine を起こし、寝かせる。
trait ViewDemand {
    async fn enter(&mut self) -> Result<(), String>;
    /// 購読が切れるまで待つ。
    async fn lost(&mut self);
    async fn leave(&mut self);
}

struct DaemonView<'a> {
    client: &'a unison::ProtocolClient,
    repo_path: &'a str,
    lane_key: &'a str,
    channel: Option<unison::network::UnisonChannel>,
}

impl ViewDemand for DaemonView<'_> {
    async fn enter(&mut self) -> Result<(), String> {
        let channel = self
            .client
            .open_channel("gui")
            .await
            .map_err(|e| format!("open gui channel (conversation view): {e}"))?;
        // 応答の前に中断されても `leave` が降りられるよう、先に持つ。
        let channel = self.channel.insert(channel);
        let topic = format!(
            "repo/conversation/view/{}/active",
            self.lane_key.replace('/', "~")
        );
        channel
            .request::<serde_json::Value, serde_json::Value>(
                "subscribe",
                &serde_json::json!({ "repo_path": self.repo_path, "pattern": topic }),
            )
            .await
            .map_err(|e| format!("conversation view subscribe handshake: {e}"))?;
        // 購読の直後に engine 復活 + replay の demand を毎回明示的に撃つ。daemon の hook は再起動レースで
        // 取りこぼすことがあり、chat が空で始まる。冪等なので二重発火は無害。
        if let Err(e) = channel
            .request::<serde_json::Value, serde_json::Value>(
                "conversation_demand_start",
                &serde_json::json!({ "lane": self.lane_key }),
            )
            .await
        {
            tracing::warn!(
                "conversation view demand_start 失敗（次 submit の self-heal に委ねる, lane={}）: {e}",
                self.lane_key
            );
        }
        tracing::info!("conversation view enter: lane={}", self.lane_key);
        Ok(())
    }

    async fn lost(&mut self) {
        if let Some(channel) = &self.channel {
            while channel.recv().await.is_ok() {}
        }
        self.channel = None;
    }

    // channel を drop するだけでは daemon の demand は下がらない。明示的に購読を降りる。
    async fn leave(&mut self) {
        let Some(channel) = &self.channel else {
            return;
        };
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            channel.request::<serde_json::Value, serde_json::Value>(
                "unsubscribe",
                &serde_json::json!({}),
            ),
        )
        .await;
        // 応答を待つ間に中断されたら、次の `leave` がもう一度降りる。
        self.channel = None;
        tracing::info!("conversation view leave: lane={}", self.lane_key);
    }
}

const VIEW_RETRY: std::time::Duration = std::time::Duration::from_millis(500);

/// `in_view` に合わせて購読を出し入れする。終わるのは呼び手が future を落とした時だけ。
async fn hold_view(
    view: &mut impl ViewDemand,
    mut in_view: tokio::sync::watch::Receiver<bool>,
) -> std::convert::Infallible {
    // 送り手が消えたら（lane の会話を閉じた）、もう入り直さない。
    while in_view.has_changed().is_ok() && in_view.wait_for(|on| *on).await.is_ok() {
        if let Err(e) = view.enter().await {
            tracing::warn!("{e}");
            view.leave().await;
            tokio::time::sleep(VIEW_RETRY).await;
            continue;
        }
        let left = tokio::select! {
            _ = in_view.wait_for(|on| !*on) => true,
            _ = view.lost() => false,
        };
        if left {
            view.leave().await;
        } else {
            tokio::time::sleep(VIEW_RETRY).await;
        }
    }
    std::future::pending().await
}

async fn run_conversation_session(
    proxy: &EventLoopProxy<AppEvent>,
    repo_path: &str,
    lane_key: &str,
    client: &unison::ProtocolClient,
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<ConversationCmd>,
    in_view: tokio::sync::watch::Receiver<bool>,
) -> Result<SubscriptionOutcome, String> {
    let channel = client
        .open_channel("gui")
        .await
        .map_err(|e| format!("open gui channel (conversation): {}", e))?;
    let topic = format!(
        "repo/conversation/data/{}/event",
        lane_key.replace('/', "~")
    );
    channel
        .request::<serde_json::Value, serde_json::Value>(
            "subscribe",
            &serde_json::json!({ "repo_path": repo_path, "pattern": topic }),
        )
        .await
        .map_err(|e| format!("conversation subscribe handshake: {}", e))?;
    tracing::info!(
        "conversation session connected: lane={} topic={}",
        lane_key,
        topic
    );

    // 会話の event は retained でない。上の購読より先に表示の demand を出すと、replay が誰にも届かず chat が空になる。
    let mut view = DaemonView {
        client,
        repo_path,
        lane_key,
        channel: None,
    };
    let outcome = tokio::select! {
        outcome = pump_conversation(proxy, lane_key, &channel, cmd_rx) => outcome,
        never = hold_view(&mut view, in_view) => match never {},
    };
    view.leave().await;
    outcome
}

async fn pump_conversation(
    proxy: &EventLoopProxy<AppEvent>,
    lane_key: &str,
    channel: &unison::network::UnisonChannel,
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<ConversationCmd>,
) -> Result<SubscriptionOutcome, String> {
    use unison::network::MessageType;

    loop {
        tokio::select! {
            recvd = channel.recv() => {
                let msg = match recvd {
                    Ok(m) => m,
                    Err(_) => return Ok(SubscriptionOutcome::Disconnected),
                };
                if msg.msg_type != MessageType::Event || msg.method != "pane" {
                    continue;
                }
                let payload = match msg.payload_as_value() {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if let Some(event) = pane_event(&payload) {
                    let session = payload
                        .get("session")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1) as u32;
                    if proxy
                        .send_event(AppEvent::ConversationEvent {
                            lane: lane_key.to_string(),
                            event,
                            session,
                        })
                        .is_err()
                    {
                        return Ok(SubscriptionOutcome::AppClosing);
                    }
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(ConversationCmd::Submit { prompt, session, images, reply, client_user_message_id }) => {
                        if reply.is_closed() { continue; }
                        let result = channel
                            .request::<serde_json::Value, serde_json::Value>(
                                "conversation_submit",
                                &crate::chat::attachments::submit_payload(
                                    lane_key, session, &prompt, &client_user_message_id, images,
                                ),
                            )
                            .await;
                        let _ = reply.send(result);
                    }
                    Some(ConversationCmd::Respond { request_id, answers, behavior, message, session }) => {
                        let mut req = serde_json::json!({
                            "lane": lane_key, "request_id": request_id, "session": session,
                        });
                        if let Some(a) = answers {
                            req["answers"] = a;
                        }
                        if let Some(b) = behavior {
                            req["behavior"] = serde_json::Value::String(b);
                        }
                        if let Some(m) = message {
                            req["message"] = serde_json::Value::String(m);
                        }
                        let _ = channel
                            .request::<serde_json::Value, serde_json::Value>("conversation_respond", &req)
                            .await;
                    }
                    Some(ConversationCmd::Interrupt { session }) => {
                        let response = channel
                            .request::<serde_json::Value, serde_json::Value>(
                                "conversation_interrupt",
                                &serde_json::json!({ "lane": lane_key, "session": session }),
                            )
                            .await;
                        if let Some(reason) = interrupt_failure(response) {
                            tracing::warn!("conversation_interrupt 失敗: lane={lane_key}: {reason}");
                            if proxy
                                .send_event(AppEvent::ConversationEvent {
                                    lane: lane_key.to_string(),
                                    session: session.unwrap_or(1),
                                    event: interrupt_undelivered_event(&reason),
                                })
                                .is_err()
                            {
                                return Ok(SubscriptionOutcome::AppClosing);
                            }
                        }
                    }
                    Some(ConversationCmd::SetPermissionMode { mode, session }) => {
                        let _ = channel
                            .request::<serde_json::Value, serde_json::Value>(
                                "conversation_set_permission_mode",
                                &serde_json::json!({
                                    "lane": lane_key, "mode": mode, "session": session,
                                }),
                            )
                            .await;
                    }
                    // channel を drop するだけでは daemon の購読は残る。明示的に降りてから抜ける。
                    None => {
                        let _ = channel
                            .request::<serde_json::Value, serde_json::Value>(
                                "unsubscribe",
                                &serde_json::json!({}),
                            )
                            .await;
                        tracing::info!(
                            "conversation session disconnected: lane={lane_key} (unsubscribed)"
                        );
                        return Ok(SubscriptionOutcome::AppClosing);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_event_carries_the_context_breakdown() {
        let breakdown = serde_json::json!([{"id":"messages","tokens":7}]);
        let event = pane_event(&serde_json::json!({
            "event": {"kind":"context_usage","context_tokens":7}, "context_breakdown": breakdown,
        }))
        .unwrap();
        assert_eq!(event["context_tokens"], 7);
        assert_eq!(event["context_breakdown"], breakdown);
        let plain = serde_json::json!({"kind":"replay_start"});
        assert_eq!(
            pane_event(&serde_json::json!({"event": plain.clone()})),
            Some(plain)
        );
        assert_eq!(pane_event(&serde_json::json!({"session": 1})), None);
    }

    #[test]
    fn pane_event_reads_the_prompt_suggestion_and_its_withdrawal() {
        for suggestion in [serde_json::json!("run tests"), serde_json::Value::Null] {
            assert_eq!(
                pane_event(&serde_json::json!({
                    "type": "prompt_suggestion", "lane": "vp/lane/lead", "session": 2,
                    "suggestion": suggestion.clone(),
                })),
                Some(serde_json::json!({"kind": "prompt_suggestion", "suggestion": suggestion}))
            );
        }
    }

    #[test]
    fn pane_event_reads_the_claude_send_queue() {
        let queued = serde_json::json!([{"id": "a", "text": "t", "image_count": 0}]);
        assert_eq!(
            pane_event(&serde_json::json!({
                "type": "claude_send_queue", "lane": "vp/lane/lead", "session": 2,
                "queued": queued.clone(), "withdrawn": ["b"], "turn_starts": ["c"],
            })),
            Some(serde_json::json!({
                "kind": "claude_send_queue", "queued": queued, "withdrawn": ["b"], "turn_starts": ["c"],
            }))
        );
    }

    /// GUI だけ先に更新した時、daemon は `turn_starts` を知らない。
    #[test]
    fn a_send_queue_from_an_older_daemon_is_still_shown() {
        let event = pane_event(&serde_json::json!({
            "type": "claude_send_queue", "lane": "vp/lane/lead", "session": 1,
            "queued": [{"id": "a", "text": "t", "image_count": 0}], "withdrawn": [],
        }))
        .expect("event");
        assert!(event.get("turn_starts").is_none());
        let mut chat = crate::chat::model::ChatState::new();
        chat.fold_event(
            &serde_json::json!({"kind": "user_message", "text": "t", "client_id": "a"}),
        );
        chat.fold_event(&event);
        assert!(chat.items.is_empty(), "待っている発話は会話から外れる");
    }

    #[test]
    fn pane_event_carries_the_checkpoint_of_a_message() {
        let event = pane_event(&serde_json::json!({
            "type": "conversation_event", "lane": "vp/lane/lead", "session": 1,
            "event": {"kind": "user_message", "text": "t"}, "checkpoint": "u1",
        }))
        .expect("event");
        assert_eq!(event["checkpoint"], "u1");
    }

    #[test]
    fn interrupt_fallback_event_closes_the_turn() {
        let event = interrupt_undelivered_event("connection lost");
        let kind = event["kind"].as_str().expect("kind string");
        assert_eq!(kind, "error", "届かなかった理由を見せる");
        assert!(
            event["message"]
                .as_str()
                .is_some_and(|m| m.contains("connection lost")),
            "{event}"
        );
        assert!(
            crate::app::on_conversation::TURN_CLOSING_KINDS.contains(&kind),
            "error は turn を閉じる kind ではない"
        );
    }

    #[test]
    fn interrupt_failure_reads_both_daemon_error_forms() {
        const ERROR_FRAME: &str = r#"Protocol error: Request error: {"error":"conversation_interrupt: session が存在しません（addr=vp/lane/x, session=9）"}"#;
        assert_eq!(
            interrupt_failure(Err::<serde_json::Value, _>(ERROR_FRAME)).as_deref(),
            Some(ERROR_FRAME)
        );
        assert_eq!(
            interrupt_failure(Ok::<_, String>(
                serde_json::json!({ "error": "conversation_interrupt: Lane not found" })
            ))
            .as_deref(),
            Some("conversation_interrupt: Lane not found")
        );
        assert_eq!(
            interrupt_failure(Ok::<_, String>(
                serde_json::json!({ "status": "ok", "lane": "vp/lane/x" })
            )),
            None,
            "届いた停止は失敗にしない"
        );
    }

    /// daemon の `gui` channel の代わり。届いた要求を（topic か method で）順に記録する。
    async fn fake_daemon() -> (
        unison::network::ServerHandle,
        std::sync::Arc<unison::ProtocolClient>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        use unison::network::MessageType;
        use unison::network::channel::UnisonChannel;
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let (seen, requests) = tokio::sync::mpsc::unbounded_channel();
        let server = std::sync::Arc::new(unison::ProtocolServer::with_identity("t", "1", "test"));
        server
            .register_channel("gui", move |_ctx, stream| {
                let seen = seen.clone();
                async move {
                    let ch: UnisonChannel = UnisonChannel::new(stream);
                    let mut topic = String::new();
                    while let Ok(msg) = ch.recv().await {
                        if msg.msg_type != MessageType::Request {
                            continue;
                        }
                        if msg.method == "subscribe" {
                            topic = msg.payload_as_value().unwrap_or_default()["pattern"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string();
                        }
                        let _ = seen.send(format!("{} {topic}", msg.method));
                        ch.send_response(msg.id, &msg.method, &serde_json::json!({}))
                            .await?;
                    }
                    Ok(())
                }
            })
            .await;
        let handle = server.listener("[::1]:0").spawn().await.unwrap();
        let transport = unison::network::quic::QuicClient::insecure_localhost().unwrap();
        let client = std::sync::Arc::new(unison::ProtocolClient::new(transport));
        client
            .connect(&handle.local_addr().to_string())
            .await
            .unwrap();
        (handle, client, requests)
    }

    const DATA: &str = "repo/conversation/data/vp~lane~lead/event";
    const VIEW: &str = "repo/conversation/view/vp~lane~lead/active";

    async fn next(requests: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
            .await
            .expect("要求が届かない")
            .expect("daemon")
    }

    async fn assert_quiet(requests: &mut tokio::sync::mpsc::UnboundedReceiver<String>) {
        let more =
            tokio::time::timeout(std::time::Duration::from_millis(200), requests.recv()).await;
        assert!(more.is_err(), "余分な要求: {more:?}");
    }

    /// engine を起こすのは表示中だけ。replay を受け取れるよう、表示の demand は event の購読より後に出す。
    #[tokio::test]
    async fn only_the_lane_in_view_demands_an_engine() {
        let (_server, client, mut requests) = fake_daemon().await;
        let (proxy, _events) = EventLoopProxy::channel(None);
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (in_view, view_rx) = tokio::sync::watch::channel(false);
        let lane = LaneConversation { cmd_tx, in_view };
        let session = tokio::task::LocalSet::new();
        session
            .run_until(async {
                let running = tokio::task::spawn_local(async move {
                    run_conversation_session(
                        &proxy,
                        "/w/vp",
                        "vp/lane/lead",
                        &client,
                        &mut cmd_rx,
                        view_rx,
                    )
                    .await
                });
                assert_eq!(next(&mut requests).await, format!("subscribe {DATA}"));
                assert_quiet(&mut requests).await;

                for _ in 0..2 {
                    lane.set_in_view(true);
                    assert_eq!(next(&mut requests).await, format!("subscribe {VIEW}"));
                    assert_eq!(
                        next(&mut requests).await,
                        format!("conversation_demand_start {VIEW}")
                    );
                    lane.set_in_view(true);
                    assert_quiet(&mut requests).await;
                    lane.set_in_view(false);
                    assert_eq!(next(&mut requests).await, format!("unsubscribe {VIEW}"));
                }

                // 表示したまま lane の会話を閉じても、両方の購読を降りる。
                lane.set_in_view(true);
                next(&mut requests).await;
                next(&mut requests).await;
                drop(lane);
                let mut closed = [next(&mut requests).await, next(&mut requests).await];
                closed.sort();
                assert_eq!(
                    closed,
                    [format!("unsubscribe {DATA}"), format!("unsubscribe {VIEW}")]
                );
                assert!(matches!(
                    running.await.unwrap(),
                    Ok(SubscriptionOutcome::AppClosing)
                ));
            })
            .await;
    }

    #[tokio::test]
    async fn a_reconnect_in_view_subscribes_events_before_the_view() {
        let (_server, client, mut requests) = fake_daemon().await;
        let (proxy, _events) = EventLoopProxy::channel(None);
        let (_cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_in_view, view_rx) = tokio::sync::watch::channel(true);
        let session = run_conversation_session(
            &proxy,
            "/w/vp",
            "vp/lane/lead",
            &client,
            &mut cmd_rx,
            view_rx,
        );
        let order = async {
            let mut seen = Vec::new();
            for _ in 0..3 {
                seen.push(next(&mut requests).await);
            }
            seen
        };
        tokio::select! {
            _ = session => panic!("切断していない"),
            seen = order => assert_eq!(
                seen,
                [
                    format!("subscribe {DATA}"),
                    format!("subscribe {VIEW}"),
                    format!("conversation_demand_start {VIEW}"),
                ]
            ),
        }
    }

    #[derive(Default)]
    struct FlakyView {
        failures: usize,
        losses: usize,
        log: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
    }

    impl ViewDemand for FlakyView {
        async fn enter(&mut self) -> Result<(), String> {
            self.log.borrow_mut().push("enter");
            if self.failures > 0 {
                self.failures -= 1;
                return Err("refused".into());
            }
            Ok(())
        }
        async fn lost(&mut self) {
            if self.losses == 0 {
                std::future::pending::<()>().await;
            }
            self.losses -= 1;
        }
        async fn leave(&mut self) {
            self.log.borrow_mut().push("leave");
        }
    }

    #[tokio::test]
    async fn a_view_that_failed_or_was_lost_is_taken_again_while_in_view() {
        for (failures, losses, expected) in [
            (1, 0, vec!["enter", "leave", "enter"]),
            (0, 1, vec!["enter", "enter"]),
        ] {
            let mut view = FlakyView {
                failures,
                losses,
                ..Default::default()
            };
            let log = view.log.clone();
            let (_in_view, rx) = tokio::sync::watch::channel(true);
            let _ = tokio::time::timeout(VIEW_RETRY * 2, hold_view(&mut view, rx)).await;
            assert_eq!(*log.borrow(), expected);
        }
    }
}
