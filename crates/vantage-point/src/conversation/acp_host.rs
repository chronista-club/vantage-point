use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_chat_acp::{
    AcpClientHost, HostError, HostOptions, LaunchContext, LoadFallback, PermissionDecision,
    PromptAttachment, PromptImage,
};
use agent_client_protocol::v1::schema::{
    EnvVariable, McpServer, McpServerStdio, RequestPermissionRequest,
};
use tokio::sync::broadcast;

use super::acp_config::{AcpConfigOption, AcpConfigView};
use super::attachments::{LoadedFile, SubmitMedia};
use super::event::ConversationEvent;
use super::host::{ImageInput, InFlight};
use super::replay_source::{AttachFuture, ReplayAttach, ReplayPort, ReplayRequester, ReplaySource};
use crate::repo::session_title_watcher::TitleUpdateNotifier;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpEngine {
    Grok,
    OpenCode,
    Agy,
    Muse,
    Bokka,
}

impl AcpEngine {
    pub fn name(self) -> &'static str {
        match self {
            Self::Grok => "grok",
            Self::OpenCode => "opencode",
            Self::Agy => "agy",
            Self::Muse => "muse",
            Self::Bokka => "bokka",
        }
    }

    pub(crate) fn cli_path(self) -> String {
        match self {
            Self::Bokka => vp_binary(),
            Self::Muse => {
                let home = std::env::var("HOME").unwrap_or_default();
                crate::lane::session_store::resolve_cli(
                    "muse",
                    &[PathBuf::from(home).join(".local/bin/muse")],
                )
            }
            Self::Grok => {
                let home = std::env::var("HOME").unwrap_or_default();
                crate::lane::session_store::resolve_cli(
                    "grok",
                    &[PathBuf::from(home).join(".grok/bin/grok")],
                )
            }
            Self::OpenCode => crate::lane::session_store::resolve_cli(
                "opencode",
                &[PathBuf::from("/opt/homebrew/bin/opencode")],
            ),
            Self::Agy => {
                #[cfg(windows)]
                let known = std::env::var_os("LOCALAPPDATA")
                    .map(|dir| PathBuf::from(dir).join("agy/bin/agy.exe"));
                #[cfg(not(windows))]
                let known = Some(PathBuf::from("/opt/homebrew/bin/agy"));
                crate::lane::session_store::resolve_cli("agy", known.as_slice())
            }
        }
    }

    fn spawn_args(self) -> &'static [&'static str] {
        match self {
            Self::Grok => &["agent", "--always-approve", "stdio"],
            Self::OpenCode => &["acp"],
            Self::Agy => &["acp", "--dangerously-skip-permissions"],
            Self::Muse => &["acp", "--disable-sandbox", "--trust-workspace"],
            Self::Bokka => &["bokka", "acp"],
        }
    }
}

fn vp_binary() -> String {
    resolve_vp_binary_with(
        |k| std::env::var(k).ok(),
        std::env::current_exe().ok(),
        |p| p.is_file(),
    )
}

fn resolve_vp_binary_with<F, E>(env_get: F, current_exe: Option<PathBuf>, is_file: E) -> String
where
    F: Fn(&str) -> Option<String>,
    E: Fn(&std::path::Path) -> bool,
{
    let exe_name = if cfg!(windows) { "vp.exe" } else { "vp" };
    if let Some(raw) = env_get("VP_BINARY") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && is_file(std::path::Path::new(trimmed)) {
            return trimmed.to_string();
        }
    }
    if let Some(exe) = current_exe {
        if exe
            .file_name()
            .is_some_and(|n| n == std::ffi::OsStr::new(exe_name))
            && is_file(&exe)
            && let Some(s) = exe.to_str()
        {
            return s.to_string();
        }
        if let Some(sibling) = exe.parent().map(|d| d.join(exe_name))
            && is_file(&sibling)
            && let Some(s) = sibling.to_str()
        {
            return s.to_string();
        }
    }
    "vp".to_string()
}

#[derive(Debug, Clone)]
pub struct AcpHostConfig {
    pub engine: AcpEngine,
    pub cwd: String,
    pub repo: String,
    pub lane: String,
    pub lane_label: String,
    pub session_key: crate::lane::session_registry::SessionKey,
    pub session_id: Option<String>,
    // agy は session/load 後に設定値を保たないため、session 確定後に保存した意図を当て直す。
    pub config_intent: Vec<(String, String)>,
    /// cwd のほかに作業 root にする directory（`lane::config::additional_directories`）。agy だけが使う。
    pub additional_directories: Vec<PathBuf>,
}

impl AcpHostConfig {
    /// この session の身元。engine の process と、engine がつなぐ VP の MCP server の両方に渡す。
    fn identity_env(&self) -> Vec<(String, String)> {
        vec![
            ("VP_REPO".to_string(), self.repo.clone()),
            ("VP_LANE".to_string(), self.lane_label.clone()),
            ("VP_SESSION_KEY".to_string(), self.session_key.to_string()),
        ]
    }
}

/// agy の system prompt の末尾に足す、VP の session の身元（doc 88 §12）。
///
/// agy は `session/new` で受けた文を会話に保存し、分岐した会話にも引き継ぐ。`session/load` で渡した文は
/// それに足されるだけなので、分岐した会話や別の lane で開いた会話には、古い身元の文も並ぶ。
/// どれが今のものかを、起動ごとに必ず正しい環境変数で決められるようにしておく。
fn identity_prompt(config: &AcpHostConfig) -> String {
    format!(
        "<vantage_point_session>\n\
         You are running inside Vantage Point (VP): repo={repo}, lane={lane}, session_key={key}.\n\
         If this block appears more than once (forked or moved conversations), the environment variables \
         VP_REPO, VP_LANE and VP_SESSION_KEY are authoritative.\n\
         Other lanes reach you through VP wire messages: read them with the `wire_recv` tool, answer with \
         `wire_send` using `reply_to`, and call `wire_ack` only after handling a command.\n\
         </vantage_point_session>",
        repo = config.repo,
        lane = config.lane_label,
        key = config.session_key,
    )
}

/// この session の身元を持った VP の MCP server（stdio）。`VP_PROFILE` などほかの env は、agy の process から
/// 継承される（実測）。
fn vp_mcp_server(config: &AcpHostConfig) -> McpServer {
    let env = config
        .identity_env()
        .into_iter()
        .map(|(name, value)| EnvVariable::new(name, value))
        .collect();
    McpServer::Stdio(
        McpServerStdio::new("vantage-point", vp_binary())
            .args(vec!["mcp".to_string()])
            .env(env),
    )
}

/// agy の会話 `source` を、`config.cwd` を作業 directory とする新しい会話に分岐する。
///
/// 使い捨ての process で行う。生きている元の process に別の directory への分岐を頼むと、両方の会話の
/// 作業 root に相手の directory が残る（doc 88 §12）。
pub(crate) async fn fork_into(
    config: AcpHostConfig,
    source: String,
    message_id: Option<String>,
) -> Result<String, String> {
    agent_chat_acp::fork_session_at(
        launch_context(&config),
        &source,
        message_id.as_deref(),
        HostOptions::default().establish_timeout,
    )
    .await
    .map_err(|e| format!("{} の会話を分岐できません: {e}", config.engine.name()))
}

fn launch_context(config: &AcpHostConfig) -> LaunchContext {
    LaunchContext {
        program: PathBuf::from(config.engine.cli_path()),
        args: config
            .engine
            .spawn_args()
            .iter()
            .map(|arg| (*arg).to_string())
            .collect(),
        cwd: PathBuf::from(&config.cwd),
        env: config.identity_env(),
        env_remove: crate::spawn_env::inherited_agent_host_env_to_strip(),
    }
}

fn auto_allow(request: &RequestPermissionRequest) -> PermissionDecision {
    match agent_chat_acp::permission::allow(request) {
        PermissionDecision::Cancelled => request
            .options
            .first()
            .map_or(PermissionDecision::Cancelled, |option| {
                PermissionDecision::Select(option.option_id.to_string())
            }),
        selected => selected,
    }
}

/// agy が付けた題を session の自動タイトルに採用し、変わったら GUI に知らせる。
fn adopt_engine_title(config: &AcpHostConfig, notify: Option<TitleUpdateNotifier>, title: &str) {
    let saved = crate::lane::session_registry::set_engine_title_in(
        &crate::config::vp_state_dir(),
        &config.repo,
        &config.lane_label,
        config.engine.name(),
        config.session_key,
        title,
    );
    match saved {
        Ok(true) => {
            if let Some(notify) = notify {
                notify();
            }
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(
            "{} の会話の題の registry 記録失敗（repo={}, lane={}）: {e}",
            config.engine.name(),
            config.repo,
            config.lane
        ),
    }
}

fn host_options(config: &AcpHostConfig, title_notify: Option<TitleUpdateNotifier>) -> HostOptions {
    let engine = config.engine;
    // 題と `_meta.antigravity` を確かめたのは agy だけ（opencode も題を流すが、中身は未確認）。
    let on_session_title: agent_chat_acp::host::TitleCallback = if engine == AcpEngine::Agy {
        let config = config.clone();
        Arc::new(move |title| adopt_engine_title(&config, title_notify.clone(), title))
    } else {
        Arc::new(|_| {})
    };
    let on_session_meta: agent_chat_acp::host::SessionMetaCallback = if engine == AcpEngine::Agy {
        Arc::new(crate::usage::passive::observe_agy_session_meta)
    } else {
        Arc::new(|_| {})
    };
    let repo = config.repo.clone();
    let lane = config.lane.clone();
    // 身元の追記・追加の作業 root・MCP・応答の id は、受け取り方を実測した agy だけ。
    let is_agy = engine == AcpEngine::Agy;
    HostOptions {
        system_prompt_append: is_agy.then(|| identity_prompt(config)),
        additional_directories: if is_agy {
            config.additional_directories.clone()
        } else {
            Vec::new()
        },
        mcp_servers: if is_agy {
            vec![vp_mcp_server(config)]
        } else {
            Vec::new()
        },
        message_anchors: is_agy,
        resume: config.session_id.clone(),
        on_load_failed: LoadFallback::NewSession,
        config_intent: config.config_intent.clone(),
        permission: Arc::new(auto_allow),
        steer: matches!(engine, AcpEngine::Agy | AcpEngine::Grok),
        live_usage: true,
        on_session_title,
        on_session_meta,
        on_stderr: Arc::new(move |line| tracing::warn!("{} stderr: {line}", engine.name())),
        on_session: Arc::new(move |session_id| {
            let (lane_label, key) = crate::lane::session_registry::parse_session_label(&lane);
            crate::lane::session_registry::set_conversation(
                &repo,
                lane_label,
                engine.name(),
                key,
                Some(session_id),
            )
            .map(|_| ())
            .map_err(|e| {
                tracing::warn!(
                    "{} sessionId の registry 記録失敗（repo={repo}, lane={lane}）: {e}",
                    engine.name()
                );
                e.to_string()
            })
        }),
        ..HostOptions::default()
    }
}

pub struct AcpAgentHost {
    engine: AcpEngine,
    whom: String,
    host: Arc<AcpClientHost>,
    grok: Arc<super::grok_settings::GrokConfigState>,
    unverified_mode: Arc<Mutex<Option<String>>>,
    replay: ReplayRequester,
    port: Mutex<Option<ReplayPort>>,
    answered: tokio::sync::mpsc::UnboundedSender<String>,
}

impl AcpAgentHost {
    pub fn engine_name(&self) -> &'static str {
        self.engine.name()
    }

    pub fn spawn(config: AcpHostConfig) -> anyhow::Result<Self> {
        Self::spawn_with_title_notifier(config, None)
    }

    /// `title_notify` は、engine の題で session の表示名が変わった時に呼ぶ（GUI への再投影）。
    pub fn spawn_with_title_notifier(
        config: AcpHostConfig,
        title_notify: Option<TitleUpdateNotifier>,
    ) -> anyhow::Result<Self> {
        let engine = config.engine;
        let options = host_options(&config, title_notify);
        let host = AcpClientHost::spawn(launch_context(&config), options)
            .map_err(|e| spawn_error(engine, e))?;
        tracing::info!(
            "AcpAgentHost spawn（常駐 {} ACP、repo={}, lane={}, resume={}）",
            engine.name(),
            config.repo,
            config.lane,
            config.session_id.as_deref().unwrap_or("new"),
        );
        Ok(Self::wrap(&config, host))
    }

    #[cfg(test)]
    pub(crate) fn spawn_with<C: agent_chat_acp::Connector>(
        config: AcpHostConfig,
        connector: C,
    ) -> anyhow::Result<Self> {
        Self::spawn_with_connector(config, connector, None)
    }

    #[cfg(test)]
    fn spawn_with_connector<C: agent_chat_acp::Connector>(
        config: AcpHostConfig,
        connector: C,
        title_notify: Option<TitleUpdateNotifier>,
    ) -> anyhow::Result<Self> {
        let engine = config.engine;
        let options = host_options(&config, title_notify);
        let host = AcpClientHost::spawn_with(connector, PathBuf::from(&config.cwd), options)
            .map_err(|e| spawn_error(engine, e))?;
        Ok(Self::wrap(&config, host))
    }

    fn wrap(config: &AcpHostConfig, host: AcpClientHost) -> Self {
        let engine = config.engine;
        let host = Arc::new(host);
        let (replay, requests) = ReplayRequester::channel();
        let (answered, answered_rx) = tokio::sync::mpsc::unbounded_channel();
        let whom = format!("repo={}, lane={}", config.repo, config.lane);
        tokio::spawn(watch_exit(engine, whom.clone(), host.subscribe()));
        let grok = Arc::default();
        let unverified_mode = Arc::new(Mutex::new(
            config
                .config_intent
                .iter()
                .find(|(id, _)| id == "mode")
                .map(|(_, mode)| mode.clone()),
        ));
        let handle = AcpConfigHandle {
            engine,
            host: Arc::clone(&host),
            grok: Arc::clone(&grok),
            unverified_mode: Arc::clone(&unverified_mode),
        };
        Self {
            engine,
            whom,
            replay,
            port: Mutex::new(Some(ReplayPort {
                source: Arc::new(AcpReplaySource(handle)),
                requests,
                answered: Some(answered_rx),
            })),
            answered,
            host,
            grok,
            unverified_mode,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ConversationEvent> {
        self.host.subscribe()
    }

    pub fn exited(&self) -> bool {
        self.host.is_finished()
    }

    pub fn take_replay_port(&self) -> Option<ReplayPort> {
        self.port
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// turn の最中か、受け取ってまだ送っていない発話があるか。
    pub fn is_busy(&self) -> bool {
        self.host.is_busy()
    }

    pub fn request_replay(&self) -> bool {
        self.replay.request()
    }

    pub fn config_view(&self) -> Option<AcpConfigView> {
        self.host.config_view().map(|v| {
            let mut view = AcpConfigView::from(v);
            if self.engine == AcpEngine::Grok {
                let feedback = self.grok.feedback.lock().unwrap();
                view.notice = feedback.notice.clone();
                if feedback.error.is_some() {
                    view.error.clone_from(&feedback.error);
                }
                drop(feedback);
                if view.options.iter().any(|o| {
                    o.id == "reasoning_effort"
                        && !o.choices.iter().any(|c| c.value == o.current_value)
                }) {
                    let handle = self.config_handle();
                    tokio::spawn(async move {
                        let _ = handle.normalize_grok().await;
                    });
                }
            }
            view
        })
    }

    // pool の lock を離してから応答を待てるよう、設定用 handle を持ち出す。
    pub fn config_handle(&self) -> AcpConfigHandle {
        AcpConfigHandle {
            engine: self.engine,
            host: Arc::clone(&self.host),
            grok: Arc::clone(&self.grok),
            unverified_mode: Arc::clone(&self.unverified_mode),
        }
    }

    pub fn session_init(&self) -> Option<ConversationEvent> {
        self.host.session_init()
    }

    pub fn in_flight(&self) -> InFlight {
        InFlight::default()
    }

    pub fn commit_seq(&self) -> u64 {
        0
    }

    pub fn pid(&self) -> Option<u32> {
        self.host.pid()
    }

    pub async fn submit(&self, prompt: &str) -> anyhow::Result<()> {
        self.submit_with_images(prompt, &[]).await
    }

    pub async fn submit_with_images(
        &self,
        prompt: &str,
        images: &[ImageInput],
    ) -> anyhow::Result<()> {
        let images: Vec<PromptImage> = images
            .iter()
            .map(|image| PromptImage {
                media_type: image.media_type.clone(),
                data: image.data_base64.clone(),
            })
            .collect();
        self.host.submit(prompt, &images).map_err(|e| {
            anyhow::anyhow!(
                "{} へ送れません（engine 再起動で復旧）: {e}",
                self.engine.name()
            )
        })
    }

    /// ファイルを添えて送る。先に [`AcpConfigHandle::check_media`] を待つこと（起動の途中は断られる）。
    pub fn submit_with_files(
        &self,
        prompt: &str,
        images: &[ImageInput],
        files: &[LoadedFile],
    ) -> anyhow::Result<()> {
        let images = images.iter().map(|image| PromptAttachment {
            uri: "attachment:///image".to_string(),
            media_type: image.media_type.clone(),
            data: image.data_base64.clone(),
        });
        let files = files.iter().map(|file| PromptAttachment {
            uri: file.uri.clone(),
            media_type: file.media_type.clone(),
            data: file.data_base64.clone(),
        });
        self.host
            .submit_with_attachments(prompt, images.chain(files).collect())
            .map_err(|e| anyhow::anyhow!("{} へ送れません: {e}", self.engine.name()))
    }

    pub async fn interrupt(&self) -> anyhow::Result<()> {
        self.host
            .interrupt()
            .map_err(|e| anyhow::anyhow!("{} を中断できません: {e}", self.engine.name()))
    }

    pub async fn restart(&self) -> Result<(), String> {
        self.host.restart().await.map_err(|e| e.to_string())?;
        self.replay.request();
        Ok(())
    }

    pub async fn respond_permission(
        &self,
        request_id: &str,
        decision: super::host::PermissionDecision,
    ) -> anyhow::Result<()> {
        let (answers, cancel) = match decision {
            super::host::PermissionDecision::Allow { answers } => (answers, false),
            super::host::PermissionDecision::Deny { .. } => (None, true),
        };
        self.host
            .respond_permission(request_id, answers, cancel)
            .await
            .map_err(|e| anyhow::anyhow!("{} の質問に答えられません: {e}", self.engine.name()))?;
        let _ = self.answered.send(request_id.to_string());
        Ok(())
    }

    pub fn stop(&mut self) {
        self.host.stop();
        tracing::info!("AcpAgentHost stop（{}、{}）", self.engine.name(), self.whom);
    }
}

fn spawn_error(engine: AcpEngine, error: HostError) -> anyhow::Error {
    let detail = match error {
        HostError::Spawn(detail) => detail,
        other => other.to_string(),
    };
    anyhow::anyhow!("{} を起動できません: {detail}", engine.name())
}

async fn watch_exit(
    engine: AcpEngine,
    whom: String,
    mut events: broadcast::Receiver<ConversationEvent>,
) {
    loop {
        match events.recv().await {
            Ok(ConversationEvent::EngineExited { message }) => {
                tracing::warn!("{} が終了しました（{whom}）: {message}", engine.name());
                return;
            }
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

struct AcpReplaySource(AcpConfigHandle);

impl ReplaySource for AcpReplaySource {
    fn attach(&self) -> AttachFuture {
        let handle = self.0.clone();
        Box::pin(async move {
            let (history, rx) = handle.host.attach().await.map_err(|e| e.to_string())?;
            let _ = handle.normalize_grok().await;
            // 控えは会話の中身だけなので、ゲージの最新値を末尾に足す（`ReplayEnd` の直前に届く）。
            // 控えと購読を取った後に読む: その間に進んだ分は `rx` にもあり、最後は同じ値になる。
            let mut events = history.events;
            events.extend(handle.host.context_usage());
            Ok(ReplayAttach {
                events,
                in_flight: history.in_flight,
                truncated: history.truncated,
                rx,
            })
        })
    }

    fn session_init(&self) -> Option<ConversationEvent> {
        self.0.host.session_init()
    }

    fn is_busy(&self) -> bool {
        self.0.host.is_busy()
    }
}

// pool の lock を保持したまま engine の応答を待たないよう、handle を持ち出す。
#[derive(Clone)]
pub struct AcpConfigHandle {
    engine: AcpEngine,
    host: Arc<AcpClientHost>,
    grok: Arc<super::grok_settings::GrokConfigState>,
    /// 起動時に頼んだ権限 mode。効いたと確かめるまで残る。
    unverified_mode: Arc<Mutex<Option<String>>>,
}

/// 共有 host の上限（会話の確定 30 秒を load と new で 2 回、設定の当て直し 15 秒）を待ち切れる長さ。
const MODE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

impl AcpConfigHandle {
    /// 頼んだ権限 mode が、まだ効いていない（確かめられていない）か。
    pub(crate) fn unverified_mode(&self) -> Option<String> {
        self.unverified_mode.lock().unwrap().clone()
    }

    /// 起動時に頼んだ権限 mode が効いているかを、最初の発話の前に確かめる。
    ///
    /// 共有 host は当て直しに失敗しても発話を流すので、ここで止めないと engine の既定の権限で動く。
    /// 一度効けば、その後 engine や利用者が mode を変えるのは妨げない。
    pub(crate) async fn check_mode(&self) -> Result<(), String> {
        let Some(mode) = self.unverified_mode() else {
            return Ok(());
        };
        // `SessionInit` は、設定の当て直しが終わってから控えられる。
        let settled = tokio::time::timeout(MODE_CHECK_TIMEOUT, async {
            while self.host.session_init().is_none() && !self.host.is_finished() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        if self.host.is_finished() {
            // 続く送信が失敗し、呼び手がいつもの経路で engine を作り直す。
            return Ok(());
        }
        let applied = settled.is_ok()
            && self.options().is_some_and(|options| {
                options
                    .iter()
                    .any(|o| o.id == "mode" && o.current_value == mode)
            });
        if applied || self.unverified_mode().is_none() {
            *self.unverified_mode.lock().unwrap() = None;
            return Ok(());
        }
        Err(format!(
            "{} に Mode「{mode}」を適用できないため、送信を止めました。下の Mode を選び直すと送れます",
            self.engine.name()
        ))
    }

    pub(crate) fn options(&self) -> Option<Vec<AcpConfigOption>> {
        self.host
            .config_view()
            .map(|v| v.options.into_iter().map(Into::into).collect())
    }

    pub(crate) async fn normalize_grok(&self) -> Result<(), String> {
        if self.engine != AcpEngine::Grok {
            return Ok(());
        }
        self.grok.normalize(self).await
    }

    pub(crate) async fn apply_grok(
        &self,
        desired: &super::grok_settings::GrokSettings,
    ) -> Result<(), String> {
        if self.engine != AcpEngine::Grok {
            return Err("grok 以外の host には適用できません".into());
        }
        self.grok.apply(self, desired).await
    }

    /// 動いている engine が、ファイルつきの発話の添付をすべて受け付けるか（会話の確定まで待つ）。
    /// [`AcpAgentHost::submit_with_files`] は画像も能力で断るので、ここでも一緒に見る。
    ///
    /// engine が起動できなかった時は Ok: 続く送信が失敗し、呼び手がいつもの経路で engine を作り直す。
    pub(crate) async fn check_media(&self, media: SubmitMedia<'_>) -> Result<(), String> {
        let Ok(capabilities) = self.host.prompt_capabilities().await else {
            return Ok(());
        };
        let images = media.images.iter().map(|image| &image.media_type);
        let files = media.files.iter().map(|file| &file.media_type);
        match images.chain(files).find(|m| !capabilities.supports(m)) {
            None => Ok(()),
            Some(media_type) => Err(format!(
                "動いている {} は {media_type} の添付に対応していません（CLI を更新してください）",
                self.engine.name(),
            )),
        }
    }

    /// 今の会話を、同じ作業 directory の新しい会話に分岐して、その id を返す。
    pub(crate) async fn fork(&self, message_id: Option<&str>) -> Result<String, String> {
        self.host.fork_session(message_id).await.map_err(|e| {
            let reason = match e {
                HostError::Busy => "応答の途中です。終わってから分岐してください".to_string(),
                other => other.to_string(),
            };
            format!("{} の会話を分岐できません: {reason}", self.engine.name())
        })
    }

    /// 最後の turn の、最後の応答の id。その turn に本文の応答が無ければ None。会話の確定まで待つ。
    pub(crate) async fn latest_reply_id(&self) -> Result<Option<String>, String> {
        let history = self.host.history().await.map_err(|e| e.to_string())?;
        Ok(history
            .events
            .into_iter()
            .rev()
            .take_while(|e| !matches!(e, ConversationEvent::UserMessage { .. }))
            .find_map(|e| match e {
                ConversationEvent::MessageAnchor { message_id } => Some(message_id),
                _ => None,
            }))
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.host.is_busy()
    }

    pub async fn set(&self, config_id: &str, value: &str) -> Result<Vec<AcpConfigOption>, String> {
        self.host
            .set_config(config_id, value)
            .await
            .map(|options| {
                let options: Vec<AcpConfigOption> = options.into_iter().map(Into::into).collect();
                if config_id == "mode" {
                    let mut unverified = self.unverified_mode.lock().unwrap();
                    let applied = options
                        .iter()
                        .any(|o| o.id == "mode" && o.current_value == value);
                    // 成功と返っても切り替わっていないことがある。止めている間は、選び直した値で待つ。
                    if applied {
                        *unverified = None;
                    } else if unverified.is_some() {
                        *unverified = Some(value.to_string());
                    }
                }
                options
            })
            .map_err(|e| format!("{}: {e}", self.engine.name()))
    }
}

#[cfg(test)]
pub(crate) mod testing;

#[cfg(test)]
mod tests {
    use super::*;

    fn config(engine: AcpEngine) -> AcpHostConfig {
        AcpHostConfig {
            engine,
            cwd: "/tmp/vp-acp".into(),
            repo: "vptest-acp".into(),
            lane: "lead#2".into(),
            lane_label: "lead".into(),
            session_key: 2,
            session_id: Some("sess-1".into()),
            config_intent: vec![("model".into(), "gemini-3.8-flash".into())],
            additional_directories: Vec::new(),
        }
    }

    #[test]
    fn acp_engine_spawn_args_and_name_are_engine_specific() {
        assert_eq!(
            AcpEngine::Grok.spawn_args(),
            &["agent", "--always-approve", "stdio"],
            "grok は agent サブコマンド + 二段防御 flag"
        );
        assert_eq!(
            AcpEngine::OpenCode.spawn_args(),
            &["acp"],
            "opencode は acp サブコマンドのみ（flag なし — doc 43 §3）"
        );
        assert_eq!(
            AcpEngine::Agy.spawn_args(),
            &["acp", "--dangerously-skip-permissions"],
            "agy は acp サブコマンド + 二段防御 flag（doc 88 §2）"
        );
        assert_eq!(
            AcpEngine::Grok.name(),
            super::super::EngineKind::Grok.agent_name()
        );
        assert_eq!(
            AcpEngine::OpenCode.name(),
            super::super::EngineKind::OpenCode.agent_name()
        );
        assert_eq!(
            AcpEngine::Agy.name(),
            super::super::EngineKind::Agy.agent_name()
        );
    }

    #[test]
    fn launch_context_carries_engine_args_cwd_and_identity_env() {
        let launch = launch_context(&config(AcpEngine::Agy));
        assert_eq!(launch.args, ["acp", "--dangerously-skip-permissions"]);
        assert_eq!(launch.cwd, PathBuf::from("/tmp/vp-acp"));
        assert_eq!(
            launch.env,
            [
                ("VP_REPO".to_string(), "vptest-acp".to_string()),
                ("VP_LANE".to_string(), "lead".to_string()),
                ("VP_SESSION_KEY".to_string(), "2".to_string()),
            ]
        );
    }

    #[test]
    fn host_options_resume_fall_back_to_new_session_and_carry_intent() {
        let options = host_options(&config(AcpEngine::Agy), None);
        assert_eq!(options.resume.as_deref(), Some("sess-1"));
        assert_eq!(options.on_load_failed, LoadFallback::NewSession);
        assert_eq!(
            options.config_intent,
            [("model".to_string(), "gemini-3.8-flash".to_string())]
        );
    }

    #[tokio::test]
    async fn an_unapplied_mode_blocks_prompts_until_the_user_picks_one() {
        let _state = crate::test_env::state_dir_async().await;
        let mode = |current: &str| {
            serde_json::json!({"id": "mode", "name": "Mode", "type": "select",
                "currentValue": current, "options": [
                    {"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"}]})
        };
        let start = |script: Script| {
            let (agent, connector) = FakeAgent::new(script);
            let mut cfg = fake_config(AcpEngine::Agy, "vptest-agy-mode", None);
            cfg.config_intent = vec![("mode".into(), "plan".into())];
            let host = AcpAgentHost::spawn_with(cfg, connector).unwrap();
            (agent, host)
        };

        let (_agent, host) = start(Script {
            config: vec![mode("default")],
            ..Script::default()
        });
        host.config_handle().check_mode().await.expect("効いた");

        for script in [
            Script {
                config: vec![mode("default")],
                reject_config: Some("mode".into()),
                ..Script::default()
            },
            Script {
                config: vec![mode("default")],
                ignore_config: true,
                ..Script::default()
            },
            Script::default(),
        ] {
            let (_agent, host) = start(script);
            let err = host.config_handle().check_mode().await.unwrap_err();
            assert!(err.contains("plan"), "{err}");
        }

        let (_agent, host) = start(Script {
            config: vec![mode("default")],
            ignore_config: true,
            ..Script::default()
        });
        host.config_handle().set("mode", "plan").await.unwrap();
        host.config_handle()
            .check_mode()
            .await
            .expect_err("成功と返っても、現在値が変わっていなければ止めたまま");
        let handle = host.config_handle();
        handle.check_mode().await.unwrap_err();
        handle.set("mode", "default").await.unwrap();
        handle.check_mode().await.expect("選び直した値で送れる");
    }

    /// agy の new / load に、身元の追記・追加の作業 root・VP の MCP が載る。
    #[tokio::test]
    async fn agy_session_carries_identity_directories_and_vp_mcp() {
        let _state = crate::test_env::state_dir_async().await;
        for (method, resume) in [("session/new", None), ("session/load", Some("sess-1"))] {
            let (agent, connector) = FakeAgent::new(Script {
                agy: true,
                ..Script::default()
            });
            let mut cfg = fake_config(AcpEngine::Agy, "vptest-agy-context", resume);
            cfg.session_key = 3;
            cfg.additional_directories = vec![PathBuf::from("/other/repo")];
            let host = AcpAgentHost::spawn_with(cfg, connector).unwrap();
            let port = host.take_replay_port().unwrap();
            port.source.attach().await.unwrap();

            let sent = &agent.params_of(method)[0];
            let append = sent["_meta"]["antigravity"]["systemPrompt"]["append"]
                .as_str()
                .expect("追記は文字列");
            assert!(
                append.contains("repo=vptest-agy-context, lane=lead, session_key=3"),
                "{append}"
            );
            assert!(
                append.contains("VP_REPO, VP_LANE and VP_SESSION_KEY are authoritative"),
                "分岐した会話には古い身元も並ぶ: {append}"
            );
            assert_eq!(
                sent["additionalDirectories"],
                serde_json::json!(["/other/repo"])
            );
            let mcp = &sent["mcpServers"][0];
            assert_eq!(mcp["name"], "vantage-point");
            assert_eq!(mcp["args"], serde_json::json!(["mcp"]));
            let env = mcp["env"].as_array().expect("env は name / value の配列");
            for (name, value) in [
                ("VP_REPO", "vptest-agy-context"),
                ("VP_LANE", "lead"),
                ("VP_SESSION_KEY", "3"),
            ] {
                assert!(
                    env.contains(&serde_json::json!({"name": name, "value": value})),
                    "{name}: {env:?}"
                );
            }
        }
    }

    /// 受け取り方を確かめていない engine には、何も足さない。
    #[test]
    fn session_context_is_only_for_agy() {
        for engine in [
            AcpEngine::Grok,
            AcpEngine::OpenCode,
            AcpEngine::Muse,
            AcpEngine::Bokka,
        ] {
            let mut cfg = config(engine);
            cfg.additional_directories = vec![PathBuf::from("/other")];
            let options = host_options(&cfg, None);
            assert_eq!(options.system_prompt_append, None, "{engine:?}");
            assert!(options.additional_directories.is_empty(), "{engine:?}");
            assert!(options.mcp_servers.is_empty(), "{engine:?}");
            assert!(!options.message_anchors, "{engine:?}");
        }
    }

    fn permission_request(options: serde_json::Value) -> RequestPermissionRequest {
        serde_json::from_value(serde_json::json!({
            "sessionId": "s",
            "toolCall": {"toolCallId": "t1"},
            "options": options,
        }))
        .expect("permission の要求")
    }

    #[test]
    fn permission_policy_allows_and_falls_back_to_the_first_option() {
        let policy = host_options(&config(AcpEngine::OpenCode), None).permission;
        assert_eq!(
            policy(&permission_request(serde_json::json!([
                {"optionId": "rej", "name": "No", "kind": "reject_once"},
                {"optionId": "yes", "name": "Yes", "kind": "allow_once"},
            ]))),
            PermissionDecision::Select("yes".into())
        );
        assert_eq!(
            policy(&permission_request(serde_json::json!([
                {"optionId": "first", "name": "No", "kind": "reject_once"},
            ]))),
            PermissionDecision::Select("first".into())
        );
        assert_eq!(
            policy(&permission_request(serde_json::json!([]))),
            PermissionDecision::Cancelled
        );
    }

    use super::testing::{FakeAgent, Script, agent_text, user_text};

    fn fake_config(engine: AcpEngine, repo: &str, resume: Option<&str>) -> AcpHostConfig {
        AcpHostConfig {
            engine,
            cwd: "/tmp/vp-acp".into(),
            repo: repo.into(),
            lane: "lead".into(),
            lane_label: "lead".into(),
            session_key: 1,
            session_id: resume.map(str::to_string),
            config_intent: Vec::new(),
            additional_directories: Vec::new(),
        }
    }

    fn red_image_256() -> ImageInput {
        use base64::Engine as _;
        let image = image::RgbImage::from_pixel(256, 256, image::Rgb([255, 0, 0]));
        let mut png = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("PNG");
        ImageInput {
            media_type: "image/png".into(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(png.into_inner()),
        }
    }

    #[test]
    fn bokka_launch_contract() {
        assert_eq!(AcpEngine::Bokka.name(), "bokka");
        let launch = launch_context(&config(AcpEngine::Bokka));
        assert_eq!(launch.args, ["bokka", "acp"]);
        assert!(!host_options(&config(AcpEngine::Bokka), None).steer);

        let exe_name = if cfg!(windows) { "vp.exe" } else { "vp" };
        let env_bin = if cfg!(windows) {
            r"C:\custom\vp.exe"
        } else {
            "/custom/bin/vp"
        };
        let self_vp = PathBuf::from(if cfg!(windows) {
            r"C:\app\vp.exe"
        } else {
            "/opt/vp/vp"
        });
        let test_bin = PathBuf::from(if cfg!(windows) {
            r"C:\target\deps\vantage_point-abc.exe"
        } else {
            "/target/deps/vantage_point-abc"
        });
        let sibling_vp = test_bin.parent().unwrap().join(exe_name);

        // 1. VP_BINARY を最優先
        assert_eq!(
            resolve_vp_binary_with(
                |k| (k == "VP_BINARY").then(|| env_bin.to_string()),
                Some(self_vp.clone()),
                |p| p == std::path::Path::new(env_bin) || p == self_vp.as_path(),
            ),
            env_bin
        );
        // 2. current_exe が vp 自身なら採用
        assert_eq!(
            resolve_vp_binary_with(|_| None, Some(self_vp.clone()), |p| p == self_vp.as_path()),
            self_vp.to_str().unwrap()
        );
        // 3. test binary 自身は誤採用せず、隣の vp があれば採用
        assert_eq!(
            resolve_vp_binary_with(
                |_| None,
                Some(test_bin.clone()),
                |p| p == test_bin.as_path() || p == sibling_vp.as_path(),
            ),
            sibling_vp.to_str().unwrap()
        );
        // 4. test binary しか無ければ "vp" へフォールバック（test binary 自身は返さない）
        assert_eq!(
            resolve_vp_binary_with(
                |_| None,
                Some(test_bin.clone()),
                |p| p == test_bin.as_path(),
            ),
            "vp"
        );
    }

    #[test]
    fn muse_launch_contract() {
        assert_eq!(AcpEngine::Muse.name(), "muse");
        assert_eq!(
            launch_context(&config(AcpEngine::Muse)).args,
            ["acp", "--disable-sandbox", "--trust-workspace"]
        );
    }

    #[tokio::test]
    async fn muse_acp_new_load_intent_images_and_replay() {
        use crate::conversation::muse_settings::MuseSettings;
        let _state = crate::test_env::state_dir_async().await;
        let intent = MuseSettings {
            model: Some("muse-spark-1.3".into()),
            mode: Some("allowAll".into()),
        };
        for resume in [None, Some("01a21c8b-8008-7091-aa5d-2dafd79b8b0b")] {
            let (agent, connector) = FakeAgent::new(Script {
                config: serde_json::from_value(serde_json::json!([
                    {"id":"model","name":"Model","type":"select","currentValue":"muse-wonder-1.0",
                     "options":[{"value":"muse-wonder-1.0","name":"muse-wonder-1.0"},{"value":"muse-spark-1.3","name":"muse-spark-1.3"}]},
                    {"id":"mode","name":"Mode","type":"select","currentValue":"onRequest",
                     "options":[{"value":"onRequest","name":"onRequest"},{"value":"allowAll","name":"allowAll"}]}
                ]))
                .unwrap(),
                replay: vec![user_text("earlier prompt"), agent_text("earlier answer")],
                ..Script::default()
            });
            let mut cfg = fake_config(AcpEngine::Muse, "vptest-muse-acp", resume);
            cfg.config_intent = intent.config_pairs();
            let adapter = AcpAgentHost::spawn_with(cfg, connector).unwrap();
            let mut host = super::super::ChatHost::Muse(adapter);
            let replay = host
                .take_replay_port()
                .unwrap()
                .source
                .attach()
                .await
                .unwrap();
            if resume.is_some() {
                assert!(replay.events.iter().any(|event| matches!(event,
                    ConversationEvent::UserMessage { text } if text == "earlier prompt")));
            }
            let view = host.acp_config().expect("roster config");
            assert_eq!(
                view.options
                    .iter()
                    .map(|o| (o.id.as_str(), o.current_value.as_str()))
                    .collect::<Vec<_>>(),
                [("model", "muse-spark-1.3"), ("mode", "allowAll")]
            );
            let image = red_image_256();
            host.submit_with_images("Describe.", std::slice::from_ref(&image))
                .await
                .unwrap();
            agent.wait_for("session/prompt").await;
            {
                let log = agent.log.lock().unwrap();
                let configs: Vec<_> = log
                    .iter()
                    .filter(|(m, _)| m == "session/set_config_option")
                    .map(|(_, p)| {
                        (
                            p["configId"].as_str().unwrap(),
                            p["value"].as_str().unwrap(),
                        )
                    })
                    .collect();
                assert_eq!(configs, [("model", "muse-spark-1.3"), ("mode", "allowAll")]);
                assert_eq!(
                    log[1].0,
                    if resume.is_some() {
                        "session/load"
                    } else {
                        "session/new"
                    }
                );
                let prompt = &log.iter().find(|(m, _)| m == "session/prompt").unwrap().1["prompt"];
                assert_eq!(
                    *prompt,
                    serde_json::json!([
                        {"type":"text","text":"Describe."},
                        {"type":"image","mimeType":"image/png","data":image.data_base64}
                    ])
                );
            }
            let registry = crate::lane::session_registry::load("vptest-muse-acp", "lead", "muse");
            assert_eq!(
                registry.sessions[0].conversation.as_deref(),
                Some(resume.unwrap_or("new-1"))
            );
            host.stop();
        }
    }

    #[tokio::test]
    async fn grok_chat_host_sends_image_content_block() {
        let _state = crate::test_env::state_dir_async().await;
        let (agent, connector) = FakeAgent::new(Script::default());
        let adapter = AcpAgentHost::spawn_with(
            fake_config(AcpEngine::Grok, "vptest-grok-image", None),
            connector,
        )
        .expect("起動");
        let mut host = super::super::ChatHost::Grok(adapter);
        let image = red_image_256();
        host.submit_with_images("Describe the image.", std::slice::from_ref(&image))
            .await
            .expect("送信");
        agent.wait_for("session/prompt").await;
        let prompt = agent
            .log
            .lock()
            .unwrap()
            .iter()
            .find(|(method, _)| method == "session/prompt")
            .expect("prompt")
            .1["prompt"]
            .clone();
        host.stop();
        assert_eq!(
            prompt,
            serde_json::json!([
                {"type": "text", "text": "Describe the image."},
                {"type": "image", "mimeType": "image/png", "data": image.data_base64}
            ]),
            "Grok へ text と image の両方を渡す"
        );
    }

    #[test]
    fn steer_is_enabled_only_for_engines_that_accept_it() {
        for (engine, steer) in [
            (AcpEngine::Agy, true),
            (AcpEngine::Grok, true),
            (AcpEngine::OpenCode, false),
            (AcpEngine::Muse, false),
        ] {
            assert_eq!(
                host_options(&config(engine), None).steer,
                steer,
                "{engine:?}"
            );
        }
    }

    #[tokio::test]
    async fn agy_title_and_usage_reach_the_registry_and_the_replay() {
        use crate::lane::session_registry::{self as registry, TitleOrigin};
        let _state = crate::test_env::state_dir_async().await;
        let (title, usage) = (
            serde_json::json!({"sessionUpdate": "session_info_update", "title": "engine の題"}),
            serde_json::json!({"sessionUpdate": "usage_update", "used": 9786, "size": 1_048_576}),
        );
        let snapshot = ConversationEvent::ContextUsage {
            context_tokens: 9786,
            context_window: 1_048_576,
            turn_usage: None,
        };
        for (engine, adopted) in [(AcpEngine::Agy, true), (AcpEngine::OpenCode, false)] {
            let repo = format!("vptest-title-{}", engine.name());
            let (agent, connector) = FakeAgent::new(Script {
                replay: vec![
                    user_text("q"),
                    agent_text("a"),
                    title.clone(),
                    usage.clone(),
                ],
                ..Script::default()
            });
            let notified = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = Arc::clone(&notified);
            let mut host = AcpAgentHost::spawn_with_connector(
                fake_config(engine, &repo, Some("29fa9ed4-cd23-429f-9a63-a5d490b0d9b3")),
                connector,
                Some(Arc::new(move || {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })),
            )
            .expect("起動");
            let attached = host
                .take_replay_port()
                .expect("履歴の口")
                .source
                .attach()
                .await
                .expect("履歴");
            assert_eq!(attached.events.last(), Some(&snapshot), "{engine:?}");
            assert_eq!(attached.events.len(), 3, "再生に使用量は 1 件だけ");

            let entry = registry::load(&repo, "lead", engine.name())
                .sessions
                .remove(0);
            let expected = adopted.then(|| "engine の題".to_string());
            assert_eq!(entry.title, expected, "{engine:?}");
            assert_eq!(
                entry.effective_title_origin(),
                adopted.then_some(TitleOrigin::Auto)
            );
            assert_eq!(
                notified.load(std::sync::atomic::Ordering::SeqCst),
                usize::from(adopted)
            );

            // turn の終わりを待たずに届く（全 engine で有効）。
            let mut rx = attached.rx;
            host.submit("続き").await.expect("送信");
            agent.wait_for("session/prompt").await;
            agent.update(serde_json::json!({"sessionUpdate": "usage_update", "used": 9999, "size": 1_048_576}));
            loop {
                let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                    .await
                    .expect("turn の途中の使用量")
                    .expect("recv");
                if matches!(
                    event,
                    ConversationEvent::ContextUsage {
                        context_tokens: 9999,
                        ..
                    }
                ) {
                    break;
                }
            }
            host.stop();
        }
    }

    #[test]
    fn only_agy_session_meta_reaches_the_usage_meter() {
        use crate::usage::{model::UsageEngine, passive, service::UsageService};
        // 受け口は process に 1 つ。test で入れるのはここだけ（本番は daemon の起動時）。
        let service = Arc::new(UsageService::inert());
        passive::install(&service);
        let plan = || {
            let snapshot = service.subscribe().borrow().clone();
            snapshot
                .engine(UsageEngine::Agy)
                .and_then(|u| u.plan.clone())
        };
        let meta = serde_json::json!({"antigravity": {"tier": {"id": "g1-ultra-tier", "name": "Google AI Ultra"}}});
        (host_options(&config(AcpEngine::OpenCode), None).on_session_meta)(&meta);
        assert_eq!(plan(), None);
        (host_options(&config(AcpEngine::Agy), None).on_session_meta)(&meta);
        assert_eq!(plan().as_deref(), Some("Google AI Ultra"));
    }

    async fn events_until_turn_end(
        rx: &mut broadcast::Receiver<ConversationEvent>,
        within: std::time::Duration,
    ) -> (Vec<ConversationEvent>, bool) {
        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + within;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Err(_) => return (out, false),
                Ok(Ok(event)) => {
                    let done = matches!(event, ConversationEvent::TurnCompleted { .. });
                    out.push(event);
                    if done {
                        return (out, true);
                    }
                }
                Ok(Err(e)) => panic!("recv: {e}"),
            }
        }
    }

    #[tokio::test]
    async fn steer_engines_send_mid_turn_prompt_and_close_the_turn_once() {
        let _state = crate::test_env::state_dir_async().await;
        let short = std::time::Duration::from_millis(200);
        for engine in [AcpEngine::Agy, AcpEngine::Grok] {
            let (agent, connector) = FakeAgent::new(Script::default());
            let mut host =
                AcpAgentHost::spawn_with(fake_config(engine, "vptest-acp-steer", None), connector)
                    .expect("起動");
            let mut rx = host.subscribe();
            host.submit("first").await.expect("送信");
            agent.wait_for("session/prompt").await;
            agent.update(agent_text("1"));
            host.submit("second").await.expect("送信");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while agent
                .methods()
                .iter()
                .filter(|m| *m == "session/prompt")
                .count()
                < 2
            {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{engine:?}: 2 本目の session/prompt が turn の最中に届かない"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            agent.end_turn();
            let (events, closed) = events_until_turn_end(&mut rx, short).await;
            assert!(!closed, "{engine:?}: 1 本目の応答で閉じた: {events:?}");
            agent.update(agent_text("2"));
            agent.end_turn();
            let (events, closed) =
                events_until_turn_end(&mut rx, std::time::Duration::from_secs(5)).await;
            assert!(closed, "{engine:?}: 2 本目の応答で閉じない: {events:?}");
            let (events, closed) = events_until_turn_end(&mut rx, short).await;
            assert!(!closed, "{engine:?}: turn の終わりが 2 回出た: {events:?}");
            host.stop();
        }

        let (agent, connector) = FakeAgent::new(Script::default());
        let mut host = AcpAgentHost::spawn_with(
            fake_config(AcpEngine::OpenCode, "vptest-acp-steer", None),
            connector,
        )
        .expect("起動");
        let mut rx = host.subscribe();
        host.submit("first").await.expect("送信");
        agent.wait_for("session/prompt").await;
        host.submit("second").await.expect("送信");
        tokio::time::sleep(short).await;
        assert_eq!(
            agent
                .methods()
                .iter()
                .filter(|m| *m == "session/prompt")
                .count(),
            1,
            "opencode は turn の終わりまで待つ"
        );
        agent.end_turn();
        let (_, closed) = events_until_turn_end(&mut rx, std::time::Duration::from_secs(5)).await;
        assert!(closed);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while agent
            .methods()
            .iter()
            .filter(|m| *m == "session/prompt")
            .count()
            < 2
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "turn の終わりの後に 2 本目が送られない"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        host.stop();
    }

    #[tokio::test]
    async fn elicitation_reaches_question_and_answer_returns_to_engine() {
        use super::super::host::PermissionDecision as Decision;
        let _state = crate::test_env::state_dir_async().await;
        for (engine, deny) in [(AcpEngine::Agy, false), (AcpEngine::Grok, true)] {
            let (agent, connector) = FakeAgent::new(Script::default());
            let adapter = AcpAgentHost::spawn_with(
                fake_config(engine, &format!("vptest-elicit-{}", engine.name()), None),
                connector,
            )
            .expect("起動");
            let mut events = adapter.subscribe();
            let mut host = match engine {
                AcpEngine::Agy => super::super::ChatHost::Agy(adapter),
                _ => super::super::ChatHost::Grok(adapter),
            };
            host.submit("ask").await.expect("送信");
            agent.wait_for("session/prompt").await;
            agent.elicit(serde_json::json!({
                "mode": "form",
                "message": "Choose",
                "requestedSchema": {"type": "object", "properties": {
                    "color": {"type": "string", "enum": ["red", "blue"]}
                }}
            }));
            let (request_id, question) =
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        if let ConversationEvent::Question {
                            request_id,
                            questions,
                        } = events.recv().await.expect("event")
                        {
                            return (request_id, questions[0].question.clone());
                        }
                    }
                })
                .await
                .expect("Question が出る");

            let decision = if deny {
                Decision::Deny {
                    message: "やめる".into(),
                }
            } else {
                Decision::Allow {
                    answers: Some(serde_json::json!({ question: "blue" })),
                }
            };
            host.respond_permission(&request_id, decision)
                .await
                .expect("回答を返せる");
            agent.wait_for("elicitation/response").await;
            let response = agent
                .log
                .lock()
                .unwrap()
                .iter()
                .find(|(method, _)| method == "elicitation/response")
                .expect("応答")
                .1["result"]
                .clone();
            if deny {
                assert_eq!(response["action"], "cancel", "Deny は cancel: {response}");
                assert!(response.get("content").is_none());
            } else {
                assert_eq!(response["action"], "accept", "Allow は accept: {response}");
                assert_eq!(response["content"], serde_json::json!({"color": "blue"}));
            }

            agent.end_turn();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !matches!(
                    events.recv().await.expect("event"),
                    ConversationEvent::TurnCompleted { .. }
                ) {}
            })
            .await
            .expect("turn が完了する");
            assert!(
                host.respond_permission(&request_id, Decision::Allow { answers: None })
                    .await
                    .is_err(),
                "使用済みの request_id は Err"
            );
            host.stop();
        }
    }

    #[tokio::test]
    async fn agy_other_pair_is_one_question_and_write_in_returns_to_other_key() {
        use super::super::host::PermissionDecision as Decision;
        let _state = crate::test_env::state_dir_async().await;
        for (answer, expected) in [
            ("Blue", serde_json::json!({"q1": "2"})),
            ("Green", serde_json::json!({"q1_other": "Green"})),
            ("1", serde_json::json!({"q1_other": "1"})),
        ] {
            let (agent, connector) = FakeAgent::new(Script::default());
            let adapter = AcpAgentHost::spawn_with(
                fake_config(AcpEngine::Agy, "vptest-elicit-other-pair", None),
                connector,
            )
            .expect("起動");
            let mut events = adapter.subscribe();
            let mut host = super::super::ChatHost::Agy(adapter);
            host.submit("ask").await.expect("送信");
            agent.wait_for("session/prompt").await;
            agent.elicit(serde_json::json!({
                "mode": "form",
                "message": "The agent has a question.",
                "requestedSchema": {"type": "object", "properties": {
                    "q1": {"type": "string", "title": "Red or Blue?", "oneOf": [
                        {"const": "1", "title": "Red"},
                        {"const": "2", "title": "Blue"}
                    ]},
                    "q1_other": {"type": "string", "title": "Other",
                        "description": "Optional free-form answer to: Red or Blue?"}
                }}
            }));
            let (request_id, questions) =
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        if let ConversationEvent::Question {
                            request_id,
                            questions,
                        } = events.recv().await.expect("event")
                        {
                            return (request_id, questions);
                        }
                    }
                })
                .await
                .expect("Question が出る");
            assert_eq!(questions.len(), 1, "q1_other は別の質問にしない");
            assert_eq!(questions[0].question, "Red or Blue?");
            let question = questions[0].question.clone();

            host.respond_permission(
                &request_id,
                Decision::Allow {
                    answers: Some(serde_json::json!({ question: answer })),
                },
            )
            .await
            .expect("回答を返せる");
            agent.wait_for("elicitation/response").await;
            let response = agent
                .log
                .lock()
                .unwrap()
                .iter()
                .find(|(method, _)| method == "elicitation/response")
                .expect("応答")
                .1["result"]
                .clone();
            assert_eq!(response["action"], "accept", "{response}");
            assert_eq!(response["content"], expected, "回答 {answer}");
            host.stop();
        }
    }

    #[tokio::test]
    async fn muse_chat_host_sends_image_content_block() {
        let _state = crate::test_env::state_dir_async().await;
        let (agent, connector) = FakeAgent::new(Script::default());
        let adapter = AcpAgentHost::spawn_with(
            fake_config(AcpEngine::Muse, "vptest-muse-image", None),
            connector,
        )
        .expect("起動");
        let mut host = super::super::ChatHost::Muse(adapter);
        let image = red_image_256();
        host.submit_with_images("Describe the image.", std::slice::from_ref(&image))
            .await
            .expect("送信");
        agent.wait_for("session/prompt").await;
        let prompt = agent
            .log
            .lock()
            .unwrap()
            .iter()
            .find(|(method, _)| method == "session/prompt")
            .expect("prompt")
            .1["prompt"]
            .clone();
        host.stop();
        assert_eq!(
            prompt,
            serde_json::json!([
                {"type": "text", "text": "Describe the image."},
                {"type": "image", "mimeType": "image/png", "data": image.data_base64}
            ]),
            "Muse へ text と image の両方を渡す"
        );
    }

    fn opencode_like_config() -> Vec<serde_json::Value> {
        serde_json::from_value(serde_json::json!([
            {"id": "model", "name": "Model", "type": "select",
             "currentValue": "lmstudio/qwen/qwen2.5-coder-14b",
             "options": [{"value": "lmstudio/qwen/qwen2.5-coder-14b", "name": "Qwen"}]},
            {"id": "effort", "name": "Effort", "type": "select", "currentValue": "default",
             "options": [{"value": "low", "name": "low"}, {"value": "default", "name": "default"}]},
            {"id": "mode", "name": "Mode", "type": "select", "currentValue": "build",
             "options": [{"value": "build", "name": "build"}, {"value": "plan", "name": "plan"}]}
        ]))
        .unwrap()
    }

    #[tokio::test]
    async fn load_replay_reaches_the_replay_port_with_registry_config_and_pid() {
        let _state = crate::test_env::state_dir_async().await;
        let (agent, connector) = FakeAgent::new(Script {
            replay: vec![user_text("前の発話"), agent_text("前の答え")],
            config: opencode_like_config(),
            ..Script::default()
        });
        let host = AcpAgentHost::spawn_with(
            fake_config(
                AcpEngine::OpenCode,
                "vptest-acp-load",
                Some("ses_e097a9a7affeaFoxUCE8kUecOO"),
            ),
            connector,
        )
        .expect("起動");

        let port = host.take_replay_port().expect("履歴の口");
        assert!(host.take_replay_port().is_none(), "口は 1 度だけ取り出せる");
        let attached = port.source.attach().await.expect("attach");
        assert_eq!(
            attached.events,
            [
                ConversationEvent::UserMessage {
                    text: "前の発話".into()
                },
                ConversationEvent::MessageChunk {
                    text: "前の答え".into()
                },
            ]
        );
        assert!(!attached.in_flight && !attached.truncated);
        assert_eq!(agent.methods(), ["initialize", "session/load"]);

        let view = host.config_view().expect("設定面");
        assert_eq!(
            view.options
                .iter()
                .map(|o| (o.id.as_str(), o.current_value.as_str()))
                .collect::<Vec<_>>(),
            [
                ("model", "lmstudio/qwen/qwen2.5-coder-14b"),
                ("effort", "default"),
                ("mode", "build")
            ]
        );
        assert_eq!(host.pid(), Some(4242));

        let registry = crate::lane::session_registry::load("vptest-acp-load", "lead", "opencode");
        assert_eq!(
            registry.sessions[0].conversation.as_deref(),
            Some("ses_e097a9a7affeaFoxUCE8kUecOO")
        );
    }

    #[tokio::test]
    async fn failed_load_falls_back_to_a_new_session_and_overwrites_the_registry() {
        let _state = crate::test_env::state_dir_async().await;
        let (agent, connector) = FakeAgent::new(Script {
            load_error: true,
            ..Script::default()
        });
        let host = AcpAgentHost::spawn_with(
            fake_config(AcpEngine::Grok, "vptest-acp-fallback", Some("gone")),
            connector,
        )
        .expect("起動");
        let mut events = host.subscribe();

        let attached = host
            .take_replay_port()
            .expect("履歴の口")
            .source
            .attach()
            .await
            .expect("新規の会話で確定する");
        assert!(attached.events.is_empty());
        assert_eq!(
            agent.methods(),
            ["initialize", "session/load", "session/new"]
        );
        let registry = crate::lane::session_registry::load("vptest-acp-fallback", "lead", "grok");
        assert_eq!(registry.sessions[0].conversation.as_deref(), Some("new-1"));
        let notice = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("Notice")
            .expect("broadcast");
        assert!(
            matches!(notice, ConversationEvent::Notice { .. }),
            "{notice:?}"
        );
    }

    #[tokio::test]
    async fn exited_is_raised_when_the_engine_goes_away() {
        let _state = crate::test_env::state_dir_async().await;
        let (agent, connector) = FakeAgent::new(Script::default());
        let host = AcpAgentHost::spawn_with(
            fake_config(AcpEngine::Grok, "vptest-acp-exit", None),
            connector,
        )
        .expect("起動");
        let port = host.take_replay_port().expect("履歴の口");
        port.source.attach().await.expect("会話は確定する");
        assert!(!host.exited());

        agent.close();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !host.exited() {
            assert!(tokio::time::Instant::now() < deadline, "exited が立たない");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            port.source.attach().await.is_err(),
            "終了した host は履歴を渡せない"
        );
    }

    #[tokio::test]
    async fn config_handle_switches_an_axis_and_returns_the_wire_view() {
        let _state = crate::test_env::state_dir_async().await;
        let (_agent, connector) = FakeAgent::new(Script {
            config: opencode_like_config(),
            ..Script::default()
        });
        let host = AcpAgentHost::spawn_with(
            fake_config(AcpEngine::OpenCode, "vptest-acp-config", None),
            connector,
        )
        .expect("起動");
        let options = host
            .config_handle()
            .set("mode", "plan")
            .await
            .expect("切替");
        let mode = options.iter().find(|o| o.id == "mode").expect("mode の軸");
        assert_eq!(mode.current_value, "plan");
        assert_eq!(
            host.config_view()
                .expect("設定面")
                .options
                .iter()
                .find(|o| o.id == "mode")
                .map(|o| o.current_value.clone())
                .as_deref(),
            Some("plan")
        );
    }

    fn e2e_intent(var: &str) -> Vec<(String, String)> {
        std::env::var(var)
            .ok()
            .filter(|model| !model.is_empty())
            .map(|model| vec![("model".to_string(), model)])
            .unwrap_or_default()
    }

    async fn e2e_new_send_respawn_history(
        engine: AcpEngine,
        intent: Vec<(String, String)>,
        with_tool: bool,
    ) {
        let _state = crate::test_env::state_dir_async().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = format!("vptest-acp-e2e-{}", engine.name());
        let config = |resume: Option<String>| AcpHostConfig {
            engine,
            cwd: tmp.path().to_string_lossy().into_owned(),
            repo: repo.clone(),
            lane: "lead".into(),
            lane_label: "lead".into(),
            session_key: 1,
            session_id: resume,
            config_intent: intent.clone(),
            additional_directories: Vec::new(),
        };

        let mut host = AcpAgentHost::spawn(config(None)).expect("spawn");
        let mut rx = host.subscribe();
        let prompt = if with_tool {
            "Create a file named hello.txt containing the text hi in the current directory \
             using your file tool, then reply with exactly: pong-acp"
        } else {
            "Reply with exactly: pong-acp. Nothing else."
        };
        host.submit(prompt).await.expect("submit");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
        let mut answer = String::new();
        loop {
            let event = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("180 秒以内に turn が終わる")
                .expect("recv");
            match event {
                ConversationEvent::MessageChunk { text } => answer.push_str(&text),
                ConversationEvent::TurnCompleted { .. } => break,
                ConversationEvent::Error { message } => panic!("engine error: {message}"),
                ConversationEvent::EngineExited { message } => panic!("engine exited: {message}"),
                _ => {}
            }
        }
        assert!(answer.contains("pong-acp"), "answer: {answer}");
        let pid = host.pid();
        assert!(pid.is_some(), "engine の pid が読める");
        let axes: Vec<String> = host
            .config_view()
            .map(|view| view.options.into_iter().map(|o| o.id).collect())
            .unwrap_or_default();
        let session_id = crate::lane::session_registry::load(&repo, "lead", engine.name()).sessions
            [0]
        .conversation
        .clone()
        .expect("会話 id が registry に記録される（registry-native）");
        host.stop();
        drop(host);
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        let mut host = AcpAgentHost::spawn(config(Some(session_id.clone()))).expect("respawn");
        let attached = host
            .take_replay_port()
            .expect("履歴の口")
            .source
            .attach()
            .await
            .expect("attach");
        let mut kinds = std::collections::BTreeMap::<&str, usize>::new();
        let (mut said, mut answered) = (String::new(), String::new());
        for event in &attached.events {
            let kind = match event {
                ConversationEvent::UserMessage { text } => {
                    said.push_str(text);
                    "UserMessage"
                }
                ConversationEvent::MessageChunk { text } => {
                    answered.push_str(text);
                    "MessageChunk"
                }
                ConversationEvent::ThoughtChunk { .. } => "ThoughtChunk",
                ConversationEvent::ToolCall { .. } => "ToolCall",
                ConversationEvent::ToolCallUpdate { .. } => "ToolCallUpdate",
                _ => "other",
            };
            *kinds.entry(kind).or_default() += 1;
        }
        println!(
            "E2E {}: pid {pid:?} → {:?} / 設定面の軸 {axes:?} / 立て直しの後の控え {kinds:?} / in_flight={} truncated={}",
            engine.name(),
            host.pid(),
            attached.in_flight,
            attached.truncated
        );
        assert!(said.contains("pong-acp"), "発話が履歴に戻る: {said}");
        assert!(
            answered.contains("pong-acp"),
            "答えが履歴に戻る: {answered}"
        );
        assert!(!attached.in_flight);
        if with_tool {
            assert!(
                tmp.path().join("hello.txt").exists(),
                "tool が file を作った"
            );
            let calls = kinds.get("ToolCall").copied().unwrap_or(0);
            let updates = kinds.get("ToolCallUpdate").copied().unwrap_or(0);
            assert!(calls >= 1, "tool の呼び出しが履歴に戻る: {kinds:?}");
            assert_eq!(calls, updates, "呼び出しと結果が対で戻る: {kinds:?}");
        }
        assert_eq!(
            crate::lane::session_registry::load(&repo, "lead", engine.name()).sessions[0]
                .conversation
                .as_deref(),
            Some(session_id.as_str()),
            "load に成功した時は会話 id が変わらない"
        );
        host.stop();
    }

    #[tokio::test]
    #[ignore = "実機 agy CLI + auth が必要（ローカル E2E 専用）"]
    async fn e2e_real_agy_prompt_right_after_respawn_is_in_history() {
        let _state = crate::test_env::state_dir_async().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let intent = e2e_intent("VP_AGY_E2E_MODEL");
        let config = |resume: Option<String>| AcpHostConfig {
            engine: AcpEngine::Agy,
            cwd: tmp.path().to_string_lossy().into_owned(),
            repo: "vptest-acp-e2e-early".into(),
            lane: "lead".into(),
            lane_label: "lead".into(),
            session_key: 1,
            session_id: resume,
            config_intent: intent.clone(),
            additional_directories: Vec::new(),
        };
        async fn until_turn_end(rx: &mut broadcast::Receiver<ConversationEvent>) -> String {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
            let mut answer = String::new();
            loop {
                match tokio::time::timeout_at(deadline, rx.recv())
                    .await
                    .expect("180 秒以内に turn が終わる")
                    .expect("recv")
                {
                    ConversationEvent::MessageChunk { text } => answer.push_str(&text),
                    ConversationEvent::TurnCompleted { .. } => return answer,
                    ConversationEvent::Error { message } => panic!("engine error: {message}"),
                    ConversationEvent::EngineExited { message } => {
                        panic!("engine exited: {message}")
                    }
                    _ => {}
                }
            }
        }

        let mut host = AcpAgentHost::spawn(config(None)).expect("spawn");
        let mut rx = host.subscribe();
        host.submit("Reply with exactly: pong-one. Nothing else.")
            .await
            .expect("submit");
        assert!(until_turn_end(&mut rx).await.contains("pong-one"));
        let session_id = crate::lane::session_registry::load("vptest-acp-e2e-early", "lead", "agy")
            .sessions[0]
            .conversation
            .clone()
            .expect("会話 id");
        host.stop();
        drop(host);
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        let mut host = AcpAgentHost::spawn(config(Some(session_id))).expect("respawn");
        let mut rx = host.subscribe();
        host.submit("Reply with exactly: pong-two. Nothing else.")
            .await
            .expect("submit");
        let attached = host
            .take_replay_port()
            .expect("履歴の口")
            .source
            .attach()
            .await
            .expect("attach");
        let users: Vec<&str> = attached
            .events
            .iter()
            .filter_map(|event| match event {
                ConversationEvent::UserMessage { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        println!(
            "E2E agy（開いた直後に送る）: 控えの発話 {} 件 / 末尾は発話か {} / in_flight={} / 設定の意図 {intent:?}",
            users.len(),
            matches!(
                attached.events.last(),
                Some(ConversationEvent::UserMessage { .. })
            ),
            attached.in_flight
        );
        assert_eq!(users.len(), 2, "前の発話と、今送った発話: {users:?}");
        assert!(users[0].contains("pong-one") && users[1].contains("pong-two"));
        assert!(
            matches!(
                attached.events.last(),
                Some(ConversationEvent::UserMessage { text }) if text.contains("pong-two")
            ),
            "今送った発話が控えの末尾にある"
        );
        assert!(attached.in_flight, "これから turn が走る");
        assert!(until_turn_end(&mut rx).await.contains("pong-two"));
        host.stop();
    }

    #[tokio::test]
    #[ignore = "実機 agy CLI + auth が必要（ローカル E2E 専用）"]
    async fn e2e_real_agy_new_send_respawn_history() {
        e2e_new_send_respawn_history(AcpEngine::Agy, e2e_intent("VP_AGY_E2E_MODEL"), false).await;
    }

    #[tokio::test]
    #[ignore = "実機 agy CLI + auth が必要（ローカル E2E 専用）"]
    async fn e2e_real_agy_tool_turn_history() {
        e2e_new_send_respawn_history(AcpEngine::Agy, e2e_intent("VP_AGY_E2E_MODEL"), true).await;
    }

    #[tokio::test]
    #[ignore = "実機 grok CLI + auth が必要（ローカル E2E 専用）"]
    async fn e2e_real_grok_new_send_respawn_history() {
        e2e_new_send_respawn_history(AcpEngine::Grok, Vec::new(), false).await;
    }

    #[tokio::test]
    #[ignore = "実機 grok CLI + auth が必要（ローカル E2E 専用）"]
    async fn e2e_real_grok_tool_turn_history() {
        e2e_new_send_respawn_history(AcpEngine::Grok, Vec::new(), true).await;
    }

    #[tokio::test]
    #[ignore = "実機 grok CLI + auth + model の使用枠が必要（ローカル E2E 専用）"]
    async fn e2e_real_grok_image_prompt() {
        let _state = crate::test_env::state_dir_async().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = "vptest-grok-image-e2e";
        let adapter = AcpAgentHost::spawn(AcpHostConfig {
            engine: AcpEngine::Grok,
            cwd: tmp.path().to_string_lossy().into_owned(),
            repo: repo.into(),
            lane: "lead".into(),
            lane_label: "lead".into(),
            session_key: 1,
            session_id: None,
            config_intent: e2e_intent("VP_GROK_E2E_MODEL"),
            additional_directories: Vec::new(),
        })
        .expect("spawn");
        let mut rx = adapter.subscribe();
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            adapter
                .take_replay_port()
                .expect("履歴の口")
                .source
                .attach(),
        )
        .await
        .expect("60 秒以内に会話が確定する")
        .expect("attach");
        let model = adapter
            .config_view()
            .expect("設定面")
            .options
            .into_iter()
            .find(|option| option.id == "model")
            .expect("model")
            .current_value;
        let session = crate::lane::session_registry::load(repo, "lead", "grok").sessions[0]
            .conversation
            .clone()
            .expect("試験用の会話 id");
        println!(
            "Grok image E2E: model={model}, session={session}, cwd={:?}, image=256x256 PNG, turns=1",
            tmp.path()
        );
        let mut host = super::super::ChatHost::Grok(adapter);
        host.submit_with_images(
            "What is the dominant color in this image? Reply with only one English word. Do not use tools.",
            &[red_image_256()],
        )
        .await
        .expect("submit");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
        let mut answer = String::new();
        loop {
            let event = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("180 秒以内に turn が終わる")
                .expect("recv");
            match event {
                ConversationEvent::MessageChunk { text } => answer.push_str(&text),
                ConversationEvent::TurnCompleted { .. } => break,
                ConversationEvent::Error { message } => panic!("engine error: {message}"),
                ConversationEvent::EngineExited { message } => panic!("engine exited: {message}"),
                _ => {}
            }
        }
        host.stop();
        assert_eq!(
            answer.trim().trim_end_matches('.').to_ascii_lowercase(),
            "red",
            "画像の色を読めた: {answer}"
        );
    }

    #[tokio::test]
    #[ignore = "実機 opencode CLI + 接続先が必要（ローカル E2E 専用）"]
    async fn e2e_real_opencode_new_send_respawn_history() {
        let intent = e2e_intent("VP_OPENCODE_E2E_MODEL");
        e2e_new_send_respawn_history(AcpEngine::OpenCode, intent, false).await;
    }

    #[tokio::test]
    #[ignore = "実機 opencode CLI + 接続先が必要（ローカル E2E 専用）"]
    async fn e2e_real_opencode_tool_turn_history() {
        let intent = e2e_intent("VP_OPENCODE_E2E_MODEL");
        e2e_new_send_respawn_history(AcpEngine::OpenCode, intent, true).await;
    }
}
