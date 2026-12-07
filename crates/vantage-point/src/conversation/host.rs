//! 未完了の message は transcript にまだ無いため、replay には in-flight tail も必要。

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::broadcast;

use super::claude_translate::ClaudeTranslator;
use super::event::{ConversationEvent, QuestionOption, QuestionSpec};

const INIT_REQUEST_ID: &str = "vp-init-1";

#[derive(Debug, Clone, PartialEq)]
pub struct ImageInput {
    pub media_type: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct InFlight {
    pub seq: u64,
    pub tail: Vec<ConversationEvent>,
}

impl InFlight {
    fn reset(&mut self) {
        self.tail.clear();
        self.seq = self.seq.wrapping_add(1);
    }
}

// ToolCall は発火前に transcript へ commit 済みなので、tail に積むと replay が二重化する。
fn is_uncommitted_chunk(event: &ConversationEvent) -> bool {
    matches!(
        event,
        ConversationEvent::MessageChunk { .. } | ConversationEvent::ThoughtChunk { .. }
    )
}

fn fold_in_flight(f: &mut InFlight, out: &super::claude_translate::Ingested) {
    if out.commits_transcript {
        f.reset();
    }
    for event in &out.events {
        match event {
            ConversationEvent::SessionInit { .. }
            | ConversationEvent::TurnCompleted { .. }
            | ConversationEvent::Error { .. }
            | ConversationEvent::EngineExited { .. } => f.reset(),
            e if is_uncommitted_chunk(e) => f.tail.push(e.clone()),
            _ => {}
        }
    }
}

pub const RESUME_INTERRUPTED_TURN_ENV: &str = "CLAUDE_CODE_RESUME_INTERRUPTED_TURN";

#[derive(Debug, Clone)]
pub struct ClaudeHostConfig {
    pub cwd: String,
    pub repo: String,
    pub lane: String,
    pub lane_label: String,
    pub session_key: crate::lane::session_registry::SessionKey,
    pub resume_session_id: Option<String>,
    pub settings: super::claude_settings::ClaudeSettings,
    pub claude_cli_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PermissionDecision {
    Allow { answers: Option<serde_json::Value> },
    Deny { message: String },
}

// submit と control frame が stdin を共有するため、JSON 1 行と flush を同じ Mutex で直列化する。
pub struct ClaudeHost {
    child: Child,
    stdin: Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>,
    event_tx: broadcast::Sender<ConversationEvent>,
    pid: Option<u32>,
    in_flight: Arc<Mutex<InFlight>>,
    // 回答時に元の questions を updatedInput へそのまま返すため、request の input を保持する。
    pending_permissions: Arc<Mutex<HashMap<String, serde_json::Value>>>,
    // SessionInit は一度しか流れず transcript にも無いため、GUI 再接続用に保持する。
    session_init: Arc<Mutex<Option<ConversationEvent>>>,
}

// --help / --version は未知 option を黙殺するため probe に使わない。
// 既知・未知とも非ゼロ終了するので stderr の unknown option で判定する。
fn supports_forward_subagent_text(claude_path: &str) -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let supported = probe_forward_subagent_text(claude_path);
        if !supported {
            tracing::warn!(
                "claude CLI が --forward-subagent-text 未対応（2.1.211 未満）— \
                 フラグ無しで起動します（gui に subagent 発話は出ません。claude update で解消）"
            );
        }
        supported
    })
}

// probe は pool の write lock 内で走るため、無期限に待つと repo 全体の操作が止まる。
fn probe_forward_subagent_text(claude_path: &str) -> bool {
    const PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
    let Ok(mut child) = std::process::Command::new(claude_path)
        .args(["-p", "--forward-subagent-text"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + PROBE_DEADLINE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() >= deadline => {
                tracing::warn!(
                    "claude probe が {PROBE_DEADLINE:?} 以内に終了せず — kill して未対応扱い"
                );
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(_) => {
                let _ = child.kill();
                return false;
            }
        }
    }
    let mut stderr = String::new();
    if let Some(mut s) = child.stderr.take() {
        use std::io::Read;
        let _ = s.read_to_string(&mut stderr);
    }
    !stderr.contains("unknown option")
}

fn get_claude_cli_path(config_path: Option<&str>) -> String {
    if let Some(path) = config_path {
        return path.to_string();
    }

    if let Ok(output) = std::process::Command::new("which").arg("claude").output()
        && output.status.success()
        && let Ok(path) = String::from_utf8(output.stdout)
    {
        let path = path.trim();
        if !path.is_empty() {
            return path.to_string();
        }
    }

    let home = std::env::var("HOME").unwrap_or_default();
    let candidates = [
        format!("{}/.local/bin/claude", home),
        format!("{}/.claude/local/claude", home),
        "/usr/local/bin/claude".to_string(),
    ];

    for path in &candidates {
        if std::path::Path::new(path).exists() {
            return path.clone();
        }
    }

    "claude".to_string()
}

impl ClaudeHost {
    pub fn spawn(config: ClaudeHostConfig) -> anyhow::Result<Self> {
        let claude_path = get_claude_cli_path(config.claude_cli_path.as_deref());
        let mut cmd = Command::new(&claude_path);
        cmd.envs(std::env::vars());
        for key in crate::spawn_env::inherited_agent_host_env_to_strip() {
            cmd.env_remove(key);
        }
        cmd.env("VP_REPO", &config.repo);
        cmd.env("VP_LANE", &config.lane_label);
        cmd.env("VP_SESSION_KEY", config.session_key.to_string());
        // daemon から起動する GUI engine には user の shell env が届かないため、hook 有効化を明示する。
        cmd.env(crate::repo::agent_spawner::CLAUDE_FUNCTION_HOOKS_ENV, "1");
        cmd.env(RESUME_INTERRUPTED_TURN_ENV, "1");
        if !config.cwd.is_empty() {
            cmd.current_dir(&config.cwd);
        }

        cmd.arg("-p")
            .arg("--input-format")
            .arg("stream-json")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--include-partial-messages")
            .arg("--verbose");

        if supports_forward_subagent_text(&claude_path) {
            cmd.arg("--forward-subagent-text");
        }

        cmd.arg("--permission-mode").arg("bypassPermissions");

        cmd.arg("--permission-prompt-tool").arg("stdio");

        for (flag, value) in config.settings.flag_pairs() {
            cmd.arg(flag).arg(value);
        }
        if let Some(ref sid) = config.resume_session_id {
            cmd.arg("--resume").arg(sid);
        }

        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);

        tracing::info!(
            "ClaudeHost spawn (repo={}, lane={}, resume={:?})",
            config.repo,
            config.lane,
            config.resume_session_id.as_deref().unwrap_or("new")
        );

        let mut child = cmd.spawn().map_err(|e| {
            anyhow::anyhow!("headless claude の起動に失敗（PATH に claude があるか確認）: {e}")
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("stdin のキャプチャに失敗"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("stdout のキャプチャに失敗"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("stderr のキャプチャに失敗"))?;

        let (event_tx, _rx) = broadcast::channel::<ConversationEvent>(256);

        let in_flight = Arc::new(Mutex::new(InFlight::default()));
        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
        let session_init: Arc<Mutex<Option<ConversationEvent>>> = Arc::new(Mutex::new(None));
        let pending_permissions: Arc<Mutex<HashMap<String, serde_json::Value>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let handshake_stdin = stdin.clone();
        tokio::spawn(async move {
            let frame = initialize_handshake_json();
            if let Err(e) = write_json_line(&handshake_stdin, &frame).await {
                tracing::warn!("conversation: initialize handshake 送信失敗: {e}");
            }
        });

        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let drain_tail = stderr_tail.clone();
        let lane_err = config.lane.clone();
        let stderr_handle = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                tracing::warn!("headless claude stderr (lane={lane_err}): {line}");
                let mut tail = drain_tail.lock().expect("stderr_tail lock");
                if tail.len() >= 5 {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        });

        let tx = event_tx.clone();
        let repo = config.repo.clone();
        let lane = config.lane.clone();
        let pump_in_flight = in_flight.clone();
        let pump_pending = pending_permissions.clone();
        let pump_session_init = session_init.clone();
        tokio::spawn(async move {
            let mut translator = ClaudeTranslator::new();
            let mut docs_memo: Option<std::collections::HashMap<String, String>> = None;
            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(frame) = classify_control_frame(&line) {
                    handle_control_frame(frame, &tx, &pump_pending);
                    continue;
                }
                crate::usage::passive::observe_claude_line(&line);
                let out = translator.ingest(&line);
                // 配信済みだが tail に無い増分を replay が取りこぼさないよう、tail を broadcast より先に更新する。
                fold_in_flight(&mut pump_in_flight.lock().expect("in_flight lock"), &out);
                for mut event in out.events {
                    if let ConversationEvent::SessionInit {
                        session_id,
                        command_docs,
                        ..
                    } = &mut event
                    {
                        record_session(&repo, &lane, session_id);
                        // 説明の探索は多数のファイルを同期で読むため、tokio worker から隔離する。
                        if docs_memo.is_none() {
                            let dir = std::path::PathBuf::from(&repo);
                            docs_memo = Some(
                                tokio::task::spawn_blocking(move || {
                                    crate::conversation::skill_docs::skill_descriptions(&dir)
                                })
                                .await
                                .unwrap_or_default(),
                            );
                        }
                        if let Some(docs) = &docs_memo {
                            command_docs.clone_from(docs);
                        }
                        // replay で配り直すため保持する（この event は一度きりで transcript にも
                        // 載らない = 保持しないと GUI 再起動で永久に失われる）。
                        *pump_session_init.lock().expect("session_init lock") = Some(event.clone());
                    }
                    let _ = tx.send(event);
                }
            }
            tracing::debug!("ClaudeHost stdout ポンプ終了（repo={repo}, lane={lane}）");
            pump_in_flight.lock().expect("in_flight lock").reset();
            pump_pending.lock().expect("pending lock").clear();
            // stdout EOF と stderr の最終行の race を避ける。stderr が開いたままでも
            // 通知を止めないよう 100ms で打ち切る（drain task は終了までログを読み続ける）。
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(100), stderr_handle).await;
            let tail = stderr_tail
                .lock()
                .expect("stderr_tail lock")
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let mut message = "エンジンが休眠しました（メッセージ送信で再開します）".to_string();
            if !tail.is_empty() {
                message.push('\n');
                message.push_str(&tail);
            }
            let _ = tx.send(ConversationEvent::EngineExited { message });
        });

        let pid = child.id();
        Ok(Self {
            child,
            stdin,
            event_tx,
            pid,
            in_flight,
            pending_permissions,
            session_init,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ConversationEvent> {
        self.event_tx.subscribe()
    }

    pub fn in_flight(&self) -> InFlight {
        self.in_flight.lock().expect("in_flight lock").clone()
    }

    pub fn session_init(&self) -> Option<ConversationEvent> {
        self.session_init.lock().expect("session_init lock").clone()
    }

    pub fn commit_seq(&self) -> u64 {
        self.in_flight.lock().expect("in_flight lock").seq
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub async fn submit(&self, prompt: &str) -> anyhow::Result<()> {
        self.submit_with_images(prompt, &[]).await
    }

    pub async fn submit_with_images(
        &self,
        prompt: &str,
        images: &[ImageInput],
    ) -> anyhow::Result<()> {
        let json = user_message_json_with_images(prompt, images);
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(json.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok(())
    }

    pub async fn respond_permission(
        &self,
        request_id: &str,
        decision: PermissionDecision,
    ) -> anyhow::Result<()> {
        let original = self
            .pending_permissions
            .lock()
            .expect("pending lock")
            .remove(request_id);
        let frame = build_permission_response(request_id, &decision, original.as_ref());
        write_json_line(&self.stdin, &frame).await
    }

    pub async fn interrupt(&self) -> anyhow::Result<()> {
        let seq = CONTROL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let frame = interrupt_request_json(&format!("interrupt-{seq}"));
        write_json_line(&self.stdin, &frame).await
    }

    pub async fn set_permission_mode(&self, mode: &str) -> anyhow::Result<()> {
        let seq = CONTROL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let frame = set_permission_mode_json(&format!("set-mode-{seq}"), mode);
        write_json_line(&self.stdin, &frame).await
    }

    pub async fn stop(&mut self) -> anyhow::Result<()> {
        self.child.kill().await?;
        Ok(())
    }
}

fn user_message_json_with_images(text: &str, images: &[ImageInput]) -> String {
    let mut content: Vec<serde_json::Value> = images
        .iter()
        .map(|img| {
            serde_json::json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": img.media_type,
                    "data": img.data_base64,
                }
            })
        })
        .collect();
    content.push(serde_json::json!({ "type": "text", "text": text }));
    serde_json::json!({
        "type": "user",
        "message": { "role": "user", "content": content }
    })
    .to_string()
}

fn record_session(repo: &str, lane: &str, session_id: &str) {
    let (lane_label, key) = crate::lane::session_registry::parse_session_label(lane);
    if let Err(e) = crate::lane::session_registry::set_conversation(
        repo,
        lane_label,
        "claude",
        key,
        Some(session_id),
    ) {
        tracing::warn!("会話 id の registry 記録失敗（repo={repo}, lane={lane}）: {e}");
    }
}

async fn write_json_line(
    stdin: &tokio::sync::Mutex<tokio::process::ChildStdin>,
    value: &serde_json::Value,
) -> anyhow::Result<()> {
    let line = serde_json::to_string(value)?;
    let mut guard = stdin.lock().await;
    guard.write_all(line.as_bytes()).await?;
    guard.write_all(b"\n").await?;
    guard.flush().await?;
    Ok(())
}

static CONTROL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn interrupt_request_json(request_id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "control_request",
        "request_id": request_id,
        "request": { "subtype": "interrupt" }
    })
}

fn set_permission_mode_json(request_id: &str, mode: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "control_request",
        "request_id": request_id,
        "request": { "subtype": "set_permission_mode", "mode": mode }
    })
}

fn initialize_handshake_json() -> serde_json::Value {
    serde_json::json!({
        "type": "control_request",
        "request_id": INIT_REQUEST_ID,
        "request": { "subtype": "initialize", "hooks": null }
    })
}

#[derive(Debug, PartialEq)]
enum ControlFrame {
    CanUseTool {
        request_id: String,
        tool_name: String,
        input: serde_json::Value,
    },
    ControlResponse {
        request_id: Option<String>,
    },
}

fn classify_control_frame(line: &str) -> Option<ControlFrame> {
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    match v.get("type").and_then(|t| t.as_str())? {
        "control_request" => {
            let req = v.get("request")?;
            if req.get("subtype").and_then(|s| s.as_str())? != "can_use_tool" {
                return None;
            }
            let request_id = v.get("request_id").and_then(|r| r.as_str())?.to_string();
            let tool_name = req.get("tool_name").and_then(|t| t.as_str())?.to_string();
            let input = req
                .get("input")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            Some(ControlFrame::CanUseTool {
                request_id,
                tool_name,
                input,
            })
        }
        "control_response" => Some(ControlFrame::ControlResponse {
            request_id: v
                .get("request_id")
                .or_else(|| v.get("response").and_then(|r| r.get("request_id")))
                .and_then(|r| r.as_str())
                .map(str::to_string),
        }),
        _ => None,
    }
}

fn parse_question_specs(input: &serde_json::Value) -> Vec<QuestionSpec> {
    let Some(questions) = input.get("questions").and_then(|q| q.as_array()) else {
        return Vec::new();
    };
    questions
        .iter()
        .map(|q| QuestionSpec {
            question: str_field(q, "question"),
            header: str_field(q, "header"),
            options: q
                .get("options")
                .and_then(|o| o.as_array())
                .map(|opts| {
                    opts.iter()
                        .map(|o| QuestionOption {
                            label: str_field(o, "label"),
                            description: str_field(o, "description"),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            multi_select: q
                .get("multiSelect")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        })
        .collect()
}

fn str_field(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

fn build_permission_response(
    request_id: &str,
    decision: &PermissionDecision,
    original_input: Option<&serde_json::Value>,
) -> serde_json::Value {
    let inner = match decision {
        PermissionDecision::Allow { answers } => {
            let mut updated = original_input
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            if let Some(answers) = answers
                && let Some(obj) = updated.as_object_mut()
            {
                obj.insert("answers".to_string(), answers.clone());
            }
            serde_json::json!({ "behavior": "allow", "updatedInput": updated })
        }
        PermissionDecision::Deny { message } => {
            serde_json::json!({ "behavior": "deny", "message": message })
        }
    };
    serde_json::json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": inner,
        }
    })
}

fn handle_control_frame(
    frame: ControlFrame,
    tx: &broadcast::Sender<ConversationEvent>,
    pending: &Arc<Mutex<HashMap<String, serde_json::Value>>>,
) {
    match frame {
        ControlFrame::CanUseTool {
            request_id,
            tool_name,
            input,
        } => {
            if tool_name == "AskUserQuestion" {
                let questions = parse_question_specs(&input);
                pending
                    .lock()
                    .expect("pending lock")
                    .insert(request_id.clone(), input);
                let _ = tx.send(ConversationEvent::Question {
                    request_id,
                    questions,
                });
            } else {
                pending
                    .lock()
                    .expect("pending lock")
                    .insert(request_id.clone(), input.clone());
                let _ = tx.send(ConversationEvent::PermissionRequest {
                    request_id,
                    tool_name,
                    input,
                    display_name: None,
                    description: None,
                    tool_use_id: None,
                    suggestions: Vec::new(),
                });
            }
        }
        ControlFrame::ControlResponse { request_id } => {
            if request_id.as_deref() == Some(INIT_REQUEST_ID) {
                tracing::debug!(
                    "conversation: initialize handshake 確認（request_id={INIT_REQUEST_ID}）"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tail_after(lines: &[&str]) -> InFlight {
        let mut translator = ClaudeTranslator::new();
        let mut f = InFlight::default();
        for line in lines {
            fold_in_flight(&mut f, &translator.ingest(line));
        }
        f
    }

    fn text_delta(text: &str) -> String {
        format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{text}"}}}}}}"#
        )
    }

    const TEXT_BLOCK_START: &str = r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}"#;
    const ASSISTANT_SNAPSHOT: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"完成"}]},"session_id":"s"}"#;

    #[test]
    fn in_flight_tail_accumulates_uncommitted_text() {
        let f = tail_after(&[TEXT_BLOCK_START, &text_delta("こん"), &text_delta("にちは")]);
        assert_eq!(
            f.tail,
            vec![
                ConversationEvent::MessageChunk {
                    text: "こん".into()
                },
                ConversationEvent::MessageChunk {
                    text: "にちは".into()
                },
            ]
        );
    }

    #[test]
    fn commit_clears_tail_and_bumps_seq() {
        let f = tail_after(&[TEXT_BLOCK_START, &text_delta("完成"), ASSISTANT_SNAPSHOT]);
        assert_eq!(f.tail, Vec::new(), "commit 済み text は tail に残さない");
        assert_eq!(f.seq, 1, "commit 世代が進む");
    }

    #[test]
    fn tail_holds_only_chunks_after_last_commit() {
        let f = tail_after(&[
            TEXT_BLOCK_START,
            &text_delta("前"),
            ASSISTANT_SNAPSHOT,
            TEXT_BLOCK_START,
            &text_delta("後"),
        ]);
        assert_eq!(
            f.tail,
            vec![ConversationEvent::MessageChunk { text: "後".into() }]
        );
    }

    // ToolCall は snapshot の commit 後に届くため、tail にも積むと replay で二重化する。
    #[test]
    fn tool_call_is_never_buffered_in_tail() {
        let f = tail_after(&[
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tu-1","name":"Bash","input":{}}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ls\"}"}}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tu-1","name":"Bash","input":{"command":"ls"}}]},"session_id":"s"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_stop","index":1}}"#,
        ]);
        assert_eq!(f.tail, Vec::new(), "ToolCall は tail 対象外");
    }

    #[test]
    fn tool_result_commits_and_is_not_buffered() {
        let f = tail_after(&[
            TEXT_BLOCK_START,
            &text_delta("途中"),
            r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"tu-1","type":"tool_result","content":"ok","is_error":false}]}}"#,
        ]);
        assert_eq!(f.tail, Vec::new());
        assert_eq!(f.seq, 1);
    }

    #[test]
    fn terminal_events_reset_tail() {
        for last in [
            r#"{"type":"result","subtype":"success","session_id":"s","is_error":false}"#,
            r#"{"type":"result","subtype":"error","session_id":"s","is_error":true,"result":"boom"}"#,
            r#"{"type":"system","subtype":"init","session_id":"s2","cwd":"/tmp"}"#,
        ] {
            let f = tail_after(&[TEXT_BLOCK_START, &text_delta("途中"), last]);
            assert_eq!(f.tail, Vec::new(), "tail が残っている: {last}");
            assert!(f.seq > 0, "世代が進む: {last}");
        }
    }

    #[test]
    fn user_message_json_puts_images_before_text() {
        let img = ImageInput {
            media_type: "image/png".to_string(),
            data_base64: "aGk=".to_string(),
        };
        let json = user_message_json_with_images("これは？", std::slice::from_ref(&img));
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let content = v["message"]["content"].as_array().expect("content 配列");
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["source"]["type"], "base64");
        assert_eq!(content[0]["source"]["media_type"], "image/png");
        assert_eq!(content[0]["source"]["data"], "aGk=");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "これは？");
    }

    #[test]
    fn user_message_json_is_valid_stream_json() {
        let json = user_message_json_with_images("こんにちは", &[]);
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(v["type"], "user");
        assert_eq!(v["message"]["role"], "user");
        assert_eq!(v["message"]["content"][0]["type"], "text");
        assert_eq!(v["message"]["content"][0]["text"], "こんにちは");
    }

    #[test]
    fn user_message_json_escapes_quotes_and_newlines() {
        let tricky = "say \"hi\"\nnext\tline \\ end";
        let json = user_message_json_with_images(tricky, &[]);
        assert!(
            !json.contains('\n'),
            "serialized JSON は 1 行（生改行なし）"
        );
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(v["message"]["content"][0]["text"], tricky);
    }

    #[test]
    fn interrupt_request_json_is_wellformed() {
        let v = interrupt_request_json("interrupt-7");
        assert_eq!(v["type"], "control_request");
        assert_eq!(v["request_id"], "interrupt-7");
        assert_eq!(v["request"]["subtype"], "interrupt");
    }

    #[test]
    fn set_permission_mode_json_is_wellformed() {
        let v = set_permission_mode_json("set-mode-1", "default");
        assert_eq!(v["type"], "control_request");
        assert_eq!(v["request"]["subtype"], "set_permission_mode");
        assert_eq!(v["request"]["mode"], "default");
    }

    #[test]
    fn handle_control_frame_non_question_emits_permission_request() {
        let (tx, mut rx) = broadcast::channel::<ConversationEvent>(4);
        let pending: Arc<Mutex<HashMap<String, serde_json::Value>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let frame = ControlFrame::CanUseTool {
            request_id: "r-perm".to_string(),
            tool_name: "Bash".to_string(),
            input: serde_json::json!({ "command": "ls" }),
        };
        handle_control_frame(frame, &tx, &pending);
        assert!(
            pending.lock().unwrap().contains_key("r-perm"),
            "原 input が pending に退避される"
        );
        match rx.try_recv().expect("event") {
            ConversationEvent::PermissionRequest {
                request_id,
                tool_name,
                ..
            } => {
                assert_eq!(request_id, "r-perm");
                assert_eq!(tool_name, "Bash");
            }
            other => panic!("PermissionRequest を期待: {other:?}"),
        }
    }

    const CAN_USE_TOOL_ASK: &str = r#"{"type":"control_request","request_id":"req-1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","display_name":"AskUserQuestion","tool_use_id":"toolu_1","input":{"questions":[{"question":"Which language?","header":"Greeting Language","options":[{"label":"English","description":"en"},{"label":"Japanese (日本語)","description":"ja"}],"multiSelect":false}]}}}"#;

    #[test]
    fn classify_detects_can_use_tool() {
        match classify_control_frame(CAN_USE_TOOL_ASK) {
            Some(ControlFrame::CanUseTool {
                request_id,
                tool_name,
                input,
            }) => {
                assert_eq!(request_id, "req-1");
                assert_eq!(tool_name, "AskUserQuestion");
                assert!(input.get("questions").is_some(), "input.questions を保持");
            }
            other => panic!("expected CanUseTool, got {other:?}"),
        }
    }

    #[test]
    fn classify_detects_control_response() {
        let line = r#"{"type":"control_response","response":{"subtype":"success","request_id":"vp-init-1","response":{"commands":[]}}}"#;
        assert_eq!(
            classify_control_frame(line),
            Some(ControlFrame::ControlResponse {
                request_id: Some("vp-init-1".to_string())
            })
        );
    }

    #[test]
    fn classify_passes_through_non_control_lines() {
        for line in [
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[]},"session_id":"s"}"#,
            r#"{"type":"result","subtype":"success","session_id":"s","is_error":false}"#,
            r#"{"type":"control_request","request_id":"x","request":{"subtype":"mcp_message"}}"#,
            "not json",
        ] {
            assert_eq!(
                classify_control_frame(line),
                None,
                "translator に流すべき: {line}"
            );
        }
    }

    #[test]
    fn parse_question_specs_maps_wire_to_vocab() {
        let input: serde_json::Value = serde_json::from_str(
            r#"{"questions":[{"question":"Q?","header":"H","options":[{"label":"A","description":"da"},{"label":"B"}],"multiSelect":true}]}"#,
        )
        .unwrap();
        let specs = parse_question_specs(&input);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].question, "Q?");
        assert_eq!(specs[0].header, "H");
        assert!(specs[0].multi_select, "multiSelect→multi_select");
        assert_eq!(specs[0].options.len(), 2);
        assert_eq!(specs[0].options[0].label, "A");
        assert_eq!(specs[0].options[0].description, "da");
        assert_eq!(specs[0].options[1].label, "B");
        assert_eq!(specs[0].options[1].description, "", "description 欠落は空");
    }

    #[test]
    fn parse_question_specs_handles_missing_questions() {
        assert!(parse_question_specs(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn build_allow_response_merges_answers_into_original_input() {
        let original: serde_json::Value =
            serde_json::from_str(r#"{"questions":[{"question":"Q?"}]}"#).unwrap();
        let answers = serde_json::json!({ "Q?": "English" });
        let frame = build_permission_response(
            "req-1",
            &PermissionDecision::Allow {
                answers: Some(answers.clone()),
            },
            Some(&original),
        );
        assert_eq!(frame["type"], "control_response");
        let resp = &frame["response"];
        assert_eq!(resp["subtype"], "success");
        assert_eq!(resp["request_id"], "req-1");
        assert_eq!(resp["response"]["behavior"], "allow");
        let updated = &resp["response"]["updatedInput"];
        assert_eq!(updated["questions"][0]["question"], "Q?");
        assert_eq!(updated["answers"]["Q?"], "English");
    }

    #[test]
    fn build_deny_response_carries_message() {
        let frame = build_permission_response(
            "req-2",
            &PermissionDecision::Deny {
                message: "却下".to_string(),
            },
            None,
        );
        let inner = &frame["response"]["response"];
        assert_eq!(inner["behavior"], "deny");
        assert_eq!(inner["message"], "却下");
        assert!(inner.get("updatedInput").is_none());
    }

    #[test]
    fn build_allow_response_without_answers_conversation_original() {
        let original = serde_json::json!({ "command": "ls" });
        let frame = build_permission_response(
            "req-3",
            &PermissionDecision::Allow { answers: None },
            Some(&original),
        );
        assert_eq!(
            frame["response"]["response"]["updatedInput"]["command"],
            "ls"
        );
    }

    #[test]
    fn initialize_handshake_is_well_formed() {
        let f = initialize_handshake_json();
        assert_eq!(f["type"], "control_request");
        assert_eq!(f["request_id"], INIT_REQUEST_ID);
        assert_eq!(f["request"]["subtype"], "initialize");
        assert!(f["request"]["hooks"].is_null());
    }

    #[cfg(unix)]
    async fn exit_message_from_script(body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let tmp = tempfile::tempdir().expect("tempdir");
        let script = tmp.path().join("fake-claude");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncase \"$*\" in *--input-format*) ;; *) exit 0 ;; esac\n\
                 IFS= read -r handshake\nIFS= read -r message\n{body}\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut host = ClaudeHost::spawn(ClaudeHostConfig {
            cwd: tmp.path().to_string_lossy().to_string(),
            repo: "vp-test".to_string(),
            lane: "stderr-tail".to_string(),
            lane_label: "stderr-tail".to_string(),
            session_key: 1,
            resume_session_id: None,
            settings: Default::default(),
            claude_cli_path: Some(script.to_string_lossy().to_string()),
        })
        .expect("spawn");
        let mut rx = host.subscribe();
        host.submit("exit").await.expect("submit");
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await;
        host.stop().await.expect("stop");
        match event
            .expect("EngineExited must not wait indefinitely for stderr")
            .expect("event")
        {
            ConversationEvent::EngineExited { message } => message,
            other => panic!("expected EngineExited, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_exit_includes_last_five_nonempty_stderr_lines() {
        let message = exit_message_from_script(
            "printf 'one\\ntwo\\n  three  \\n\\n \\t\\nfour\\nfive\\nsix\\nseven' >&2",
        )
        .await;
        assert_eq!(
            message,
            "エンジンが休眠しました（メッセージ送信で再開します）\n  three  \nfour\nfive\nsix\nseven"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_exit_without_stderr_preserves_message() {
        for body in ["exit 0", "printf '\\n \\t\\n' >&2"] {
            assert_eq!(
                exit_message_from_script(body).await,
                "エンジンが休眠しました（メッセージ送信で再開します）"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_exit_drains_stderr_after_stdout_eof() {
        let message = exit_message_from_script("exec 1>&-\nprintf 'late diagnostic\\n' >&2").await;
        assert_eq!(
            message,
            "エンジンが休眠しました（メッセージ送信で再開します）\nlate diagnostic"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_exit_does_not_wait_for_open_stderr() {
        let message = exit_message_from_script(
            "printf 'diagnostic before EOF\\n' >&2\nexec 1>&-\nIFS= read -r hold_stderr_open",
        )
        .await;
        assert_eq!(
            message,
            "エンジンが休眠しました（メッセージ送信で再開します）\ndiagnostic before EOF"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_sets_resume_interrupted_turn_env() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let out = tmp.path().join("env.txt");
        let script = tmp.path().join("fake-claude");
        std::fs::write(
            &script,
            // spawn 前の `--forward-subagent-text` 対応 probe も同じ path を叩くので、本体の起動
            // （`--input-format` を持つ方）だけを記録する。
            format!(
                "#!/bin/sh\ncase \"$*\" in *--input-format*) env > '{}' ;; esac\ncat > /dev/null\n",
                out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _host = ClaudeHost::spawn(ClaudeHostConfig {
            cwd: tmp.path().to_string_lossy().to_string(),
            repo: "vp-test".to_string(),
            lane: "env".to_string(),
            lane_label: "env".to_string(),
            session_key: 1,
            resume_session_id: None,
            settings: Default::default(),
            claude_cli_path: Some(script.to_string_lossy().to_string()),
        })
        .expect("spawn");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let env = loop {
            if let Ok(s) = std::fs::read_to_string(&out)
                && s.contains("VP_SESSION_KEY")
            {
                break s;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "偽 claude が env を書かない"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        assert!(
            env.lines()
                .any(|l| l == format!("{RESUME_INTERRUPTED_TURN_ENV}=1")),
            "中断 turn の継続 env が渡っていない"
        );
    }

    #[tokio::test]
    #[ignore = "requires claude CLI + subscription"]
    async fn conversation_host_roundtrip() {
        use std::time::Duration;

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut host = ClaudeHost::spawn(ClaudeHostConfig {
            cwd: tmp.path().to_string_lossy().to_string(),
            repo: "vp-test".to_string(),
            lane: "spike".to_string(),
            lane_label: "spike".to_string(),
            session_key: 1,
            resume_session_id: None,
            settings: crate::conversation::claude_settings::ClaudeSettings {
                model: Some("haiku".to_string()),
                effort: None,
            },
            claude_cli_path: None,
        })
        .expect("spawn host");

        let mut rx = host.subscribe();
        host.submit("Reply with exactly: PONG")
            .await
            .expect("submit");

        let mut got_init = false;
        let mut text = String::new();
        let mut got_done = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(90), rx.recv()).await {
                Ok(Ok(ev)) => match ev {
                    ConversationEvent::SessionInit { session_id, .. } => {
                        assert!(!session_id.is_empty());
                        got_init = true;
                    }
                    ConversationEvent::MessageChunk { text: t } => text.push_str(&t),
                    ConversationEvent::TurnCompleted { .. } => {
                        got_done = true;
                        break;
                    }
                    ConversationEvent::Error { message } => panic!("engine error: {message}"),
                    _ => {}
                },
                _ => break,
            }
        }
        host.stop().await.ok();

        assert!(got_init, "SessionInit を受信");
        assert!(got_done, "TurnCompleted を受信");
        assert!(
            text.to_uppercase().contains("PONG"),
            "本文に PONG を含む: {text:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires claude CLI + subscription"]
    async fn conversation_host_question_roundtrip() {
        use std::time::Duration;

        let tmp = tempfile::tempdir().expect("tempdir");
        let host = ClaudeHost::spawn(ClaudeHostConfig {
            cwd: tmp.path().to_string_lossy().to_string(),
            repo: "vp-test".to_string(),
            lane: "spike-q".to_string(),
            lane_label: "spike-q".to_string(),
            session_key: 1,
            resume_session_id: None,
            settings: crate::conversation::claude_settings::ClaudeSettings {
                model: Some("haiku".to_string()),
                effort: None,
            },
            claude_cli_path: None,
        })
        .expect("spawn host");

        let mut rx = host.subscribe();
        host.submit(
            "I want you to greet me, but I have not decided the language. Use the AskUserQuestion \
             tool to ask whether the greeting should be in English or Japanese. Ask exactly one \
             question with those two options, then wait for my answer. Do not guess.",
        )
        .await
        .expect("submit");

        let mut got_question = false;
        let mut got_done = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(90), rx.recv()).await {
                Ok(Ok(ConversationEvent::Question {
                    request_id,
                    questions,
                })) => {
                    got_question = true;
                    assert!(!questions.is_empty(), "questions が空でない");
                    let first = &questions[0];
                    assert!(!first.options.is_empty(), "選択肢がある");
                    let answers = serde_json::json!({
                        first.question.clone(): first.options[0].label.clone(),
                    });
                    host.respond_permission(
                        &request_id,
                        PermissionDecision::Allow {
                            answers: Some(answers),
                        },
                    )
                    .await
                    .expect("respond_permission");
                }
                Ok(Ok(ConversationEvent::TurnCompleted { .. })) => {
                    got_done = true;
                    break;
                }
                Ok(Ok(ConversationEvent::Error { message })) => panic!("engine error: {message}"),
                Ok(Ok(_)) => {}
                _ => break,
            }
        }

        assert!(got_question, "Question event を受信");
        assert!(got_done, "回答後 turn が継続して TurnCompleted に到達");
    }
}
