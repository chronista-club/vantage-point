//! 未完了の message は transcript にまだ無いため、replay には in-flight tail も必要。

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use super::claude_context::ClaudeContext;
use super::claude_queries::{McpServerStatus, mcp_servers, suggested_paths};
use super::claude_queue::{QueuedMessage, SendQueue};
use super::claude_rewind::RewindFilesResult;
use super::claude_settings::{
    ClaudeCatalog, ClaudeSettings, commands_changed, normalized_effort,
    normalized_non_default_model, normalized_output_style,
};
use super::claude_shells::{RunningShells, ShellOutput};
use super::claude_suggestion::{PromptSuggestions, prompt_suggestion};
use super::claude_title_sync::{TitleSync, title_changed};
use super::claude_translate::ClaudeTranslator;
use super::engine::SubmitOrigin;
use super::event::{ConversationEvent, QuestionOption, QuestionSpec};

const INIT_REQUEST_ID: &str = "vp-init-1";
// Claude CLI 2.1.307+ の set_model は API 側の確認と過負荷リトライで最大 15〜18 秒待つため余裕を持たせる。
const CONTROL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);
// 実測は 1 秒未満。答えない host は諦めて、usage は CLI の起動へ、ゲージは turn 完了の値へ倒す。
const QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
// 応答しない MCP server への再接続は、CLI が 30 秒で諦めて理由を返す（実測）。それを受け取れる長さにする。
const MCP_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(40);
// 戻すファイルの数だけ読み書きする。途中で諦めると、戻ったかどうかが分からなくなる。
const REWIND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(40);
const INIT_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

type ControlReceiver = oneshot::Receiver<Result<serde_json::Value, String>>;
type PendingControlMap = HashMap<String, oneshot::Sender<Result<serde_json::Value, String>>>;
/// catalog 到着や engine 側の改名など、lane 投影に出る値が変わった時の通知口。
pub type ProjectionObserver = Arc<dyn Fn() + Send + Sync>;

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

/// `rewind_files` が戻せるよう、turn ごとにファイルの控えを取らせる。
const FILE_CHECKPOINTING_ENV: &str = "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING";

/// stdin が閉じた後、`claude -p` が残った背景の仕事を待つ上限（ミリ秒）。
///
/// VP は stdin を開いたまま使うので、稼働中の会話には効かない。効くのは daemon が落ちて process が残った
/// 時だけ。`0`（無制限）にすると、その process がいつまでも居残り得る。
/// CLI の既定と同じ長さで、VP が上限を外していないことを明示する。
const BG_WAIT_CEILING_ENV: &str = "CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS";
pub(crate) const BG_WAIT_CEILING_MS: &str = "600000";

#[derive(Debug, Clone)]
pub struct ClaudeHostConfig {
    pub cwd: String,
    pub repo: String,
    pub lane: String,
    pub lane_label: String,
    pub session_key: crate::lane::session_registry::SessionKey,
    pub resume_session_id: Option<String>,
    pub settings: super::claude_settings::ClaudeSettings,
    /// `None` は VP の既定（`bypassPermissions`）。
    pub permission_mode: Option<String>,
    pub claude_cli_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PermissionDecision {
    Allow { answers: Option<serde_json::Value> },
    Deny { message: String },
}

/// 回答を待っている `can_use_tool`。
struct PendingPermission {
    request_id: String,
    // 回答時に元の questions を updatedInput へそのまま返すため、request の input を保持する。
    input: serde_json::Value,
    // transcript に載らないので、開き直した client へ配り直すために保持する。
    event: ConversationEvent,
}

/// 届いた順の未回答の要求。
///
/// 出し入れと event の送信を同じ lock の中で行う。一覧に無い要求には、必ず `PermissionCancelled` が
/// 送信済みになる（`EngineExited` で一括に閉じる時を除く）。
#[derive(Clone, Default)]
struct PendingPermissions(Arc<Mutex<Vec<PendingPermission>>>);

impl PendingPermissions {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<PendingPermission>> {
        self.0.lock().expect("pending lock")
    }

    fn open(
        &self,
        tx: &broadcast::Sender<ConversationEvent>,
        request_id: String,
        input: serde_json::Value,
        event: ConversationEvent,
    ) {
        let mut pending = self.lock();
        pending.push(PendingPermission {
            request_id,
            input,
            event: event.clone(),
        });
        let _ = tx.send(event);
    }

    /// 要求を閉じて、その input を返す。待っていない要求なら何も送らず None。
    fn close(
        &self,
        tx: &broadcast::Sender<ConversationEvent>,
        request_id: &str,
    ) -> Option<serde_json::Value> {
        let mut pending = self.lock();
        let at = pending.iter().position(|p| p.request_id == request_id)?;
        let closed = pending.remove(at);
        let _ = tx.send(ConversationEvent::PermissionCancelled {
            request_id: closed.request_id,
        });
        Some(closed.input)
    }

    fn events(&self) -> Vec<ConversationEvent> {
        self.lock().iter().map(|p| p.event.clone()).collect()
    }
}

// submit と control frame が stdin を共有するため、JSON 1 行と flush を同じ Mutex で直列化する。
pub struct ClaudeHost {
    child: Child,
    stdin: Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>,
    event_tx: broadcast::Sender<ConversationEvent>,
    pid: Option<u32>,
    in_flight: Arc<Mutex<InFlight>>,
    pending_permissions: PendingPermissions,
    pending_controls: Arc<Mutex<PendingControlMap>>,
    apply_gate: Arc<tokio::sync::Mutex<()>>,
    title: Arc<TitleLink>,
    catalog: Arc<Mutex<Option<ClaudeCatalog>>>,
    init_ready: watch::Receiver<bool>,
    exited: Arc<AtomicBool>,
    // SessionInit は一度しか流れず transcript にも無いため、GUI 再接続用に保持する。
    session_init: Arc<Mutex<Option<ConversationEvent>>>,
    context: ContextLink,
    query_gate: Arc<tokio::sync::Mutex<()>>,
    // transcript に無いので、GUI 再接続用に保持する。
    shells: RunningShells,
    suggestions: PromptSuggestions,
    /// `None` は、発話の行方を伝えない古い CLI。
    queue: Option<SendQueue>,
}

/// Context の最新値と、取り直しの合図。
#[derive(Clone)]
pub(crate) struct ContextLink {
    latest: Arc<Mutex<Option<ClaudeContext>>>,
    // 強い sender は stdout ポンプだけが持つ。process が終われば取り直しの task も終わる。
    refresh: mpsc::WeakSender<()>,
}

impl ContextLink {
    fn latest(&self) -> std::sync::MutexGuard<'_, Option<ClaudeContext>> {
        self.latest.lock().expect("context lock")
    }

    pub(crate) fn snapshot(&self) -> Option<ClaudeContext> {
        self.latest().clone()
    }

    /// 進行中の取り直しがあれば、その後にもう 1 回だけ走る（容量 1 の channel にまとめる）。
    pub(crate) fn request_refresh(&self) {
        if let Some(tx) = self.refresh.upgrade() {
            let _ = tx.try_send(());
        }
    }

    /// 持っている値を古いものとして捨て、取り直す。`latest` の lock の中で呼ぶ: 進行中だった取り直しの応答は、
    /// 同じ lock の中で合図の有無を見て捨てられる。
    fn invalidate(&self, latest: &mut Option<ClaudeContext>) {
        *latest = None;
        self.request_refresh();
    }
}

#[derive(Clone)]
pub struct ClaudeConfigHandle {
    context: ContextLink,
    query_gate: Arc<tokio::sync::Mutex<()>>,
    stdin: Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>,
    pending_controls: Arc<Mutex<PendingControlMap>>,
    apply_gate: Arc<tokio::sync::Mutex<()>>,
    title: Arc<TitleLink>,
    catalog: Arc<Mutex<Option<ClaudeCatalog>>>,
    session_init: Arc<Mutex<Option<ConversationEvent>>>,
    init_ready: watch::Receiver<bool>,
    exited: Arc<AtomicBool>,
}

/// session 名について、registry の書き手（VP）と stdout ポンプ（engine）が共有する状態。
struct TitleLink {
    repo: String,
    /// `<lane>` または `<lane>#<session>`。
    label: String,
    sync: Mutex<TitleSync>,
    gate: tokio::sync::Mutex<()>,
    on_adopted: Option<ProjectionObserver>,
}

impl TitleLink {
    fn new(repo: &str, label: &str, on_adopted: Option<ProjectionObserver>) -> Self {
        Self {
            repo: repo.to_string(),
            label: label.to_string(),
            sync: Mutex::default(),
            gate: tokio::sync::Mutex::default(),
            on_adopted,
        }
    }

    fn sync(&self) -> std::sync::MutexGuard<'_, TitleSync> {
        self.sync.lock().expect("title sync lock")
    }

    /// registry の読み取りと「送信中」の記録を同じ lock で行い、間に届いた engine の改名を取りこぼさない。
    fn begin_push(&self) -> Option<String> {
        use crate::lane::session_registry as registry;
        let (lane, key) = registry::parse_session_label(&self.label);
        let mut sync = self.sync();
        let current = registry::load(&self.repo, lane, "claude")
            .sessions
            .into_iter()
            .find(|s| s.key == key)
            .and_then(|s| s.title);
        sync.begin_push(current)
    }

    fn finish_push(&self, accepted: bool) {
        let mut sync = self.sync();
        if let Some(title) = sync.finish_push(accepted) {
            self.adopt(&title);
        }
    }

    /// engine が名乗った名前を受ける。
    fn receive(&self, title: &str, startup: bool) {
        let mut sync = self.sync();
        if sync.observe(title, startup) {
            self.adopt(title);
        }
    }

    /// engine の名前を registry に書き、変わった時だけ投影を配る。呼び手は `sync` の lock を持ったまま呼ぶ
    /// （判断と書き込みの間に [`Self::begin_push`] を挟ませない）。
    fn adopt(&self, title: &str) {
        use crate::lane::session_registry as registry;
        let (lane, key) = registry::parse_session_label(&self.label);
        match registry::adopt_engine_title(&self.repo, lane, "claude", key, title) {
            Ok(true) => {
                if let Some(notify) = &self.on_adopted {
                    notify();
                }
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(
                "Claude 側の session 名を registry に書けず（repo={}, lane={}）: {e}",
                self.repo,
                self.label
            ),
        }
    }
}

impl ClaudeConfigHandle {
    pub fn is_finished(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    pub fn catalog(&self) -> Option<ClaudeCatalog> {
        self.catalog.lock().expect("catalog lock").clone()
    }

    pub fn session_init(&self) -> Option<ConversationEvent> {
        self.session_init.lock().expect("session_init lock").clone()
    }

    /// 同一 `ClaudeHost` への並行 `conversation_set_settings` で `current` 読取・stdin 送信・registry 保存が交錯しないよう直列化する。
    pub async fn lock_apply(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.apply_gate.lock().await
    }

    async fn wait_for_init(&self) {
        let mut rx = self.init_ready.clone();
        if *rx.borrow() {
            return;
        }
        let _ = tokio::time::timeout(INIT_WAIT_TIMEOUT, async move {
            while !*rx.borrow_and_update() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
    }

    /// request を書き、応答の受け口を返す。受け口は process の終了でも解放される。
    async fn begin_control(
        &self,
        request: serde_json::Value,
    ) -> Result<(String, ControlReceiver), String> {
        if self.is_finished() {
            return Err("Claude engine が終了しました".to_string());
        }
        let seq = CONTROL_SEQ.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("vp-ctrl-{seq}");
        let (tx, rx) = oneshot::channel();
        self.pending_controls
            .lock()
            .expect("pending_controls lock")
            .insert(request_id.clone(), tx);
        if self.is_finished() {
            self.pending_controls
                .lock()
                .expect("pending_controls lock")
                .remove(&request_id);
            return Err("Claude engine が終了しました".to_string());
        }
        let frame = serde_json::json!({
            "type": "control_request",
            "request_id": request_id,
            "request": request,
        });
        if let Err(e) = write_json_line(&self.stdin, &frame).await {
            self.pending_controls
                .lock()
                .expect("pending_controls lock")
                .remove(&request_id);
            return Err(format!("Claude への設定送信に失敗: {e}"));
        }
        Ok((request_id, rx))
    }

    async fn send_control(&self, request: serde_json::Value) -> Result<serde_json::Value, String> {
        let (request_id, rx) = self.begin_control(request).await?;
        self.await_control(&request_id, rx, CONTROL_REQUEST_TIMEOUT)
            .await
    }

    /// サブスクの使用率（`get_usage` の応答の中身）。turn は起こさない。
    pub async fn get_usage(&self) -> Result<serde_json::Value, String> {
        self.query(crate::usage::probe::get_usage_request()).await
    }

    /// Context の使用量と内訳。turn は起こさない。
    pub async fn get_context_usage(&self) -> Result<ClaudeContext, String> {
        let response = self
            .query(serde_json::json!({ "subtype": "get_context_usage" }))
            .await?;
        ClaudeContext::from_response(&response)
            .ok_or_else(|| "get_context_usage の応答に使用量がありません".to_string())
    }

    /// `@` 補完の候補。空の query は cwd 直下の一覧になる。
    pub async fn file_suggestions(&self, query: &str) -> Result<Vec<String>, String> {
        let response = self
            .query(serde_json::json!({ "subtype": "file_suggestions", "query": query }))
            .await?;
        suggested_paths(&response)
            .ok_or_else(|| "file_suggestions の応答に候補がありません".to_string())
    }

    pub async fn mcp_status(&self) -> Result<Vec<McpServerStatus>, String> {
        let response = self
            .query(serde_json::json!({ "subtype": "mcp_status" }))
            .await?;
        mcp_servers(&response).ok_or_else(|| "mcp_status の応答に一覧がありません".to_string())
    }

    pub async fn mcp_reconnect(&self, server: &str) -> Result<(), String> {
        let request = serde_json::json!({ "subtype": "mcp_reconnect", "serverName": server });
        self.query_within(request, MCP_CONNECT_TIMEOUT)
            .await
            .map(|_| ())
    }

    /// CLI が project 単位で保存する（同じ project の次の起動にも、TUI にも効く）。
    pub async fn mcp_toggle(&self, server: &str, enabled: bool) -> Result<(), String> {
        let request = serde_json::json!({
            "subtype": "mcp_toggle", "serverName": server, "enabled": enabled,
        });
        self.query_within(request, MCP_CONNECT_TIMEOUT)
            .await
            .map(|_| ())
    }

    /// 走っている、または終わった shell の出力の末尾。
    pub async fn task_output(&self, task_id: &str) -> Result<ShellOutput, String> {
        let response = self
            .query(serde_json::json!({ "subtype": "get_task_output", "task_id": task_id }))
            .await?;
        ShellOutput::from_response(&response)
            .ok_or_else(|| "get_task_output の応答に出力がありません".to_string())
    }

    /// 止まったことは `ShellTask` の event で届く。CLI は存在しない id も成功で受ける。
    pub async fn stop_task(&self, task_id: &str) -> Result<(), String> {
        self.query(serde_json::json!({ "subtype": "stop_task", "task_id": task_id }))
            .await
            .map(|_| ())
    }

    /// 順番を待っている発話を取り消す。`false` は、もう Claude に渡っていて取り消せない。
    pub async fn cancel_queued(&self, message_id: &str) -> Result<bool, String> {
        let response = self
            .query(serde_json::json!({
                "subtype": "cancel_async_message", "message_uuid": message_id,
            }))
            .await?;
        response["cancelled"]
            .as_bool()
            .ok_or_else(|| "cancel_async_message の応答に結果がありません".to_string())
    }

    /// `user_message_id` の発話の直前までファイルを戻す。`dry_run` なら何が変わるかだけを返す。
    pub async fn rewind_files(
        &self,
        user_message_id: &str,
        dry_run: bool,
    ) -> Result<RewindFilesResult, String> {
        let request = serde_json::json!({
            "subtype": "rewind_files", "user_message_id": user_message_id, "dry_run": dry_run,
        });
        let response = self.query_within(request, REWIND_TIMEOUT).await?;
        RewindFilesResult::from_response(&response, dry_run)
            .ok_or_else(|| "rewind_files の応答を読めません".to_string())
    }

    async fn query(&self, request: serde_json::Value) -> Result<serde_json::Value, String> {
        self.query_within(request, QUERY_TIMEOUT).await
    }

    /// stdin が詰まった host でも時間内に戻る。書き込みは別 task に預けて最後まで走らせる:
    /// 途中で捨てると stdin に半端な行が残り、次の発話まで壊れる。書き終わるまで次の問い合わせは始めないので、
    /// 詰まった host に溜まる task は 1 つだけ。
    async fn query_within(
        &self,
        request: serde_json::Value,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value, String> {
        let handle = self.clone();
        let exchange = async move {
            let writing = handle.query_gate.clone().lock_owned().await;
            tokio::spawn(async move {
                let sent = handle.begin_control(request).await;
                drop(writing);
                let (request_id, rx) = sent?;
                handle.await_control(&request_id, rx, timeout).await
            })
            .await
            .unwrap_or_else(|e| Err(format!("Claude への問い合わせが落ちました: {e}")))
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .unwrap_or_else(|_| Err("Claude が時間内に答えません".to_string()))
    }

    async fn await_control(
        &self,
        request_id: &str,
        rx: ControlReceiver,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value, String> {
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Claude engine が終了しました".to_string()),
            Err(_) => {
                self.pending_controls
                    .lock()
                    .expect("pending_controls lock")
                    .remove(request_id);
                Err("Claude の設定応答がタイムアウトしました".to_string())
            }
        }
    }

    pub(crate) async fn set_model(&self, model: Option<&str>) -> Result<serde_json::Value, String> {
        let wire_model = normalized_non_default_model(model).unwrap_or("default");
        let payload = self
            .send_control(serde_json::json!({
                "subtype": "set_model",
                "model": wire_model,
            }))
            .await?;
        if let Some(resolved) = payload
            .get("model")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            && let Some(ConversationEvent::SessionInit {
                model: ref mut init_model,
                ..
            }) = *self.session_init.lock().expect("session_init lock")
        {
            *init_model = Some(resolved.to_string());
        }
        // 分母は model で変わる。前の model の値を turn 完了や replay に使わせない。
        self.context.invalidate(&mut self.context.latest());
        Ok(payload)
    }

    /// `settings` に載せた key だけが変わる。`null` はその key の上書きをやめる。
    async fn apply_flags(
        &self,
        settings: serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        self.send_control(serde_json::json!({
            "subtype": "apply_flag_settings",
            "settings": settings,
        }))
        .await
        .map(|_| ())
    }

    /// registry の session 名を engine へ渡す（best-effort、結果は待たない）。
    /// 名前を registry に書いた後に呼ぶ。engine が同じ名前を名乗っていれば何も送らない。
    pub(crate) fn spawn_title_sync(self) {
        tokio::spawn(async move {
            self.wait_for_init().await;
            // 送信を直列化する。待っている間に変わった名前は、順番が来た時に registry から読む。
            let _gate = self.title.gate.lock().await;
            let Some(title) = self.title.begin_push() else {
                return;
            };
            let request = serde_json::json!({ "subtype": "rename_session", "title": title });
            // 誰も結果を待たないので timeout を置かない。先に諦めると、遅れて届く echo を人の改名と取り違える。
            let result = match self.begin_control(request).await {
                Ok((_, rx)) => rx
                    .await
                    .unwrap_or_else(|_| Err("Claude engine が終了しました".to_string())),
                Err(e) => Err(e),
            };
            self.title.finish_push(result.is_ok());
            if let Err(e) = result {
                tracing::debug!(
                    "conversation: session 名を Claude へ渡せず（registry は更新済み）: {e}"
                );
            }
        });
    }

    pub async fn apply_settings(
        &self,
        current: &ClaudeSettings,
        desired: &ClaudeSettings,
    ) -> Result<ClaudeSettings, String> {
        desired.validate_shape()?;
        self.wait_for_init().await;
        let effective = match self.catalog() {
            Some(cat) => cat.normalize_desired(Some(current), desired)?,
            None => desired.normalized(),
        };
        let cur_model = normalized_non_default_model(current.model.as_deref());
        let cur_effort = normalized_effort(current.effort.as_deref());
        let cur_style = normalized_output_style(current.output_style.as_deref());
        let model_changed = cur_model != effective.model.as_deref();
        // effort と style は 1 通にまとめ、片方だけ効いた状態を作らない。
        let mut flags = serde_json::Map::new();
        if cur_effort != effective.effort.as_deref() {
            flags.insert("effortLevel".into(), effective.effort.clone().into());
        }
        if cur_style != effective.output_style.as_deref() {
            flags.insert("outputStyle".into(), effective.output_style.clone().into());
        }
        if model_changed {
            self.set_model(effective.model.as_deref()).await?;
        }
        if !flags.is_empty()
            && let Err(err) = self.apply_flags(flags).await
        {
            if model_changed && let Err(rollback_err) = self.set_model(cur_model).await {
                tracing::warn!(
                    "conversation: apply_flag_settings 失敗後の set_model 巻き戻しにも失敗: {rollback_err}"
                );
            }
            return Err(err);
        }
        Ok(effective)
    }
}

/// 別の mode で始めた会話も、後から GUI で bypass に切り替えられるようにしておく（CLI は、
/// 起動時に許していない会話の bypass への切替を拒否する）。
fn permission_mode_args(mode: Option<&str>) -> Vec<&str> {
    const BYPASS: &str = "bypassPermissions";
    let mode = mode.unwrap_or(BYPASS);
    let mut args = vec!["--permission-mode", mode];
    if mode != BYPASS {
        args.push("--allow-dangerously-skip-permissions");
    }
    args
}

/// 起動する CLI が受け付ける option（古い CLI は知らない option で起動に失敗する）。
#[derive(Clone, Copy)]
struct CliFlags {
    forward_subagent_text: bool,
    prompt_suggestions: bool,
    replay_user_messages: bool,
}

impl CliFlags {
    fn args(self) -> Vec<&'static str> {
        let mut args = Vec::new();
        if self.forward_subagent_text {
            args.push("--forward-subagent-text");
        }
        if self.prompt_suggestions {
            // 値は省略できる。後ろは必ず `--` で始まる option にする（位置引数だと値に食われる）。
            args.push("--prompt-suggestions");
        }
        if self.replay_user_messages {
            args.push("--replay-user-messages");
        }
        args
    }

    /// 戻す先は発話の `uuid` で指す。それを渡せない CLI では、ファイルの控えを取っても使えない。
    fn envs(self) -> Option<(&'static str, &'static str)> {
        self.replay_user_messages
            .then_some((FILE_CHECKPOINTING_ENV, "1"))
    }
}

// --help / --version は未知 option を黙殺するため probe に使わない。
// 既知・未知とも非ゼロ終了するので stderr の unknown option で判定する。
fn supported_cli_flags(claude_path: &str) -> CliFlags {
    static SUPPORTED: std::sync::OnceLock<CliFlags> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        // 呼び手は pool の write lock を持つので、並べて調べて待ちを 1 回分にする。
        let flags = std::thread::scope(|scope| {
            let suggestions = scope.spawn(|| probe_flag(claude_path, "--prompt-suggestions"));
            let replay = scope.spawn(|| probe_flag(claude_path, "--replay-user-messages"));
            CliFlags {
                forward_subagent_text: probe_flag(claude_path, "--forward-subagent-text"),
                prompt_suggestions: suggestions.join().unwrap_or(false),
                replay_user_messages: replay.join().unwrap_or(false),
            }
        });
        if !flags.forward_subagent_text {
            tracing::warn!(
                "claude CLI が --forward-subagent-text 未対応（2.1.211 未満）— \
                 フラグ無しで起動します（gui に subagent 発話は出ません。claude update で解消）"
            );
        }
        if !flags.prompt_suggestions {
            tracing::warn!(
                "claude CLI が --prompt-suggestions 未対応 — フラグ無しで起動します\
                 （次の発話の候補は出ません。claude update で解消）"
            );
        }
        if !flags.replay_user_messages {
            tracing::warn!(
                "claude CLI が --replay-user-messages 未対応 — フラグ無しで起動します\
                 （応答中に送った発話は取り消せません。claude update で解消）"
            );
        }
        flags
    })
}

// probe は pool の write lock 内で走るため、無期限に待つと repo 全体の操作が止まる。
pub(crate) fn probe_flag(claude_path: &str, flag: &str) -> bool {
    const PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
    let Ok(mut child) = std::process::Command::new(claude_path)
        .args(["-p", flag])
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
        Self::spawn_with_projection_observer(config, None, None)
    }

    pub fn spawn_with_projection_observer(
        config: ClaudeHostConfig,
        catalog_sink: Option<Arc<Mutex<Option<ClaudeCatalog>>>>,
        on_projection: Option<ProjectionObserver>,
    ) -> anyhow::Result<Self> {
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
        // 親 agent の env 除去後にも利用者の非空の指定値を戻す。未設定・空なら既定値。
        let bg_wait_ceiling = std::env::var_os(BG_WAIT_CEILING_ENV)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| BG_WAIT_CEILING_MS.into());
        cmd.env(BG_WAIT_CEILING_ENV, bg_wait_ceiling);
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

        let flags = supported_cli_flags(&claude_path);
        cmd.args(flags.args());
        cmd.envs(flags.envs());

        cmd.args(permission_mode_args(config.permission_mode.as_deref()));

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
        let pending_permissions = PendingPermissions::default();
        let pending_controls: Arc<Mutex<PendingControlMap>> = Arc::new(Mutex::new(HashMap::new()));
        let apply_gate = Arc::new(tokio::sync::Mutex::new(()));
        let title = Arc::new(TitleLink::new(
            &config.repo,
            &config.lane,
            on_projection.clone(),
        ));
        let catalog: Arc<Mutex<Option<ClaudeCatalog>>> = Arc::new(Mutex::new(None));
        let (refresh_tx, mut refresh_rx) = mpsc::channel::<()>(1);
        let context = ContextLink {
            latest: Arc::default(),
            refresh: refresh_tx.downgrade(),
        };
        let (init_ready_tx, init_ready) = watch::channel(false);
        let exited = Arc::new(AtomicBool::new(false));

        // 最初の発話より先に style を効かせるため、stdin の lock は spawn を返す前に取る。
        // `initialize` を先に送るので、応答の `output_style` は上書き前の既定値になる。
        let mut handshake_stdin = stdin
            .clone()
            .try_lock_owned()
            .map_err(|_| anyhow::anyhow!("stdin の確保に失敗"))?;
        let mut handshake = format!("{}\n", initialize_handshake_json());
        if let Some(style) = normalized_output_style(config.settings.output_style.as_deref()) {
            let frame = output_style_json("vp-style-1", style);
            handshake.push_str(&format!("{frame}\n"));
        }
        tokio::spawn(async move {
            let sent = async {
                handshake_stdin.write_all(handshake.as_bytes()).await?;
                handshake_stdin.flush().await
            };
            if let Err(e) = sent.await {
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
        let pump_controls = pending_controls.clone();
        let pump_catalog = catalog.clone();
        let pump_exited = exited.clone();
        let pump_session_init = session_init.clone();
        let pump_title = title.clone();
        let pump_context = context.clone();
        let shells = RunningShells::default();
        let pump_shells = shells.clone();
        let suggestions = PromptSuggestions::default();
        let pump_suggestions = suggestions.clone();
        let queue = flags.replay_user_messages.then(SendQueue::default);
        let pump_queue = queue.clone();
        tokio::spawn(async move {
            let mut translator = ClaudeTranslator::new();
            let mut docs_memo: Option<std::collections::HashMap<String, String>> = None;
            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(frame) = classify_control_frame(&line) {
                    let initialized = matches!(
                        &frame,
                        ControlFrame::ControlResponse { request_id: Some(id), .. }
                            if id == INIT_REQUEST_ID
                    );
                    handle_control_frame(
                        frame,
                        &tx,
                        &pump_pending,
                        &pump_controls,
                        &pump_catalog,
                        catalog_sink.as_ref(),
                        on_projection.as_ref(),
                        &init_ready_tx,
                    );
                    if initialized {
                        pump_context.request_refresh();
                    }
                    continue;
                }
                if let Some(name) = title_changed(&line) {
                    // `initialize` の応答も同じ stdout に載るので、この判定は行順で決まる。
                    let startup = !*init_ready_tx.borrow();
                    pump_title.receive(&name, startup);
                    continue;
                }
                if let Some(commands) = commands_changed(&line) {
                    let slots = std::iter::once(&pump_catalog).chain(catalog_sink.as_ref());
                    for slot in slots {
                        if let Some(catalog) = slot.lock().expect("catalog lock").as_mut() {
                            catalog.commands = commands.clone();
                        }
                    }
                    continue;
                }
                if let Some(text) = prompt_suggestion(&line) {
                    pump_suggestions.offer(text);
                    continue;
                }
                // エコーを translator に渡すと、親の user 行として transcript の commit 境界に数えられ、
                // 生成中の本文が replay から落ちる。
                if let Some(queue) = &pump_queue
                    && queue.observe_line(&line)
                {
                    continue;
                }
                crate::usage::passive::observe_claude_line(&line);
                let out = translator.ingest(&line);
                // 配信済みだが tail に無い増分を replay が取りこぼさないよう、tail を broadcast より先に更新する。
                fold_in_flight(&mut pump_in_flight.lock().expect("in_flight lock"), &out);
                for mut event in out.events {
                    pump_shells.observe(&event);
                    pump_suggestions.observe(&event);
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
                    if matches!(
                        event,
                        ConversationEvent::TurnCompleted { .. } | ConversationEvent::Error { .. }
                    ) {
                        // 送信までを lock に含め、turn の前に取った値がこの event の後に流れないようにする。
                        let mut latest = pump_context.latest();
                        // `modelUsage.contextWindow` は圧縮の方針を含まない。分母を揃えないと turn ごとに針が動く。
                        if let ConversationEvent::TurnCompleted {
                            context_window: Some(window),
                            ..
                        } = &mut event
                            && let Some(context) = latest.as_ref()
                        {
                            *window = context.window;
                        }
                        pump_context.invalidate(&mut latest);
                        let _ = tx.send(event);
                    } else {
                        let _ = tx.send(event);
                    }
                }
            }
            tracing::debug!("ClaudeHost stdout ポンプ終了（repo={repo}, lane={lane}）");
            pump_exited.store(true, Ordering::Release);
            crate::usage::live::CLAUDE_HOSTS.prune();
            drop(refresh_tx);
            let _ = init_ready_tx.send(true);
            for (_, responder) in pump_controls.lock().expect("pending_controls lock").drain() {
                let _ = responder.send(Err("Claude engine が終了しました".to_string()));
            }
            pump_in_flight.lock().expect("in_flight lock").reset();
            pump_pending.lock().clear();
            pump_shells.clear();
            pump_suggestions.close();
            if let Some(queue) = &pump_queue {
                queue.clear();
            }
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
        let host = Self {
            child,
            stdin,
            event_tx,
            pid,
            in_flight,
            pending_permissions,
            pending_controls,
            apply_gate,
            title,
            catalog,
            init_ready,
            exited,
            session_init,
            context,
            query_gate: Arc::default(),
            shells,
            suggestions,
            queue,
        };
        // 休眠中に VP で変えた名前を渡す。
        host.config_handle().spawn_title_sync();
        crate::usage::live::CLAUDE_HOSTS.register(host.config_handle());
        let handle = host.config_handle();
        let tx = host.event_tx.clone();
        tokio::spawn(async move {
            while refresh_rx.recv().await.is_some() {
                let context = handle.get_context_usage().await;
                let mut latest = handle.context.latest();
                if !refresh_rx.is_empty() {
                    // 待つ間に turn か model が進んだ。この応答は古いので、次の応答に任せる。
                    continue;
                }
                match context {
                    Ok(context) => {
                        let event = context.event();
                        *latest = Some(context);
                        let _ = tx.send(event);
                    }
                    Err(e) => {
                        *latest = None;
                        tracing::debug!("conversation: Context の内訳を取れず: {e}");
                    }
                }
            }
        });
        Ok(host)
    }

    pub fn is_finished(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    pub fn catalog(&self) -> Option<ClaudeCatalog> {
        self.catalog.lock().expect("catalog lock").clone()
    }

    pub fn config_handle(&self) -> ClaudeConfigHandle {
        ClaudeConfigHandle {
            stdin: self.stdin.clone(),
            pending_controls: self.pending_controls.clone(),
            apply_gate: self.apply_gate.clone(),
            title: self.title.clone(),
            catalog: self.catalog.clone(),
            session_init: self.session_init.clone(),
            context: self.context.clone(),
            query_gate: self.query_gate.clone(),
            init_ready: self.init_ready.clone(),
            exited: self.exited.clone(),
        }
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

    pub(crate) fn context_link(&self) -> ContextLink {
        self.context.clone()
    }

    pub fn commit_seq(&self) -> u64 {
        self.in_flight.lock().expect("in_flight lock").seq
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    #[cfg(test)]
    pub async fn submit(&self, prompt: &str) -> anyhow::Result<()> {
        self.submit_with_images(prompt, &[], SubmitOrigin::HUMAN)
            .await
    }

    pub async fn submit_with_images(
        &self,
        prompt: &str,
        images: &[ImageInput],
        origin: SubmitOrigin<'_>,
    ) -> anyhow::Result<()> {
        self.suggestions.close();
        let mut frame = user_message_json_with_images(prompt, images, origin.is_synthetic());
        let Some(queue) = &self.queue else {
            return write_json_line(&self.stdin, &frame).await;
        };
        let id = message_uuid(origin.client_id());
        frame["uuid"] = id.as_str().into();
        // VP の自動注入は人の発話ではないので、待っていても見せない。
        if !origin.is_synthetic() {
            queue.sending(QueuedMessage {
                id: id.clone(),
                text: origin.typed().unwrap_or(prompt).to_string(),
                image_count: images.len(),
            });
        }
        let sent = write_json_line(&self.stdin, &frame).await;
        if sent.is_err() {
            queue.unsent(&id);
        }
        sent
    }

    /// 回答を待っている `Question` / `PermissionRequest`（届いた順）。
    pub fn pending_interaction_events(&self) -> Vec<ConversationEvent> {
        self.pending_permissions.events()
    }

    pub(crate) fn prompt_suggestions(&self) -> PromptSuggestions {
        self.suggestions.clone()
    }

    pub(crate) fn send_queue(&self) -> Option<SendQueue> {
        self.queue.clone()
    }

    pub(crate) fn shells(&self) -> &RunningShells {
        &self.shells
    }

    /// 待っていない `request_id`（ほかの client が回答済み・取り消し済み・未知）は Err。
    pub async fn respond_permission(
        &self,
        request_id: &str,
        decision: PermissionDecision,
    ) -> anyhow::Result<()> {
        // 書き込みの失敗は engine の終了なので、閉じた要求は戻さない。
        let Some(input) = self.pending_permissions.close(&self.event_tx, request_id) else {
            anyhow::bail!("この要求はもう回答を受け付けていません（回答済みか、取り消し済みです）");
        };
        let frame = build_permission_response(request_id, &decision, Some(&input));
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

/// 発話の id。client が UUID を付けていればそのまま使い、client の手元の発話と CLI の発話を同じ id で指す。
fn message_uuid(client_id: Option<&str>) -> String {
    client_id
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .unwrap_or_else(uuid::Uuid::new_v4)
        .to_string()
}

fn user_message_json_with_images(
    text: &str,
    images: &[ImageInput],
    is_synthetic: bool,
) -> serde_json::Value {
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
    let mut frame = serde_json::json!({
        "type": "user",
        "message": { "role": "user", "content": content }
    });
    if is_synthetic {
        // CLI が読むのは frame のトップレベルだけ（`message` の中に置くと無視される）。
        frame["isSynthetic"] = true.into();
    }
    frame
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

fn output_style_json(request_id: &str, style: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "control_request",
        "request_id": request_id,
        "request": { "subtype": "apply_flag_settings", "settings": { "outputStyle": style } }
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
    CancelRequest {
        request_id: String,
    },
    ControlResponse {
        request_id: Option<String>,
        result: Result<serde_json::Value, String>,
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
        // engine が自分の要求を取り下げた（中断など）。
        "control_cancel_request" => Some(ControlFrame::CancelRequest {
            request_id: v.get("request_id").and_then(|r| r.as_str())?.to_string(),
        }),
        "control_response" => {
            let resp = v.get("response");
            let request_id = v
                .get("request_id")
                .or_else(|| resp.and_then(|r| r.get("request_id")))
                .and_then(|r| r.as_str())
                .map(str::to_string);
            let subtype = resp
                .and_then(|r| r.get("subtype"))
                .or_else(|| v.get("subtype"))
                .and_then(|s| s.as_str());
            let result = match subtype {
                Some("success") => Ok(resp
                    .and_then(|r| r.get("response"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null)),
                _ => {
                    let msg = resp
                        .and_then(|r| r.get("error"))
                        .or_else(|| v.get("error"))
                        .and_then(|e| e.as_str())
                        .unwrap_or("Claude control request が失敗しました")
                        .to_string();
                    Err(msg)
                }
            };
            Some(ControlFrame::ControlResponse { request_id, result })
        }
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

#[allow(clippy::too_many_arguments)]
fn handle_control_frame(
    frame: ControlFrame,
    tx: &broadcast::Sender<ConversationEvent>,
    pending: &PendingPermissions,
    pending_controls: &Arc<Mutex<PendingControlMap>>,
    catalog: &Arc<Mutex<Option<ClaudeCatalog>>>,
    catalog_sink: Option<&Arc<Mutex<Option<ClaudeCatalog>>>>,
    on_projection: Option<&ProjectionObserver>,
    init_ready_tx: &watch::Sender<bool>,
) {
    match frame {
        ControlFrame::CanUseTool {
            request_id,
            tool_name,
            input,
        } => {
            let event = if tool_name == "AskUserQuestion" {
                ConversationEvent::Question {
                    request_id: request_id.clone(),
                    questions: parse_question_specs(&input),
                }
            } else {
                ConversationEvent::PermissionRequest {
                    request_id: request_id.clone(),
                    tool_name,
                    input: input.clone(),
                    display_name: None,
                    description: None,
                    tool_use_id: None,
                    suggestions: Vec::new(),
                }
            };
            pending.open(tx, request_id, input, event);
        }
        ControlFrame::CancelRequest { request_id } => {
            pending.close(tx, &request_id);
        }
        ControlFrame::ControlResponse { request_id, result } => {
            if request_id.as_deref() == Some(INIT_REQUEST_ID) {
                tracing::debug!(
                    "conversation: initialize handshake 確認（request_id={INIT_REQUEST_ID}）"
                );
                if let Ok(ref payload) = result
                    && let Some(parsed) = ClaudeCatalog::from_initialize_response(payload)
                {
                    super::engine_profile::observe_claude(&parsed);
                    *catalog.lock().expect("catalog lock") = Some(parsed.clone());
                    if let Some(sink) = catalog_sink {
                        *sink.lock().expect("catalog_sink lock") = Some(parsed);
                    }
                    if let Some(notify) = on_projection {
                        notify();
                    }
                }
                let _ = init_ready_tx.send(true);
            }
            if let Some(rid) = request_id
                && let Some(responder) = pending_controls
                    .lock()
                    .expect("pending_controls lock")
                    .remove(&rid)
            {
                let _ = responder.send(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// stdin を読まない host に聞き続けても、待つ task と未決の要求を溜めない。
    #[cfg(unix)]
    #[tokio::test]
    async fn queries_to_a_stuck_host_give_up_without_piling_up() {
        use std::os::unix::fs::PermissionsExt;
        let state = crate::test_env::state_dir_async().await;
        let script = state.path().join("stuck-claude");
        std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$*\" in *--input-format*) exec sleep 60 ;; *) exit 1 ;; esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let host = Arc::new(
            ClaudeHost::spawn(ClaudeHostConfig {
                cwd: state.path().to_string_lossy().into_owned(),
                repo: "stuck".into(),
                lane: "lead".into(),
                lane_label: "lead".into(),
                session_key: 1,
                resume_session_id: None,
                settings: Default::default(),
                permission_mode: None,
                claude_cli_path: Some(script.to_string_lossy().into_owned()),
            })
            .unwrap(),
        );
        let writer = host.clone();
        let blocked = tokio::spawn(async move { writer.submit(&"x".repeat(1 << 20)).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let handle = host.config_handle();
        let (a, b, c) = tokio::join!(handle.get_usage(), handle.get_usage(), handle.get_usage());
        assert!(a.is_err() && b.is_err() && c.is_err());
        assert_eq!(host.pending_controls.lock().unwrap().len(), 1);
        assert!(!blocked.is_finished(), "stdin は詰まったまま");
        blocked.abort();
    }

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
        let json = user_message_json_with_images("これは？", std::slice::from_ref(&img), false)
            .to_string();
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
        let json = user_message_json_with_images("こんにちは", &[], false).to_string();
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(v["type"], "user");
        assert_eq!(v["message"]["role"], "user");
        assert_eq!(v["message"]["content"][0]["type"], "text");
        assert_eq!(v["message"]["content"][0]["text"], "こんにちは");
    }

    #[test]
    fn user_message_json_escapes_quotes_and_newlines() {
        let tricky = "say \"hi\"\nnext\tline \\ end";
        let json = user_message_json_with_images(tricky, &[], false).to_string();
        assert!(
            !json.contains('\n'),
            "serialized JSON は 1 行（生改行なし）"
        );
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(v["message"]["content"][0]["text"], tricky);
    }

    #[test]
    fn a_message_keeps_the_uuid_of_the_client() {
        const ID: &str = "0b0f6a5e-6c1d-4f43-9f6e-2f1f1c0a9d11";
        assert_eq!(message_uuid(Some(ID)), ID);
        for other in [None, Some("gpui-req-1")] {
            assert!(uuid::Uuid::parse_str(&message_uuid(other)).is_ok());
        }
    }

    #[test]
    fn interrupt_request_json_is_wellformed() {
        let v = interrupt_request_json("interrupt-7");
        assert_eq!(v["type"], "control_request");
        assert_eq!(v["request_id"], "interrupt-7");
        assert_eq!(v["request"]["subtype"], "interrupt");
    }

    #[test]
    fn files_are_checkpointed_only_when_messages_can_be_named() {
        let envs = |replay_user_messages| {
            CliFlags {
                forward_subagent_text: true,
                prompt_suggestions: true,
                replay_user_messages,
            }
            .envs()
        };
        assert_eq!(
            envs(true),
            Some(("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING", "1"))
        );
        assert_eq!(envs(false), None);
    }

    #[test]
    fn only_supported_flags_are_passed() {
        let args = |forward_subagent_text, prompt_suggestions, replay_user_messages| {
            CliFlags {
                forward_subagent_text,
                prompt_suggestions,
                replay_user_messages,
            }
            .args()
        };
        assert!(args(false, false, false).is_empty());
        assert_eq!(args(false, true, false), ["--prompt-suggestions"]);
        assert_eq!(args(false, false, true), ["--replay-user-messages"]);
        assert_eq!(
            args(true, true, true),
            [
                "--forward-subagent-text",
                "--prompt-suggestions",
                "--replay-user-messages"
            ]
        );
    }

    #[test]
    fn a_non_bypass_start_still_allows_switching_to_bypass() {
        assert_eq!(
            permission_mode_args(None),
            ["--permission-mode", "bypassPermissions"]
        );
        assert_eq!(
            permission_mode_args(Some("plan")),
            [
                "--permission-mode",
                "plan",
                "--allow-dangerously-skip-permissions"
            ]
        );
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
        let pending = PendingPermissions::default();
        let pending_controls: Arc<Mutex<PendingControlMap>> = Arc::new(Mutex::new(HashMap::new()));
        let catalog: Arc<Mutex<Option<ClaudeCatalog>>> = Arc::new(Mutex::new(None));
        let (init_tx, _init_rx) = watch::channel(false);
        let frame = ControlFrame::CanUseTool {
            request_id: "r-perm".to_string(),
            tool_name: "Bash".to_string(),
            input: serde_json::json!({ "command": "ls" }),
        };
        handle_control_frame(
            frame,
            &tx,
            &pending,
            &pending_controls,
            &catalog,
            None,
            None,
            &init_tx,
        );
        assert_eq!(
            pending.lock()[0].input,
            serde_json::json!({ "command": "ls" }),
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
                request_id: Some("vp-init-1".to_string()),
                result: Ok(serde_json::json!({"commands": []})),
            })
        );
        let err_line = r#"{"type":"control_response","response":{"subtype":"error","request_id":"r-5","error":"Model not found"}}"#;
        assert_eq!(
            classify_control_frame(err_line),
            Some(ControlFrame::ControlResponse {
                request_id: Some("r-5".to_string()),
                result: Err("Model not found".to_string()),
            })
        );
        let missing_subtype = r#"{"type":"control_response","response":{"request_id":"r-6","error":"Malformed failure"}}"#;
        assert_eq!(
            classify_control_frame(missing_subtype),
            Some(ControlFrame::ControlResponse {
                request_id: Some("r-6".to_string()),
                result: Err("Malformed failure".to_string()),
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
            permission_mode: None,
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

    // Memory: mem_1CiNiXTd7NrTiGvNMKgUsX
    // 親環境を別プロセスで用意し、並行テストの環境を変更しない。
    #[cfg(unix)]
    fn check_bg_wait_env(parent: Option<&str>, expected: &str) {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "conversation::host::tests::spawn_sets_resume_interrupted_turn_env",
            "--exact",
            "--nocapture",
        ]);
        cmd.env_remove(BG_WAIT_CEILING_ENV);
        if let Some(value) = parent {
            cmd.env(BG_WAIT_CEILING_ENV, value);
        }
        cmd.env("VP_TEST_EXPECT_BG_WAIT", expected);
        cmd.env("CLAUDECODE", "1");
        cmd.env("CLAUDE_CODE_SESSION_ID", "must-be-stripped");
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn bg_wait_env_unset_uses_default() {
        check_bg_wait_env(None, BG_WAIT_CEILING_MS);
    }

    #[cfg(unix)]
    #[test]
    fn bg_wait_env_preserves_parent_value() {
        check_bg_wait_env(Some("60000"), "60000");
    }

    #[cfg(unix)]
    #[test]
    fn bg_wait_env_empty_uses_default() {
        check_bg_wait_env(Some(""), BG_WAIT_CEILING_MS);
    }

    #[cfg(unix)]
    #[test]
    fn bg_wait_env_strips_other_claude_vars() {
        check_bg_wait_env(None, BG_WAIT_CEILING_MS);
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
            permission_mode: None,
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
        if let Ok(expected) = std::env::var("VP_TEST_EXPECT_BG_WAIT") {
            assert!(
                env.lines()
                    .any(|l| l == format!("{BG_WAIT_CEILING_ENV}={expected}")),
                "BG wait env missing or incorrect: expected {expected}"
            );
            assert!(
                !env.lines()
                    .any(|l| l.starts_with("CLAUDE_CODE_SESSION_ID=")),
                "親の session env が残っている"
            );
        }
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
            permission_mode: None,
            cwd: tmp.path().to_string_lossy().to_string(),
            repo: "vp-test".to_string(),
            lane: "spike".to_string(),
            lane_label: "spike".to_string(),
            session_key: 1,
            resume_session_id: None,
            settings: crate::conversation::claude_settings::ClaudeSettings {
                model: Some("haiku".to_string()),
                effort: None,
                ..Default::default()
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

    /// 実 CLI が出した候補が、送信で取り下げられるまで出ている。
    #[tokio::test]
    #[ignore = "実 claude を起動する（haiku、数 turn）"]
    async fn real_cli_offers_a_prompt_suggestion() {
        use std::time::Duration;

        let _state = crate::test_env::state_dir_async().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut host = ClaudeHost::spawn(ClaudeHostConfig {
            permission_mode: None,
            cwd: tmp.path().to_string_lossy().to_string(),
            repo: "vp-test".to_string(),
            lane: "spike".to_string(),
            lane_label: "spike".to_string(),
            session_key: 1,
            resume_session_id: None,
            settings: crate::conversation::claude_settings::ClaudeSettings {
                model: Some("haiku".to_string()),
                ..Default::default()
            },
            claude_cli_path: None,
        })
        .expect("spawn host");
        let suggestions = host.prompt_suggestions();
        let mut offers = suggestions.subscribe();
        let mut offered = None;
        // 会話の始めの turn には届かないので、届くまで数 turn 回す。
        for prompt in [
            "Create a.txt containing hello, then tell me in one sentence.",
            "Now change it to world.",
            "Now add a second line foo.",
            "Read a.txt.",
            "Delete the second line.",
        ] {
            let mut rx = host.subscribe();
            host.submit(prompt).await.expect("submit");
            tokio::time::timeout(Duration::from_secs(60), async {
                while !matches!(
                    rx.recv().await.expect("event"),
                    ConversationEvent::TurnCompleted { .. }
                ) {}
            })
            .await
            .expect("TurnCompleted");
            let _ = tokio::time::timeout(Duration::from_secs(5), offers.changed()).await;
            offers.mark_unchanged();
            offered = suggestions.current();
            if offered.is_some() {
                break;
            }
        }
        println!("offered: {offered:?}");
        assert!(offered.is_some(), "候補が届かない");
        host.submit("Reply with exactly: PONG")
            .await
            .expect("submit");
        assert_eq!(suggestions.current(), None, "送信で取り下げる");
        host.stop().await.ok();
    }

    /// 実 CLI が待っている発話を取り消せて、渡った後は取り消せない。
    #[tokio::test]
    #[ignore = "実 claude を起動する（haiku、1 turn）"]
    async fn real_cli_cancels_a_queued_message() {
        use std::time::Duration;

        const RUN: &str = "0b0f6a5e-6c1d-4f43-9f6e-2f1f1c0a9d11";
        const DROP: &str = "0b0f6a5e-6c1d-4f43-9f6e-2f1f1c0a9d12";
        const KEEP: &str = "0b0f6a5e-6c1d-4f43-9f6e-2f1f1c0a9d13";
        let _state = crate::test_env::state_dir_async().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut host = ClaudeHost::spawn(ClaudeHostConfig {
            permission_mode: None,
            cwd: tmp.path().to_string_lossy().to_string(),
            repo: "vp-test".to_string(),
            lane: "spike".to_string(),
            lane_label: "spike".to_string(),
            session_key: 1,
            resume_session_id: None,
            settings: crate::conversation::claude_settings::ClaudeSettings {
                model: Some("haiku".to_string()),
                ..Default::default()
            },
            claude_cli_path: None,
        })
        .expect("spawn host");
        let queue = host.send_queue().expect("--replay-user-messages 対応");
        let mut changes = queue.subscribe();
        let mut events = host.subscribe();
        let send = |id, text| {
            host.submit_with_images(
                text,
                &[],
                SubmitOrigin::Human {
                    client_id: Some(id),
                    typed: None,
                },
            )
        };
        send(
            RUN,
            "Run bash `sleep 6` in the foreground, then reply with one word: ALPHA",
        )
        .await
        .unwrap();
        let text = tokio::time::timeout(Duration::from_secs(90), async {
            while !matches!(
                events.recv().await.unwrap(),
                ConversationEvent::ToolCall { .. }
            ) {}
            send(DROP, "Also say the word BRAVO.").await.unwrap();
            send(KEEP, "Also say the word CHARLIE.").await.unwrap();
            while queue.snapshot().queued.len() < 2 {
                changes.changed().await.unwrap();
            }
            let handle = host.config_handle();
            assert_eq!(handle.cancel_queued(DROP).await, Ok(true));
            assert_eq!(handle.cancel_queued(DROP).await, Ok(false));
            assert_eq!(handle.cancel_queued(RUN).await, Ok(false));
            let snapshot = queue.snapshot();
            assert_eq!(snapshot.withdrawn, [DROP]);
            assert_eq!(snapshot.queued.len(), 1);
            assert_eq!(snapshot.queued[0].id, KEEP);
            let mut text = String::new();
            loop {
                match events.recv().await.unwrap() {
                    ConversationEvent::MessageChunk { text: t } => text.push_str(&t),
                    ConversationEvent::UserMessage { text } => panic!("二重表示になる: {text}"),
                    ConversationEvent::TurnCompleted { .. } => break text,
                    _ => {}
                }
            }
        })
        .await
        .expect("turn が終わらない");
        println!("reply: {text}");
        assert!(queue.snapshot().queued.is_empty());
        assert!(
            text.contains("CHARLIE") && !text.contains("BRAVO"),
            "{text}"
        );
        host.stop().await.ok();
    }

    /// 実 CLI が、turn を始めた発話の直前までファイルを戻す。途中に入った発話へは戻せない。
    #[tokio::test]
    #[ignore = "実 claude を起動する（haiku、2 turn）"]
    async fn real_cli_rewinds_files_to_the_message_that_started_the_turn() {
        use std::time::Duration;

        let [start, steer, next] = [(); 3].map(|()| uuid::Uuid::new_v4().to_string());
        let _state = crate::test_env::state_dir_async().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let (file, created) = (tmp.path().join("f.txt"), tmp.path().join("new.txt"));
        std::fs::write(&file, "before\n").unwrap();
        let mut host = ClaudeHost::spawn(ClaudeHostConfig {
            permission_mode: Some("bypassPermissions".to_string()),
            cwd: tmp.path().to_string_lossy().to_string(),
            repo: "vp-test".to_string(),
            lane: "spike".to_string(),
            lane_label: "spike".to_string(),
            session_key: 1,
            resume_session_id: None,
            settings: crate::conversation::claude_settings::ClaudeSettings {
                model: Some("haiku".to_string()),
                ..Default::default()
            },
            claude_cli_path: None,
        })
        .expect("spawn host");
        let queue = host.send_queue().expect("--replay-user-messages 対応");
        let mut events = host.subscribe();
        let send = |id: &str, text: &'static str| {
            let id = id.to_string();
            let host = &host;
            async move {
                let origin = SubmitOrigin::Human {
                    client_id: Some(&id),
                    typed: None,
                };
                host.submit_with_images(text, &[], origin).await.unwrap();
            }
        };
        let handle = host.config_handle();
        let session = tokio::time::timeout(Duration::from_secs(150), async {
            send(
                &start,
                "Do these in order: 1) Read f.txt. 2) Use the Edit tool to replace before with after \
                 in f.txt. 3) Use the Write tool to create new.txt containing hi. \
                 4) Run bash `sleep 5` in the foreground. 5) Reply DONE.",
            )
            .await;
            loop {
                if let ConversationEvent::ToolCall { name, .. } = events.recv().await.unwrap()
                    && name == "Bash"
                {
                    break;
                }
            }
            send(&steer, "Also say BRAVO.").await;
            let mut turns = 0;
            loop {
                if let ConversationEvent::TurnCompleted { session_id, .. } =
                    events.recv().await.unwrap()
                {
                    turns += 1;
                    if turns == 2 {
                        break session_id;
                    }
                    send(&next, "Reply only: hi").await;
                }
            }
        })
        .await
        .expect("turn が終わらない");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "after\n");

        let steered = handle.rewind_files(&steer, true).await.unwrap();
        assert!(
            !steered.can_rewind && steered.error.is_some(),
            "{steered:?}"
        );
        let unchanged = handle.rewind_files(&next, true).await.unwrap();
        assert_eq!(unchanged.files_changed, Some(vec![]));

        let preview = handle.rewind_files(&start, true).await.unwrap();
        println!("preview: {preview:?}");
        assert_eq!(preview.files_changed.as_ref().map(Vec::len), Some(2));
        assert_eq!((preview.insertions, preview.deletions), (1, 2));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "after\n",
            "下見は変えない"
        );

        let done = handle.rewind_files(&start, false).await.unwrap();
        println!("rewound: {done:?}");
        assert!(done.can_rewind);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before\n");
        assert!(!created.exists(), "新しく作られたファイルは消える");
        assert!(!host.is_finished(), "engine は動いたまま");

        // live と replay のどちらから見ても、戻せる発話は同じ。
        assert_eq!(queue.snapshot().turn_starts, [start.clone(), next.clone()]);
        let replayed: Vec<String> = crate::conversation::transcript::replay_events(&session)
            .into_iter()
            .filter_map(|e| e.checkpoint)
            .collect();
        assert_eq!(replayed, [start, next]);
        host.stop().await.ok();
    }

    #[tokio::test]
    #[ignore = "requires claude CLI + subscription"]
    async fn conversation_host_question_roundtrip() {
        use std::time::Duration;

        let tmp = tempfile::tempdir().expect("tempdir");
        let host = ClaudeHost::spawn(ClaudeHostConfig {
            permission_mode: None,
            cwd: tmp.path().to_string_lossy().to_string(),
            repo: "vp-test".to_string(),
            lane: "spike-q".to_string(),
            lane_label: "spike-q".to_string(),
            session_key: 1,
            resume_session_id: None,
            settings: crate::conversation::claude_settings::ClaudeSettings {
                model: Some("haiku".to_string()),
                effort: None,
                ..Default::default()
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

    #[cfg(unix)]
    #[tokio::test]
    async fn control_requests_correlate_out_of_order_rollback_on_effort_error_and_wake_on_eof() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let tmp = tempfile::tempdir().expect("tempdir");
        let log_path = tmp.path().join("ctrl.jsonl");
        let script = tmp.path().join("fake-claude-ctrl");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
case "$*" in
  *--input-format*) ;;
  *) exit 1 ;;
esac
hold_rid=""
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{log}'
  rid=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"models":[{{"value":"default","displayName":"Default","supportsEffort":true,"supportedEffortLevels":["low","high"]}},{{"value":"opus","displayName":"Opus","supportsEffort":true,"supportedEffortLevels":["low","high"]}},{{"value":"sonnet","displayName":"Sonnet","supportsEffort":true,"supportedEffortLevels":["low","high"]}}]}}}}}}\n' "$rid"
      ;;
    *'"model":"hold-first"'*)
      hold_rid="$rid"
      ;;
    *'"model":"fast-second"'*)
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"model":"fast-second"}}}}}}\n' "$rid"
      if [ -n "$hold_rid" ]; then
        printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"model":"hold-first"}}}}}}\n' "$hold_rid"
        hold_rid=""
      fi
      ;;
    *'"model":"drop-eof"'*)
      exit 0
      ;;
    *'"subtype":"set_model"'*)
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"model":"ok"}}}}}}\n' "$rid"
      ;;
    *'"effortLevel":"high"'*)
      printf '{{"type":"control_response","response":{{"subtype":"error","request_id":"%s","error":"effort rejected by engine"}}}}\n' "$rid"
      ;;
    *'"subtype":"apply_flag_settings"'*)
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$rid"
      ;;
  esac
done
"#,
                log = log_path.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let host = ClaudeHost::spawn(ClaudeHostConfig {
            cwd: tmp.path().to_string_lossy().to_string(),
            repo: "vp-test".to_string(),
            lane: "ctrl".to_string(),
            lane_label: "ctrl".to_string(),
            session_key: 1,
            resume_session_id: None,
            settings: Default::default(),
            permission_mode: None,
            claude_cli_path: Some(script.to_string_lossy().to_string()),
        })
        .expect("spawn");
        let handle = host.config_handle();

        // 1. out-of-order response でも request_id ごとに対応する応答が返ること
        let h1 = handle.clone();
        let h2 = handle.clone();
        let (r1, r2) = tokio::join!(h1.set_model(Some("hold-first")), async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            h2.set_model(Some("fast-second")).await
        });
        assert_eq!(r1.expect("first")["model"], "hold-first");
        assert_eq!(r2.expect("second")["model"], "fast-second");

        // 2. apply_flag_settings が失敗した場合、直前に変えた set_model を元の model へ巻き戻すこと
        let current = ClaudeSettings {
            model: Some("opus".into()),
            effort: Some("low".into()),
            ..Default::default()
        };
        let desired = ClaudeSettings {
            model: Some("sonnet".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        let err = handle
            .apply_settings(&current, &desired)
            .await
            .expect_err("effort rejection fails apply_settings");
        assert!(err.contains("effort rejected by engine"), "{err}");
        let logged = std::fs::read_to_string(&log_path).unwrap();
        let set_models: Vec<&str> = logged
            .lines()
            .filter(|l| l.contains(r#""subtype":"set_model""#))
            .collect();
        assert!(
            set_models
                .last()
                .is_some_and(|l| l.contains(r#""model":"opus""#)),
            "set_effort 失敗後に元の opus へ set_model で巻き戻されている: {set_models:?}"
        );

        // 3. 待機中に stdout EOF になった場合、10 秒タイムアウトを待たず即座にエラー解放されること
        let start = tokio::time::Instant::now();
        let eof_err = handle
            .set_model(Some("drop-eof"))
            .await
            .expect_err("EOF wakes pending request");
        assert!(eof_err.contains("終了"), "{eof_err}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "タイムアウトまで待たず EOF で即座に返る"
        );
    }
}
