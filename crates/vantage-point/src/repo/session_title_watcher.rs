//! ローカル SLM / Embedding を使ったセッションタイトルの裏監視・自動命名・フェーズ追従更新。
//!
//! - 既定は完全ローカル: 推論の接続先は loopback（`127.0.0.1` / `localhost` / `::1`）のみ許可し、
//!   プロキシと HTTP リダイレクトも無効化する。会話が外へ出るのは、`bokka.kdl` で命名の頭脳に
//!   クラウドを選んだ時だけ（[`brain`]）。
//! - Manual 保護: `TitleOrigin::Manual`（および `title_origin: None` の旧 JSON タイトル）は
//!   推論前チェックと `session_registry::set_auto_title_in` のロック内再確認の二重防壁で保護する。

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::conversation::{ClaudeConfigHandle, ConversationEvent};
use crate::lane::session_registry::{self, SessionKey, TitleOrigin};

mod brain;

pub(crate) const DEFAULT_INFER_BASE_URL: &str = "http://127.0.0.1:1234";
/// 自動タイトルの表示幅上限（ASCII = 1、非 ASCII = 2。日本語のみ 22 文字相当、英単語混じりでも途中で切れにくくする）。
pub(crate) const MAX_AUTO_TITLE_DISPLAY_WIDTH: usize = 44;

pub(crate) const MODELS_TIMEOUT: Duration = Duration::from_millis(1500);
pub(crate) const EMBEDDINGS_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const CHAT_COMPLETIONS_TIMEOUT: Duration = Duration::from_secs(8);

const MAX_WINDOW_TURNS: usize = 4;
const MAX_USER_TURN_CHARS: usize = 300;
const MAX_ASSISTANT_TURN_CHARS: usize = 400;
const MAX_PENDING_ASSISTANT_CHARS: usize = 1600;
const MAX_PENDING_USER_ITEMS: usize = 4;

const SYSTEM_PROMPT: &str = "\
開発セッションの会話内容から、現在の作業対象と作業内容がひと目で分かる\
簡潔な日本語の体言止めタイトルを1行だけ出力してください。\
説明文・前置き・引用符・句点・ラベル・思考過程は出力しないでください。\n";

/// 1 回目が英語だけだった時の補強指示（日本語必須ガード）。
const JAPANESE_REINFORCEMENT: &str = "\
重要: 出力は必ず日本語（ひらがな・カタカナ・漢字を含む）にしてください。\
英語だけのタイトルは不可です。固有名詞やコード名は英字のままでも構いませんが、\
「〜の設計」「〜修正」のように日本語の語を必ず含めてください。";

/// セッションタイトルが自動更新されたときに UI 投影（`LanesProjectionChanged`）を通知するコールバック。
pub type TitleUpdateNotifier = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone)]
pub(crate) struct WatcherConfig {
    pub enabled: bool,
    /// 明示の推論先。`follow_resident` が true の時は既定値（使われない）。
    pub base_url: String,
    /// `VP_BOKKA_INFER_URL` が無い時は、歩荷くんの常駐（同じプロセス / 状態ファイル）を per call で追う。
    pub follow_resident: bool,
    pub chat_model_override: Option<String>,
    pub embed_model_override: Option<String>,
}

impl WatcherConfig {
    pub(crate) fn from_env() -> Self {
        let enabled = std::env::var("VP_BOKKA_AUTO_TITLE")
            .ok()
            .map(|v| !is_disabled_flag(&v))
            .unwrap_or(true);
        let explicit = std::env::var(vp_bokka::resident::ENV_INFER_URL)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let follow_resident = explicit.is_none();
        let base_url = explicit.unwrap_or_else(|| DEFAULT_INFER_BASE_URL.to_string());
        let chat_model_override = std::env::var("VP_BOKKA_CHAT_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let embed_model_override = std::env::var("VP_BOKKA_EMBED_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            enabled,
            base_url,
            follow_resident,
            chat_model_override,
            embed_model_override,
        }
    }
}

fn is_disabled_flag(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

/// 文字列にひらがな・カタカナ・漢字が含まれるか（日本語必須ガード）。
pub(crate) fn contains_japanese(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(c,
            '\u{3040}'..='\u{309F}'   // ひらがな
            | '\u{30A0}'..='\u{30FF}' // カタカナ
            | '\u{31F0}'..='\u{31FF}' // カタカナ拡張
            | '\u{FF66}'..='\u{FF9F}' // 半角カタカナ
            | '\u{3400}'..='\u{4DBF}' // CJK 拡張 A
            | '\u{4E00}'..='\u{9FFF}' // CJK 統合漢字
            | '\u{F900}'..='\u{FAFF}' // CJK 互換漢字
        )
    })
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct WatcherPolicy {
    pub min_turns_between_updates: usize,
    pub min_elapsed_secs_between_updates: u64,
    pub embed_similarity_threshold: f32,
    pub bigram_jaccard_threshold: f32,
}

impl Default for WatcherPolicy {
    fn default() -> Self {
        Self {
            min_turns_between_updates: 3,
            min_elapsed_secs_between_updates: 180,
            embed_similarity_threshold: 0.78,
            bigram_jaccard_threshold: 0.25,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SessionTitleTarget {
    pub state_dir: PathBuf,
    pub repo: String,
    pub lane: String,
    pub default_agent: String,
    pub session: SessionKey,
    pub cwd: Option<PathBuf>,
}

/// 接続先 URL が loopback（`127.0.0.1` / `localhost` / `::1`）のみを指すことを検証する。
/// 外部ホスト・非 HTTP(S)・userinfo 付き URL はすべて拒否して `None` を返す（正本は `vp_bokka::resident`）。
pub(crate) fn validate_loopback_base_url(raw: &str) -> Option<url::Url> {
    vp_bokka::resident::validate_loopback_url(raw)
}

/// `/v1/models` の一覧からチャットモデルを選択する（PLaMo-3 chat / instruct 第一、Qwen / Gemma 次点、
/// 翻訳専用モデルは除外。正本は `vp_bokka::resident::chat_model_rank`）。
pub(crate) fn select_chat_model(models: &[String]) -> Option<String> {
    vp_bokka::resident::select_chat_model(models)
}

/// `/v1/models` の一覧から embedding モデルを選択する（PLaMo embedding 第一）。
pub(crate) fn select_embed_model(models: &[String]) -> Option<String> {
    vp_bokka::resident::select_embed_model(models)
}

#[async_trait::async_trait]
pub(crate) trait LocalTitleInfer: Send + Sync {
    /// `strict_japanese` は日本語必須の補強指示を付けた再試行（日本語必須ガードの 2 回目）。
    async fn generate_title(
        &self,
        prompt_context: &str,
        current_title: Option<&str>,
        strict_japanese: bool,
    ) -> Option<String>;
    /// `generate_title` の理由付き版。失敗時は chain ログに出せる 1 行の理由を返す。
    /// 既定実装は理由を持たない実装（テスト用 fake 等）向けの汎用文言。
    async fn generate_title_diag(
        &self,
        prompt_context: &str,
        current_title: Option<&str>,
        strict_japanese: bool,
    ) -> Result<String, String> {
        self.generate_title(prompt_context, current_title, strict_japanese)
            .await
            .ok_or_else(|| "推論先から使えるタイトルが返りませんでした".to_string())
    }
    async fn embed_text(&self, text: &str) -> Option<Vec<f32>>;
    /// 次の命名に使う頭脳。クラウドは失敗を再送せず、航跡にも送信先を出す。
    fn brain(&self) -> vp_bokka::SessionNamingBrain {
        vp_bokka::SessionNamingBrain::Local
    }
    /// 命名 1 回分の頭脳と締め切りを固定した推論器。固定する必要が無ければ `None`。
    fn pin(&self) -> Option<Arc<dyn LocalTitleInfer>> {
        None
    }
}

struct ValidatedHttpEndpoint {
    base_url: String,
    client: reqwest::Client,
    models_timeout: Duration,
    embeddings_timeout: Duration,
    chat_timeout: Duration,
}

/// 1 回の呼び出しで使う推論先（base URL は呼ぶたびに決める）。
struct CallEndpoint<'a> {
    base_url: String,
    client: &'a reqwest::Client,
    models_timeout: Duration,
    embeddings_timeout: Duration,
    chat_timeout: Duration,
}

pub(crate) struct LocalHttpInferClient {
    endpoint: Option<ValidatedHttpEndpoint>,
    follow_resident: bool,
    chat_model_override: Option<String>,
    embed_model_override: Option<String>,
}

impl LocalHttpInferClient {
    pub(crate) fn new(config: WatcherConfig) -> Self {
        Self::with_timeouts(
            config,
            MODELS_TIMEOUT,
            EMBEDDINGS_TIMEOUT,
            CHAT_COMPLETIONS_TIMEOUT,
        )
    }

    pub(crate) fn with_timeouts(
        config: WatcherConfig,
        models_timeout: Duration,
        embeddings_timeout: Duration,
        chat_timeout: Duration,
    ) -> Self {
        // 常駐を追う時は既定の loopback で client を作り、base URL だけ per call で差し替える。
        let initial = if config.follow_resident {
            DEFAULT_INFER_BASE_URL.to_string()
        } else {
            config.base_url.clone()
        };
        let endpoint = match validate_loopback_base_url(&initial) {
            Some(url) => {
                // リダイレクトと外部プロキシを無効化し、loopback 外への流出経路を断つ。
                match reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .no_proxy()
                    .build()
                {
                    Ok(client) => Some(ValidatedHttpEndpoint {
                        base_url: url.as_str().trim_end_matches('/').to_string(),
                        client,
                        models_timeout,
                        embeddings_timeout,
                        chat_timeout,
                    }),
                    Err(e) => {
                        tracing::debug!(
                            "session_title_watcher: HTTP クライアント構築失敗のため無効化: {e}"
                        );
                        None
                    }
                }
            }
            None => {
                tracing::debug!(
                    "session_title_watcher: 非 loopback URL のためローカル推論を拒否 (url={})",
                    config.base_url
                );
                None
            }
        };
        Self {
            endpoint,
            follow_resident: config.follow_resident,
            chat_model_override: config.chat_model_override,
            embed_model_override: config.embed_model_override,
        }
    }

    /// この呼び出しの推論先。常駐を追う時は `同じプロセスの常駐 → 状態ファイルの Ready → :1234`。
    /// どの経路でも loopback 以外は使わない（検証できなければ no-op）。
    fn call_endpoint(&self) -> Option<CallEndpoint<'_>> {
        let ep = self.endpoint.as_ref()?;
        let base_url = if self.follow_resident {
            let status = vp_bokka::resident::read_status(&crate::config::vp_state_dir());
            let resolved = vp_bokka::resident::resolve_infer_base_url(
                None,
                vp_bokka::resident::current_endpoint().as_deref(),
                status.as_ref(),
            );
            let url = validate_loopback_base_url(&resolved)?;
            url.as_str().trim_end_matches('/').to_string()
        } else {
            ep.base_url.clone()
        };
        vp_bokka::resident::touch();
        Some(CallEndpoint {
            base_url,
            client: &ep.client,
            models_timeout: ep.models_timeout,
            embeddings_timeout: ep.embeddings_timeout,
            chat_timeout: ep.chat_timeout,
        })
    }

    async fn fetch_models(&self, ep: &CallEndpoint<'_>) -> Option<Vec<String>> {
        let url = format!("{}/v1/models", ep.base_url);
        let resp = ep
            .client
            .get(&url)
            .timeout(ep.models_timeout)
            .send()
            .await
            .map_err(|e| {
                tracing::debug!("session_title_watcher: /v1/models 取得失敗 (no-op): {e}");
                e
            })
            .ok()?;
        if !resp.status().is_success() {
            tracing::debug!(
                "session_title_watcher: /v1/models 非2xx応答 (status={})",
                resp.status()
            );
            return None;
        }
        let body: ModelsResponse = resp
            .json()
            .await
            .map_err(|e| {
                tracing::debug!("session_title_watcher: /v1/models JSON パース失敗: {e}");
                e
            })
            .ok()?;
        Some(body.data.into_iter().map(|m| m.id).collect())
    }
}

#[derive(Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    temperature: f32,
    max_tokens: u32,
    stop: &'static [&'static str],
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_budget_tokens: Option<u32>,
    messages: Vec<ChatMessage<'a>>,
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Deserialize)]
struct ChatCompletionResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    /// サーバーごとの想定外型（小数・負数・文字列）で命名全体を落とさないよう `Value` で受ける。
    #[serde(default)]
    usage: Option<serde_json::Value>,
}

/// Bokka 呼び出しメトリクスを KDL v2 ログ（`target = "vantage_point::bokka"`）へ出す。
/// prompt / 応答本文は絶対に載せない。`observation/bokka.jsonl` へは二重書きしない。
#[allow(clippy::too_many_arguments)]
fn emit_bokka_metric(
    role: &str,
    brain: &str,
    model: Option<&str>,
    outcome: &str,
    reason: Option<&str>,
    elapsed_ms: u64,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
) {
    if matches!(outcome, "error" | "timeout") {
        tracing::warn!(
            target: "vantage_point::bokka",
            role,
            brain,
            model,
            outcome,
            reason,
            elapsed_ms,
            prompt_tokens,
            completion_tokens,
            "bokka call finished"
        );
    } else {
        tracing::info!(
            target: "vantage_point::bokka",
            role,
            brain,
            model,
            outcome,
            reason,
            elapsed_ms,
            prompt_tokens,
            completion_tokens,
            "bokka call finished"
        );
    }
}

#[derive(Deserialize)]
struct ChatChoice {
    message: Option<ChatChoiceMessage>,
}

#[derive(Deserialize)]
struct ChatChoiceMessage {
    content: Option<String>,
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    model: &'a str,
    input: &'a str,
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    #[serde(default)]
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    #[serde(default)]
    embedding: Vec<f32>,
}

#[async_trait::async_trait]
impl LocalTitleInfer for LocalHttpInferClient {
    async fn generate_title(
        &self,
        prompt_context: &str,
        current_title: Option<&str>,
        strict_japanese: bool,
    ) -> Option<String> {
        self.generate_title_diag(prompt_context, current_title, strict_japanese)
            .await
            .ok()
    }

    async fn generate_title_diag(
        &self,
        prompt_context: &str,
        current_title: Option<&str>,
        strict_japanese: bool,
    ) -> Result<String, String> {
        let started = std::time::Instant::now();
        let elapsed_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let Some(ep) = self.call_endpoint() else {
            emit_bokka_metric(
                "session-naming",
                "local",
                self.chat_model_override.as_deref(),
                "skipped",
                Some("no_endpoint"),
                elapsed_ms(),
                None,
                None,
            );
            return Err("推論先が無効です（非 loopback / 未構成）".to_string());
        };
        let model = match &self.chat_model_override {
            Some(m) => m.clone(),
            None => {
                let Some(models) = self.fetch_models(&ep).await else {
                    emit_bokka_metric(
                        "session-naming",
                        "local",
                        None,
                        "error",
                        Some("models_unavailable"),
                        elapsed_ms(),
                        None,
                        None,
                    );
                    return Err(
                        "/v1/models を取得できません（接続不可・タイムアウト・非 2xx・JSON 不正）"
                            .to_string(),
                    );
                };
                let Some(selected) = select_chat_model(&models) else {
                    emit_bokka_metric(
                        "session-naming",
                        "local",
                        None,
                        "skipped",
                        Some("no_chat_model"),
                        elapsed_ms(),
                        None,
                        None,
                    );
                    return Err("命名に使えるチャットモデルがありません".to_string());
                };
                selected
            }
        };
        let user_content = build_title_user_prompt(prompt_context, current_title, strict_japanese);
        let system = if strict_japanese {
            format!("{SYSTEM_PROMPT}{JAPANESE_REINFORCEMENT}")
        } else {
            SYSTEM_PROMPT.to_string()
        };
        let url = format!("{}/v1/chat/completions", ep.base_url);
        let mut resp = None;
        for thinking_budget_tokens in [Some(0), None] {
            let req_body = ChatCompletionRequest {
                model: &model,
                temperature: if strict_japanese { 0.2 } else { 0.1 },
                max_tokens: 64,
                stop: &["</s>"],
                thinking_budget_tokens,
                messages: vec![
                    ChatMessage {
                        role: "system",
                        content: &system,
                    },
                    ChatMessage {
                        role: "user",
                        content: &user_content,
                    },
                ],
            };
            let current = match ep
                .client
                .post(&url)
                .timeout(ep.chat_timeout)
                .json(&req_body)
                .send()
                .await
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::debug!(
                        "session_title_watcher: /v1/chat/completions 失敗 (model={model}, no-op): {e}"
                    );
                    let (outcome, reason, msg) = if e.is_timeout() {
                        (
                            "timeout",
                            "timeout",
                            format!("推論がタイムアウトしました (model={model})"),
                        )
                    } else {
                        (
                            "error",
                            "connect",
                            format!("推論先へ接続できません (model={model})"),
                        )
                    };
                    emit_bokka_metric(
                        "session-naming",
                        "local",
                        Some(&model),
                        outcome,
                        Some(reason),
                        elapsed_ms(),
                        None,
                        None,
                    );
                    return Err(msg);
                }
            };
            // 厳密な OpenAI 互換サーバー / 一部 LM Studio が thinking_budget_tokens を HTTP 400 で弾く場合のみ 1 回外して送る。
            if thinking_budget_tokens.is_some()
                && current.status() == reqwest::StatusCode::BAD_REQUEST
            {
                let status = current.status();
                let err_body = current.text().await.unwrap_or_default();
                if err_body.contains("thinking_budget_tokens") {
                    tracing::debug!(
                        "session_title_watcher: thinking_budget_tokens 非対応のため再送します (model={model})"
                    );
                    continue;
                }
                tracing::debug!(
                    "session_title_watcher: /v1/chat/completions 非2xx (model={model}, status={status}, body={})",
                    truncate_for_log(&err_body, 120)
                );
                emit_bokka_metric(
                    "session-naming",
                    "local",
                    Some(&model),
                    "error",
                    Some("http_status"),
                    elapsed_ms(),
                    None,
                    None,
                );
                return Err(format!(
                    "推論先が HTTP {} を返しました (model={model})",
                    status.as_u16()
                ));
            }
            resp = Some(current);
            break;
        }
        let Some(resp) = resp else {
            emit_bokka_metric(
                "session-naming",
                "local",
                Some(&model),
                "error",
                Some("connect"),
                elapsed_ms(),
                None,
                None,
            );
            return Err(format!("推論先へ接続できません (model={model})"));
        };
        if !resp.status().is_success() {
            tracing::debug!(
                "session_title_watcher: /v1/chat/completions 非2xx (model={model}, status={})",
                resp.status()
            );
            emit_bokka_metric(
                "session-naming",
                "local",
                Some(&model),
                "error",
                Some("http_status"),
                elapsed_ms(),
                None,
                None,
            );
            return Err(format!(
                "推論先が HTTP {} を返しました (model={model})",
                resp.status().as_u16()
            ));
        }
        let body: ChatCompletionResponse = match resp.json().await {
            Ok(b) => b,
            Err(e) => {
                tracing::debug!("session_title_watcher: /v1/chat/completions JSON パース失敗: {e}");
                emit_bokka_metric(
                    "session-naming",
                    "local",
                    Some(&model),
                    "error",
                    Some("parse_json"),
                    elapsed_ms(),
                    None,
                    None,
                );
                return Err(format!("推論応答の JSON を解釈できません (model={model})"));
            }
        };
        let prompt_tokens = body
            .usage
            .as_ref()
            .and_then(|u| u.get("prompt_tokens"))
            .and_then(serde_json::Value::as_u64);
        let completion_tokens = body
            .usage
            .as_ref()
            .and_then(|u| u.get("completion_tokens"))
            .and_then(serde_json::Value::as_u64);
        let Some(raw) = body
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message)
            .and_then(|m| m.content)
        else {
            emit_bokka_metric(
                "session-naming",
                "local",
                Some(&model),
                "error",
                Some("empty"),
                elapsed_ms(),
                prompt_tokens,
                completion_tokens,
            );
            return Err(format!("推論応答が空です (model={model})"));
        };
        if raw.trim().is_empty() {
            emit_bokka_metric(
                "session-naming",
                "local",
                Some(&model),
                "skipped",
                Some("empty_raw"),
                elapsed_ms(),
                prompt_tokens,
                completion_tokens,
            );
            return Err(format!(
                "応答からタイトルを抽出できません (model={model}, raw=\"{}\")",
                truncate_for_log(&raw, 80)
            ));
        }
        match sanitize_generated_title(&raw) {
            Some(title) => {
                emit_bokka_metric(
                    "session-naming",
                    "local",
                    Some(&model),
                    "ok",
                    None,
                    elapsed_ms(),
                    prompt_tokens,
                    completion_tokens,
                );
                Ok(title)
            }
            None => {
                emit_bokka_metric(
                    "session-naming",
                    "local",
                    Some(&model),
                    "error",
                    Some("invalid_title"),
                    elapsed_ms(),
                    prompt_tokens,
                    completion_tokens,
                );
                Err(format!(
                    "応答からタイトルを抽出できません (model={model}, raw=\"{}\")",
                    truncate_for_log(&raw, 80)
                ))
            }
        }
    }

    async fn embed_text(&self, text: &str) -> Option<Vec<f32>> {
        if text.trim().is_empty() {
            return None;
        }
        let ep = self.call_endpoint()?;
        let model = match &self.embed_model_override {
            Some(m) => m.clone(),
            None => {
                let models = self.fetch_models(&ep).await?;
                select_embed_model(&models)?
            }
        };
        let url = format!("{}/v1/embeddings", ep.base_url);
        let req_body = EmbeddingRequest {
            model: &model,
            input: text,
        };
        let resp = ep
            .client
            .post(&url)
            .timeout(ep.embeddings_timeout)
            .json(&req_body)
            .send()
            .await
            .map_err(|e| {
                tracing::debug!(
                    "session_title_watcher: /v1/embeddings 失敗 (model={model}, no-op): {e}"
                );
                e
            })
            .ok()?;
        if !resp.status().is_success() {
            tracing::debug!(
                "session_title_watcher: /v1/embeddings 非2xx (model={model}, status={})",
                resp.status()
            );
            return None;
        }
        let body: EmbeddingResponse = resp
            .json()
            .await
            .map_err(|e| {
                tracing::debug!("session_title_watcher: /v1/embeddings JSON パース失敗: {e}");
                e
            })
            .ok()?;
        let emb = body.data.into_iter().next()?.embedding;
        if emb.is_empty() || !emb.iter().all(|v| v.is_finite()) {
            return None;
        }
        Some(emb)
    }
}

/// 命名の user prompt（calculation）。
pub(crate) fn build_title_user_prompt(
    prompt_context: &str,
    current_title: Option<&str>,
    strict_japanese: bool,
) -> String {
    let ask = if strict_japanese {
        "作業対象と作業内容が伝わる簡潔な体言止めのタイトル（必ず日本語を含める）:"
    } else {
        "作業対象と作業内容が伝わる簡潔な体言止めの日本語タイトル:"
    };
    match current_title {
        Some(cur) if !cur.trim().is_empty() => {
            format!("現在のタイトル: {cur}\n\n直近の会話:\n{prompt_context}\n\n{ask}")
        }
        _ => format!("直近の会話:\n{prompt_context}\n\n{ask}"),
    }
}

/// ログ用に改行を潰して先頭 `max_chars` 文字へ切り詰める。
fn truncate_for_log(text: &str, max_chars: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    if flat.chars().count() > max_chars {
        format!("{}…", flat.chars().take(max_chars).collect::<String>())
    } else {
        flat.to_string()
    }
}

/// 日本語必須ガード付きの命名。1 回目が日本語を含まなければ、補強指示付きで 1 回だけ再試行する。
/// 2 回目も英語だけなら `None`（英語タイトルで上書きしない）。
#[cfg(test)]
pub(crate) async fn generate_japanese_title(
    infer: &dyn LocalTitleInfer,
    prompt_context: &str,
    current_title: Option<&str>,
) -> Option<String> {
    generate_japanese_title_diag(infer, prompt_context, current_title)
        .await
        .ok()
}

/// `generate_japanese_title` の理由付き版。失敗理由は chain ログに出せる 1 行。
pub(crate) async fn generate_japanese_title_diag(
    infer: &dyn LocalTitleInfer,
    prompt_context: &str,
    current_title: Option<&str>,
) -> Result<String, String> {
    let is_cloud = infer.brain().is_cloud();
    let cloud_label = is_cloud.then(|| infer.brain().label());
    let started = std::time::Instant::now();
    let elapsed_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let first_err = match infer
        .generate_title_diag(prompt_context, current_title, false)
        .await
    {
        Ok(first) if contains_japanese(&first) => {
            if let Some(model) = cloud_label {
                emit_bokka_metric(
                    "session-naming",
                    "cloud",
                    Some(model),
                    "ok",
                    None,
                    elapsed_ms(),
                    None,
                    None,
                );
            }
            return Ok(first);
        }
        Ok(first) => format!("日本語を含まない応答: {}", truncate_for_log(&first, 80)),
        // クラウドの失敗（未ログイン・期限切れ等）は、同じ会話を送り直さない。
        Err(e) if is_cloud => {
            emit_bokka_metric(
                "session-naming",
                "cloud",
                cloud_label,
                "error",
                Some("cloud_error"),
                elapsed_ms(),
                None,
                None,
            );
            return Err(e);
        }
        Err(e) => e,
    };
    match infer
        .generate_title_diag(prompt_context, current_title, true)
        .await
    {
        Ok(second) if contains_japanese(&second) => {
            if let Some(model) = cloud_label {
                emit_bokka_metric(
                    "session-naming",
                    "cloud",
                    Some(model),
                    "ok",
                    None,
                    elapsed_ms(),
                    None,
                    None,
                );
            }
            Ok(second)
        }
        Ok(second) => {
            if let Some(model) = cloud_label {
                emit_bokka_metric(
                    "session-naming",
                    "cloud",
                    Some(model),
                    "error",
                    Some("non_japanese"),
                    elapsed_ms(),
                    None,
                    None,
                );
            }
            Err(format!(
                "日本語を含まない応答（再試行後）: {}",
                truncate_for_log(&second, 80)
            ))
        }
        Err(e) => {
            if let Some(model) = cloud_label {
                emit_bokka_metric(
                    "session-naming",
                    "cloud",
                    Some(model),
                    "error",
                    Some("cloud_error"),
                    elapsed_ms(),
                    None,
                    None,
                );
            }
            Err(format!("{e}（1 回目: {first_err}）"))
        }
    }
}

/// `<think>...</think>` ブロックを大文字小文字無視で除去する（未閉じの `<think>` は末尾まで除去）。
fn strip_think_blocks(raw: &str) -> String {
    let mut s = raw.to_string();
    loop {
        let lower = s.to_ascii_lowercase();
        let Some(start) = lower.find("<think>") else {
            break;
        };
        let search_from = start + "<think>".len();
        let end = match lower[search_from..].find("</think>") {
            Some(rel) => search_from + rel + "</think>".len(),
            None => s.len(),
        };
        s.replace_range(start..end, "");
    }
    s
}

/// Markdown の装飾（見出し `#`、強調 `**` / `__` / `*`、文中インラインコード `` ` ``）を剥がす（calculation）。
/// 本文中の `_` / 単体 `*` は触らない（`snake_case` 等を壊さないため）。
fn strip_markdown_decoration(s: &str) -> String {
    let mut s = s.trim().replace('`', "").replace("**", "");
    if s.starts_with('#') {
        let rest = s.trim_start_matches('#');
        if rest.starts_with(' ') {
            s = rest.trim().to_string();
        }
    }
    loop {
        let before = s.clone();
        if let Some(rest) = s.strip_prefix("__") {
            s = rest.trim().to_string();
        }
        if let Some(rest) = s.strip_suffix("__") {
            s = rest.trim().to_string();
        }
        s = s.trim_matches('*').trim().to_string();
        if s == before {
            return s;
        }
    }
}

/// タイトルの表示幅（ASCII = 1、非 ASCII = 2）を返す。
pub(crate) fn title_display_width(text: &str) -> usize {
    text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

/// 表示幅 `max_width` を超えるタイトルを、なるべく空白や助詞の手前で自然に切る。
fn clamp_title_by_display_width(text: &str, max_width: usize) -> String {
    if title_display_width(text) <= max_width {
        return text.to_string();
    }
    let mut prefix: Vec<char> = Vec::new();
    let mut width = 0usize;
    for ch in text.chars() {
        let w = if ch.is_ascii() { 1 } else { 2 };
        if width + w > max_width {
            break;
        }
        width += w;
        prefix.push(ch);
    }

    // 末尾が助詞や空白の直後でブツ切れになるのを防ぐため、表示幅 8 以上残る範囲で区切り手前を選ぶ。
    let mut widths: Vec<usize> = Vec::with_capacity(prefix.len() + 1);
    widths.push(0);
    for ch in &prefix {
        let prev = *widths.last().unwrap_or(&0);
        widths.push(prev + if ch.is_ascii() { 1 } else { 2 });
    }
    let cut = prefix
        .iter()
        .enumerate()
        .rev()
        .find(|(i, c)| {
            widths[*i] >= 8
                && matches!(
                    c,
                    ' ' | '　' | 'の' | 'を' | 'に' | 'で' | 'と' | 'が' | 'は' | '、'
                )
        })
        .map_or(prefix.len(), |(i, _)| i);

    prefix[..cut]
        .iter()
        .collect::<String>()
        .trim_end_matches([
            ' ', '　', '・', '/', '-', '—', '–', '、', ',', '(', '（', '「', '『', '【', ':', '：',
            '`',
        ])
        .trim_end()
        .to_string()
}

/// SLM の生応答から自然なセッションタイトルを抽出・正規化する。
/// `<think>` 除去・先頭行抽出・Markdown/括弧/引用符/句点除去・表示幅クランプ・記号のみ破棄を行う。
pub(crate) fn sanitize_generated_title(raw: &str) -> Option<String> {
    let without_think = strip_think_blocks(raw);
    let first_line = without_think
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;

    let mut s = first_line.to_string();
    loop {
        let before = s.clone();
        s = s.trim().to_string();
        if let Some(rest) = s.strip_suffix("</s>") {
            s = rest.trim().to_string();
        }
        for prefix in [
            "セッションタイトル：",
            "セッションタイトル:",
            "セッション名：",
            "セッション名:",
            "現在の作業テーマ：",
            "現在の作業テーマ:",
            "作業テーマ：",
            "作業テーマ:",
            "タイトル：",
            "タイトル:",
            "Title:",
            "title:",
            "- ",
            "* ",
            "・",
            "# ",
        ] {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.trim().to_string();
            }
        }
        s = strip_markdown_decoration(&s);
        for (open, close) in [
            ('「', '」'),
            ('『', '』'),
            ('【', '】'),
            ('（', '）'),
            ('(', ')'),
            ('"', '"'),
            ('\'', '\''),
            ('`', '`'),
            ('\u{201C}', '\u{201D}'),
            ('\u{2018}', '\u{2019}'),
        ] {
            if s.starts_with(open) && s.ends_with(close) && s.chars().count() >= 2 {
                s = s
                    .strip_prefix(open)
                    .and_then(|t| t.strip_suffix(close))
                    .unwrap_or(&s)
                    .trim()
                    .to_string();
            }
        }
        s = s
            .trim_start_matches(['「', '『', '"', '\'', '`', '\u{201C}', '\u{2018}'])
            .trim_end_matches([
                '」', '』', '"', '\'', '`', '\u{201D}', '\u{2019}', '。', '、', '.', ',', '！',
                '!', '？', '?', '：', ':', '；', ';',
            ])
            .trim()
            .to_string();
        if s == before {
            break;
        }
    }

    // クランプで隠れる前に自己紹介文と壊れた接頭辞を除外する。
    let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let compact = compact.to_ascii_lowercase();
    if ["aiアシスタント", "このai", "アシスタントです"]
        .iter()
        .any(|phrase| compact.contains(phrase))
    {
        return None;
    }
    // 英単語・識別子・ファイル名は残し、短い ASCII トークン中の comma / semicolon に限定する。
    if let Some((prefix, _)) = s.split_once(':')
        && (3..=16).contains(&prefix.len())
        && prefix.contains([',', ';'])
        && prefix
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b",.;_-".contains(&c))
    {
        return None;
    }

    let normalized = session_registry::normalize_session_title(Some(&s))?;
    if !normalized.chars().any(char::is_alphanumeric) {
        return None;
    }

    let clamped = clamp_title_by_display_width(&normalized, MAX_AUTO_TITLE_DISPLAY_WIDTH);

    if clamped.is_empty() || !clamped.chars().any(char::is_alphanumeric) {
        return None;
    }
    Some(clamped)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

fn is_wire_boilerplate_line(line: &str) -> bool {
    let t = line.trim();
    t.is_empty()
        || t.starts_with("📨 wire:")
        || t.starts_with("📬 wire:")
        || t.starts_with("[VP wire]")
        || t.contains("mcp__vantage-point__wire_recv")
        || t.contains("mcp__vantage-point__wire_ack")
        || t.contains("root から task が届いています")
        || t.contains("wire_send + reply_to で thread 返信")
}

/// ユーザー発話から `<system-reminder>` 等および wire 定型文を取り除いた実質テキストを返す。
pub(crate) fn clean_user_text_for_title(raw: &str) -> Option<String> {
    let cleaned = crate::conversation::transcript::clean_user_message_text(raw)?;
    let kept: Vec<&str> = cleaned
        .lines()
        .map(str::trim)
        .filter(|line| !is_wire_boilerplate_line(line))
        .collect();
    if kept.is_empty() {
        return None;
    }
    let joined = kept.join(" ");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_chars(trimmed, MAX_USER_TURN_CHARS))
}

fn clean_assistant_text_for_title(raw: &str) -> Option<String> {
    let stripped = strip_think_blocks(raw);
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_chars(&collapsed, MAX_ASSISTANT_TURN_CHARS))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnExcerpt {
    pub user: String,
    pub assistant: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompletedTurnSnapshot {
    pub window_text: String,
    pub recent_text: String,
}

/// セッションごとの直近数ターンの軽量バッファ。
#[derive(Debug, Default)]
pub(crate) struct SessionTurnWindow {
    turns: VecDeque<TurnExcerpt>,
    pending_user: Vec<String>,
    pending_assistant: String,
    pending_codex: Vec<(String, String)>,
}

impl SessionTurnWindow {
    pub(crate) fn record_user_prompt(&mut self, raw: &str) {
        let Some(cleaned) = clean_user_text_for_title(raw) else {
            return;
        };
        if self
            .pending_user
            .last()
            .is_some_and(|prev| prev == &cleaned)
        {
            return;
        }
        if self.pending_user.len() >= MAX_PENDING_USER_ITEMS {
            self.pending_user.remove(0);
        }
        self.pending_user.push(cleaned);
    }

    pub(crate) fn record_assistant_chunk(&mut self, chunk: &str) {
        let current_chars = self.pending_assistant.chars().count();
        if current_chars >= MAX_PENDING_ASSISTANT_CHARS {
            return;
        }
        let remain = MAX_PENDING_ASSISTANT_CHARS - current_chars;
        for ch in chunk.chars().take(remain) {
            self.pending_assistant.push(ch);
        }
    }

    pub(crate) fn record_codex_message(&mut self, item_id: &str, text: &str, append: bool) {
        if let Some((_, existing)) = self.pending_codex.iter_mut().find(|(id, _)| id == item_id) {
            if append {
                let current_chars = existing.chars().count();
                if current_chars < MAX_PENDING_ASSISTANT_CHARS {
                    let remain = MAX_PENDING_ASSISTANT_CHARS - current_chars;
                    for ch in text.chars().take(remain) {
                        existing.push(ch);
                    }
                }
            } else {
                *existing = truncate_chars(text, MAX_PENDING_ASSISTANT_CHARS);
            }
        } else {
            if self.pending_codex.len() >= 8 {
                self.pending_codex.remove(0);
            }
            self.pending_codex.push((
                item_id.to_string(),
                truncate_chars(text, MAX_PENDING_ASSISTANT_CHARS),
            ));
        }
    }

    /// `TurnCompleted` 時に pending を 1 ターンに確定し、実質ユーザー発話＋アシスタント応答が
    /// 両方揃っているときのみスナップショットを返す。
    pub(crate) fn complete_turn(&mut self) -> Option<CompletedTurnSnapshot> {
        let user_raw = std::mem::take(&mut self.pending_user).join(" ");
        let mut assistant_parts = Vec::new();
        let chunks = std::mem::take(&mut self.pending_assistant);
        if !chunks.trim().is_empty() {
            assistant_parts.push(chunks);
        }
        for (_, text) in std::mem::take(&mut self.pending_codex) {
            if !text.trim().is_empty() {
                assistant_parts.push(text);
            }
        }
        let user = truncate_chars(user_raw.trim(), MAX_USER_TURN_CHARS);
        let assistant = clean_assistant_text_for_title(&assistant_parts.join(" "))?;
        if user.is_empty() {
            return None;
        }
        let excerpt = TurnExcerpt { user, assistant };
        let recent_text = format!("User: {}\nAssistant: {}", excerpt.user, excerpt.assistant);
        if self.turns.len() >= MAX_WINDOW_TURNS {
            self.turns.pop_front();
        }
        self.turns.push_back(excerpt);
        let window_text = self
            .turns
            .iter()
            .map(|t| format!("User: {}\nAssistant: {}", t.user, t.assistant))
            .collect::<Vec<_>>()
            .join("\n---\n");
        Some(CompletedTurnSnapshot {
            window_text,
            recent_text,
        })
    }

    /// 既に確定済みのターン列から現在の命名窓を組む（`vp lane rename --auto` の GUI セッション対応）。
    pub(crate) fn current_snapshot(&self) -> Option<CompletedTurnSnapshot> {
        let last = self.turns.back()?;
        let window_text = self
            .turns
            .iter()
            .map(|t| format!("User: {}\nAssistant: {}", t.user, t.assistant))
            .collect::<Vec<_>>()
            .join("\n---\n");
        let recent_text = format!("User: {}\nAssistant: {}", last.user, last.assistant);
        Some(CompletedTurnSnapshot {
            window_text,
            recent_text,
        })
    }
}

/// transcript（Claude の jsonl）から読む末尾の上限。長い会話でも直近だけ読めば足りる。
pub(crate) const TRANSCRIPT_TAIL_BYTES: u64 = 256 * 1024;

/// ファイル末尾 `max_bytes` を読む（先頭の途中行は捨てる）。
pub(crate) fn read_tail(path: &Path, max_bytes: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity(usize::try_from(len - start).unwrap_or(0));
    f.take(max_bytes).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    if start == 0 {
        return Some(text);
    }
    // 途中から読んだので、最初の改行までは壊れた行。
    Some(
        text.split_once('\n')
            .map(|(_, rest)| rest.to_string())
            .unwrap_or_default(),
    )
}

/// transcript の event 列から、GUI の pump と同じ形の命名窓（直近 4 ターン）を組む（calculation）。
///
/// wire / nudge で進む sub-lane は「人の発話」がほぼ定型文（除去される）なので、user が空のターンも
/// assistant の応答があれば数える（GUI の `complete_turn` より緩い — TUI sub-lane が無名のまま残る原因）。
pub(crate) fn snapshot_from_events(events: &[ConversationEvent]) -> Option<CompletedTurnSnapshot> {
    let mut turns: Vec<(String, String)> = Vec::new();
    let mut user = String::new();
    let mut assistant = String::new();
    let flush = |user: &mut String, assistant: &mut String, turns: &mut Vec<(String, String)>| {
        let a = clean_assistant_text_for_title(assistant);
        let u = user.trim().to_string();
        if let Some(a) = a {
            turns.push((truncate_chars(&u, MAX_USER_TURN_CHARS), a));
        }
        user.clear();
        assistant.clear();
    };
    for event in events {
        match event {
            ConversationEvent::UserMessage { text } => {
                if !assistant.trim().is_empty() {
                    flush(&mut user, &mut assistant, &mut turns);
                }
                if let Some(cleaned) = clean_user_text_for_title(text) {
                    if !user.is_empty() {
                        user.push(' ');
                    }
                    user.push_str(&cleaned);
                }
            }
            ConversationEvent::MessageChunk { text } => {
                if assistant.chars().count() < MAX_PENDING_ASSISTANT_CHARS {
                    if !assistant.is_empty() {
                        assistant.push(' ');
                    }
                    assistant.push_str(text);
                }
            }
            ConversationEvent::CodexMessage { text, append, .. } => {
                if !append {
                    assistant.clear();
                }
                if assistant.chars().count() < MAX_PENDING_ASSISTANT_CHARS {
                    if !assistant.is_empty() && *append {
                        assistant.push(' ');
                    }
                    assistant.push_str(text);
                }
            }
            _ => {}
        }
    }
    flush(&mut user, &mut assistant, &mut turns);
    let start = turns.len().saturating_sub(MAX_WINDOW_TURNS);
    let window: Vec<String> = turns[start..]
        .iter()
        .map(|(u, a)| format_turn(u, a))
        .collect();
    let (lu, la) = turns.last()?;
    Some(CompletedTurnSnapshot {
        window_text: window.join("\n---\n"),
        recent_text: format_turn(lu, la),
    })
}

fn format_turn(user: &str, assistant: &str) -> String {
    if user.is_empty() {
        format!("Assistant: {assistant}")
    } else {
        format!("User: {user}\nAssistant: {assistant}")
    }
}

/// handoff の task_spec を命名窓にする（`段:` / `Memory:` 等のメタ行は落とす）。
pub(crate) fn snapshot_from_seed(seed: &str) -> Option<CompletedTurnSnapshot> {
    let body: Vec<&str> = seed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_spec_meta_line(l))
        .collect();
    if body.is_empty() {
        return None;
    }
    let text = truncate_chars(&body.join("\n"), 1200);
    let turn = format!("User: {text}\nAssistant: 了解しました。この仕様で着手します。");
    Some(CompletedTurnSnapshot {
        window_text: turn.clone(),
        recent_text: turn,
    })
}

fn is_spec_meta_line(line: &str) -> bool {
    let l = line.trim_start_matches(['#', '>', '-', '*', ' ']).trim();
    [
        "段:",
        "段：",
        "Memory:",
        "Memory：",
        "Branch slug:",
        "Tier:",
    ]
    .iter()
    .any(|p| l.starts_with(p))
}

/// SLM を待たずに付ける種タイトル（calculation）。task_spec の最初の「日本語を含む本文の行」を
/// `MAX_AUTO_TITLE_DISPLAY_WIDTH` に詰める。`## 目的` のような見出しや、メタ行・コードは飛ばす。日本語が無ければ `None`。
pub(crate) fn heuristic_seed_title(seed: &str) -> Option<String> {
    let mut in_code = false;
    for raw in seed.lines() {
        let line = raw.trim();
        if line.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code || line.is_empty() || is_spec_meta_line(line) {
            continue;
        }
        // 見出しは「目的」「背景」等の汎用語が多いので、汎用でない見出しだけ使う。
        let is_heading = line.starts_with('#');
        let stripped: String = line
            .trim_start_matches(['#', '>', '-', '*', ' '])
            .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ')')
            .replace("**", "")
            .replace('`', "")
            .trim()
            .to_string();
        if is_heading && GENERIC_HEADINGS.iter().any(|h| stripped.starts_with(h)) {
            continue;
        }
        if !contains_japanese(&stripped) {
            continue;
        }
        // 文の区切りまでを主題とみなす。
        let head = stripped
            .split(['。', '：', ':', '（', '('])
            .next()
            .unwrap_or(&stripped);
        let head = clamp_title_by_display_width(head.trim(), MAX_AUTO_TITLE_DISPLAY_WIDTH);
        if let Some(t) = sanitize_generated_title(&head)
            && contains_japanese(&t)
        {
            return Some(t);
        }
    }
    None
}

const GENERIC_HEADINGS: &[&str] = &[
    "目的",
    "背景",
    "確定要件",
    "要件",
    "境界",
    "概要",
    "やること",
    "手順",
    "注意",
    "補足",
    "非目標",
];

pub(crate) fn cosine_similarity(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let mut dot = 0.0f64;
    let mut norm_a = 0.0f64;
    let mut norm_b = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        norm_a += xf * xf;
        norm_b += yf * yf;
    }
    if norm_a <= 0.0 || norm_b <= 0.0 {
        return None;
    }
    let sim = (dot / (norm_a.sqrt() * norm_b.sqrt())).clamp(-1.0, 1.0);
    Some(sim as f32)
}

pub(crate) fn bigram_jaccard_similarity(a: &str, b: &str) -> f32 {
    fn bigrams(s: &str) -> HashSet<(char, char)> {
        let chars: Vec<char> = s
            .chars()
            .filter(|c| c.is_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let mut set = HashSet::new();
        if chars.is_empty() {
            return set;
        }
        if chars.len() == 1 {
            set.insert((chars[0], '\0'));
            return set;
        }
        for pair in chars.windows(2) {
            set.insert((pair[0], pair[1]));
        }
        set
    }
    let sa = bigrams(a);
    let sb = bigrams(b);
    if sa.is_empty() && sb.is_empty() {
        return 1.0;
    }
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f32;
    let union = sa.union(&sb).count() as f32;
    inter / union
}

/// worktree / repo の `.git/HEAD`（worktree なら `gitdir:` 先の `HEAD`）を読み、
/// ブランチのステージ prefix（`spike` / `wip` / `review` / `exp` / `hotfix` 等）を返す。
pub(crate) fn detect_branch_stage_in(cwd: &Path) -> Option<String> {
    let branch = read_git_branch_name(cwd)?;
    extract_branch_stage(&branch)
}

pub(crate) fn extract_branch_stage(branch: &str) -> Option<String> {
    let (prefix, rest) = branch.trim().split_once('/')?;
    if prefix.is_empty() || rest.is_empty() {
        return None;
    }
    Some(prefix.to_ascii_lowercase())
}

fn read_git_branch_name(start: &Path) -> Option<String> {
    let mut cur = Some(start);
    for _ in 0..16 {
        let dir = cur?;
        let dot_git = dir.join(".git");
        let head_path = if dot_git.is_dir() {
            Some(dot_git.join("HEAD"))
        } else if dot_git.is_file() {
            let content = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir = content
                .lines()
                .find_map(|l| l.trim().strip_prefix("gitdir:"))?
                .trim();
            let resolved = if Path::new(gitdir).is_absolute() {
                PathBuf::from(gitdir)
            } else {
                dir.join(gitdir)
            };
            Some(resolved.join("HEAD"))
        } else {
            None
        };
        if let Some(head) = head_path {
            let raw = std::fs::read_to_string(head).ok()?;
            let first = raw.lines().next()?.trim();
            return first.strip_prefix("ref: refs/heads/").map(str::to_string);
        }
        cur = dir.parent();
    }
    None
}

#[derive(Debug, Default)]
struct WatcherPhaseState {
    turn_count: usize,
    last_named_turn: Option<usize>,
    last_named_at_secs: Option<u64>,
    last_named_snapshot: Option<String>,
    last_named_embedding: Option<Vec<f32>>,
    last_named_branch_stage: Option<String>,
}

struct InFlightGuard(Arc<AtomicBool>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// `session:title` Chain の 3 phase（R-Peek Chains / Bottom Edge に航跡として出る）。
pub(crate) const TITLE_CHAIN_ID: &str = "session:title";
pub(crate) const TITLE_CHAIN_PHASES: [&str; 3] =
    ["Collect Context", "Generate Title (JA)", "Apply Title"];
/// 1 回の命名は数秒で終わる。止まった run を長く Running に残さない。
const TITLE_CHAIN_LEASE_SECS: u64 = 120;

/// 1 回の命名の航跡（`vp_chains::driver` の外部 run）。記録に失敗しても命名は止めない。
/// 未完了のまま drop された場合（lane 削除・reset・engine 再起動での `cancel` 等）は
/// `Running` のまま放置せず `Failed` に畳む。
pub(crate) struct TitleTrace {
    store: vp_chains::ChainStore,
    run_id: String,
    settled: bool,
}

impl TitleTrace {
    pub(crate) fn begin(
        store: &vp_chains::ChainStore,
        repo_root: &Path,
        label: &str,
        context_note: &str,
    ) -> Option<Self> {
        let req = vp_chains::driver::BeginRequest {
            chain_id: TITLE_CHAIN_ID.to_string(),
            label: Some(label.to_string()),
            phases: TITLE_CHAIN_PHASES
                .iter()
                .map(|p| (*p).to_string())
                .collect(),
            slot: Some(TITLE_CHAIN_ID.to_string()),
            ttl_secs: Some(TITLE_CHAIN_LEASE_SECS),
            notify_to: None,
            max_rounds: None,
        };
        match vp_chains::driver::begin_external(store, repo_root, req) {
            Ok(run) => {
                let trace = Self {
                    store: store.clone(),
                    run_id: run.run_id,
                    settled: false,
                };
                trace.log(context_note);
                Some(trace)
            }
            Err(e) => {
                tracing::debug!("session_title_watcher: session:title の航跡を始められず: {e}");
                None
            }
        }
    }

    fn log(&self, message: &str) {
        if let Ok(run) = self.store.load(&self.run_id) {
            let _ = vp_chains::driver::append_message(&self.store, &run, message);
        }
    }

    pub(crate) fn step(&self, message: &str) {
        if let Err(e) = vp_chains::driver::step_external(
            &self.store,
            &self.run_id,
            None,
            Some(message),
            Some(TITLE_CHAIN_LEASE_SECS),
        ) {
            tracing::debug!("session_title_watcher: session:title の step に失敗: {e}");
        }
    }

    pub(crate) fn finish(mut self, message: &str) {
        self.settled = true;
        let _ = vp_chains::driver::finish_external(&self.store, &self.run_id, Some(message));
    }

    pub(crate) fn fail(mut self, error: &str) {
        self.settled = true;
        let _ = vp_chains::driver::fail_external(&self.store, &self.run_id, error, None);
    }
}

impl Drop for TitleTrace {
    fn drop(&mut self) {
        if !self.settled {
            self.settled = true;
            let _ = vp_chains::driver::fail_external(
                &self.store,
                &self.run_id,
                "session:title がキャンセルされました",
                None,
            );
        }
    }
}

/// 強制命名（`vp lane rename --auto`）の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AutoTitleOutcome {
    /// 保存した。
    Applied(String),
    /// 生成したが保存しなかった（同値・Manual 保護・dry-run）。
    Proposed(String),
    /// 生成できなかった（推論先なし・日本語にならない等）。理由付き。
    Failed(String),
}

pub(crate) struct SessionTitleHandle {
    target: SessionTitleTarget,
    policy: WatcherPolicy,
    infer: Arc<dyn LocalTitleInfer>,
    on_updated: Option<TitleUpdateNotifier>,
    /// 保存した名前を渡す先（この session を動かしている Claude host）。
    engine: Mutex<Option<ClaudeConfigHandle>>,
    enabled: bool,
    /// 役割（`bokka.kdl` の `role`）の置き場。`None` は全 ON 扱い（テスト）。
    roles_path: Option<PathBuf>,
    /// `session:title` の航跡の置き場。`None` は記録しない（テスト）。
    chain_store: Option<vp_chains::ChainStore>,
    window: Mutex<SessionTurnWindow>,
    phase: Mutex<WatcherPhaseState>,
    in_flight: Arc<AtomicBool>,
    cancel_token: CancellationToken,
}

impl SessionTitleHandle {
    pub(crate) fn for_session(
        target: SessionTitleTarget,
        on_updated: Option<TitleUpdateNotifier>,
    ) -> Self {
        let config = WatcherConfig::from_env();
        let enabled = config.enabled
            && (config.follow_resident || validate_loopback_base_url(&config.base_url).is_some());
        let roles_path = vp_bokka::BokkaEnv::from_env().ok().map(|e| e.config_path);
        let infer: Arc<dyn LocalTitleInfer> = Arc::new(brain::BrainSwitchingInfer::new(
            Arc::new(LocalHttpInferClient::new(config)),
            roles_path.clone(),
        ));
        Self::with_components(target, WatcherPolicy::default(), infer, on_updated, enabled)
            .with_roles_path(roles_path)
            .with_chain_store(Some(vp_chains::ChainStore::from_env()))
    }

    pub(crate) fn with_components(
        target: SessionTitleTarget,
        policy: WatcherPolicy,
        infer: Arc<dyn LocalTitleInfer>,
        on_updated: Option<TitleUpdateNotifier>,
        enabled: bool,
    ) -> Self {
        Self {
            target,
            policy,
            infer,
            on_updated,
            engine: Mutex::new(None),
            enabled,
            roles_path: None,
            chain_store: None,
            window: Mutex::new(SessionTurnWindow::default()),
            phase: Mutex::new(WatcherPhaseState::default()),
            in_flight: Arc::new(AtomicBool::new(false)),
            cancel_token: CancellationToken::new(),
        }
    }

    #[must_use]
    pub(crate) fn with_roles_path(mut self, path: Option<PathBuf>) -> Self {
        self.roles_path = path;
        self
    }

    #[must_use]
    pub(crate) fn with_chain_store(mut self, store: Option<vp_chains::ChainStore>) -> Self {
        self.chain_store = store;
        self
    }

    /// 以後、自動で付けた名前をこの Claude host にも渡す。
    pub(crate) fn bind_engine(&self, engine: ClaudeConfigHandle) {
        *self.engine.lock().unwrap_or_else(|e| e.into_inner()) = Some(engine);
    }

    fn sync_engine_title(&self) {
        let engine = self.engine.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(engine) = engine.clone() {
            engine.spawn_title_sync();
        }
    }

    /// 次の命名に使う頭脳。
    pub(crate) fn naming_brain(&self) -> vp_bokka::SessionNamingBrain {
        self.infer.brain()
    }

    fn roles(&self) -> vp_bokka::RoleStates {
        self.roles_path
            .as_deref()
            .map(vp_bokka::load_role_states)
            .unwrap_or_default()
    }

    fn trace_root(&self) -> PathBuf {
        self.target
            .cwd
            .clone()
            .unwrap_or_else(|| self.target.state_dir.clone())
    }

    fn begin_trace(&self, why: &str, snapshot: &CompletedTurnSnapshot) -> Option<TitleTrace> {
        let store = self.chain_store.as_ref()?;
        let label = format!(
            "Session Title · {}#{}",
            self.target.lane, self.target.session
        );
        let note = format!(
            "{why}: 直近 {} 文字の会話から命名します",
            snapshot.window_text.chars().count()
        );
        TitleTrace::begin(store, &self.trace_root(), &label, &note)
    }

    /// 背景の自動命名（初回命名 / 話題変化・ブランチの段の変化 / handoff の種まき）で頭脳が答えられなかった時の畳み方。
    /// 既存タイトルを維持し、理由だけ chain ログに残して成功終了する
    /// （`Failed` にすると bottom direct に赤く居座り、ユーザーの作業ノイズになる）。
    fn skip_quietly(&self, trace: Option<TitleTrace>, why: &str) {
        tracing::debug!(
            "session_title_watcher: 自動命名をスキップ (session={}): {why}",
            self.target.session
        );
        if let Some(t) = trace {
            t.finish(&format!("スキップ（既存タイトルを維持）: {why}"));
        }
    }

    /// 航跡付きで日本語タイトルを生成する（Collect Context → Generate Title (JA)）。
    async fn generate_traced(
        &self,
        trace: Option<&TitleTrace>,
        snapshot: &CompletedTurnSnapshot,
        current_title: Option<&str>,
    ) -> Result<String, String> {
        // ログ・送信・再試行が同じ頭脳を見るよう、開始時に 1 回だけ決める。
        let pinned = self.infer.pin();
        let infer = pinned.as_deref().unwrap_or(self.infer.as_ref());
        if let Some(t) = trace {
            let brain = infer.brain();
            if brain.is_cloud() {
                t.step(&format!(
                    "クラウドの {} に会話の断片を送って日本語タイトルを問い合わせます（外部送信あり）",
                    brain.label()
                ));
            } else {
                t.step("ローカル SLM に日本語タイトルを問い合わせます");
            }
        }
        generate_japanese_title_diag(infer, &snapshot.window_text, current_title).await
    }

    /// engine drop / lane remove / reset 時に進行中の裏推論を中断し、
    /// 削除済み session / lane への遅延書き込み（ゾンビファイル生成）を防ぐ。
    pub(crate) fn cancel(&self) {
        self.cancel_token.cancel();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    /// バッファ済みの live 会話ターンから命名窓を返す（GUI Chat セッション用）。
    pub(crate) fn current_snapshot(&self) -> Option<CompletedTurnSnapshot> {
        let window = self.window.lock().unwrap_or_else(|e| e.into_inner());
        window.current_snapshot()
    }

    /// `session:title` Chain の Phase 3（Apply Title）専用: 前段で生成済みの日本語候補を検証して保存する。
    pub(crate) async fn apply_proposed_title(
        &self,
        raw_title: &str,
        force: bool,
        dry_run: bool,
    ) -> AutoTitleOutcome {
        if self.cancel_token.is_cancelled() {
            return AutoTitleOutcome::Failed("session が閉じられました".to_string());
        }
        let Some(title) = sanitize_generated_title(raw_title).filter(|t| contains_japanese(t))
        else {
            return AutoTitleOutcome::Failed(
                "候補タイトルが空または日本語を含んでいません".to_string(),
            );
        };
        let entry = self.load_entry().await;
        if !force
            && entry.as_ref().and_then(|e| e.effective_title_origin()) == Some(TitleOrigin::Manual)
        {
            return AutoTitleOutcome::Failed(
                "手動で付けた名前は保護されています（上書きするなら --force）".to_string(),
            );
        }
        if dry_run {
            return AutoTitleOutcome::Proposed(title);
        }
        let saved = if force {
            self.persist_forced_title(title.clone()).await
        } else {
            self.persist_auto_title(title.clone()).await
        };
        if saved {
            if let Some(notify) = &self.on_updated {
                notify();
            }
            AutoTitleOutcome::Applied(title)
        } else {
            AutoTitleOutcome::Proposed(title)
        }
    }

    /// `pool.submit_identified_chat` や live の `UserMessage` からユーザー発話を記録する。
    pub(crate) fn record_user_prompt(&self, text: &str) {
        if !self.enabled {
            return;
        }
        let mut window = self.window.lock().unwrap_or_else(|e| e.into_inner());
        window.record_user_prompt(text);
    }

    /// `!replaying` 中の live `ConversationEvent` を軽量バッファへ積む。
    pub(crate) fn observe_live_event(&self, event: &ConversationEvent) {
        if !self.enabled {
            return;
        }
        match event {
            ConversationEvent::UserMessage { text } => {
                self.record_user_prompt(text);
            }
            ConversationEvent::MessageChunk { text } => {
                let mut window = self.window.lock().unwrap_or_else(|e| e.into_inner());
                window.record_assistant_chunk(text);
            }
            ConversationEvent::CodexMessage {
                item_id,
                text,
                append,
                ..
            } => {
                let mut window = self.window.lock().unwrap_or_else(|e| e.into_inner());
                window.record_codex_message(item_id, text, *append);
            }
            _ => {}
        }
    }

    /// `!replaying` 中の `TurnCompleted` で呼ばれる。同一セッションで in-flight があればスキップし、
    /// 無ければ非同期裏タスクを 1 本だけ起動する。
    pub(crate) fn on_turn_completed(self: &Arc<Self>) -> Option<JoinHandle<()>> {
        self.on_turn_completed_at(unix_now_secs())
    }

    pub(crate) fn on_turn_completed_at(self: &Arc<Self>, now_secs: u64) -> Option<JoinHandle<()>> {
        if !self.enabled || self.cancel_token.is_cancelled() {
            return None;
        }
        let snapshot = {
            let mut window = self.window.lock().unwrap_or_else(|e| e.into_inner());
            window.complete_turn()?
        };
        self.spawn_for_snapshot(snapshot, now_secs)
    }

    /// GUI の pump を持たない session（TUI / wire で進む sub-lane）向け。transcript から組んだ
    /// スナップショットを 1 ターンとして受け、GUI と同じ規則（初回命名 → 話題追従）で裏推論する。
    pub(crate) fn on_external_snapshot_at(
        self: &Arc<Self>,
        snapshot: CompletedTurnSnapshot,
        now_secs: u64,
    ) -> Option<JoinHandle<()>> {
        if !self.enabled || self.cancel_token.is_cancelled() {
            return None;
        }
        self.spawn_for_snapshot(snapshot, now_secs)
    }

    fn spawn_for_snapshot(
        self: &Arc<Self>,
        snapshot: CompletedTurnSnapshot,
        now_secs: u64,
    ) -> Option<JoinHandle<()>> {
        let turn_count = {
            let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
            phase.turn_count = phase.turn_count.saturating_add(1);
            phase.turn_count
        };
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            tracing::debug!(
                "session_title_watcher: in-flight 推論中のためスキップ (repo={}, lane={}, session={})",
                self.target.repo,
                self.target.lane,
                self.target.session
            );
            return None;
        }
        let this = Arc::clone(self);
        let cancel = self.cancel_token.clone();
        Some(tokio::spawn(async move {
            let _guard = InFlightGuard(Arc::clone(&this.in_flight));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = this.process_completed_turn(snapshot, turn_count, now_secs) => {}
            }
        }))
    }

    /// `vp lane rename --auto`（手動）— いま 1 回だけ命名する（クールダウン・話題判定なし）。
    /// `force` は Manual も上書きする（人が明示的に `--auto` を打った時だけ）。`dry_run` は保存しない。
    pub(crate) async fn name_now(
        &self,
        snapshot: CompletedTurnSnapshot,
        force: bool,
        dry_run: bool,
        why: &str,
    ) -> AutoTitleOutcome {
        self.name_now_inner(snapshot, force, dry_run, why, false)
            .await
    }

    /// 人が頼んでいない背景の命名（handoff の種まき）。SLM が答えられなくても chain は
    /// `Failed` にせず静かにスキップする（戻り値は従来どおり `Failed` だが、呼び出し側は `Applied` 以外を無視する）。
    pub(crate) async fn name_now_background(
        &self,
        snapshot: CompletedTurnSnapshot,
        why: &str,
    ) -> AutoTitleOutcome {
        self.name_now_inner(snapshot, false, false, why, true).await
    }

    async fn name_now_inner(
        &self,
        snapshot: CompletedTurnSnapshot,
        force: bool,
        dry_run: bool,
        why: &str,
        quiet_on_infer_failure: bool,
    ) -> AutoTitleOutcome {
        if self.cancel_token.is_cancelled() {
            return AutoTitleOutcome::Failed("session が閉じられました".to_string());
        }
        let entry = self.load_entry().await;
        let current = entry.as_ref().and_then(|e| e.title.clone());
        if !force
            && entry.as_ref().and_then(|e| e.effective_title_origin()) == Some(TitleOrigin::Manual)
        {
            return AutoTitleOutcome::Failed(
                "手動で付けた名前は保護されています（上書きするなら --force）".to_string(),
            );
        }
        let trace = self.begin_trace(why, &snapshot);
        let generated = tokio::select! {
            biased;
            () = self.cancel_token.cancelled() => {
                if let Some(t) = trace {
                    t.fail("session が閉じられました");
                }
                return AutoTitleOutcome::Failed("session が閉じられました".to_string());
            }
            res = self.generate_traced(trace.as_ref(), &snapshot, current.as_deref()) => res,
        };
        let title = match generated {
            Ok(title) => title,
            Err(why) => {
                let reason = format!(
                    "日本語タイトルを得られません: {why}（vp bokka status で推論先と頭脳を確認）"
                );
                if quiet_on_infer_failure {
                    self.skip_quietly(trace, &why);
                } else if let Some(t) = trace {
                    t.fail(&reason);
                }
                return AutoTitleOutcome::Failed(reason);
            }
        };
        if let Some(t) = trace.as_ref() {
            t.step(&format!("候補: {title}"));
        }
        if dry_run {
            if let Some(t) = trace {
                t.finish(&format!("dry-run（保存しない）: {title}"));
            }
            return AutoTitleOutcome::Proposed(title);
        }
        let saved = if force {
            self.persist_forced_title(title.clone()).await
        } else {
            self.persist_auto_title(title.clone()).await
        };
        if saved {
            if let Some(t) = trace {
                t.finish(&format!("→ {title}"));
            }
            self.mark_named(unix_now_secs(), &snapshot, None, None);
            if let Some(notify) = &self.on_updated {
                notify();
            }
            AutoTitleOutcome::Applied(title)
        } else {
            if let Some(t) = trace {
                t.finish(&format!("変更なし（同じ名前 / 保護）: {title}"));
            }
            AutoTitleOutcome::Proposed(title)
        }
    }

    async fn load_entry(&self) -> Option<session_registry::SessionEntry> {
        let target = self.target.clone();
        tokio::task::spawn_blocking(move || {
            session_registry::load_in(
                &target.state_dir,
                &target.repo,
                &target.lane,
                &target.default_agent,
            )
            .sessions
            .into_iter()
            .find(|s| s.key == target.session)
        })
        .await
        .ok()
        .flatten()
    }

    fn mark_named(
        &self,
        now_secs: u64,
        snapshot: &CompletedTurnSnapshot,
        embedding: Option<Vec<f32>>,
        branch_stage: Option<String>,
    ) {
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        let turn = phase.turn_count;
        phase.last_named_turn = Some(turn);
        phase.last_named_at_secs = Some(now_secs);
        phase.last_named_snapshot = Some(snapshot.recent_text.clone());
        phase.last_named_embedding = embedding;
        if branch_stage.is_some() {
            phase.last_named_branch_stage = branch_stage;
        }
    }

    async fn process_completed_turn(
        &self,
        snapshot: CompletedTurnSnapshot,
        turn_count: usize,
        now_secs: u64,
    ) {
        let roles = self.roles();
        if !roles.is_effective(vp_bokka::BokkaRole::SessionNaming) {
            return;
        }
        let target = self.target.clone();
        let state_read = tokio::task::spawn_blocking(move || {
            let reg = session_registry::load_in(
                &target.state_dir,
                &target.repo,
                &target.lane,
                &target.default_agent,
            );
            let entry = reg.sessions.into_iter().find(|s| s.key == target.session);
            let branch_stage = target.cwd.as_deref().and_then(detect_branch_stage_in);
            (entry, branch_stage)
        })
        .await;

        let Ok((Some(entry), current_branch_stage)) = state_read else {
            return;
        };

        let origin = entry.effective_title_origin();
        if origin == Some(TitleOrigin::Manual) {
            return;
        }

        // ① 初回命名（無題）
        if origin.is_none() {
            let trace = self.begin_trace("初回命名", &snapshot);
            let new_title = match self.generate_traced(trace.as_ref(), &snapshot, None).await {
                Ok(title) => title,
                Err(why) => {
                    self.skip_quietly(trace, &why);
                    return;
                }
            };
            if let Some(t) = trace.as_ref() {
                t.step(&format!("候補: {new_title}"));
            }
            let saved = self.persist_auto_title(new_title.clone()).await;
            if let Some(t) = trace {
                if saved {
                    t.finish(&format!("→ {new_title}"));
                } else {
                    t.finish(&format!("保存せず（保護 / 同値）: {new_title}"));
                }
            }
            if saved {
                {
                    let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
                    phase.last_named_turn = Some(turn_count);
                    phase.last_named_at_secs = Some(now_secs);
                    phase.last_named_snapshot = Some(snapshot.recent_text.clone());
                    phase.last_named_embedding = None;
                    phase.last_named_branch_stage = current_branch_stage;
                }
                if let Some(notify) = &self.on_updated {
                    notify();
                }
                // UI 反映後に best-effort でベースライン embedding を計算してキャッシュする。
                if let Some(emb) = self.infer.embed_text(&snapshot.recent_text).await {
                    let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
                    if phase.last_named_turn == Some(turn_count) {
                        phase.last_named_embedding = Some(emb);
                    }
                }
            }
            return;
        }

        // ② フェーズ追従更新（Auto）— 「話題の変化を検知」を任せている時だけ。
        if !roles.is_effective(vp_bokka::BokkaRole::TopicShift) {
            return;
        }
        let (last_turn, last_at, prev_snapshot, prev_embedding, prev_branch_stage) = {
            let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
            if phase.last_named_turn.is_none() {
                // daemon 再起動後など初回観測時は現在の状態をベースラインとして記録し、
                // 再起動直後の 1 ターン目で勝手に上書きしない。
                phase.last_named_turn = Some(turn_count);
                phase.last_named_at_secs = Some(now_secs);
                phase.last_named_snapshot = Some(snapshot.recent_text.clone());
                phase.last_named_branch_stage = current_branch_stage;
                return;
            }
            (
                phase.last_named_turn.unwrap_or(0),
                phase.last_named_at_secs.unwrap_or(0),
                phase.last_named_snapshot.clone(),
                phase.last_named_embedding.clone(),
                phase.last_named_branch_stage.clone(),
            )
        };

        let branch_stage_changed = prev_branch_stage != current_branch_stage
            && (prev_branch_stage.is_some() || current_branch_stage.is_some());
        let turns_since = turn_count.saturating_sub(last_turn);
        let elapsed_secs = now_secs.saturating_sub(last_at);

        if !branch_stage_changed
            && (turns_since < self.policy.min_turns_between_updates
                || elapsed_secs < self.policy.min_elapsed_secs_between_updates)
        {
            return;
        }

        let mut curr_embedding: Option<Vec<f32>> = None;
        let should_rename = if branch_stage_changed {
            true
        } else {
            curr_embedding = self.infer.embed_text(&snapshot.recent_text).await;
            let resolved_prev_emb = match prev_embedding {
                Some(emb) => Some(emb),
                None => match prev_snapshot.as_deref() {
                    Some(prev_text) if curr_embedding.is_some() => {
                        let emb = self.infer.embed_text(prev_text).await;
                        if let Some(ref e) = emb {
                            let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
                            if phase.last_named_turn == Some(last_turn) {
                                phase.last_named_embedding = Some(e.clone());
                            }
                        }
                        emb
                    }
                    _ => None,
                },
            };

            match (resolved_prev_emb.as_deref(), curr_embedding.as_deref()) {
                (Some(prev_e), Some(curr_e)) => match cosine_similarity(prev_e, curr_e) {
                    Some(sim) => sim < self.policy.embed_similarity_threshold,
                    None => false,
                },
                _ => match prev_snapshot.as_deref() {
                    Some(prev_text) => {
                        bigram_jaccard_similarity(prev_text, &snapshot.recent_text)
                            < self.policy.bigram_jaccard_threshold
                    }
                    None => false,
                },
            }
        };

        if !should_rename {
            return;
        }

        let why = if branch_stage_changed {
            "ブランチの段が変化"
        } else {
            "話題の変化を検知"
        };
        let trace = self.begin_trace(why, &snapshot);
        let new_title = match self
            .generate_traced(trace.as_ref(), &snapshot, entry.title.as_deref())
            .await
        {
            Ok(title) => title,
            Err(why) => {
                self.skip_quietly(trace, &why);
                return;
            }
        };
        if let Some(t) = trace.as_ref() {
            t.step(&format!("候補: {new_title}"));
        }

        let same_as_before = entry.title.as_deref() == Some(new_title.as_str());
        let saved = self.persist_auto_title(new_title.clone()).await;
        if let Some(t) = trace {
            if saved {
                t.finish(&format!("→ {new_title}"));
            } else {
                t.finish(&format!("変更なし: {new_title}"));
            }
        }
        if saved {
            {
                let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
                phase.last_named_turn = Some(turn_count);
                phase.last_named_at_secs = Some(now_secs);
                phase.last_named_snapshot = Some(snapshot.recent_text.clone());
                phase.last_named_embedding = curr_embedding.clone();
                phase.last_named_branch_stage = current_branch_stage;
            }
            if let Some(notify) = &self.on_updated {
                notify();
            }
            if curr_embedding.is_none()
                && let Some(emb) = self.infer.embed_text(&snapshot.recent_text).await
            {
                let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
                if phase.last_named_turn == Some(turn_count) {
                    phase.last_named_embedding = Some(emb);
                }
            }
        } else if same_as_before {
            // 同値タイトルが返った場合はクールダウン基点を進めて毎ターン連打を防ぐ。
            let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
            phase.last_named_turn = Some(turn_count);
            phase.last_named_at_secs = Some(now_secs);
            phase.last_named_snapshot = Some(snapshot.recent_text);
            if curr_embedding.is_some() {
                phase.last_named_embedding = curr_embedding;
            }
            phase.last_named_branch_stage = current_branch_stage;
        }
    }

    async fn persist_auto_title(&self, title: String) -> bool {
        self.persist_with(title, false).await
    }

    async fn persist_forced_title(&self, title: String) -> bool {
        self.persist_with(title, true).await
    }

    async fn persist_with(&self, title: String, force: bool) -> bool {
        if self.cancel_token.is_cancelled() {
            return false;
        }
        let target = self.target.clone();
        let cancel = self.cancel_token.clone();
        match tokio::task::spawn_blocking(move || {
            if force {
                session_registry::set_auto_title_forced_checked_in(
                    &target.state_dir,
                    &target.repo,
                    &target.lane,
                    &target.default_agent,
                    target.session,
                    &title,
                    || cancel.is_cancelled(),
                )
            } else {
                session_registry::set_auto_title_checked_in(
                    &target.state_dir,
                    &target.repo,
                    &target.lane,
                    &target.default_agent,
                    target.session,
                    &title,
                    || cancel.is_cancelled(),
                )
            }
        })
        .await
        {
            Ok(Ok(saved)) => {
                if saved {
                    self.sync_engine_title();
                }
                saved
            }
            Ok(Err(e)) => {
                tracing::debug!("session_title_watcher: auto title 保存失敗: {e}");
                false
            }
            Err(e) => {
                tracing::debug!("session_title_watcher: auto title 保存タスク失敗: {e}");
                false
            }
        }
    }
}

pub(crate) fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn test_target(dir: &Path, cwd: Option<PathBuf>) -> SessionTitleTarget {
        SessionTitleTarget {
            state_dir: dir.to_path_buf(),
            repo: "vp".to_string(),
            lane: "lead".to_string(),
            default_agent: "claude".to_string(),
            session: 1,
            cwd,
        }
    }

    struct FakeInfer {
        titles: Mutex<VecDeque<Option<String>>>,
        embeddings: Mutex<VecDeque<Option<Vec<f32>>>>,
        chat_calls: AtomicUsize,
        embed_calls: AtomicUsize,
        gate: Option<Arc<tokio::sync::Notify>>,
        entered: Option<Arc<tokio::sync::Notify>>,
    }

    impl FakeInfer {
        fn new(titles: Vec<Option<&str>>, embeddings: Vec<Option<Vec<f32>>>) -> Arc<Self> {
            Arc::new(Self {
                titles: Mutex::new(titles.into_iter().map(|t| t.map(str::to_string)).collect()),
                embeddings: Mutex::new(embeddings.into_iter().collect()),
                chat_calls: AtomicUsize::new(0),
                embed_calls: AtomicUsize::new(0),
                gate: None,
                entered: None,
            })
        }

        fn gated(
            titles: Vec<Option<&str>>,
            entered: Arc<tokio::sync::Notify>,
            gate: Arc<tokio::sync::Notify>,
        ) -> Arc<Self> {
            Arc::new(Self {
                titles: Mutex::new(titles.into_iter().map(|t| t.map(str::to_string)).collect()),
                embeddings: Mutex::new(VecDeque::new()),
                chat_calls: AtomicUsize::new(0),
                embed_calls: AtomicUsize::new(0),
                gate: Some(gate),
                entered: Some(entered),
            })
        }
    }

    #[async_trait::async_trait]
    impl LocalTitleInfer for FakeInfer {
        async fn generate_title(
            &self,
            _prompt_context: &str,
            _current_title: Option<&str>,
            _strict_japanese: bool,
        ) -> Option<String> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(entered) = &self.entered {
                entered.notify_one();
            }
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            let raw = self.titles.lock().unwrap().pop_front().flatten()?;
            sanitize_generated_title(&raw)
        }

        async fn embed_text(&self, _text: &str) -> Option<Vec<f32>> {
            self.embed_calls.fetch_add(1, Ordering::SeqCst);
            self.embeddings.lock().unwrap().pop_front().flatten()
        }
    }

    #[test]
    fn loopback_guard_accepts_loopback_and_rejects_external_hosts() {
        for ok in [
            "http://127.0.0.1:1234",
            "http://127.0.0.1:1234/",
            "http://localhost:11434",
            "http://LOCALHOST:1234",
            "http://[::1]:1234",
            "https://127.0.0.1:8443",
        ] {
            assert!(
                validate_loopback_base_url(ok).is_some(),
                "loopback URL は許可されるべき: {ok}"
            );
        }
        for bad in [
            "",
            "not-a-url",
            "https://api.openai.com",
            "http://192.168.1.10:1234",
            "http://10.0.0.1:1234",
            "http://127.0.0.1@evil.example:1234",
            "http://user:pass@127.0.0.1:1234",
            "http://localhost.evil.example:1234",
            "ftp://127.0.0.1:1234",
            "file:///etc/passwd",
            "http://127.0.0.1:1234?redirect=https://evil.example",
            "http://127.0.0.1:1234#frag",
        ] {
            assert!(
                validate_loopback_base_url(bad).is_none(),
                "非 loopback / 不正 URL は拒否されるべき: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn non_loopback_http_client_is_noop_without_network() {
        let client = LocalHttpInferClient::new(WatcherConfig {
            enabled: true,
            base_url: "https://api.openai.com".to_string(),
            follow_resident: false,
            chat_model_override: Some("gpt-4o".to_string()),
            embed_model_override: Some("text-embedding-3-small".to_string()),
        });
        assert!(client.endpoint.is_none());
        assert_eq!(client.generate_title("hello", None, false).await, None);
        assert_eq!(client.embed_text("hello").await, None);
    }

    #[test]
    fn model_selection_prefers_plamo_then_qwen_gemma_and_excludes_embeddings() {
        let with_plamo = vec![
            "text-embedding-nomic-embed-text-v1.5".to_string(),
            "qwen2.5-7b-instruct".to_string(),
            "way-sft-plamo-3-8b-chat".to_string(),
        ];
        assert_eq!(
            select_chat_model(&with_plamo).as_deref(),
            Some("way-sft-plamo-3-8b-chat")
        );
        assert_eq!(
            select_embed_model(&with_plamo).as_deref(),
            Some("text-embedding-nomic-embed-text-v1.5")
        );

        let with_qwen_gemma = vec![
            "bge-m3".to_string(),
            "llama-3.2-3b".to_string(),
            "gemma-3-4b-it".to_string(),
        ];
        assert_eq!(
            select_chat_model(&with_qwen_gemma).as_deref(),
            Some("gemma-3-4b-it")
        );

        let fallback = vec![
            "nomic-embed-text".to_string(),
            "mistral-7b-instruct".to_string(),
        ];
        assert_eq!(
            select_chat_model(&fallback).as_deref(),
            Some("mistral-7b-instruct")
        );

        let only_embed = vec!["nomic-embed-text".to_string()];
        assert_eq!(select_chat_model(&only_embed), None);
    }

    #[test]
    fn sanitize_generated_title_strips_think_quotes_punctuation_and_clamps_to_display_width() {
        assert_eq!(
            sanitize_generated_title(
                "<think>まず考える\n長い思考</think>\n「セッション自動命名の実装。」"
            ),
            Some("セッション自動命名の実装".to_string())
        );
        assert_eq!(
            sanitize_generated_title("<THINK>unclosed thought only"),
            None
        );
        assert_eq!(
            sanitize_generated_title("タイトル: `認証ミドルウェア改修`！\n2行目の補足"),
            Some("認証ミドルウェア改修".to_string())
        );
        let long =
            sanitize_generated_title("セッションタイトル自動更新とフェーズ追従機能の実装確認")
                .expect("clamped");
        assert!(
            title_display_width(&long) <= MAX_AUTO_TITLE_DISPLAY_WIDTH,
            "表示幅上限以内: {long} (width={})",
            title_display_width(&long)
        );
        assert!(
            !long.ends_with(['と', 'の', 'を', 'に', 'で', 'が', 'は']),
            "末尾が助詞でブツ切れにならない: {long}"
        );
        assert_eq!(sanitize_generated_title("『』「」。。。"), None);
        assert_eq!(sanitize_generated_title("   \n\t  "), None);
    }

    #[test]
    fn turn_window_cleans_system_reminders_wire_boilerplate_and_dedups() {
        let mut w = SessionTurnWindow::default();
        w.record_user_prompt(
            "<system-reminder>[VP wire] 未読が 1 件</system-reminder>\n\n📨 wire: command が届いています。 mcp__vantage-point__wire_recv で受信してください。",
        );
        w.record_assistant_chunk("確認しました。");
        assert!(
            w.complete_turn().is_none(),
            "wire 定型文のみは実質発話とみなさない"
        );

        w.record_user_prompt(
            "<system-reminder>hook</system-reminder>\n\nセッション自動命名を実装して",
        );
        // submit_chat と UserMessage の二重到着を想定
        w.record_user_prompt("セッション自動命名を実装して");
        w.record_codex_message("m1", "了解、", true);
        w.record_codex_message("m1", "了解しました。設計から始めます。", false);
        let snap = w.complete_turn().expect("実質ターンが成立");
        assert_eq!(
            snap.recent_text,
            "User: セッション自動命名を実装して\nAssistant: 了解しました。設計から始めます。"
        );
    }

    #[tokio::test]
    async fn initial_auto_naming_sets_auto_title_and_triggers_notifier() {
        let tmp = tempfile::tempdir().unwrap();
        let infer = FakeInfer::new(
            vec![Some("<think>ok</think>\n「自動命名の実装。」")],
            vec![Some(vec![1.0, 0.0])],
        );
        let notify_count = Arc::new(AtomicUsize::new(0));
        let n = Arc::clone(&notify_count);
        let handle = Arc::new(SessionTitleHandle::with_components(
            test_target(tmp.path(), None),
            WatcherPolicy::default(),
            infer.clone(),
            Some(Arc::new(move || {
                n.fetch_add(1, Ordering::SeqCst);
            })),
            true,
        ));

        handle.record_user_prompt("セッション自動命名を作って");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "了解しました、実装します。".into(),
        });
        handle.on_turn_completed_at(1000).unwrap().await.unwrap();

        let reg = session_registry::load_in(tmp.path(), "vp", "lead", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("自動命名の実装"));
        assert_eq!(reg.sessions[0].title_origin, Some(TitleOrigin::Auto));
        assert_eq!(notify_count.load(Ordering::SeqCst), 1);
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn manual_title_and_toctou_are_strictly_protected() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. 既存 Manual タイトルでは推論自体を呼ばない
        session_registry::set_title_in(
            tmp.path(),
            "vp",
            "lead",
            "claude",
            Some(1),
            Some("手動固定名"),
        )
        .unwrap();
        let infer = FakeInfer::new(vec![Some("上書きタイトル")], vec![]);
        let handle = Arc::new(SessionTitleHandle::with_components(
            test_target(tmp.path(), None),
            WatcherPolicy::default(),
            infer.clone(),
            None,
            true,
        ));
        handle.record_user_prompt("作業開始");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "はい".into(),
        });
        handle.on_turn_completed_at(1000).unwrap().await.unwrap();
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 0);

        // 2. TOCTOU: 無題で推論開始 → 推論完了前にユーザーが手動命名 → 上書きされず notifier も発火しない
        session_registry::set_title_in(tmp.path(), "vp", "lead", "claude", Some(1), None).unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Notify::new());
        let infer_gated = FakeInfer::gated(
            vec![Some("遅れて来た自動名")],
            entered.clone(),
            gate.clone(),
        );
        let notify_count = Arc::new(AtomicUsize::new(0));
        let n = Arc::clone(&notify_count);
        let handle2 = Arc::new(SessionTitleHandle::with_components(
            test_target(tmp.path(), None),
            WatcherPolicy::default(),
            infer_gated,
            Some(Arc::new(move || {
                n.fetch_add(1, Ordering::SeqCst);
            })),
            true,
        ));
        handle2.record_user_prompt("バグ調査して");
        handle2.observe_live_event(&ConversationEvent::MessageChunk {
            text: "調べます".into(),
        });
        let job = handle2.on_turn_completed_at(2000).unwrap();
        entered.notified().await;
        // 推論の途中でユーザーが手動命名する
        session_registry::set_title_in(
            tmp.path(),
            "vp",
            "lead",
            "claude",
            Some(1),
            Some("割り込み手動名"),
        )
        .unwrap();
        gate.notify_one();
        job.await.unwrap();

        let reg = session_registry::load_in(tmp.path(), "vp", "lead", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("割り込み手動名"));
        assert_eq!(reg.sessions[0].title_origin, Some(TitleOrigin::Manual));
        assert_eq!(notify_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cooldown_and_embedding_similarity_control_phase_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let infer = FakeInfer::new(
            vec![Some("初期設計の相談"), Some("デプロイ手順の確認")],
            vec![
                Some(vec![1.0, 0.0]),   // 初回ベースライン
                Some(vec![0.95, 0.31]), // 類似度 ~0.95 (>= 0.78) → 維持
                Some(vec![0.0, 1.0]),   // 類似度 0.0 (< 0.78) → 更新
            ],
        );
        let notify_count = Arc::new(AtomicUsize::new(0));
        let n = Arc::clone(&notify_count);
        let handle = Arc::new(SessionTitleHandle::with_components(
            test_target(tmp.path(), None),
            WatcherPolicy::default(),
            infer.clone(),
            Some(Arc::new(move || {
                n.fetch_add(1, Ordering::SeqCst);
            })),
            true,
        ));

        let run_turn = |h: &Arc<SessionTitleHandle>, u: &str, a: &str, t: u64| {
            let h = Arc::clone(h);
            let u = u.to_string();
            let a = a.to_string();
            async move {
                h.record_user_prompt(&u);
                h.observe_live_event(&ConversationEvent::MessageChunk { text: a });
                h.on_turn_completed_at(t).unwrap().await.unwrap();
            }
        };

        // Turn 1 (t=1000): 初回命名
        run_turn(&handle, "設計しよう", "案を出します", 1000).await;
        assert_eq!(
            session_registry::load_in(tmp.path(), "vp", "lead", "claude").sessions[0]
                .title
                .as_deref(),
            Some("初期設計の相談")
        );

        // Turn 2 (t=1300): 時間OK(300s) だがターン不足(1 < 3) → クールダウン抑止
        run_turn(&handle, "続き1", "はい1", 1300).await;
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 1);
        assert_eq!(infer.embed_calls.load(Ordering::SeqCst), 1);

        // Turn 3 (t=1400): ターン不足(2 < 3) → 抑止
        run_turn(&handle, "続き2", "はい2", 1400).await;
        assert_eq!(infer.embed_calls.load(Ordering::SeqCst), 1);

        // Turn 4 (t=1100? いや経過不足テスト用に 1120 -> 120s < 180s): ターンOK(3) だが時間不足 → 抑止
        run_turn(&handle, "続き3", "はい3", 1120).await;
        assert_eq!(infer.embed_calls.load(Ordering::SeqCst), 1);

        // Turn 5 (t=1200): ターンOK(4 >= 3) かつ時間OK(200s >= 180s) → Embedding 類似度高(0.95)なので維持
        run_turn(&handle, "設計の細部", "続けます", 1200).await;
        assert_eq!(infer.embed_calls.load(Ordering::SeqCst), 2);
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            session_registry::load_in(tmp.path(), "vp", "lead", "claude").sessions[0]
                .title
                .as_deref(),
            Some("初期設計の相談")
        );

        // Turn 6 (t=1250): Embedding 類似度低(0.0 < 0.78) → 再命名発火！
        run_turn(&handle, "デプロイしよう", "本番手順です", 1250).await;
        assert_eq!(infer.embed_calls.load(Ordering::SeqCst), 3);
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            session_registry::load_in(tmp.path(), "vp", "lead", "claude").sessions[0]
                .title
                .as_deref(),
            Some("デプロイ手順の確認")
        );
        assert_eq!(notify_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn fallback_bigram_jaccard_updates_only_on_large_topic_shift() {
        let tmp = tempfile::tempdir().unwrap();
        // Embedding はすべて None（未ロード環境）
        let infer = FakeInfer::new(
            vec![Some("DB接続の調査"), Some("CSSレイアウト調整")],
            vec![],
        );
        let handle = Arc::new(SessionTitleHandle::with_components(
            test_target(tmp.path(), None),
            WatcherPolicy {
                min_turns_between_updates: 1,
                min_elapsed_secs_between_updates: 10,
                ..WatcherPolicy::default()
            },
            infer.clone(),
            None,
            true,
        ));

        // Turn 1: 初回命名
        handle.record_user_prompt("SurrealDB の接続タイムアウト原因を調査して");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "SurrealDB の接続タイムアウトのログを確認します。".into(),
        });
        handle.on_turn_completed_at(100).unwrap().await.unwrap();
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 1);

        // Turn 2: ほぼ同じ話題 → Jaccard 高で維持
        handle.record_user_prompt("SurrealDB の接続タイムアウト設定を確認して");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "SurrealDB の接続タイムアウト設定は 30 秒でした。".into(),
        });
        handle.on_turn_completed_at(200).unwrap().await.unwrap();
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 1);

        // Turn 3: 全く別の話題 → Jaccard 低で更新
        handle.record_user_prompt("サイドバーの余白とフォント配色を直したい");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "Flexbox の gap とパレット変数を調整します。".into(),
        });
        handle.on_turn_completed_at(300).unwrap().await.unwrap();
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            session_registry::load_in(tmp.path(), "vp", "lead", "claude").sessions[0]
                .title
                .as_deref(),
            Some("CSSレイアウト調整")
        );
    }

    #[tokio::test]
    async fn branch_stage_transition_bypasses_cooldown_and_updates_immediately() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("worktree");
        let git_dir = repo_dir.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/spike/title-exp\n").unwrap();

        let infer = FakeInfer::new(
            vec![
                Some("タイトル自動命名の調査"),
                Some("タイトル自動命名の実装"),
            ],
            vec![],
        );
        let handle = Arc::new(SessionTitleHandle::with_components(
            test_target(tmp.path(), Some(repo_dir.clone())),
            WatcherPolicy::default(), // 3 turns / 180s
            infer.clone(),
            None,
            true,
        ));

        // Turn 1 (spike/): 初回命名
        handle.record_user_prompt("まずは挙動を探ろう");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "調査します".into(),
        });
        handle.on_turn_completed_at(1000).unwrap().await.unwrap();
        assert_eq!(
            session_registry::load_in(tmp.path(), "vp", "lead", "claude").sessions[0]
                .title
                .as_deref(),
            Some("タイトル自動命名の調査")
        );

        // ブランチ段を spike/ → wip/ に遷移
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/wip/title-exp\n").unwrap();

        // わずか 1 ターン・10 秒後でもクールダウン即解除で更新される
        handle.record_user_prompt("実装に入ろう");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "コードを書きます".into(),
        });
        handle.on_turn_completed_at(1010).unwrap().await.unwrap();
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            session_registry::load_in(tmp.path(), "vp", "lead", "claude").sessions[0]
                .title
                .as_deref(),
            Some("タイトル自動命名の実装")
        );
    }

    #[tokio::test]
    async fn in_flight_guard_prevents_concurrent_inference() {
        let tmp = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Notify::new());
        let infer = FakeInfer::gated(
            vec![Some("1本目のタイトル"), Some("2本目")],
            entered.clone(),
            gate.clone(),
        );
        let handle = Arc::new(SessionTitleHandle::with_components(
            test_target(tmp.path(), None),
            WatcherPolicy::default(),
            infer.clone(),
            None,
            true,
        ));

        handle.record_user_prompt("質問1");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "回答1".into(),
        });
        let first = handle.on_turn_completed_at(100).unwrap();
        entered.notified().await;

        handle.record_user_prompt("質問2");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "回答2".into(),
        });
        assert!(
            handle.on_turn_completed_at(105).is_none(),
            "in-flight 中は 2 本目を起動しない"
        );

        gate.notify_one();
        first.await.unwrap();
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mock_http_server_e2e_and_timeout_noop() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };

        let embed_seq = Arc::new(AtomicUsize::new(0));
        let embed_seq_c = Arc::clone(&embed_seq);
        let chat_seq = Arc::new(AtomicUsize::new(0));
        let chat_seq_c = Arc::clone(&chat_seq);

        let app = Router::new()
            .route(
                "/v1/models",
                get(|| async {
                    Json(serde_json::json!({
                        "data": [
                            {"id": "nomic-embed-text-v1.5"},
                            {"id": "way-sft-plamo-3-8b-chat"}
                        ]
                    }))
                }),
            )
            .route(
                "/v1/embeddings",
                post(move || {
                    let seq = Arc::clone(&embed_seq_c);
                    async move {
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        let vec = if n == 0 {
                            vec![1.0, 0.0]
                        } else {
                            vec![0.0, 1.0]
                        };
                        Json(serde_json::json!({
                            "data": [{"embedding": vec}]
                        }))
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<serde_json::Value>| {
                    let seq = Arc::clone(&chat_seq_c);
                    async move {
                        assert_eq!(body["model"], "way-sft-plamo-3-8b-chat");
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        let content = if n == 0 {
                            "<think>分析</think>\n「ローカル推論の検証。」"
                        } else {
                            "「PR作成と最終確認」"
                        };
                        Json(serde_json::json!({
                            "choices": [{"message": {"content": content}}]
                        }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let client = Arc::new(LocalHttpInferClient::new(WatcherConfig {
            enabled: true,
            base_url: format!("http://{addr}"),
            follow_resident: false,
            chat_model_override: None,
            embed_model_override: None,
        }));
        let handle = Arc::new(SessionTitleHandle::with_components(
            test_target(tmp.path(), None),
            WatcherPolicy {
                min_turns_between_updates: 1,
                min_elapsed_secs_between_updates: 10,
                ..WatcherPolicy::default()
            },
            client,
            None,
            true,
        ));

        handle.record_user_prompt("ローカル推論を検証しよう");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "了解、モックサーバで検証します。".into(),
        });
        handle.on_turn_completed_at(100).unwrap().await.unwrap();
        assert_eq!(
            session_registry::load_in(tmp.path(), "vp", "lead", "claude").sessions[0]
                .title
                .as_deref(),
            Some("ローカル推論の検証")
        );

        handle.record_user_prompt("そろそろ PR を作ろう");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "Draft PR を用意します。".into(),
        });
        handle.on_turn_completed_at(200).unwrap().await.unwrap();
        assert_eq!(
            session_registry::load_in(tmp.path(), "vp", "lead", "claude").sessions[0]
                .title
                .as_deref(),
            Some("PR作成と最終確認")
        );
        server.abort();

        // タイムアウト時は静かに None no-op
        let slow_app = Router::new().route(
            "/v1/models",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Json(serde_json::json!({"data": []}))
            }),
        );
        let slow_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        let slow_server = tokio::spawn(async move {
            let _ = axum::serve(slow_listener, slow_app).await;
        });
        let timeout_client = LocalHttpInferClient::with_timeouts(
            WatcherConfig {
                enabled: true,
                base_url: format!("http://{slow_addr}"),
                follow_resident: false,
                chat_model_override: None,
                embed_model_override: None,
            },
            Duration::from_millis(30),
            Duration::from_millis(30),
            Duration::from_millis(30),
        );
        assert_eq!(
            timeout_client.generate_title("hello", None, false).await,
            None
        );
        assert_eq!(timeout_client.embed_text("hello").await, None);
        slow_server.abort();
    }

    #[tokio::test]
    async fn cancel_aborts_in_flight_inference_without_writing_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Notify::new());
        let infer = FakeInfer::gated(vec![Some("ゾンビタイトル")], entered.clone(), gate.clone());
        let notify_count = Arc::new(AtomicUsize::new(0));
        let n = Arc::clone(&notify_count);
        let handle = Arc::new(SessionTitleHandle::with_components(
            test_target(tmp.path(), None),
            WatcherPolicy::default(),
            infer,
            Some(Arc::new(move || {
                n.fetch_add(1, Ordering::SeqCst);
            })),
            true,
        ));

        handle.record_user_prompt("作業開始");
        handle.observe_live_event(&ConversationEvent::MessageChunk {
            text: "了解".into(),
        });
        let job = handle.on_turn_completed_at(100).unwrap();
        entered.notified().await;

        // 推論中に lane remove / engine drop 相当の cancel() を呼ぶ
        handle.cancel();
        job.await.unwrap();

        assert!(
            !session_registry::exists_in(tmp.path(), "vp", "lead"),
            "cancel 後に削除済み lane の registry ファイルを生成しないこと"
        );
        assert_eq!(notify_count.load(Ordering::SeqCst), 0);
        assert!(
            handle.on_turn_completed_at(200).is_none(),
            "cancel 後は新しい推論タスクも起動しない"
        );
    }

    // ── bokka-resident / session-title-chain（mem_1Ci2rYxzLAiSW61o1UQz6p / mem_1Ci2qfyCZpKQ8eNEXnoMT6）──

    fn snapshot(text: &str) -> CompletedTurnSnapshot {
        CompletedTurnSnapshot {
            window_text: text.to_string(),
            recent_text: text.to_string(),
        }
    }

    #[test]
    fn contains_japanese_detects_kana_and_kanji_only() {
        assert!(contains_japanese("設計"));
        assert!(contains_japanese("ひらがな"));
        assert!(contains_japanese("カタカナ"));
        assert!(contains_japanese("ﾊﾝｶｸ"));
        assert!(contains_japanese("VP の修正"));
        assert!(!contains_japanese("Refactor session title"));
        assert!(!contains_japanese("123 / -"));
        assert!(!contains_japanese(""));
    }

    #[tokio::test]
    async fn japanese_guard_retries_once_with_reinforcement_and_rejects_english_twice() {
        // 1 回目が英語 → 補強指示で 2 回目 → 日本語なら採用。
        let infer = FakeInfer::new(
            vec![Some("Session title chain"), Some("命名チェーンの実装")],
            vec![],
        );
        let got = generate_japanese_title(infer.as_ref(), "ctx", None).await;
        assert_eq!(got.as_deref(), Some("命名チェーンの実装"));
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 2);

        // 1 回目が日本語なら再試行しない。
        let infer = FakeInfer::new(vec![Some("常駐推論の設計")], vec![]);
        assert_eq!(
            generate_japanese_title(infer.as_ref(), "ctx", None)
                .await
                .as_deref(),
            Some("常駐推論の設計")
        );
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 1);

        // 2 回とも英語なら採用しない（英語タイトルで上書きしない）。最大 1 回の再試行で止まる。
        let infer = FakeInfer::new(vec![Some("English only"), Some("Still English")], vec![]);
        assert_eq!(
            generate_japanese_title(infer.as_ref(), "ctx", None).await,
            None
        );
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn title_quality_preserves_development_titles() {
        for title in [
            "creo-ui PR #298 追従",
            "Codex: 起動時エラー調査",
            "PR #1526 レビュー",
            "debug.log ローテ化",
            "agent@machine 別名受理",
        ] {
            assert_eq!(sanitize_generated_title(title).as_deref(), Some(title));
        }
    }

    #[test]
    fn title_quality_rejects_meta_sentences() {
        for title in [
            "rccn,n0m: このAIはAIアシスタント",
            "AIアシスタントです",
            "このAIは作業を支援します",
            "開発を手伝うアシスタントです",
            "AI アシスタントです",
        ] {
            assert_eq!(sanitize_generated_title(title), None, "{title}");
        }
    }

    #[test]
    fn title_quality_rejects_corrupt_prefixes() {
        for title in ["rccn,n0m: 起動時エラー調査", "abc;123: 起動時エラー調査"] {
            assert_eq!(sanitize_generated_title(title), None, "{title}");
        }
    }

    #[test]
    fn title_quality_allows_44_columns_and_clamps_overflow() {
        let title = "あ".repeat(22);
        assert_eq!(
            sanitize_generated_title(&title).as_deref(),
            Some(title.as_str())
        );
        assert_eq!(
            sanitize_generated_title(&"あ".repeat(23)).as_deref(),
            Some(title.as_str())
        );
        let mixed = format!("Codex {}", "あ".repeat(19));
        assert_eq!(
            sanitize_generated_title(&mixed).as_deref(),
            Some(mixed.as_str())
        );
    }

    #[test]
    fn title_quality_prompt_omits_examples_and_15_character_limit() {
        for prompt in [
            SYSTEM_PROMPT.to_string(),
            build_title_user_prompt("会話", None, false),
            build_title_user_prompt("会話", None, true),
        ] {
            assert!(!prompt.contains("15文字"), "{prompt}");
        }
        for example in [
            "右レールのショートカット追加",
            "Codex 起動時エラーの調査",
            "agent@machine 別名受理の実装",
        ] {
            assert!(!SYSTEM_PROMPT.contains(example), "{example}");
        }
        assert!(!SYSTEM_PROMPT.contains("アシスタント"));
    }

    #[test]
    fn title_quality_strips_eos_marker_and_theme_prefix() {
        assert_eq!(
            sanitize_generated_title("現在の作業テーマ：常駐bokkaのスケジューリング機能設計</s>")
                .as_deref(),
            Some("常駐bokkaのスケジューリング機能設計")
        );
        assert_eq!(
            sanitize_generated_title("作業テーマ: Codex と ChatHost のエラー調査。</s>").as_deref(),
            Some("Codex と ChatHost のエラー調査")
        );
    }

    #[test]
    fn chat_completion_request_disables_thinking_and_stops_on_eos() {
        let req = ChatCompletionRequest {
            model: "sarashina",
            temperature: 0.1,
            max_tokens: 64,
            stop: &["</s>"],
            thinking_budget_tokens: Some(0),
            messages: vec![ChatMessage {
                role: "user",
                content: "hi",
            }],
        };
        let v = serde_json::to_value(req).unwrap();
        assert_eq!(v["stop"], serde_json::json!(["</s>"]));
        assert_eq!(v["thinking_budget_tokens"], 0);

        let fallback = ChatCompletionRequest {
            model: "sarashina",
            temperature: 0.1,
            max_tokens: 64,
            stop: &["</s>"],
            thinking_budget_tokens: None,
            messages: vec![ChatMessage {
                role: "user",
                content: "hi",
            }],
        };
        let fv = serde_json::to_value(fallback).unwrap();
        assert!(fv.get("thinking_budget_tokens").is_none());
    }

    #[tokio::test]
    async fn local_http_infer_retries_once_without_thinking_budget_on_http_400() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for reply in [
                (
                    "400 Bad Request",
                    r#"{"error":"unknown field thinking_budget_tokens"}"#,
                ),
                (
                    "200 OK",
                    r#"{"choices":[{"message":{"content":"互換タイトル</s>"}}]}"#,
                ),
            ] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                bodies.push(body);
                let resp = format!(
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.0,
                    reply.1.len(),
                    reply.1
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            bodies
        });

        let client = LocalHttpInferClient::new(WatcherConfig {
            enabled: true,
            base_url: format!("http://{addr}"),
            follow_resident: false,
            chat_model_override: Some("sarashina".into()),
            embed_model_override: None,
        });
        let got = client
            .generate_title_diag("会話", None, false)
            .await
            .unwrap();
        assert_eq!(got, "互換タイトル");

        let bodies = server.await.unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].contains("thinking_budget_tokens"));
        assert!(!bodies[1].contains("thinking_budget_tokens"));
    }

    #[test]
    fn strict_prompt_asks_for_japanese_explicitly() {
        let normal = build_title_user_prompt("会話", Some("旧名"), false);
        let strict = build_title_user_prompt("会話", None, true);
        assert!(normal.contains("現在のタイトル: 旧名"));
        assert!(strict.contains("必ず日本語を含める"));
        assert!(!normal.contains("必ず日本語を含める"));
    }

    #[test]
    fn model_selection_skips_translate_only_plamo_for_naming() {
        let lmstudio = vec![
            "plamo-2-translate".to_string(),
            "way-sft-plamo-3-8b-chat".to_string(),
        ];
        assert_eq!(
            select_chat_model(&lmstudio).as_deref(),
            Some("way-sft-plamo-3-8b-chat")
        );
    }

    fn write_roles(dir: &Path, naming: bool, topic: bool) -> PathBuf {
        let path = dir.join("bokka.kdl");
        vp_bokka::set_role_enabled(&path, vp_bokka::BokkaRole::SessionNaming, naming).unwrap();
        vp_bokka::set_role_enabled(&path, vp_bokka::BokkaRole::TopicShift, topic).unwrap();
        path
    }

    #[tokio::test]
    async fn naming_role_off_skips_inference_entirely() {
        let tmp = tempfile::tempdir().unwrap();
        let roles = write_roles(tmp.path(), false, true);
        let infer = FakeInfer::new(vec![Some("呼ばれない")], vec![]);
        let handle = Arc::new(
            SessionTitleHandle::with_components(
                test_target(tmp.path(), None),
                WatcherPolicy::default(),
                infer.clone(),
                None,
                true,
            )
            .with_roles_path(Some(roles)),
        );
        let task = handle
            .on_external_snapshot_at(snapshot("User: 設計\nAssistant: はい"), 1000)
            .unwrap();
        task.await.unwrap();
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 0);
        let reg = session_registry::load_in(tmp.path(), "vp", "lead", "claude");
        assert_eq!(reg.sessions[0].title, None);
    }

    #[tokio::test]
    async fn topic_shift_role_off_keeps_initial_naming_but_stops_follow_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let roles = write_roles(tmp.path(), true, false);
        let policy = WatcherPolicy {
            min_turns_between_updates: 1,
            min_elapsed_secs_between_updates: 0,
            embed_similarity_threshold: 0.99,
            bigram_jaccard_threshold: 0.99,
        };
        let infer = FakeInfer::new(vec![Some("初回の名前"), Some("二回目の名前")], vec![]);
        let handle = Arc::new(
            SessionTitleHandle::with_components(
                test_target(tmp.path(), None),
                policy,
                infer.clone(),
                None,
                true,
            )
            .with_roles_path(Some(roles)),
        );
        handle
            .on_external_snapshot_at(snapshot("User: 初回\nAssistant: はい"), 1000)
            .unwrap()
            .await
            .unwrap();
        handle
            .on_external_snapshot_at(snapshot("User: 全く別の話題\nAssistant: 了解"), 5000)
            .unwrap()
            .await
            .unwrap();
        let reg = session_registry::load_in(tmp.path(), "vp", "lead", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("初回の名前"));
        assert_eq!(
            infer.chat_calls.load(Ordering::SeqCst),
            1,
            "話題追従は呼ばない"
        );
    }

    #[tokio::test]
    async fn auto_naming_records_session_title_chain_trace() {
        let tmp = tempfile::tempdir().unwrap();
        let store = vp_chains::ChainStore::at(tmp.path().join("chains"));
        let cwd = tmp.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let infer = FakeInfer::new(vec![Some("航跡つきの命名")], vec![]);
        let handle = Arc::new(
            SessionTitleHandle::with_components(
                test_target(tmp.path(), Some(cwd.clone())),
                WatcherPolicy::default(),
                infer,
                None,
                true,
            )
            .with_chain_store(Some(store.clone())),
        );
        handle
            .on_external_snapshot_at(snapshot("User: 航跡\nAssistant: はい"), 1000)
            .unwrap()
            .await
            .unwrap();
        let runs = store.list();
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.chain_id, TITLE_CHAIN_ID);
        assert_eq!(run.slot, TITLE_CHAIN_ID);
        assert!(run.belongs_to(&cwd));
        let labels: Vec<&str> = run.phases.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, TITLE_CHAIN_PHASES.to_vec());
        assert_eq!(
            run.state.label(),
            vp_chains::ChainRunState::Succeeded.label()
        );
        let logs = vp_chains::driver::read_logs(&store, &run.run_id, 50).unwrap();
        assert!(logs.contains("→ 航跡つきの命名"), "logs={logs}");
    }

    #[test]
    fn sanitize_generated_title_strips_markdown_decoration() {
        // 実機ログで先頭の `**` が残った事例。
        assert_eq!(
            sanitize_generated_title("**プロトコル / デーモン").as_deref(),
            Some("プロトコル / デーモン")
        );
        assert_eq!(
            sanitize_generated_title("**命名の改善**").as_deref(),
            Some("命名の改善")
        );
        assert_eq!(
            sanitize_generated_title("__命名の改善__").as_deref(),
            Some("命名の改善")
        );
        assert_eq!(
            sanitize_generated_title("`タイトル`").as_deref(),
            Some("タイトル")
        );
        assert_eq!(
            sanitize_generated_title("# 見出し").as_deref(),
            Some("見出し")
        );
        assert_eq!(
            sanitize_generated_title("## 見出し二").as_deref(),
            Some("見出し二")
        );
        assert_eq!(
            sanitize_generated_title("*強調タイトル*").as_deref(),
            Some("強調タイトル")
        );
        // 本文中の `_` は壊さない。
        assert_eq!(
            sanitize_generated_title("snake_case の整理").as_deref(),
            Some("snake_case の整理")
        );
        // 実機で発生したインラインバッククォート混入 + 英単語混じりタイトルの再現。
        assert_eq!(
            sanitize_generated_title("`World Agent` と `Bokka Base` の分離").as_deref(),
            Some("World Agent と Bokka Base の分離")
        );
        assert_eq!(
            sanitize_generated_title("`World Agent` と **Bokka Base** の画面設計").as_deref(),
            Some("World Agent と Bokka Base の画面設計")
        );
        // 表示幅上限を超える場合は助詞・空白の手前で自然に切る。
        assert_eq!(
            sanitize_generated_title(
                "`World Agent` と `Bokka Base` のセッション切り替え機能の設計と実装"
            )
            .as_deref(),
            Some("World Agent と Bokka Base")
        );
    }

    #[test]
    fn truncate_for_log_flattens_newlines_and_clamps() {
        assert_eq!(truncate_for_log("a\nb\r\nc", 80), "a b  c");
        let long = "あ".repeat(100);
        let got = truncate_for_log(&long, 80);
        assert_eq!(got.chars().count(), 81);
        assert!(got.ends_with('…'));
    }

    #[tokio::test]
    async fn japanese_diag_reports_reason_for_english_only_and_missing_reply() {
        let infer = FakeInfer::new(vec![Some("English only"), Some("Still English")], vec![]);
        let err = generate_japanese_title_diag(infer.as_ref(), "ctx", None)
            .await
            .unwrap_err();
        assert!(err.contains("日本語を含まない"), "err={err}");
        assert!(err.contains("Still English"), "err={err}");

        let infer = FakeInfer::new(vec![None, None], vec![]);
        let err = generate_japanese_title_diag(infer.as_ref(), "ctx", None)
            .await
            .unwrap_err();
        assert!(err.contains("推論先"), "err={err}");
    }

    #[tokio::test]
    async fn auto_naming_failure_skips_quietly_and_keeps_chain_succeeded() {
        let tmp = tempfile::tempdir().unwrap();
        let store = vp_chains::ChainStore::at(tmp.path().join("chains"));
        let infer = FakeInfer::new(vec![Some("English"), Some("Again")], vec![]);
        let handle = Arc::new(
            SessionTitleHandle::with_components(
                test_target(tmp.path(), Some(tmp.path().to_path_buf())),
                WatcherPolicy::default(),
                infer,
                None,
                true,
            )
            .with_chain_store(Some(store.clone())),
        );
        handle
            .on_external_snapshot_at(snapshot("User: x\nAssistant: y"), 1000)
            .unwrap()
            .await
            .unwrap();
        let runs = store.list();
        assert_eq!(runs.len(), 1);
        assert!(
            matches!(runs[0].state, vp_chains::ChainRunState::Succeeded),
            "自動命名の失敗で chain を Failed にしない: {:?}",
            runs[0].state
        );
        let logs = vp_chains::driver::read_logs(&store, &runs[0].run_id, 50).unwrap();
        assert!(logs.contains("スキップ"), "logs={logs}");
        assert!(
            logs.contains("日本語を含まない"),
            "理由がログに残る: {logs}"
        );
    }

    #[tokio::test]
    async fn background_name_now_skips_quietly_when_slm_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let store = vp_chains::ChainStore::at(tmp.path().join("chains"));
        let infer = FakeInfer::new(vec![Some("English"), Some("Again")], vec![]);
        let handle = Arc::new(
            SessionTitleHandle::with_components(
                test_target(tmp.path(), Some(tmp.path().to_path_buf())),
                WatcherPolicy::default(),
                infer,
                None,
                true,
            )
            .with_chain_store(Some(store.clone())),
        );
        let out = handle
            .name_now_background(snapshot("User: x\nAssistant: y"), "handoff の種まき")
            .await;
        assert!(matches!(out, AutoTitleOutcome::Failed(_)));
        let runs = store.list();
        assert!(
            matches!(runs[0].state, vp_chains::ChainRunState::Succeeded),
            "背景命名の失敗で chain を Failed にしない: {:?}",
            runs[0].state
        );
    }

    #[tokio::test]
    async fn manual_name_now_still_fails_with_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let store = vp_chains::ChainStore::at(tmp.path().join("chains"));
        let infer = FakeInfer::new(vec![Some("English"), Some("Again")], vec![]);
        let handle = Arc::new(
            SessionTitleHandle::with_components(
                test_target(tmp.path(), Some(tmp.path().to_path_buf())),
                WatcherPolicy::default(),
                infer,
                None,
                true,
            )
            .with_chain_store(Some(store.clone())),
        );
        let out = handle
            .name_now(snapshot("User: x\nAssistant: y"), false, false, "手動")
            .await;
        match out {
            AutoTitleOutcome::Failed(r) => assert!(r.contains("日本語を含まない"), "r={r}"),
            other => panic!("手動経路は Failed を返す: {other:?}"),
        }
        let runs = store.list();
        assert!(matches!(
            runs[0].state,
            vp_chains::ChainRunState::Failed { .. }
        ));
    }

    #[tokio::test]
    async fn cancelling_in_flight_turn_or_name_now_settles_chain_trace_and_prevents_zombie_registry()
     {
        let tmp = tempfile::tempdir().unwrap();
        let store = vp_chains::ChainStore::at(tmp.path().join("chains"));
        let cwd = tmp.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();

        // 1) on_external_snapshot_at の推論中に cancel() された場合、TitleTrace の Drop が Failed に畳む
        let entered1 = Arc::new(tokio::sync::Notify::new());
        let gate1 = Arc::new(tokio::sync::Notify::new());
        let infer1 = FakeInfer::gated(
            vec![Some("キャンセル後の幽霊名")],
            Arc::clone(&entered1),
            Arc::clone(&gate1),
        );
        let handle1 = Arc::new(
            SessionTitleHandle::with_components(
                test_target(tmp.path(), Some(cwd.clone())),
                WatcherPolicy::default(),
                infer1,
                None,
                true,
            )
            .with_chain_store(Some(store.clone())),
        );
        let task1 = handle1
            .on_external_snapshot_at(snapshot("User: テスト\nAssistant: 応答"), 1000)
            .unwrap();
        entered1.notified().await;
        handle1.cancel();
        session_registry::clear_in(tmp.path(), "vp", "lead").unwrap();
        task1.await.unwrap();

        let runs = store.list();
        assert_eq!(runs.len(), 1);
        assert!(
            matches!(runs[0].state, vp_chains::ChainRunState::Failed { .. }),
            "cancel で中断された外部 run が Running のまま残ってはならない: {:?}",
            runs[0].state
        );
        assert!(
            !tmp.path()
                .join("conversation_sessions/vp__lead.json")
                .exists(),
            "削除済み lane の registry ファイルが復活してはならない"
        );

        // 2) name_now (手動 --auto 等) の推論中に cancel() された場合も gate を待たず即座に中断・Failed 記録する
        let entered2 = Arc::new(tokio::sync::Notify::new());
        let gate2 = Arc::new(tokio::sync::Notify::new());
        let infer2 = FakeInfer::gated(
            vec![Some("種まき幽霊名")],
            Arc::clone(&entered2),
            Arc::clone(&gate2),
        );
        let handle2 = Arc::new(
            SessionTitleHandle::with_components(
                test_target(tmp.path(), Some(cwd)),
                WatcherPolicy::default(),
                infer2,
                None,
                true,
            )
            .with_chain_store(Some(store.clone())),
        );
        let h2 = Arc::clone(&handle2);
        let task2 = tokio::spawn(async move {
            h2.name_now(
                snapshot("User: 種まき\nAssistant: 了解"),
                false,
                false,
                "handoff の種まき",
            )
            .await
        });
        entered2.notified().await;
        handle2.cancel();
        session_registry::clear_in(tmp.path(), "vp", "lead").unwrap();
        let out2 = tokio::time::timeout(Duration::from_millis(500), task2)
            .await
            .expect("cancel() で name_now が即座に中断すべき")
            .unwrap();
        assert!(matches!(out2, AutoTitleOutcome::Failed(_)));

        let runs = store.list();
        assert_eq!(runs.len(), 2);
        assert!(
            runs.iter()
                .all(|r| matches!(r.state, vp_chains::ChainRunState::Failed { .. })),
            "両方の run が Failed に落ち着いていること: {runs:?}"
        );
        assert!(
            !tmp.path()
                .join("conversation_sessions/vp__lead.json")
                .exists(),
            "削除済み lane の registry ファイルが復活してはならない"
        );
    }

    #[tokio::test]
    async fn name_now_respects_manual_unless_forced_and_supports_dry_run() {
        let tmp = tempfile::tempdir().unwrap();
        session_registry::set_title_in(tmp.path(), "vp", "lead", "claude", Some(1), Some("手動名"))
            .unwrap();
        let infer = FakeInfer::new(vec![Some("提案だけの名前"), Some("強制した名前")], vec![]);
        let handle = SessionTitleHandle::with_components(
            test_target(tmp.path(), None),
            WatcherPolicy::default(),
            infer.clone(),
            None,
            true,
        );
        let snap = snapshot("User: 再命名\nAssistant: はい");
        let out = handle.name_now(snap.clone(), false, false, "test").await;
        assert!(matches!(out, AutoTitleOutcome::Failed(ref m) if m.contains("--force")));
        assert_eq!(
            infer.chat_calls.load(Ordering::SeqCst),
            0,
            "保護時は推論しない"
        );

        let out = handle.name_now(snap.clone(), true, true, "test").await;
        assert_eq!(out, AutoTitleOutcome::Proposed("提案だけの名前".into()));
        let reg = session_registry::load_in(tmp.path(), "vp", "lead", "claude");
        assert_eq!(
            reg.sessions[0].title.as_deref(),
            Some("手動名"),
            "dry-run は保存しない"
        );

        let out = handle.name_now(snap, true, false, "test").await;
        assert_eq!(out, AutoTitleOutcome::Applied("強制した名前".into()));
        let reg = session_registry::load_in(tmp.path(), "vp", "lead", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("強制した名前"));
        assert_eq!(reg.sessions[0].title_origin, Some(TitleOrigin::Auto));
    }

    #[test]
    fn snapshot_from_events_counts_assistant_only_turns_for_wire_driven_subs() {
        let events = vec![
            ConversationEvent::UserMessage {
                text: "root から task が届いています。 mcp__vantage-point__wire_recv で確認".into(),
            },
            ConversationEvent::MessageChunk {
                text: "常駐ローカル推論の設計を読みます".into(),
            },
            ConversationEvent::UserMessage {
                text: "World Peek の Hub ツリーも頼む".into(),
            },
            ConversationEvent::MessageChunk {
                text: "Hub を組織と場所で束ねます".into(),
            },
        ];
        let snap = snapshot_from_events(&events).expect("assistant があれば窓を作る");
        assert!(snap.window_text.starts_with("Assistant: 常駐ローカル推論"));
        assert!(
            snap.window_text
                .contains("---\nUser: World Peek の Hub ツリーも頼む")
        );
        assert_eq!(
            snap.recent_text,
            "User: World Peek の Hub ツリーも頼む\nAssistant: Hub を組織と場所で束ねます"
        );
        assert!(
            snapshot_from_events(&[ConversationEvent::UserMessage { text: "x".into() }]).is_none()
        );
    }

    #[test]
    fn read_tail_drops_partial_first_line() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("t.jsonl");
        std::fs::write(&p, "aaaaaaaaaa\nbbb\nccc\n").unwrap();
        assert_eq!(read_tail(&p, 1024).unwrap(), "aaaaaaaaaa\nbbb\nccc\n");
        // ちょうど改行の直後から読む時は 1 行目も完全な行。
        assert_eq!(read_tail(&p, 9).unwrap(), "bbb\nccc\n");
        assert_eq!(read_tail(&p, 7).unwrap(), "ccc\n");
        assert!(read_tail(&tmp.path().join("none"), 10).is_none());
    }

    #[test]
    fn seed_title_skips_meta_and_generic_headings() {
        let spec = "段: C\nMemory: `mem_x`\n\n## 目的\n手動の LM Studio 起動待ちによる無音スキップを根本解決する。\n";
        assert_eq!(
            heuristic_seed_title(spec).as_deref(),
            Some("手動の LM Studio 起動待ち")
        );
        assert_eq!(
            heuristic_seed_title("## 目的\n# Repo アイコンの基準線レイアウト\n").as_deref(),
            Some("Repo アイコンの基準線レイアウト")
        );
        // 英字が先頭で表示幅上限内に日本語が入らない行は種にしない（SLM に任せる）。
        assert_eq!(
            heuristic_seed_title("# Sidebar Repo Icon Layout Engine Inspector Architecture 調整"),
            None
        );
        assert_eq!(
            heuristic_seed_title("only english\n```\n日本語のコード\n```"),
            None
        );
        let seed = snapshot_from_seed(spec).unwrap();
        assert!(!seed.window_text.contains("Memory:"));
        assert!(seed.window_text.contains("無音スキップ"));
    }

    #[tokio::test]
    async fn apply_proposed_title_enforces_japanese_and_manual_protection() {
        let tmp = tempfile::tempdir().unwrap();
        let infer = FakeInfer::new(vec![], vec![]);
        let handle = SessionTitleHandle::with_components(
            test_target(tmp.path(), None),
            WatcherPolicy::default(),
            infer.clone(),
            None,
            true,
        );

        // 英語のみ候補は拒否
        assert!(matches!(
            handle
                .apply_proposed_title("English only", false, false)
                .await,
            AutoTitleOutcome::Failed(_)
        ));
        // 日本語候補は保存され Auto になる
        assert_eq!(
            handle
                .apply_proposed_title("「常駐推論の統合。」", false, false)
                .await,
            AutoTitleOutcome::Applied("常駐推論の統合".into())
        );
        let reg = session_registry::load_in(tmp.path(), "vp", "lead", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("常駐推論の統合"));
        assert_eq!(reg.sessions[0].title_origin, Some(TitleOrigin::Auto));

        // Manual 設定後は force=false で拒否、force=true で上書き
        session_registry::set_title_in(tmp.path(), "vp", "lead", "claude", Some(1), Some("手動名"))
            .unwrap();
        assert!(matches!(
            handle
                .apply_proposed_title("別の自動名", false, false)
                .await,
            AutoTitleOutcome::Failed(_)
        ));
        assert_eq!(
            handle.apply_proposed_title("別の自動名", true, false).await,
            AutoTitleOutcome::Applied("別の自動名".into())
        );
        assert_eq!(infer.chat_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn current_snapshot_and_codex_events_build_window() {
        let mut w = SessionTurnWindow::default();
        assert!(w.current_snapshot().is_none());
        w.record_user_prompt("World Peek の 3 段統合");
        w.record_codex_message("item-1", "Bokka Base と Hub ツリーを実装します", false);
        let snap1 = w.complete_turn().unwrap();
        let snap2 = w.current_snapshot().unwrap();
        assert_eq!(snap1, snap2);

        let events = vec![
            ConversationEvent::UserMessage {
                text: "Codex セッションの履歴".into(),
            },
            ConversationEvent::CodexMessage {
                item_id: "i1".into(),
                text: "途中".into(),
                questions: Vec::new(),
                append: false,
            },
            ConversationEvent::CodexMessage {
                item_id: "i1".into(),
                text: "最終応答です".into(),
                questions: Vec::new(),
                append: false,
            },
        ];
        let from_ev = snapshot_from_events(&events).unwrap();
        assert!(from_ev.recent_text.contains("最終応答です"));
        assert!(!from_ev.recent_text.contains("途中"));
    }
}
