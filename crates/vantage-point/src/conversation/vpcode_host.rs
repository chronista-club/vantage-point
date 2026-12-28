use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use super::event::ConversationEvent;
use super::host::{InFlight, PermissionDecision};

fn observe_vpcode(operation: &str, outcome: &str, repo: &str, lane: &str) {
    if let Err(e) = crate::observation::record_vpcode(operation, outcome, repo, lane) {
        tracing::warn!("vpcode observation の記録に失敗: {e}");
    }
}

#[derive(Debug, Clone)]
pub struct VpcodeHostConfig {
    pub cwd: String,
    pub repo: String,
    pub lane: String,
    pub lane_label: String,
    pub session_key: crate::lane::session_registry::SessionKey,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub permission_mode: Option<String>,
}

struct VcpState {
    ready: bool,
    queue: VecDeque<String>,
    in_flight: InFlight,
    child_pid: Option<u32>,
    last_envelope_id: Option<String>,
    stopping: bool,
    dead: bool,
    auto_approve: bool,
    stderr_tail: VecDeque<String>,
}

struct VcpInner {
    event_tx: broadcast::Sender<ConversationEvent>,
    repo: String,
    lane: String,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    state: Mutex<VcpState>,
    child: Mutex<Option<Child>>,
}

impl VcpInner {
    async fn write_line(&self, line: &str) -> std::io::Result<()> {
        let mut guard = self.stdin.lock().await;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| std::io::Error::other("vpcode stdin は閉じられています"))?;
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        stdin.write_all(&buf).await?;
        stdin.flush().await
    }

    fn emit(&self, event: ConversationEvent) {
        {
            let mut st = self.state.lock().expect("vcp state lock");
            match &event {
                ConversationEvent::MessageChunk { .. } | ConversationEvent::ThoughtChunk { .. } => {
                    st.in_flight.tail.push(event.clone());
                }
                ConversationEvent::SessionInit { .. }
                | ConversationEvent::TurnCompleted { .. }
                | ConversationEvent::Error { .. }
                | ConversationEvent::EngineExited { .. } => {
                    st.in_flight.tail.clear();
                    st.in_flight.seq = st.in_flight.seq.wrapping_add(1);
                }
                _ => {}
            }
        }
        let _ = self.event_tx.send(event);
    }
}

pub struct VpcodeHost {
    inner: Arc<VcpInner>,
    reader: Option<JoinHandle<()>>,
    session_id: String,
}

impl VpcodeHost {
    pub fn spawn(config: VpcodeHostConfig) -> anyhow::Result<Self> {
        let model = resolve_model(config.model.clone(), std::env::var("VPCODE_MODEL").ok())
            .ok_or_else(|| {
                observe_vpcode("model_resolve", "failed", &config.repo, &config.lane);
                anyhow::anyhow!(
                    "vpcode の model を解決できません（session の model 指定か、daemon 環境の VPCODE_MODEL）。候補は `vpcode --models` で一覧できます"
                )
            })?;
        let session_id = match &config.session_id {
            Some(id) => id.clone(),
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                let (lane_label, key) =
                    crate::lane::session_registry::parse_session_label(&config.lane);
                if let Err(e) = crate::lane::session_registry::set_conversation(
                    &config.repo,
                    lane_label,
                    "vpcode",
                    key,
                    Some(&id),
                ) {
                    tracing::warn!("vpcode: 会話 id の registry 書き込みに失敗: {e}");
                }
                id
            }
        };
        let transcript = super::vpcode_transcript::load_messages(&config.repo, &config.lane);
        let last_envelope_id = super::vpcode_transcript::last_id(&config.repo, &config.lane);

        let mut cmd = tokio::process::Command::new("vpcode");
        for key in crate::spawn_env::inherited_agent_host_env_to_strip() {
            cmd.env_remove(key);
        }
        cmd.arg("--vcp")
            .current_dir(&config.cwd)
            .env("VP_REPO", &config.repo)
            .env("VP_LANE", &config.lane_label)
            .env("VP_SESSION_KEY", config.session_key.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        observe_vpcode("process_start", "started", &config.repo, &config.lane);
        let mut child = cmd.spawn().map_err(|e| {
            observe_vpcode("process_start", "failed", &config.repo, &config.lane);
            anyhow::anyhow!("vpcode の起動に失敗（PATH に vpcode が要ります）: {e}")
        })?;
        observe_vpcode("process_start", "succeeded", &config.repo, &config.lane);
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("vpcode の stdout が取れません"))?;
        let stderr = child.stderr.take();
        let child_pid = child.id();

        let (event_tx, _rx) = broadcast::channel::<ConversationEvent>(256);
        let inner = Arc::new(VcpInner {
            event_tx,
            repo: config.repo.clone(),
            lane: config.lane.clone(),
            stdin: tokio::sync::Mutex::new(stdin),
            state: Mutex::new(VcpState {
                ready: false,
                queue: VecDeque::new(),
                in_flight: InFlight::default(),
                child_pid,
                last_envelope_id,
                stopping: false,
                dead: false,
                auto_approve: config
                    .permission_mode
                    .as_deref()
                    .and_then(parse_permission_mode)
                    .unwrap_or(false),
                stderr_tail: VecDeque::new(),
            }),
            child: Mutex::new(Some(child)),
        });
        if let Some(stderr) = stderr {
            let drain = inner.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.trim().is_empty() {
                        continue;
                    }
                    tracing::debug!("vpcode stderr: {line}");
                    let mut st = drain.state.lock().expect("vcp state lock");
                    if st.stderr_tail.len() >= 5 {
                        st.stderr_tail.pop_front();
                    }
                    st.stderr_tail.push_back(line);
                }
            });
        }
        tracing::info!(
            "VpcodeHost spawn（常駐 --vcp、repo={}, lane={}, session_id={}, resume_msgs={}, pid={:?}）",
            config.repo,
            config.lane,
            session_id,
            transcript.len(),
            child_pid
        );
        let hello = build_hello(&session_id, &config.cwd, &model, &transcript);
        let reader = tokio::spawn(run_reader(inner.clone(), stdout, hello));
        Ok(Self {
            inner,
            reader: Some(reader),
            session_id,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ConversationEvent> {
        self.inner.event_tx.subscribe()
    }

    pub fn in_flight(&self) -> InFlight {
        self.inner
            .state
            .lock()
            .expect("vcp state lock")
            .in_flight
            .clone()
    }

    pub fn commit_seq(&self) -> u64 {
        self.inner
            .state
            .lock()
            .expect("vcp state lock")
            .in_flight
            .seq
    }

    pub fn pid(&self) -> Option<u32> {
        self.inner.state.lock().expect("vcp state lock").child_pid
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub async fn submit(&self, prompt: &str) -> anyhow::Result<()> {
        let line = {
            let mut st = self.inner.state.lock().expect("vcp state lock");
            if st.dead {
                anyhow::bail!("vpcode が終了しています（engine 再起動で復旧）");
            }
            if !st.ready {
                st.queue.push_back(prompt.to_string());
                tracing::debug!(
                    "vpcode submit: handshake 前 → queue（depth={}）",
                    st.queue.len()
                );
                None
            } else {
                Some(build_user_message(prompt))
            }
        };
        if let Some(line) = line
            && let Err(e) = self.inner.write_line(&line).await
        {
            let mut st = self.inner.state.lock().expect("vcp state lock");
            st.dead = true;
            anyhow::bail!("vpcode への送信に失敗（途絶）: {e}");
        }
        Ok(())
    }

    pub async fn interrupt(&self) -> anyhow::Result<()> {
        {
            let mut st = self.inner.state.lock().expect("vcp state lock");
            st.queue.clear();
            if st.dead {
                return Ok(());
            }
        }
        if let Err(e) = self
            .inner
            .write_line(&serde_json::json!({"kind": "interrupt"}).to_string())
            .await
        {
            tracing::warn!("vpcode interrupt 送信失敗（途絶疑い）: {e}");
        }
        Ok(())
    }

    pub fn set_permission_mode(&self, mode: &str) -> anyhow::Result<()> {
        let auto = parse_permission_mode(mode).ok_or_else(|| {
            anyhow::anyhow!("vpcode の permission mode は manual / auto のみ（{mode:?}）")
        })?;
        self.inner
            .state
            .lock()
            .expect("vcp state lock")
            .auto_approve = auto;
        tracing::info!(
            "vpcode permission mode: {}（repo={}, lane={}）",
            mode,
            self.inner.repo,
            self.inner.lane
        );
        Ok(())
    }

    pub async fn respond_permission(
        &self,
        request_id: &str,
        decision: PermissionDecision,
    ) -> anyhow::Result<()> {
        let line = match decision {
            PermissionDecision::Allow { .. } => serde_json::json!({
                "kind": "control_response",
                "request_id": request_id,
                "allow": true,
            }),
            PermissionDecision::Deny { message } => serde_json::json!({
                "kind": "control_response",
                "request_id": request_id,
                "allow": false,
                "note": message,
            }),
        };
        self.inner
            .write_line(&line.to_string())
            .await
            .map_err(|e| anyhow::anyhow!("vpcode control_response の送信に失敗: {e}"))
    }

    pub fn stop(&mut self) {
        {
            let mut st = self.inner.state.lock().expect("vcp state lock");
            st.stopping = true;
            st.queue.clear();
        }
        if let Some(mut child) = self.inner.child.lock().expect("child lock").take() {
            let _ = child.start_kill();
        }
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
        tracing::info!(
            "VpcodeHost stop（repo={}, lane={}）",
            self.inner.repo,
            self.inner.lane
        );
    }
}

fn parse_permission_mode(mode: &str) -> Option<bool> {
    match mode {
        "manual" => Some(false),
        "auto" => Some(true),
        _ => None,
    }
}

fn resolve_model(session: Option<String>, env: Option<String>) -> Option<String> {
    session
        .filter(|m| !m.is_empty())
        .or_else(|| env.filter(|m| !m.is_empty()))
        .or_else(|| {
            crate::conversation::EngineKind::Vpcode
                .model_choices()
                .first()
                .map(|c| c.value.clone())
        })
}

fn build_hello(
    session_id: &str,
    cwd: &str,
    model: &str,
    transcript: &[serde_json::Value],
) -> String {
    let mut hello = serde_json::json!({
        "kind": "hello",
        "protocol_version": 1,
        "session": { "id": session_id },
        "cwd": cwd,
        "model": { "id": model },
    });
    if !transcript.is_empty() {
        hello["transcript"] = serde_json::Value::Array(transcript.to_vec());
    }
    hello.to_string()
}

fn build_user_message(text: &str) -> String {
    serde_json::json!({ "kind": "user_message", "text": text }).to_string()
}

enum Translated {
    Event(ConversationEvent),
    Transcript(serde_json::Value),
    Ready(ConversationEvent),
    Skip,
}

fn translate_line(v: &serde_json::Value) -> Translated {
    let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    let s = |key: &str| {
        v.get(key)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string()
    };
    match kind {
        "ready" => Translated::Ready(ConversationEvent::SessionInit {
            session_id: s("session_id"),
            model: v.get("model").and_then(|m| m.as_str()).map(str::to_string),
            permission_mode: None,
            cwd: v.get("cwd").and_then(|c| c.as_str()).map(str::to_string),
            tools: v
                .get("tools")
                .and_then(|t| t.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            mcp_servers: Vec::new(),
            slash_commands: Vec::new(),
            command_docs: std::collections::HashMap::new(),
        }),
        "message_chunk" => Translated::Event(ConversationEvent::MessageChunk { text: s("text") }),
        "tool_call" => Translated::Event(ConversationEvent::ToolCall {
            id: s("id"),
            name: s("name"),
            input: v.get("input").cloned().unwrap_or(serde_json::Value::Null),
        }),
        "tool_call_update" => Translated::Event(ConversationEvent::ToolCallUpdate {
            tool_use_id: s("tool_use_id"),
            content: s("content"),
            is_error: v.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false),
        }),
        "permission_request" => Translated::Event(ConversationEvent::PermissionRequest {
            request_id: s("request_id"),
            tool_name: s("tool_name"),
            input: v.get("input").cloned().unwrap_or(serde_json::Value::Null),
            display_name: None,
            description: None,
            tool_use_id: None,
            suggestions: Vec::new(),
        }),
        "turn_completed" => Translated::Event(ConversationEvent::TurnCompleted {
            session_id: s("session_id"),
            cost_usd: v.get("cost_usd").and_then(serde_json::Value::as_f64),
            context_tokens: v.get("context_tokens").and_then(serde_json::Value::as_u64),
            context_window: v.get("context_window").and_then(serde_json::Value::as_u64),
        }),
        "error" => Translated::Event(ConversationEvent::Error {
            message: s("message"),
        }),
        "transcript" => Translated::Transcript(v.clone()),
        // 未知 kind は additive なプロトコル拡張として無視し、既知の会話を壊さない。
        other => {
            if !matches!(other, "turn_started" | "inbox_consumed") {
                tracing::warn!("vpcode: 未知の VCP kind '{other}' を無視します（additive 互換）");
            }
            Translated::Skip
        }
    }
}

async fn run_reader(inner: Arc<VcpInner>, stdout: tokio::process::ChildStdout, hello_line: String) {
    // ready 応答を取りこぼさないよう、hello は reader 開始後に送る。
    if let Err(e) = inner.write_line(&hello_line).await {
        tracing::warn!("vpcode hello 送信失敗: {e}");
    }
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            tracing::warn!("vpcode: JSONL parse 失敗の行を無視: {line}");
            continue;
        };
        match translate_line(&v) {
            Translated::Ready(mut event) => {
                if let ConversationEvent::SessionInit {
                    permission_mode, ..
                } = &mut event
                {
                    let auto = inner.state.lock().expect("vcp state lock").auto_approve;
                    *permission_mode = Some(if auto { "auto" } else { "manual" }.into());
                }
                observe_vpcode("model_ready", "succeeded", &inner.repo, &inner.lane);
                inner.emit(event);
                let drained: Vec<String> = {
                    let mut st = inner.state.lock().expect("vcp state lock");
                    st.ready = true;
                    st.queue.drain(..).collect()
                };
                for prompt in drained {
                    let msg = build_user_message(&prompt);
                    if let Err(e) = inner.write_line(&msg).await {
                        tracing::warn!("vpcode queued submit の送信失敗: {e}");
                    }
                }
            }
            Translated::Transcript(payload) => {
                let envelope = {
                    let mut st = inner.state.lock().expect("vcp state lock");
                    let env = super::vpcode_transcript::TranscriptEnvelope {
                        id: uuid::Uuid::new_v4().to_string(),
                        prev: st.last_envelope_id.clone(),
                        ts: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0),
                        payload,
                    };
                    st.last_envelope_id = Some(env.id.clone());
                    env
                };
                if let Err(e) =
                    super::vpcode_transcript::append(&inner.repo, &inner.lane, &envelope)
                {
                    tracing::warn!(
                        "vpcode transcript の保存に失敗（resume が欠ける恐れ、repo={}, lane={}）: {e}",
                        inner.repo,
                        inner.lane
                    );
                }
            }
            Translated::Event(event) => {
                if matches!(&event, ConversationEvent::Error { .. }) {
                    observe_vpcode("runtime_error", "failed", &inner.repo, &inner.lane);
                }
                if let ConversationEvent::PermissionRequest { request_id, .. } = &event
                    && inner.state.lock().expect("vcp state lock").auto_approve
                {
                    let resp = serde_json::json!({
                        "kind": "control_response",
                        "request_id": request_id,
                        "allow": true,
                    });
                    if let Err(e) = inner.write_line(&resp.to_string()).await {
                        tracing::warn!("vpcode auto-approve の送信失敗（途絶疑い）: {e}");
                    }
                    continue;
                }
                inner.emit(event)
            }
            Translated::Skip => {}
        }
    }
    let (stopping, tail) = {
        let mut st = inner.state.lock().expect("vcp state lock");
        st.dead = true;
        st.child_pid = None;
        (
            st.stopping,
            st.stderr_tail
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n"),
        )
    };
    if !stopping {
        observe_vpcode("process_exit", "failed", &inner.repo, &inner.lane);
        let detail = if tail.is_empty() {
            String::new()
        } else {
            format!("\n{tail}")
        };
        inner.emit(ConversationEvent::EngineExited {
            message: format!(
                "vpcode が終了しました。次のメッセージ送信で再起動します（会話は transcript から再開）。{detail}"
            ),
        });
    } else {
        observe_vpcode("process_exit", "succeeded", &inner.repo, &inner.lane);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_hello_requires_model_and_carries_transcript() {
        let fresh = build_hello("sid-1", "/work", "qwen/x", &[]);
        let v: serde_json::Value = serde_json::from_str(&fresh).expect("json");
        assert_eq!(v["kind"], "hello");
        assert_eq!(v["protocol_version"], 1);
        assert_eq!(v["session"]["id"], "sid-1");
        assert_eq!(v["model"]["id"], "qwen/x", "model は必須 field");
        assert!(v.get("transcript").is_none(), "新規は transcript を省略");

        let msgs = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let resume = build_hello("sid-1", "/work", "qwen/x", &msgs);
        let v: serde_json::Value = serde_json::from_str(&resume).expect("json");
        assert_eq!(v["transcript"].as_array().map(Vec::len), Some(1));
        assert_eq!(v["transcript"][0]["role"], "user");
    }

    #[test]
    fn permission_mode_vocabulary_matches_catalog() {
        for c in crate::conversation::EngineKind::Vpcode.permission_choices() {
            assert!(
                parse_permission_mode(&c.value).is_some(),
                "catalog 値 {:?} を set_permission_mode が受理しない",
                c.value
            );
        }
        assert_eq!(parse_permission_mode("manual"), Some(false));
        assert_eq!(parse_permission_mode("auto"), Some(true));
        assert_eq!(
            parse_permission_mode("bypassPermissions"),
            None,
            "claude 語彙は借りない（engine ごとの catalog が SSOT）"
        );
    }

    #[test]
    fn resolve_model_priority_session_env_catalog() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(
            resolve_model(s("a"), s("b")),
            s("a"),
            "session 指定が最優先"
        );
        assert_eq!(resolve_model(None, s("b")), s("b"), "env が次点");
        assert_eq!(resolve_model(s(""), s("b")), s("b"), "空文字は未指定扱い");
        assert_eq!(
            resolve_model(None, None),
            crate::conversation::EngineKind::Vpcode
                .model_choices()
                .first()
                .map(|c| c.value.clone()),
            "fallback = catalog 先頭（VP 既定）／catalog 空なら None"
        );
    }

    #[test]
    fn translate_maps_vcp_kinds_one_to_one() {
        let chunk = serde_json::json!({"kind": "message_chunk", "text": "hi"});
        assert!(matches!(
            translate_line(&chunk),
            Translated::Event(ConversationEvent::MessageChunk { text }) if text == "hi"
        ));

        let tool = serde_json::json!({"kind": "tool_call", "id": "t1", "name": "bash", "input": {"command": "ls"}});
        assert!(matches!(
            translate_line(&tool),
            Translated::Event(ConversationEvent::ToolCall { id, name, .. }) if id == "t1" && name == "bash"
        ));

        let perm = serde_json::json!({"kind": "permission_request", "request_id": "perm_1", "tool_name": "bash", "input": {}});
        assert!(matches!(
            translate_line(&perm),
            Translated::Event(ConversationEvent::PermissionRequest { request_id, .. }) if request_id == "perm_1"
        ));

        let done = serde_json::json!({"kind": "turn_completed", "session_id": "s", "stop_reason": "end_turn", "context_tokens": 100, "context_window": 4096});
        assert!(matches!(
            translate_line(&done),
            Translated::Event(ConversationEvent::TurnCompleted {
                context_tokens: Some(100),
                context_window: Some(4096),
                ..
            })
        ));

        let ready = serde_json::json!({"kind": "ready", "session_id": "s", "model": "m", "cwd": "/w", "tools": [{"name": "bash"}]});
        match translate_line(&ready) {
            Translated::Ready(ConversationEvent::SessionInit {
                session_id,
                model,
                tools,
                ..
            }) => {
                assert_eq!(session_id, "s");
                assert_eq!(model.as_deref(), Some("m"));
                assert_eq!(tools, vec!["bash".to_string()]);
            }
            _ => panic!("ready → SessionInit"),
        }
    }

    #[test]
    fn transcript_is_intercepted_and_unknown_kinds_are_skipped() {
        let tr = serde_json::json!({"kind": "transcript", "messages": [{"role": "user", "content": "x"}]});
        assert!(matches!(translate_line(&tr), Translated::Transcript(_)));

        for k in ["turn_started", "inbox_consumed", "kind_from_the_future"] {
            let v = serde_json::json!({ "kind": k });
            assert!(
                matches!(translate_line(&v), Translated::Skip),
                "{k} は Skip"
            );
        }
    }
}
