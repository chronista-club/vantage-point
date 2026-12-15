//! ローカル SLM / Embedding を使ったセッションタイトルの裏監視・自動命名・フェーズ追従更新。
//!
//! - 完全ローカル保証: 接続先は loopback（`127.0.0.1` / `localhost` / `::1`）のみ許可し、
//!   プロキシと HTTP リダイレクトも無効化してクラウドへの会話漏洩を構造的に防ぐ。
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

use crate::conversation::ConversationEvent;
use crate::lane::session_registry::{self, SessionKey, TitleOrigin};

pub(crate) const DEFAULT_INFER_BASE_URL: &str = "http://127.0.0.1:1234";
pub(crate) const MAX_AUTO_TITLE_CHARS: usize = 15;

pub(crate) const MODELS_TIMEOUT: Duration = Duration::from_millis(1500);
pub(crate) const EMBEDDINGS_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const CHAT_COMPLETIONS_TIMEOUT: Duration = Duration::from_secs(8);

const MAX_WINDOW_TURNS: usize = 4;
const MAX_USER_TURN_CHARS: usize = 300;
const MAX_ASSISTANT_TURN_CHARS: usize = 400;
const MAX_PENDING_ASSISTANT_CHARS: usize = 1600;
const MAX_PENDING_USER_ITEMS: usize = 4;

const SYSTEM_PROMPT: &str = "\
あなたは開発セッションのタイトルを付けるアシスタントです。\
与えられた会話内容から、現在の作業テーマを表す15文字以内・体言止めの自然な日本語タイトルを1行だけ出力してください。\
括弧・引用符・句点・説明文・思考過程は出力せず、タイトル文字列のみを返してください。";

/// セッションタイトルが自動更新されたときに UI 投影（`LanesProjectionChanged`）を通知するコールバック。
pub type TitleUpdateNotifier = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone)]
pub(crate) struct WatcherConfig {
    pub enabled: bool,
    pub base_url: String,
    pub chat_model_override: Option<String>,
    pub embed_model_override: Option<String>,
}

impl WatcherConfig {
    pub(crate) fn from_env() -> Self {
        let enabled = std::env::var("VP_BOKKA_AUTO_TITLE")
            .ok()
            .map(|v| !is_disabled_flag(&v))
            .unwrap_or(true);
        let base_url = std::env::var("VP_BOKKA_INFER_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_INFER_BASE_URL.to_string());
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
/// 外部ホスト・非 HTTP(S)・userinfo 付き URL はすべて拒否して `None` を返す。
pub(crate) fn validate_loopback_base_url(raw: &str) -> Option<url::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let is_loopback = match parsed.host()? {
        url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    };
    if !is_loopback {
        return None;
    }
    Some(parsed)
}

pub(crate) fn is_embedding_model_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    lower.contains("embed")
        || lower.contains("bge-")
        || lower.contains("e5-")
        || lower.contains("text-embedding")
        || lower.contains("rerank")
}

/// `/v1/models` の一覧からチャットモデルを選択する。
/// embedding 系を除外した上で `plamo` → `qwen` / `gemma` → 先頭の優先順で選ぶ。
pub(crate) fn select_chat_model(models: &[String]) -> Option<String> {
    let candidates: Vec<&String> = models
        .iter()
        .filter(|id| !id.trim().is_empty() && !is_embedding_model_id(id))
        .collect();
    if let Some(m) = candidates
        .iter()
        .find(|id| id.to_ascii_lowercase().contains("plamo"))
    {
        return Some((*m).clone());
    }
    if let Some(m) = candidates.iter().find(|id| {
        let lower = id.to_ascii_lowercase();
        lower.contains("qwen") || lower.contains("gemma")
    }) {
        return Some((*m).clone());
    }
    candidates.first().map(|id| (*id).clone())
}

/// `/v1/models` の一覧から embedding モデルを選択する。
pub(crate) fn select_embed_model(models: &[String]) -> Option<String> {
    if let Some(m) = models
        .iter()
        .find(|id| id.to_ascii_lowercase().contains("embed"))
    {
        return Some(m.clone());
    }
    models
        .iter()
        .find(|id| {
            let lower = id.to_ascii_lowercase();
            is_embedding_model_id(&lower) && !lower.contains("rerank")
        })
        .cloned()
}

#[async_trait::async_trait]
pub(crate) trait LocalTitleInfer: Send + Sync {
    async fn generate_title(
        &self,
        prompt_context: &str,
        current_title: Option<&str>,
    ) -> Option<String>;
    async fn embed_text(&self, text: &str) -> Option<Vec<f32>>;
}

struct ValidatedHttpEndpoint {
    base_url: String,
    client: reqwest::Client,
    models_timeout: Duration,
    embeddings_timeout: Duration,
    chat_timeout: Duration,
}

pub(crate) struct LocalHttpInferClient {
    endpoint: Option<ValidatedHttpEndpoint>,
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
        let endpoint = match validate_loopback_base_url(&config.base_url) {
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
            chat_model_override: config.chat_model_override,
            embed_model_override: config.embed_model_override,
        }
    }

    async fn fetch_models(&self) -> Option<Vec<String>> {
        let ep = self.endpoint.as_ref()?;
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
    ) -> Option<String> {
        let ep = self.endpoint.as_ref()?;
        let model = match &self.chat_model_override {
            Some(m) => m.clone(),
            None => {
                let models = self.fetch_models().await?;
                select_chat_model(&models)?
            }
        };
        let user_content = match current_title {
            Some(cur) if !cur.trim().is_empty() => format!(
                "現在のタイトル: {cur}\n\n直近の会話:\n{prompt_context}\n\n15文字以内・体言止めの日本語タイトル:"
            ),
            _ => format!("直近の会話:\n{prompt_context}\n\n15文字以内・体言止めの日本語タイトル:"),
        };
        let req_body = ChatCompletionRequest {
            model: &model,
            temperature: 0.1,
            max_tokens: 64,
            messages: vec![
                ChatMessage {
                    role: "system",
                    content: SYSTEM_PROMPT,
                },
                ChatMessage {
                    role: "user",
                    content: &user_content,
                },
            ],
        };
        let url = format!("{}/v1/chat/completions", ep.base_url);
        let resp = ep
            .client
            .post(&url)
            .timeout(ep.chat_timeout)
            .json(&req_body)
            .send()
            .await
            .map_err(|e| {
                tracing::debug!(
                    "session_title_watcher: /v1/chat/completions 失敗 (model={model}, no-op): {e}"
                );
                e
            })
            .ok()?;
        if !resp.status().is_success() {
            tracing::debug!(
                "session_title_watcher: /v1/chat/completions 非2xx (model={model}, status={})",
                resp.status()
            );
            return None;
        }
        let body: ChatCompletionResponse = resp
            .json()
            .await
            .map_err(|e| {
                tracing::debug!("session_title_watcher: /v1/chat/completions JSON パース失敗: {e}");
                e
            })
            .ok()?;
        let raw = body.choices.into_iter().next()?.message?.content?;
        sanitize_generated_title(&raw)
    }

    async fn embed_text(&self, text: &str) -> Option<Vec<f32>> {
        let ep = self.endpoint.as_ref()?;
        if text.trim().is_empty() {
            return None;
        }
        let model = match &self.embed_model_override {
            Some(m) => m.clone(),
            None => {
                let models = self.fetch_models().await?;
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

/// SLM の生応答から 15 文字以内の自然なセッションタイトルを抽出・正規化する。
/// `<think>` 除去・先頭行抽出・括弧/引用符/句点除去・15 文字クランプ・記号のみ破棄を行う。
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
        for prefix in [
            "セッションタイトル：",
            "セッションタイトル:",
            "セッション名：",
            "セッション名:",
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

    let normalized = session_registry::normalize_session_title(Some(&s))?;
    if !normalized.chars().any(char::is_alphanumeric) {
        return None;
    }

    let clamped: String = if normalized.chars().count() > MAX_AUTO_TITLE_CHARS {
        normalized
            .chars()
            .take(MAX_AUTO_TITLE_CHARS)
            .collect::<String>()
            .trim_end_matches([
                ' ', '　', '・', '/', '-', '—', '–', '、', ',', '(', '（', '「', '『', '【', ':',
                '：',
            ])
            .trim_end()
            .to_string()
    } else {
        normalized
    };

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
}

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

pub(crate) struct SessionTitleHandle {
    target: SessionTitleTarget,
    policy: WatcherPolicy,
    infer: Arc<dyn LocalTitleInfer>,
    on_updated: Option<TitleUpdateNotifier>,
    enabled: bool,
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
        let enabled = config.enabled && validate_loopback_base_url(&config.base_url).is_some();
        let infer: Arc<dyn LocalTitleInfer> = Arc::new(LocalHttpInferClient::new(config));
        Self::with_components(target, WatcherPolicy::default(), infer, on_updated, enabled)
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
            enabled,
            window: Mutex::new(SessionTurnWindow::default()),
            phase: Mutex::new(WatcherPhaseState::default()),
            in_flight: Arc::new(AtomicBool::new(false)),
            cancel_token: CancellationToken::new(),
        }
    }

    /// engine drop / lane remove / reset 時に進行中の裏推論を中断し、
    /// 削除済み session / lane への遅延書き込み（ゾンビファイル生成）を防ぐ。
    pub(crate) fn cancel(&self) {
        self.cancel_token.cancel();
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
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.on_turn_completed_at(now_secs)
    }

    pub(crate) fn on_turn_completed_at(self: &Arc<Self>, now_secs: u64) -> Option<JoinHandle<()>> {
        if !self.enabled || self.cancel_token.is_cancelled() {
            return None;
        }
        let snapshot = {
            let mut window = self.window.lock().unwrap_or_else(|e| e.into_inner());
            window.complete_turn()?
        };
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

    async fn process_completed_turn(
        &self,
        snapshot: CompletedTurnSnapshot,
        turn_count: usize,
        now_secs: u64,
    ) {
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
            let Some(new_title) = self.infer.generate_title(&snapshot.window_text, None).await
            else {
                return;
            };
            let saved = self.persist_auto_title(new_title).await;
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

        // ② フェーズ追従更新（Auto）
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

        let Some(new_title) = self
            .infer
            .generate_title(&snapshot.window_text, entry.title.as_deref())
            .await
        else {
            return;
        };

        let same_as_before = entry.title.as_deref() == Some(new_title.as_str());
        let saved = self.persist_auto_title(new_title).await;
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
        if self.cancel_token.is_cancelled() {
            return false;
        }
        let target = self.target.clone();
        let cancel = self.cancel_token.clone();
        match tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Ok(false);
            }
            session_registry::set_auto_title_in(
                &target.state_dir,
                &target.repo,
                &target.lane,
                &target.default_agent,
                target.session,
                &title,
            )
        })
        .await
        {
            Ok(Ok(saved)) => saved,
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
            chat_model_override: Some("gpt-4o".to_string()),
            embed_model_override: Some("text-embedding-3-small".to_string()),
        });
        assert!(client.endpoint.is_none());
        assert_eq!(client.generate_title("hello", None).await, None);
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
    fn sanitize_generated_title_strips_think_quotes_punctuation_and_clamps_to_15_chars() {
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
            long.chars().count() <= MAX_AUTO_TITLE_CHARS,
            "15文字以内: {long} ({})",
            long.chars().count()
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
                chat_model_override: None,
                embed_model_override: None,
            },
            Duration::from_millis(30),
            Duration::from_millis(30),
            Duration::from_millis(30),
        );
        assert_eq!(timeout_client.generate_title("hello", None).await, None);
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
}
