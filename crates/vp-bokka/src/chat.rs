//! ローカル推論（loopback 限定）と会話 1 ターンの共通部品。GPUI 非依存。
//!
//! GUI の `Bokka Chat` / 育つ常駐 Bokka と、daemon のスケジューラが同じ実装を使う
//! （`Lab` が使うのは URL の検査とモデルの解決だけ）。
//! 送信前に必ず [`validate_loopback_url`] を通し、リダイレクトとプロキシは使わない。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::resident::{
    ENV_INFER_URL, chat_model_rank, current_endpoint, normalize_status_liveness, normalized_base,
    probe_models, read_status, resolve_infer_base_url, select_chat_model, touch,
    validate_loopback_url,
};

pub const MAX_ERROR_BODY_CHARS: usize = 240;
pub const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
pub const MAX_SSE_LINE_BYTES: usize = 64 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 128 * 1024;
pub const DEFAULT_MAX_TOKENS: u32 = 1024;
pub const MAX_HISTORY_TURNS: usize = 12;
pub const MAX_HISTORY_CHARS: usize = 8_000;
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(60);
pub const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(5);
pub const CHUNK_TIMEOUT: Duration = Duration::from_secs(120);
pub const EMPTY_RESPONSE_MSG: &str = "空の応答が返されました（思考ブロックのみ、または出力なし）";
pub const TRUNCATED_RESPONSE_MSG: &str = "応答が上限サイズ（128 KiB）に達したため切り上げました";
pub const STOPPED_RESPONSE_MSG: &str = "応答を停止しました";

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// チャットメッセージの話者。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BokkaChatRole {
    User,
    Assistant,
}

/// `<think>...</think>` ブロックを除去する（未閉じ `<think>`・分割 `<thi`・prefill 型 `</think>` のみにも対応）。
#[must_use]
pub fn strip_think_blocks(raw: &str) -> String {
    const OPEN: &str = "<think>";
    const CLOSE: &str = "</think>";

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    let mut stripped_leading = false;

    while !rest.is_empty() {
        let open_pos = find_ascii_ci(rest, OPEN);
        let close_pos = find_ascii_ci(rest, CLOSE);

        match (open_pos, close_pos) {
            // prefill 型モデルなど、開始 `<think>` より前に `</think>` が来た場合はそこまでを思考として落とす
            (None, Some(cp)) => {
                if out.trim().is_empty() {
                    out.clear();
                    stripped_leading = true;
                }
                rest = &rest[cp + CLOSE.len()..];
            }
            (Some(op), Some(cp)) if cp < op => {
                if out.trim().is_empty() {
                    out.clear();
                    stripped_leading = true;
                }
                rest = &rest[cp + CLOSE.len()..];
            }
            (Some(op), _) => {
                out.push_str(&rest[..op]);
                let after_open = &rest[op + OPEN.len()..];
                if let Some(cp) = find_ascii_ci(after_open, CLOSE) {
                    if out.trim().is_empty() {
                        stripped_leading = true;
                    }
                    rest = &after_open[cp + CLOSE.len()..];
                } else {
                    // 未閉じ `<think>` — 閉じタグ到着まで以降を非表示にする
                    return trim_after_leading_think(out, stripped_leading);
                }
            }
            (None, None) => {
                // 末尾に `<thi` のような未完の開始タグが来ていたら表示を一時保留する
                if let Some(partial_start) = find_trailing_open_prefix(rest, OPEN) {
                    out.push_str(&rest[..partial_start]);
                } else {
                    out.push_str(rest);
                }
                break;
            }
        }
    }

    trim_after_leading_think(out, stripped_leading)
}

fn trim_after_leading_think(out: String, stripped_leading: bool) -> String {
    if stripped_leading {
        out.trim_start().to_string()
    } else {
        out
    }
}

fn find_ascii_ci(haystack: &str, needle_lower: &str) -> Option<usize> {
    let nlen = needle_lower.len();
    if haystack.len() < nlen {
        return None;
    }
    let hbytes = haystack.as_bytes();
    let nbytes = needle_lower.as_bytes();
    for i in 0..=(hbytes.len() - nlen) {
        if hbytes[i..i + nlen]
            .iter()
            .zip(nbytes)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return Some(i);
        }
    }
    None
}

fn find_trailing_open_prefix(s: &str, open_lower: &str) -> Option<usize> {
    let lt = s.rfind('<')?;
    let tail = &s[lt..];
    if tail.len() >= open_lower.len() || tail.contains('>') {
        return None;
    }
    let matches = tail
        .bytes()
        .zip(open_lower.bytes())
        .all(|(a, b)| a.to_ascii_lowercase() == b);
    matches.then_some(lt)
}

#[must_use]
pub fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ── SSE パーサ ──────────────────────────────────────────────────────────────────────────────

/// OpenAI 互換 SSE ストリームから抽出したイベント。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseEvent {
    Delta(String),
    Error(String),
    Done,
}

/// バイト境界・UTF-8 マルチバイト境界・改行分割・1 行上限に耐える O(N) SSE パーサ。
#[derive(Debug, Default)]
pub struct SseParser {
    pending: Vec<u8>,
    dropping_long_line: bool,
    done: bool,
}

impl SseParser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        if self.done {
            return Vec::new();
        }
        let mut events = Vec::new();
        let mut cursor = 0;

        while cursor < chunk.len() {
            let slice = &chunk[cursor..];
            if let Some(rel_nl) = slice.iter().position(|&b| b == b'\n') {
                let seg = &slice[..rel_nl];
                cursor += rel_nl + 1;
                if self.dropping_long_line {
                    self.dropping_long_line = false;
                    self.pending.clear();
                    continue;
                }
                if self.pending.len().saturating_add(seg.len()) > MAX_SSE_LINE_BYTES {
                    self.pending.clear();
                    continue;
                }
                let mut line_bytes = std::mem::take(&mut self.pending);
                line_bytes.extend_from_slice(seg);
                if line_bytes.last() == Some(&b'\r') {
                    line_bytes.pop();
                }
                let line = String::from_utf8_lossy(&line_bytes);
                if let Some(ev) = self.parse_line(&line) {
                    let is_terminal = matches!(ev, SseEvent::Done | SseEvent::Error(_));
                    events.push(ev);
                    if is_terminal {
                        self.pending.clear();
                        break;
                    }
                }
            } else {
                // 改行なし残余チャンク
                if !self.dropping_long_line {
                    if self.pending.len().saturating_add(slice.len()) > MAX_SSE_LINE_BYTES {
                        self.pending.clear();
                        self.dropping_long_line = true;
                    } else {
                        self.pending.extend_from_slice(slice);
                    }
                }
                break;
            }
        }
        events
    }

    /// EOF 到達時に末尾の改行なし残余行を処理する。
    pub fn finish(&mut self) -> Vec<SseEvent> {
        if self.done || self.dropping_long_line || self.pending.is_empty() {
            self.pending.clear();
            self.dropping_long_line = false;
            return Vec::new();
        }
        let mut line_bytes = std::mem::take(&mut self.pending);
        if line_bytes.last() == Some(&b'\r') {
            line_bytes.pop();
        }
        let line = String::from_utf8_lossy(&line_bytes);
        self.parse_line(&line).into_iter().collect()
    }

    fn parse_line(&mut self, line: &str) -> Option<SseEvent> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            return None;
        }
        let raw_payload = trimmed.strip_prefix("data:")?;
        let payload = raw_payload.strip_prefix(' ').unwrap_or(raw_payload).trim();
        if payload == "[DONE]" {
            self.done = true;
            return Some(SseEvent::Done);
        }
        let json: serde_json::Value = serde_json::from_str(payload).ok()?;
        if let Some(err_val) = json.get("error").filter(|v| !v.is_null()) {
            self.done = true;
            let msg = err_val
                .get("message")
                .and_then(|v| v.as_str())
                .or_else(|| err_val.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| err_val.to_string());
            return Some(SseEvent::Error(truncate_error_body(&msg)));
        }
        let content = json
            .get("choices")?
            .get(0)?
            .get("delta")?
            .get("content")?
            .as_str()?;
        (!content.is_empty()).then(|| SseEvent::Delta(content.to_string()))
    }
}

// ── loopback ガード付きエンドポイント構築 ───────────────────────────────────────────────────

/// `base_url` が loopback であることを検証し、`{base_url}/v1/chat/completions` を返す。
pub fn build_chat_completions_url(base_url: &str) -> Result<String, String> {
    let url = validate_loopback_url(base_url)
        .ok_or_else(|| format!("推論先 {base_url} は loopback ではないため送信しません"))?;
    Ok(format!("{}/v1/chat/completions", normalized_base(&url)))
}

/// 履歴 1 件のうち、prompt に載せるか決めるのに要る部分。
#[derive(Debug, Clone, Copy)]
pub struct PromptEntry<'a> {
    pub role: BokkaChatRole,
    pub content: &'a str,
    pub failed: bool,
}

/// 履歴から prompt に載せる発言を選ぶ（完了した往復 + 末尾の未応答 user）。
#[must_use]
pub fn select_prompt_turns<'a>(
    history: impl IntoIterator<Item = PromptEntry<'a>>,
    max_chars: usize,
) -> Vec<(BokkaChatRole, &'a str)> {
    let history: Vec<PromptEntry<'a>> = history.into_iter().collect();
    // 1. 有効な (user, assistant) 完了ペアと、末尾の現在プロンプト (user) を抽出
    let mut pairs: Vec<(&'a str, &'a str)> = Vec::new();
    let mut current_user: Option<&'a str> = None;

    let mut i = 0;
    while i < history.len() {
        let content = history[i].content;
        match history[i].role {
            BokkaChatRole::User => {
                if let Some(next) = history.get(i + 1)
                    && next.role == BokkaChatRole::Assistant
                {
                    let valid_assistant = !next.failed && !next.content.trim().is_empty();
                    if !content.trim().is_empty() && valid_assistant {
                        pairs.push((content, next.content));
                    }
                    i += 2;
                } else {
                    if !content.trim().is_empty() {
                        // 連続する未応答 user があれば最新だけを残す
                        current_user = Some(content);
                    }
                    i += 1;
                }
            }
            BokkaChatRole::Assistant => {
                // 直前に user が無い孤立 assistant は送らない
                i += 1;
            }
        }
    }

    // 2. 末尾から MAX_HISTORY_TURNS / max_chars の範囲に過去ペアを絞る
    let mut used_chars = current_user.map_or(0, |u| u.chars().count());
    let mut kept_pairs: Vec<(&'a str, &'a str)> = Vec::new();
    for pair in pairs.into_iter().rev() {
        if kept_pairs.len() >= MAX_HISTORY_TURNS {
            break;
        }
        let pair_chars = pair.0.chars().count() + pair.1.chars().count();
        if used_chars.saturating_add(pair_chars) > max_chars {
            break;
        }
        used_chars = used_chars.saturating_add(pair_chars);
        kept_pairs.push(pair);
    }

    let mut turns = Vec::with_capacity(kept_pairs.len() * 2 + usize::from(current_user.is_some()));
    for (u, a) in kept_pairs.into_iter().rev() {
        turns.push((BokkaChatRole::User, u));
        turns.push((BokkaChatRole::Assistant, a));
    }
    if let Some(u) = current_user {
        turns.push((BokkaChatRole::User, u));
    }
    turns
}

/// 選んだ発言から OpenAI 互換リクエスト本体を組む。
#[must_use]
pub fn build_chat_body(
    model: &str,
    system_prompt: &str,
    turns: &[(BokkaChatRole, &str)],
) -> serde_json::Value {
    let mut messages = Vec::with_capacity(1 + turns.len());
    messages.push(serde_json::json!({ "role": "system", "content": system_prompt }));
    for (role, content) in turns {
        messages.push(serde_json::json!({ "role": role, "content": content }));
    }
    serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "max_tokens": DEFAULT_MAX_TOKENS,
    })
}

pub fn truncate_error_body(text: &str) -> String {
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = compact.chars();
    let head: String = chars.by_ref().take(MAX_ERROR_BODY_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

async fn read_error_body_capped(mut resp: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let deadline = tokio::time::Instant::now() + ERROR_BODY_TIMEOUT;
    while buf.len() < max_bytes {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                let take = (max_bytes - buf.len()).min(chunk.len());
                buf.extend_from_slice(&chunk[..take]);
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// 推論モデル名を解決する（単一正本: `crate::resident::resolve_chat_model_id`、
/// 未ロード時の案内文を呼び出し元ごとに切り替え可能）。
pub fn resolve_chat_model_with_hint(
    available_models: &[String],
    preferred_override: Option<&str>,
    unloaded_hint: &str,
) -> Result<String, String> {
    let chat_models: Vec<&String> = available_models
        .iter()
        .filter(|m| chat_model_rank(m).is_some())
        .collect();

    let trimmed_override = preferred_override.map(str::trim).filter(|s| !s.is_empty());
    if let Some(ov) = trimmed_override {
        if crate::resident::is_translation_model_id(ov) {
            return Err(format!(
                "指定モデル「{ov}」は翻訳専用モデルのため汎用チャットには使用できません。{unloaded_hint}"
            ));
        }
        if let Some(matched) = crate::resident::resolve_chat_model_id(available_models, ov) {
            return Ok(matched);
        }
        let loaded = if chat_models.is_empty() {
            "なし".to_string()
        } else {
            chat_models
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(format!(
            "指定モデル「{ov}」は推論サーバー上にロードされていません（ロード中のチャットモデル: {loaded}）。{unloaded_hint}"
        ));
    }

    let owned: Vec<String> = chat_models.into_iter().cloned().collect();
    select_chat_model(&owned).ok_or_else(|| {
        "利用可能なチャットモデルが見つかりません。Bokka Base でモデル状態を確認してください。"
            .to_string()
    })
}

/// ローカル推論の進行通知。
pub enum StreamEvent {
    Model(String),
    Delta(String),
    Finished {
        model: Option<String>,
        elapsed_ms: u64,
        error: Option<String>,
    },
}

/// ローカル常駐推論（loopback 限定）に 1 ターン答えさせ、差分を `tx` へ流す。
/// 戻り値は使ったモデル名（失敗時は `(分かっていればモデル名, 理由)`）。
pub async fn stream_local_chat(
    cancel: &AtomicBool,
    preferred_model: Option<&str>,
    unloaded_hint: &str,
    build_body: impl FnOnce(&str) -> serde_json::Value,
    tx: &async_channel::Sender<StreamEvent>,
) -> Result<String, (Option<String>, String)> {
    let override_url = std::env::var(ENV_INFER_URL).ok();
    let in_process = current_endpoint();
    let mut status = read_status(&vp_paths::vp_state_dir());
    if let Some(ref mut s) = status {
        normalize_status_liveness(s);
    }
    let base_url = resolve_infer_base_url(
        override_url.as_deref(),
        in_process.as_deref(),
        status.as_ref(),
    );

    // loopback ガード（非 loopback へは /v1/models も /v1/chat/completions も送らない）
    let completions_url = build_chat_completions_url(&base_url).map_err(|e| (None, e))?;
    let validated_base = normalized_base(&validate_loopback_url(&base_url).ok_or_else(|| {
        (
            None,
            format!("推論先 {base_url} は loopback ではないため送信しません"),
        )
    })?);

    let probe = probe_models(&validated_base, PROBE_TIMEOUT).await;
    if cancel.load(Ordering::Acquire) {
        return Err((None, STOPPED_RESPONSE_MSG.to_string()));
    }
    if !probe.ok {
        let reason = probe.error.unwrap_or_else(|| "応答なし".to_string());
        return Err((
            None,
            format!(
                "ローカル推論サーバー ({validated_base}) に接続できません（{reason}）。Bokka Base の常駐状態を確認してください。"
            ),
        ));
    }
    let model = resolve_chat_model_with_hint(&probe.models, preferred_model, unloaded_hint)
        .map_err(|err| (None, err))?;
    if tx.send(StreamEvent::Model(model.clone())).await.is_err() {
        return Ok(model);
    }

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|e| {
            (
                Some(model.clone()),
                format!("HTTP クライアント初期化失敗: {e}"),
            )
        })?;

    touch();
    let body = build_body(&model);
    let send_res = tokio::time::timeout(
        HEADER_TIMEOUT,
        client.post(&completions_url).json(&body).send(),
    )
    .await
    .map_err(|_| {
        (
            Some(model.clone()),
            "ローカル推論サーバーからの応答ヘッダ待機がタイムアウトしました".to_string(),
        )
    })?;
    let mut resp = send_res.map_err(|e| {
        (
            Some(model.clone()),
            format!("ローカル推論リクエストに失敗しました: {e}"),
        )
    })?;

    if !resp.status().is_success() {
        let code = resp.status();
        let text = read_error_body_capped(resp, MAX_ERROR_BODY_BYTES).await;
        let detail = truncate_error_body(&text);
        let msg = if detail.is_empty() {
            format!("推論サーバーがエラーを返しました (HTTP {code})")
        } else {
            format!("推論サーバーがエラーを返しました (HTTP {code}): {detail}")
        };
        return Err((Some(model), msg));
    }

    let mut parser = SseParser::new();
    let mut raw_bytes = 0usize;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err((Some(model), STOPPED_RESPONSE_MSG.to_string()));
        }
        let next = tokio::time::timeout(CHUNK_TIMEOUT, resp.chunk()).await;
        match next {
            Ok(Ok(Some(bytes))) => {
                if cancel.load(Ordering::Acquire) {
                    return Err((Some(model), STOPPED_RESPONSE_MSG.to_string()));
                }
                for ev in parser.push_bytes(&bytes) {
                    match ev {
                        SseEvent::Delta(delta) => {
                            raw_bytes = raw_bytes.saturating_add(delta.len());
                            if tx.send(StreamEvent::Delta(delta)).await.is_err() {
                                return Ok(model);
                            }
                            if raw_bytes >= MAX_RESPONSE_BYTES {
                                return Err((Some(model), TRUNCATED_RESPONSE_MSG.to_string()));
                            }
                        }
                        SseEvent::Error(err) => {
                            return Err((Some(model), format!("推論サーバーエラー: {err}")));
                        }
                        SseEvent::Done => return Ok(model),
                    }
                }
            }
            Ok(Ok(None)) => {
                for ev in parser.finish() {
                    match ev {
                        SseEvent::Delta(delta) => {
                            if tx.send(StreamEvent::Delta(delta)).await.is_err() {
                                return Ok(model);
                            }
                        }
                        SseEvent::Error(err) => {
                            return Err((Some(model), format!("推論サーバーエラー: {err}")));
                        }
                        SseEvent::Done => {}
                    }
                }
                return Ok(model);
            }
            Ok(Err(e)) => {
                return Err((
                    Some(model),
                    format!("ストリーミング受信が中断しました: {e}"),
                ));
            }
            Err(_) => {
                return Err((
                    Some(model),
                    "ローカル推論サーバーからの応答がタイムアウトしました".to_string(),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_chunks_multibyte_utf8_done_error_and_long_lines() {
        let mut parser = SseParser::new();

        // コメント・空行・不正 JSON はスキップ
        assert!(
            parser
                .push_bytes(b": keep-alive\n\ndata: {broken\n")
                .is_empty()
        );

        // 日本語 UTF-8 3 バイト文字がチャンク境界で割れても壊れない
        let line1 =
            b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe3\x81\x93\xe3\x82\x93\"}}]}\n\n";
        let split = 41;
        assert!(parser.push_bytes(&line1[..split]).is_empty());
        assert_eq!(
            parser.push_bytes(&line1[split..]),
            vec![SseEvent::Delta("こん".to_string())]
        );

        // CRLF + `[DONE]` 後の余剰行は無視
        let tail = "data:{\"choices\":[{\"delta\":{\"content\":\"にちは\"}}]}\r\ndata: [DONE]\ndata: {\"choices\":[{\"delta\":{\"content\":\"ignored\"}}]}\n".as_bytes();
        assert_eq!(
            parser.push_bytes(tail),
            vec![SseEvent::Delta("にちは".to_string()), SseEvent::Done]
        );
        assert!(
            parser
                .push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n")
                .is_empty()
        );

        // 末尾改行なしは finish() で回収
        let mut p2 = SseParser::new();
        assert!(
            p2.push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}")
                .is_empty()
        );
        assert_eq!(p2.finish(), vec![SseEvent::Delta("ok".to_string())]);

        // SSE エラーペイロードは Error として終端
        let mut p3 = SseParser::new();
        assert_eq!(
            p3.push_bytes(b"data: {\"error\":{\"message\":\"context exceeded\"}}\n"),
            vec![SseEvent::Error("context exceeded".to_string())]
        );
        assert!(
            p3.push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"after\"}}]}\n")
                .is_empty()
        );

        // 1 行上限超過は破棄してメモリを圧迫せず、次行以降を正常に継続
        let mut p4 = SseParser::new();
        let huge = vec![b'a'; MAX_SSE_LINE_BYTES + 100];
        assert!(p4.push_bytes(&huge).is_empty());
        assert!(p4.pending.is_empty());
        assert_eq!(
            p4.push_bytes(b"rest\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n"),
            vec![SseEvent::Delta("ok".to_string())]
        );
    }

    #[test]
    fn loopback_guard_blocks_non_loopback_urls() {
        assert_eq!(
            build_chat_completions_url("http://127.0.0.1:1234/"),
            Ok("http://127.0.0.1:1234/v1/chat/completions".to_string())
        );
        assert_eq!(
            build_chat_completions_url("http://localhost:39281"),
            Ok("http://localhost:39281/v1/chat/completions".to_string())
        );
        assert_eq!(
            build_chat_completions_url("http://[::1]:8080"),
            Ok("http://[::1]:8080/v1/chat/completions".to_string())
        );
        assert!(build_chat_completions_url("https://api.openai.com").is_err());
        assert!(build_chat_completions_url("http://user:pw@127.0.0.1:1234").is_err());
        assert!(build_chat_completions_url("http://127.0.0.1:1234?redirect=evil").is_err());
        assert!(build_chat_completions_url("ftp://127.0.0.1:1234").is_err());
    }
}
