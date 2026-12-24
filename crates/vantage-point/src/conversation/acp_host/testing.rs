use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use agent_client_protocol::{Channel, RawJsonRpcMessage, RawJsonRpcParams, TransportFrame};
use futures::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::mpsc;

pub(crate) enum Step {
    Update(Value),
    EndTurn,
    Close,
    ReleaseConfig,
    Elicit(Value),
}

const ELICIT_ID: &str = "elicit-1";

#[derive(Clone, Default)]
pub(crate) struct Script {
    pub replay: Vec<Value>,
    pub config: Vec<Value>,
    pub load_error: bool,
    pub hold_config: bool,
    pub config_after_model: Option<Vec<Value>>,
    pub reject_config: Option<String>,
    pub ignore_config: bool,
    /// agy 1.6.4 と同じ能力（fork・追加の作業 root・添付）を名乗り、`session/fork` に `fork-1` を返す。
    pub agy: bool,
    /// `agy` の能力から画像だけを外す。
    pub no_image: bool,
}

pub(crate) type Log = Arc<Mutex<Vec<(String, Value)>>>;

pub(crate) struct FakeAgent {
    pub steps: mpsc::UnboundedSender<Step>,
    pub log: Log,
}

impl FakeAgent {
    pub(crate) fn new(script: Script) -> (Self, FakeConnector) {
        let (steps, rx) = mpsc::unbounded_channel();
        let log = Log::default();
        (
            Self {
                steps,
                log: Arc::clone(&log),
            },
            FakeConnector {
                script,
                steps: Arc::new(tokio::sync::Mutex::new(rx)),
                log,
            },
        )
    }

    pub(crate) fn update(&self, update: Value) {
        self.steps.send(Step::Update(update)).expect("偽の agent");
    }

    pub(crate) fn end_turn(&self) {
        self.steps.send(Step::EndTurn).expect("偽の agent");
    }

    pub(crate) fn close(&self) {
        self.steps.send(Step::Close).expect("偽の agent");
    }

    pub(crate) fn release_config(&self) {
        self.steps.send(Step::ReleaseConfig).expect("偽の agent");
    }

    pub(crate) fn elicit(&self, form: Value) {
        self.steps.send(Step::Elicit(form)).expect("偽の agent");
    }

    pub(crate) async fn wait_for(&self, method: &str) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !self.methods().iter().any(|m| m == method) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "偽の agent に {method} が届かない。届いたもの: {:?}",
                self.methods()
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// `method` で届いた要求の params（届いた順）。
    pub(crate) fn params_of(&self, method: &str) -> Vec<Value> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    pub(crate) fn methods(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|(method, _)| method.clone())
            .collect()
    }
}

pub(crate) fn agent_text(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}

pub(crate) fn user_text(text: &str) -> Value {
    json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": text}})
}

pub(crate) struct FakeConnector {
    script: Script,
    steps: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Step>>>,
    log: Log,
}

impl agent_chat_acp::Connector for FakeConnector {
    type Transport = Channel;

    fn connect(&mut self) -> Result<Channel, String> {
        let (client, agent) = Channel::duplex();
        tokio::spawn(run(
            agent,
            self.script.clone(),
            Arc::clone(&self.steps),
            Arc::clone(&self.log),
        ));
        Ok(client)
    }

    fn pid(&self) -> Option<u32> {
        Some(4242)
    }
}

fn params(params: Option<&RawJsonRpcParams>) -> Value {
    params
        .cloned()
        .map_or(Value::Null, RawJsonRpcParams::into_value)
}

fn send(peer: &Channel, message: RawJsonRpcMessage) {
    let _ = peer.tx.unbounded_send(TransportFrame::Single(message));
}

fn send_update(peer: &Channel, session: &str, update: &Value) {
    let message = RawJsonRpcMessage::notification(
        "session/update".to_owned(),
        json!({"sessionId": session, "update": update}),
    )
    .expect("update");
    send(peer, message);
}

async fn run(
    mut peer: Channel,
    mut script: Script,
    steps: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Step>>>,
    log: Log,
) {
    let mut steps = steps.lock().await;
    let mut session = "new-1".to_string();
    let mut pending_prompts = VecDeque::new();
    let mut pending_config = None;
    loop {
        let frame = tokio::select! {
            frame = peer.rx.next() => match frame {
                Some(frame) => frame,
                None => return,
            },
            Some(step) = steps.recv() => {
                match step {
                    Step::Close => return,
                    Step::ReleaseConfig => {
                        if let Some(id) = pending_config.take() {
                            send(
                                &peer,
                                RawJsonRpcMessage::response(
                                    id,
                                    Ok(json!({"configOptions": script.config})),
                                ),
                            );
                        }
                    }
                    Step::Update(update) => send_update(&peer, &session, &update),
                    Step::Elicit(mut form) => {
                        form["sessionId"] = json!(session);
                        let request = RawJsonRpcMessage::request(
                            "elicitation/create".to_owned(),
                            form,
                            ELICIT_ID.to_string(),
                        )
                        .expect("elicitation");
                        send(&peer, request);
                    }
                    Step::EndTurn => {
                        if let Some(id) = pending_prompts.pop_front() {
                            send(
                                &peer,
                                RawJsonRpcMessage::response(id, Ok(json!({"stopReason": "end_turn"}))),
                            );
                        }
                    }
                }
                continue;
            }
        };
        let TransportFrame::Single(message) = frame else {
            continue;
        };
        match message {
            RawJsonRpcMessage::Request(request) => {
                let p = params(request.params.as_ref());
                log.lock()
                    .unwrap()
                    .push((request.method.to_string(), p.clone()));
                let result = match &*request.method {
                    "initialize" if script.agy => Ok(json!({
                        "protocolVersion": 1,
                        "agentCapabilities": {
                            "loadSession": true,
                            "promptCapabilities": {"image": !script.no_image, "audio": true, "embeddedContext": true},
                            "sessionCapabilities": {"fork": {}, "close": {}, "additionalDirectories": {}},
                            "_meta": {"antigravity": {"systemPrompt": {"append": true}}},
                        },
                    })),
                    "session/fork" if script.agy => Ok(json!({"sessionId": "fork-1"})),
                    "session/close" if script.agy => Ok(json!({})),
                    "initialize" => Ok(
                        json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}),
                    ),
                    "session/new" => {
                        session = "new-1".to_string();
                        Ok(json!({"sessionId": session, "configOptions": script.config}))
                    }
                    "session/load" if script.load_error => {
                        Err(agent_client_protocol::Error::invalid_params())
                    }
                    "session/load" => {
                        session = p["sessionId"].as_str().unwrap_or_default().to_string();
                        for update in &script.replay {
                            send_update(&peer, &session, update);
                        }
                        Ok(json!({"configOptions": script.config}))
                    }
                    "session/set_config_option"
                        if script.reject_config.as_deref() == p["configId"].as_str() =>
                    {
                        Err(agent_client_protocol::Error::invalid_params())
                    }
                    "session/set_config_option" => {
                        if p["configId"] == "model"
                            && let Some(options) = &script.config_after_model
                        {
                            script.config = options.clone();
                        }
                        for option in &mut script.config {
                            if option["id"] == p["configId"] && !script.ignore_config {
                                option["currentValue"] = p["value"].clone();
                            }
                        }
                        if script.hold_config {
                            pending_config = Some(request.id.clone());
                            continue;
                        }
                        Ok(json!({"configOptions": script.config}))
                    }
                    "session/prompt" => {
                        pending_prompts.push_back(request.id.clone());
                        continue;
                    }
                    _ => Err(agent_client_protocol::Error::method_not_found()),
                };
                send(&peer, RawJsonRpcMessage::response(request.id, result));
            }
            RawJsonRpcMessage::Notification(notification) => {
                log.lock().unwrap().push((
                    notification.method.to_string(),
                    params(notification.params.as_ref()),
                ));
                if &*notification.method == "session/cancel" {
                    for id in pending_prompts.drain(..) {
                        send(
                            &peer,
                            RawJsonRpcMessage::response(id, Ok(json!({"stopReason": "cancelled"}))),
                        );
                    }
                }
            }
            RawJsonRpcMessage::Response(response) => {
                let value = serde_json::to_value(&response).unwrap_or_default();
                if value["id"] == ELICIT_ID {
                    log.lock()
                        .unwrap()
                        .push(("elicitation/response".to_string(), value));
                }
            }
        }
    }
}
