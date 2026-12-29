//! 歩荷くんの常駐ローカル推論（`bokka-resident`）— モデル順位・backend 計画・状態ファイル。
//!
//! - **loopback 厳守**: 推論先は `127.0.0.1` / `localhost` / `::1` だけ。会話をクラウドへ出さない。
//! - **PLaMo 第一**: 国産 PLaMo の chat / instruct を第一選択、Qwen / Gemma 等は次点。翻訳専用モデル
//!   （`translate`）は汎用チャット・自動命名で空応答になりやすいため除外する。
//! - **既存と共存**: `VP_BOKKA_INFER_URL` や稼働中の LM Studio（`:1234`）があればそれを使い、無い時だけ
//!   `llama-server` で `.gguf` を loopback 専用ポートに常駐させる（[`supervisor`]）。
//!
//! この module は data / calculation（判定・計画・整形）と、状態ファイルの読み書きだけを持つ。
//! プロセスの起動・停止は [`supervisor`] に分ける。

pub mod supervisor;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::roles::{BokkaRole, RoleStates};

/// 歩荷くん自身が `llama-server` を立てる loopback ポートの既定。
pub const DEFAULT_RESIDENT_PORT: u16 = 39_281;
/// 既に動いている OpenAI 互換サーバーとして見に行くポート（LM Studio の既定）。
pub const PROBE_PORTS: &[u16] = &[1234];
/// 状態ファイルの形式。
pub const STATUS_SCHEMA_VERSION: u32 = 1;

/// 環境変数（`VP_BOKKA_*`）。
pub const ENV_INFER_URL: &str = "VP_BOKKA_INFER_URL";
pub const ENV_RESIDENT_PORT: &str = "VP_BOKKA_RESIDENT_PORT";
pub const ENV_IDLE_TTL_SECS: &str = "VP_BOKKA_IDLE_TTL_SECS";
pub const ENV_LLAMA_SERVER: &str = "VP_BOKKA_LLAMA_SERVER";
pub const ENV_RESIDENT: &str = "VP_BOKKA_RESIDENT";
pub const ENV_GGUF: &str = "VP_BOKKA_GGUF";

// ── loopback ─────────────────────────────────────────────────────────────────────────────────

/// 接続先 URL が loopback（`127.0.0.1` / `localhost` / `::1`）の http(s) だけを指すか検証する。
/// userinfo・query・fragment 付き、外部ホスト、非 HTTP は `None`。
#[must_use]
pub fn validate_loopback_url(raw: &str) -> Option<reqwest::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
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
    is_loopback.then_some(parsed)
}

/// 末尾 `/` を落とした base URL（`http://127.0.0.1:1234`）。
#[must_use]
pub fn normalized_base(url: &reqwest::Url) -> String {
    url.as_str().trim_end_matches('/').to_string()
}

#[must_use]
pub fn loopback_base_for_port(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

// ── モデル順位 ────────────────────────────────────────────────────────────────────────────────

/// embedding / rerank 系の id か（チャットに使わない）。
#[must_use]
pub fn is_embedding_model_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    lower.contains("embed")
        || lower.contains("bge-")
        || lower.contains("e5-")
        || lower.contains("text-embedding")
        || lower.contains("rerank")
}

/// 翻訳専用モデル（`plamo-2-translate` / `pfnet/plamo-3-translate-2b` 等）の id か。
/// 翻訳専用テンプレートのため汎用チャット・自動命名では空応答になりやすい。
#[must_use]
pub fn is_translation_model_id(id: &str) -> bool {
    id.to_ascii_lowercase().contains("translate")
}

/// チャット（命名・対話・比較）に使うモデルの順位。小さいほど優先、`None` は汎用チャットに使わない。
///
/// 0. PLaMo-3 の chat / instruct / sft（第一選択）
/// 1. その他の PLaMo（翻訳専用を除く）
/// 2. Qwen / Gemma（次点のフォールバック）
/// 3. その他のチャットモデル
///
/// Embedding / rerank 系・`mmproj`（視覚投影器）・翻訳専用モデル（`translate`）は除外（`None`）。
#[must_use]
pub fn chat_model_rank(id: &str) -> Option<u8> {
    let lower = id.trim().to_ascii_lowercase();
    if lower.is_empty()
        || lower.contains("mmproj")
        || is_embedding_model_id(&lower)
        || is_translation_model_id(&lower)
    {
        return None;
    }
    if lower.contains("plamo") {
        let gen3 = lower.contains("plamo-3") || lower.contains("plamo3");
        let chatty = lower.contains("chat") || lower.contains("instruct") || lower.contains("sft");
        return Some(if gen3 && chatty { 0 } else { 1 });
    }
    if lower.contains("qwen") || lower.contains("gemma") {
        return Some(2);
    }
    Some(3)
}

/// `/v1/models` の id 一覧からチャットモデルを選ぶ（順位が同じなら一覧の先頭）。
#[must_use]
pub fn select_chat_model(models: &[String]) -> Option<String> {
    models
        .iter()
        .filter_map(|id| chat_model_rank(id).map(|r| (r, id)))
        .min_by_key(|(r, _)| *r)
        .map(|(_, id)| id.clone())
}

/// `/v1/models` の id 一覧から embedding モデルを選ぶ（PLaMo embedding を第一選択）。
#[must_use]
pub fn select_embed_model(models: &[String]) -> Option<String> {
    let embeds: Vec<&String> = models
        .iter()
        .filter(|id| {
            let lower = id.to_ascii_lowercase();
            is_embedding_model_id(&lower) && !lower.contains("rerank")
        })
        .collect();
    embeds
        .iter()
        .find(|id| id.to_ascii_lowercase().contains("plamo"))
        .or_else(|| embeds.first())
        .map(|id| (*id).clone())
}

fn strip_gguf_suffix(name_lower: &str) -> &str {
    name_lower
        .strip_suffix(".gguf")
        .or_else(|| name_lower.strip_suffix("-gguf"))
        .or_else(|| name_lower.strip_suffix("_gguf"))
        .unwrap_or(name_lower)
}

fn gguf_parent_candidate(id_lower: &str) -> Option<&str> {
    let (head, _tail) = id_lower.rsplit_once('/')?;
    let parent = head.rsplit('/').next().unwrap_or(head);
    let stripped = parent
        .strip_suffix("-gguf")
        .or_else(|| parent.strip_suffix("_gguf"))
        .or_else(|| parent.strip_suffix(".gguf"))?;
    (!stripped.is_empty()).then_some(stripped)
}

fn strip_quant_suffix(name_norm: &str) -> &str {
    const SUFFIXES: &[&str] = &[
        "q4_k_m", "q4_k_s", "q4_0", "q4_1", "q5_k_m", "q5_k_s", "q5_0", "q5_1", "q6_k", "q8_0",
        "iq4_xs", "iq4_nl", "iq3_xxs", "iq3_xs", "iq3_m", "iq2_xxs", "iq2_xs", "f16", "f32",
        "bf16", "fp16", "mlx", "4bit", "8bit", "q3_k_l", "q3_k_m", "q3_k_s", "q2_k",
    ];
    let mut cur = name_norm;
    for _ in 0..2 {
        let mut stripped = None;
        for sfx in SUFFIXES {
            if let Some(rest) = cur.strip_suffix(sfx)
                && let Some(base) = rest.strip_suffix(['-', '.', '_'])
                && !base.is_empty()
            {
                stripped = Some(base);
                break;
            }
        }
        let Some(next) = stripped else {
            break;
        };
        cur = next;
    }
    cur
}

/// サーバー上のモデル ID とローカル/UI 側のヒントの安全な照合ランクを返す（単一正本）。
/// 小さいほど一致度が高い:
/// - `0`: 完全一致
/// - `1`: ASCII 小文字完全一致
/// - `2`: 末尾セグメント正規化（`.gguf` / `-gguf` / `_gguf` 除去）または GGUF 親ディレクトリ正規化名の完全一致
/// - `3`: 区切り文字付き量子化/フォーマットサフィックス（最大 2 段・非空ガード）除去後の正規化名完全一致
///
/// 境界なし部分一致・非 GGUF 親ディレクトリ照合は行わず、`embedding` / `rerank` / `mmproj` の
/// クロス誤マッチおよび空正規化名（例: `foo/.gguf`）を拒否する。
#[must_use]
pub fn match_server_model_rank(server_id: &str, hint: &str) -> Option<u8> {
    let server = server_id.trim();
    let hint = hint.trim();
    if server.is_empty() || hint.is_empty() {
        return None;
    }
    let server_lower = server.to_ascii_lowercase();
    let hint_lower = hint.to_ascii_lowercase();

    // embedding / rerank / mmproj / translate のクロス誤マッチを禁止
    if is_embedding_model_id(&server_lower) != is_embedding_model_id(&hint_lower)
        || server_lower.contains("rerank") != hint_lower.contains("rerank")
        || server_lower.contains("mmproj") != hint_lower.contains("mmproj")
        || is_translation_model_id(&server_lower) != is_translation_model_id(&hint_lower)
    {
        return None;
    }

    // 1. 完全一致
    if server == hint {
        return Some(0);
    }
    // 2. ASCII 小文字完全一致
    if server_lower == hint_lower {
        return Some(1);
    }

    let server_tail_norm = strip_gguf_suffix(server_lower.rsplit('/').next().unwrap_or(""));
    let hint_tail_norm = strip_gguf_suffix(hint_lower.rsplit('/').next().unwrap_or(""));
    if server_tail_norm.is_empty() || hint_tail_norm.is_empty() {
        return None;
    }

    let server_parent = gguf_parent_candidate(&server_lower);
    let hint_parent = gguf_parent_candidate(&hint_lower);

    // 3. 末尾セグメント正規化完全一致、または GGUF 親ディレクトリ正規化名の完全一致
    if server_tail_norm == hint_tail_norm
        || hint_parent == Some(server_tail_norm)
        || server_parent == Some(hint_tail_norm)
    {
        return Some(2);
    }

    // 4. 量子化/フォーマットサフィックス除去後の完全一致（区切り必須・非空ガード）
    let server_base = strip_quant_suffix(server_tail_norm);
    let hint_base = strip_quant_suffix(hint_tail_norm);
    if !server_base.is_empty()
        && !hint_base.is_empty()
        && (server_base == hint_base
            || hint_parent.map(strip_quant_suffix) == Some(server_base)
            || server_parent.map(strip_quant_suffix) == Some(hint_base))
    {
        return Some(3);
    }

    None
}

/// `/v1/models` の候補からヒントに最もよく一致するチャット可能モデル ID を解決する（単一正本）。
/// `embedding` / `rerank` / `mmproj` / 翻訳専用モデル（`translate`）は対象外。
#[must_use]
pub fn resolve_chat_model_id(available: &[String], hint: &str) -> Option<String> {
    available
        .iter()
        .filter(|id| chat_model_rank(id).is_some())
        .filter_map(|id| match_server_model_rank(id, hint).map(|rank| (rank, id)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, id)| id.clone())
}

// ── gguf の探索 ─────────────────────────────────────────────────────────────────────────────

/// `llama-server` で直に起こせる `.gguf` の候補。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GgufCandidate {
    pub path: PathBuf,
    /// 順位付けと API の alias に使う名前（親ディレクトリ名 + ファイル名の stem）。
    pub name: String,
    pub bytes: u64,
}

impl GgufCandidate {
    /// API に見せる alias（`/v1/models` の id になる）。
    #[must_use]
    pub fn alias(&self) -> String {
        self.path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("bokka-local")
            .to_string()
    }
}

const GGUF_MAX_DEPTH: usize = 5;
const GGUF_MAX_ENTRIES: usize = 4096;

/// 既定の探索先: LM Studio の models、歩荷くんの山小屋。
#[must_use]
pub fn default_gguf_roots(home: Option<&Path>, models_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(h) = home {
        roots.push(h.join(".lmstudio").join("models"));
    }
    if let Some(m) = models_dir {
        roots.push(m.to_path_buf());
    }
    roots
}

/// `overview` 表示用の `.gguf` 順位。
/// 汎用チャットモデル（`0..=3`）に加えて翻訳専用 `.gguf` も末尾（`4`）で残し、
/// `mmproj`（画像の投影器）と embedding / rerank のみ除外する。
fn gguf_rank_for_overview(name: &str) -> Option<u8> {
    if let Some(r) = chat_model_rank(name) {
        return Some(r);
    }
    let lower = name.trim().to_ascii_lowercase();
    if !lower.is_empty()
        && !lower.contains("mmproj")
        && !is_embedding_model_id(&lower)
        && is_translation_model_id(&lower)
    {
        return Some(4);
    }
    None
}

/// root 以下の汎用チャット用 `.gguf` を探し、[`sort_gguf_candidates`] のモデル・量子化順位に並べる。
/// `mmproj`（画像の投影器）・embedding / rerank・翻訳専用モデル（`translate`）は除く。symlink は辿らない。
#[must_use]
pub fn discover_gguf(roots: &[PathBuf]) -> Vec<GgufCandidate> {
    let mut out = Vec::new();
    let mut visited = 0usize;
    for root in roots {
        walk_gguf(root, 0, &mut out, &mut visited, false);
    }
    sort_gguf_candidates(&mut out);
    out
}

/// root 以下の `.gguf` を一覧表示（`overview`）向けに探し、翻訳専用を末尾にしてモデル・量子化順位に並べる。
/// `mmproj`（画像の投影器）と embedding / rerank のみ除く。symlink は辿らない。
#[must_use]
pub fn discover_gguf_for_overview(roots: &[PathBuf]) -> Vec<GgufCandidate> {
    let mut out = Vec::new();
    let mut visited = 0usize;
    for root in roots {
        walk_gguf(root, 0, &mut out, &mut visited, true);
    }
    sort_gguf_candidates(&mut out);
    out
}

fn gguf_candidate_from_path_inner(path: &Path, include_translation: bool) -> Option<GgufCandidate> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let is_gguf = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gguf"));
    if !is_gguf {
        return None;
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let parent = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let name = if parent.is_empty() {
        stem
    } else {
        format!("{parent}/{stem}")
    };
    if include_translation {
        gguf_rank_for_overview(&name)?;
    } else {
        chat_model_rank(&name)?;
    }
    Some(GgufCandidate {
        path: path.to_path_buf(),
        name,
        bytes: meta.len(),
    })
}

/// 単一ファイルが汎用チャット用 `.gguf` として有効なら [`GgufCandidate`] を組む
/// （`mmproj`・embedding / rerank・翻訳専用モデルは除外）。
#[must_use]
pub fn gguf_candidate_from_path(path: &Path) -> Option<GgufCandidate> {
    gguf_candidate_from_path_inner(path, false)
}

fn walk_gguf(
    dir: &Path,
    depth: usize,
    out: &mut Vec<GgufCandidate>,
    visited: &mut usize,
    include_translation: bool,
) {
    if depth > GGUF_MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        *visited += 1;
        if *visited > GGUF_MAX_ENTRIES {
            return;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            walk_gguf(&path, depth + 1, out, visited, include_translation);
            continue;
        }
        if let Some(cand) = gguf_candidate_from_path_inner(&path, include_translation) {
            out.push(cand);
        }
    }
}

fn gguf_model_key(candidate: &GgufCandidate) -> (PathBuf, String) {
    let stem = candidate.alias().to_ascii_lowercase();
    (
        candidate
            .path
            .parent()
            .unwrap_or(Path::new(""))
            .to_path_buf(),
        strip_quant_suffix(&stem).to_string(),
    )
}

/// 候補ファイルが 2 GiB 以下なら品質、大きければメモリとのバランスを優先する。
fn gguf_quant_rank(candidate: &GgufCandidate) -> usize {
    const SMALL: &[&str] = &[
        "q8_0", "q6_k", "q5_k_m", "q5_k_s", "q4_k_m", "q4_k_s", "iq4_xs", "q3_k_l", "q3_k_m",
        "q3_k_s", "q2_k",
    ];
    const LARGE: &[&str] = &[
        "q4_k_m", "q5_k_m", "q6_k", "q5_k_s", "q4_k_s", "iq4_xs", "q8_0", "q3_k_l", "q3_k_m",
        "q3_k_s", "q2_k",
    ];
    let stem = candidate.alias().to_ascii_lowercase();
    let quant = stem[strip_quant_suffix(&stem).len()..].trim_start_matches(['.', '-', '_']);
    let order = if candidate.bytes <= 2 * 1024 * 1024 * 1024 {
        SMALL
    } else {
        LARGE
    };
    // 未知の量子化は既知候補の後、非量子化形式は最後。サイズ・名前が同順位を決める。
    order.iter().position(|q| *q == quant).unwrap_or({
        if matches!(quant, "f16" | "bf16" | "f32" | "fp16") {
            12
        } else {
            11
        }
    })
}

/// モデルのチャット順位 → 代表サイズ（最小 bytes）→ 名前。同一親パス・base 内では量子化順位を優先。
pub fn sort_gguf_candidates(list: &mut [GgufCandidate]) {
    // モデル間とモデル内の比較を混ぜると推移律が崩れるため、先にモデルごとの順序を固定する。
    let mut models = BTreeMap::new();
    for candidate in list.iter() {
        let order = (
            gguf_rank_for_overview(&candidate.name).unwrap_or(u8::MAX),
            candidate.bytes,
            candidate.name.clone(),
        );
        let best = models
            .entry(gguf_model_key(candidate))
            .or_insert(order.clone());
        if order < *best {
            *best = order;
        }
    }
    list.sort_by_cached_key(|candidate| {
        let key = gguf_model_key(candidate);
        (
            models[&key].clone(),
            key,
            gguf_quant_rank(candidate),
            candidate.bytes,
            candidate.name.clone(),
            candidate.path.clone(),
        )
    });
}

// ── 推論サーバーの道具 ───────────────────────────────────────────────────────────────────────

/// 環境にある `llama-server` を探す（`VP_BOKKA_LLAMA_SERVER` → Homebrew → `/usr/local` → PATH）。
#[must_use]
pub fn detect_llama_server<F, E>(env_get: F, exists: E) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
    E: Fn(&Path) -> bool,
{
    if let Some(p) = env_get(ENV_LLAMA_SERVER).map(|s| s.trim().to_string())
        && !p.is_empty()
    {
        let p = PathBuf::from(p);
        return exists(&p).then_some(p);
    }
    let mut candidates = vec![
        PathBuf::from("/opt/homebrew/bin/llama-server"),
        PathBuf::from("/usr/local/bin/llama-server"),
    ];
    if let Some(path) = env_get("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|d| d.join("llama-server")));
    }
    candidates.into_iter().find(|p| exists(p))
}

/// LM Studio の CLI（`~/.lmstudio/bin/lms`）。
#[must_use]
pub fn detect_lms<E>(home: Option<&Path>, exists: E) -> Option<PathBuf>
where
    E: Fn(&Path) -> bool,
{
    let p = home?.join(".lmstudio").join("bin").join("lms");
    exists(&p).then_some(p)
}

// ── backend の計画 ───────────────────────────────────────────────────────────────────────────

/// 稼働中のサーバーをどこで見つけたか。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExistingSource {
    /// `VP_BOKKA_INFER_URL` の明示指定。
    Override,
    /// loopback を探して見つけた（LM Studio など）。
    Probed,
    /// 歩荷くんが以前に立てて生き残っている常駐（daemon 再起動をまたいだもの）。
    Resident,
}

/// 計画の材料（すべて観測済みの事実。計画は純関数）。
#[derive(Debug, Clone, Default)]
pub struct PlanInputs {
    /// `VP_BOKKA_INFER_URL` の生の値。
    pub override_url: Option<String>,
    /// override が応答したか（override がある時だけ意味を持つ）。
    pub override_alive: bool,
    /// 応答した既存の loopback サーバー（`PROBE_PORTS`）。
    pub probed_url: Option<String>,
    /// 歩荷くんの常駐ポートが既に応答しているか。
    pub resident_alive: bool,
    pub resident_port: u16,
    pub llama_server: Option<PathBuf>,
    pub lms: Option<PathBuf>,
    pub gguf: Vec<GgufCandidate>,
}

/// どう推論先を用意するか。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendPlan {
    /// 既に応答しているサーバーを使う。
    Existing {
        base_url: String,
        source: ExistingSource,
    },
    /// `llama-server` で `.gguf` を loopback 専用ポートに常駐させる。
    SpawnLlama {
        bin: PathBuf,
        model: GgufCandidate,
        port: u16,
    },
    /// LM Studio の CLI でサーバーを起こす（`lms server start`）。
    StartLms { bin: PathBuf },
    /// 用意できない。`reason` は事実、`next_step` は人と Agent がすぐ打てる次の一手。
    Unavailable { reason: String, next_step: String },
}

/// 観測から推論先の用意の仕方を決める（calculation）。
#[must_use]
pub fn plan_backend(inputs: &PlanInputs) -> BackendPlan {
    if let Some(raw) = inputs
        .override_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let Some(url) = validate_loopback_url(raw) else {
            return BackendPlan::Unavailable {
                reason: format!("{ENV_INFER_URL}={raw} は loopback ではないため拒否しました"),
                next_step: format!(
                    "{ENV_INFER_URL} を http://127.0.0.1:<port> にするか、unset して歩荷くんの常駐に任せてください"
                ),
            };
        };
        if inputs.override_alive {
            return BackendPlan::Existing {
                base_url: normalized_base(&url),
                source: ExistingSource::Override,
            };
        }
        return BackendPlan::Unavailable {
            reason: format!("{ENV_INFER_URL}={raw} が応答しません"),
            next_step: "指定先のサーバーを起動するか、unset して歩荷くんの常駐に任せてください"
                .to_string(),
        };
    }
    if inputs.resident_alive {
        return BackendPlan::Existing {
            base_url: loopback_base_for_port(inputs.resident_port),
            source: ExistingSource::Resident,
        };
    }
    if let Some(url) = inputs.probed_url.as_deref().and_then(validate_loopback_url) {
        return BackendPlan::Existing {
            base_url: normalized_base(&url),
            source: ExistingSource::Probed,
        };
    }
    if let (Some(bin), Some(model)) = (inputs.llama_server.as_ref(), inputs.gguf.first()) {
        return BackendPlan::SpawnLlama {
            bin: bin.clone(),
            model: model.clone(),
            port: inputs.resident_port,
        };
    }
    if let Some(bin) = inputs.lms.as_ref() {
        return BackendPlan::StartLms { bin: bin.clone() };
    }
    if inputs.llama_server.is_some() {
        return BackendPlan::Unavailable {
            reason: "llama-server はあるが、起こせる .gguf（PLaMo / Qwen / Gemma）が見つかりません"
                .to_string(),
            next_step: format!(
                "PLaMo の .gguf を ~/.lmstudio/models か山小屋に置くか、{ENV_GGUF}=<path> を指定してください"
            ),
        };
    }
    BackendPlan::Unavailable {
        reason: "稼働中の loopback 推論サーバーも、llama-server / lms も見つかりません".to_string(),
        next_step: "brew install llama.cpp で llama-server を入れるか、LM Studio を起動してください（その後 vp bokka status）"
            .to_string(),
    }
}

/// `llama-server` の起動引数（loopback 専用・alias 付き）。
#[must_use]
pub fn llama_server_args(model: &GgufCandidate, port: u16) -> Vec<String> {
    vec![
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
        "-m".into(),
        model.path.display().to_string(),
        "--alias".into(),
        model.alias(),
        "-c".into(),
        "4096".into(),
        "-ngl".into(),
        "99".into(),
        "--no-webui".into(),
        "--metrics".into(),
    ]
}

// ── 設定値 ────────────────────────────────────────────────────────────────────────────────────

/// 環境変数から読む常駐の設定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentSettings {
    pub enabled: bool,
    pub port: u16,
    /// 0 = 常時ウォーム（既定）。正の値なら最後の推論からその秒数で常駐を降ろす。
    pub idle_ttl_secs: u64,
    pub override_url: Option<String>,
    /// 明示の `.gguf`（探索より優先）。
    pub gguf_override: Option<PathBuf>,
}

impl ResidentSettings {
    #[must_use]
    pub fn from_env_with<F>(env_get: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let get = |k: &str| {
            env_get(k)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let enabled = get(ENV_RESIDENT).is_none_or(|v| {
            !matches!(
                v.to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        });
        let port = get(ENV_RESIDENT_PORT)
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|p| *p != 0)
            .unwrap_or(DEFAULT_RESIDENT_PORT);
        let idle_ttl_secs = get(ENV_IDLE_TTL_SECS)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        Self {
            enabled,
            port,
            idle_ttl_secs,
            override_url: get(ENV_INFER_URL),
            gguf_override: get(ENV_GGUF).map(PathBuf::from),
        }
    }

    #[must_use]
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }
}

// ── 状態ファイル ───────────────────────────────────────────────────────────────────────────────

/// 常駐の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidentState {
    /// 推論先が応答している。
    Ready,
    /// 起動中（モデル読み込み待ち）。
    Starting,
    /// 用意できない（理由と次の一手は `message` / `next_step`）。
    Unavailable,
    /// 「セッションの命名」が OFF なので常駐させていない。
    Disabled,
    /// アイドル自動アンロードで降ろした。
    Idle,
    /// supervisor が動いていない（daemon 停止中など）。
    Stopped,
}

impl ResidentState {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Starting => "starting",
            Self::Unavailable => "unavailable",
            Self::Disabled => "disabled",
            Self::Idle => "idle",
            Self::Stopped => "stopped",
        }
    }
}

/// `llama-server` の `/slots` と Prometheus `/metrics` から採取する軽量スナップショット。
/// 存在しない項目は `None` のまま省く（`kv_cache_usage_ratio` は build 13368 に存在しない）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidentMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_ctx: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_processing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_processing: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_deferred: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_cached_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_predicted_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_ms_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_ms_total: Option<u64>,
}

impl ResidentMetrics {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.n_ctx.is_none()
            && self.is_processing.is_none()
            && self.requests_processing.is_none()
            && self.requests_deferred.is_none()
            && self.prompt_tokens_total.is_none()
            && self.prompt_tokens_cached_total.is_none()
            && self.tokens_predicted_total.is_none()
            && self.prompt_ms_total.is_none()
            && self.predicted_ms_total.is_none()
    }

    pub fn merge_from(&mut self, other: Self) {
        if other.n_ctx.is_some() {
            self.n_ctx = other.n_ctx;
        }
        if other.is_processing.is_some() {
            self.is_processing = other.is_processing;
        }
        if other.requests_processing.is_some() {
            self.requests_processing = other.requests_processing;
        }
        if other.requests_deferred.is_some() {
            self.requests_deferred = other.requests_deferred;
        }
        if other.prompt_tokens_total.is_some() {
            self.prompt_tokens_total = other.prompt_tokens_total;
        }
        if other.prompt_tokens_cached_total.is_some() {
            self.prompt_tokens_cached_total = other.prompt_tokens_cached_total;
        }
        if other.tokens_predicted_total.is_some() {
            self.tokens_predicted_total = other.tokens_predicted_total;
        }
        if other.prompt_ms_total.is_some() {
            self.prompt_ms_total = other.prompt_ms_total;
        }
        if other.predicted_ms_total.is_some() {
            self.predicted_ms_total = other.predicted_ms_total;
        }
    }
}

/// `<state>/bokka/resident.json` — supervisor が書き、`vp bokka status` / vp-app / watcher が読む。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidentStatus {
    pub schema_version: u32,
    pub state: ResidentState,
    /// `existing` / `llama-server` / `lms` / `none`。
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ExistingSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<ResidentMetrics>,
    #[serde(default)]
    pub idle_ttl_secs: u64,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
    /// supervisor の pid（生死の確認用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_pid: Option<u32>,
    pub updated_at: String,
}

impl ResidentStatus {
    #[must_use]
    pub fn new(
        state: ResidentState,
        backend: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: STATUS_SCHEMA_VERSION,
            state,
            backend: backend.into(),
            source: None,
            endpoint: None,
            chat_model: None,
            embed_model: None,
            available_models: Vec::new(),
            model_path: None,
            pid: None,
            latency_ms: None,
            metrics: None,
            idle_ttl_secs: 0,
            message: message.into(),
            next_step: None,
            supervisor_pid: Some(std::process::id()),
            updated_at: chrono::Utc::now().to_rfc3339(),
        }
    }
}

/// 状態ファイルの置き場。
#[must_use]
pub fn status_path(state_dir: &Path) -> PathBuf {
    state_dir.join("bokka").join("resident.json")
}

/// 常駐 `llama-server` のログの置き場。
#[must_use]
pub fn server_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("bokka").join("llama-server.log")
}

pub fn write_status(state_dir: &Path, status: &ResidentStatus) -> crate::Result<()> {
    let path = status_path(state_dir);
    let body = serde_json::to_vec_pretty(status).map_err(|e| crate::BokkaError::Io {
        context: "resident.json のシリアライズ".to_string(),
        source: std::io::Error::other(e),
    })?;
    crate::store::atomic_write_bytes(&path, &body)
}

/// 状態ファイルを読む（無い・壊れている時は `None`）。
#[must_use]
pub fn read_status(state_dir: &Path) -> Option<ResidentStatus> {
    let raw = std::fs::read(status_path(state_dir)).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// 指定 PID のプロセスが生存しているか確認する（観測不能な環境は `None`）。
#[cfg(unix)]
#[must_use]
pub fn pid_alive(pid: u32) -> Option<bool> {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return Some(false);
    };
    if pid <= 0 {
        return Some(false);
    }
    // SAFETY: signal 0 は存在確認のみで対象プロセスへシグナルを送らない
    let r = unsafe { libc::kill(pid, 0) };
    if r == 0 {
        return Some(true);
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Some(false),
        Some(libc::EPERM) => Some(true),
        _ => None,
    }
}

#[cfg(windows)]
#[must_use]
pub fn pid_alive(pid: u32) -> Option<bool> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const STILL_ACTIVE: u32 = 259;

    if pid == 0 {
        return Some(false);
    }
    // SAFETY: 取得したハンドルは同一スコープ内で必ず CloseHandle する
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => {
                let mut code = 0u32;
                let ok = GetExitCodeProcess(handle, &mut code).is_ok();
                let _ = CloseHandle(handle);
                ok.then_some(code == STILL_ACTIVE)
            }
            Err(e) => {
                let raw = e.code().0 as u32;
                let code = if raw & 0xFFFF_0000 == 0x8007_0000 {
                    raw & 0xFFFF
                } else {
                    raw
                };
                match code {
                    ERROR_ACCESS_DENIED => Some(true),
                    ERROR_INVALID_PARAMETER => Some(false),
                    _ => None,
                }
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
#[must_use]
pub fn pid_alive(_pid: u32) -> Option<bool> {
    None
}

/// `supervisor_pid` の生存を検証し、supervisor が死んでいるのに `Ready` 等のまま残った状態を
/// `Stopped` に正規化して生存判定（`Option<bool>`）を返す。
pub fn normalize_status_liveness(status: &mut ResidentStatus) -> Option<bool> {
    let alive = status.supervisor_pid.and_then(pid_alive);
    if alive == Some(false) && status.state != ResidentState::Stopped {
        status.message = format!("（記録時点: {}）{}", status.state.label(), status.message);
        status.state = ResidentState::Stopped;
    }
    alive
}

// ── プロセス内の共有（daemon の watcher が同じプロセスの常駐を見つける） ────────────────────

static CURRENT_ENDPOINT: RwLock<Option<String>> = RwLock::new(None);
static CURRENT_STATUS: RwLock<Option<ResidentStatus>> = RwLock::new(None);
static LAST_USE_SECS: AtomicU64 = AtomicU64::new(0);

/// 推論先を公開する（supervisor が Ready にした時 / 降ろした時）。
pub fn publish_endpoint(endpoint: Option<String>) {
    let mut guard = CURRENT_ENDPOINT.write().unwrap_or_else(|e| e.into_inner());
    *guard = endpoint;
}

/// 同じプロセスの supervisor が公開している推論先。
#[must_use]
pub fn current_endpoint() -> Option<String> {
    CURRENT_ENDPOINT
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 最新スナップショットをメモリ内に公開する（`/api/health` は I/O なしでこれを読む）。
pub fn publish_status(status: Option<ResidentStatus>) {
    let mut guard = CURRENT_STATUS.write().unwrap_or_else(|e| e.into_inner());
    *guard = status;
}

/// 同じプロセスの supervisor が公開している最新ステータス。
#[must_use]
pub fn current_status() -> Option<ResidentStatus> {
    CURRENT_STATUS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 推論を使ったことを記録する（アイドル自動アンロードの基準 / 降ろした後の再起動の合図）。
pub fn touch() {
    LAST_USE_SECS.store(now_secs(), Ordering::Relaxed);
}

#[must_use]
pub fn last_use_secs() -> u64 {
    LAST_USE_SECS.load(Ordering::Relaxed)
}

/// watcher が使う推論先を決める（calculation + 読むだけ）:
/// `VP_BOKKA_INFER_URL` → 同じプロセスの常駐 → 状態ファイルの Ready → LM Studio の既定 `:1234`。
#[must_use]
pub fn resolve_infer_base_url(
    override_url: Option<&str>,
    in_process: Option<&str>,
    status: Option<&ResidentStatus>,
) -> String {
    if let Some(raw) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        // 非 loopback でもそのまま返す（呼び手が validate して拒否し、黙って別の先に流さない）。
        return raw.to_string();
    }
    if let Some(ep) = in_process.filter(|s| validate_loopback_url(s).is_some()) {
        return ep.to_string();
    }
    if let Some(ep) = status
        .filter(|s| s.state == ResidentState::Ready)
        .and_then(|s| s.endpoint.as_deref())
        .filter(|s| validate_loopback_url(s).is_some())
    {
        return ep.to_string();
    }
    loopback_base_for_port(PROBE_PORTS[0])
}

// ── 診断（`vp bokka status`） ───────────────────────────────────────────────────────────────

/// live probe の結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub endpoint: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `/v1/models` を叩いて応答と遅延を測る（loopback 以外は叩かない）。
pub async fn probe_models(base_url: &str, timeout: Duration) -> ProbeResult {
    let Some(url) = validate_loopback_url(base_url) else {
        return ProbeResult {
            endpoint: base_url.to_string(),
            ok: false,
            latency_ms: None,
            models: Vec::new(),
            error: Some("loopback ではないため叩きません".to_string()),
        };
    };
    let base = normalized_base(&url);
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return ProbeResult {
                endpoint: base,
                ok: false,
                latency_ms: None,
                models: Vec::new(),
                error: Some(e.to_string()),
            };
        }
    };
    let started = Instant::now();
    let res = client
        .get(format!("{base}/v1/models"))
        .timeout(timeout)
        .send()
        .await;
    let latency = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match res {
        Ok(resp) if resp.status().is_success() => {
            #[derive(Deserialize)]
            struct Models {
                #[serde(default)]
                data: Vec<Entry>,
            }
            #[derive(Deserialize)]
            struct Entry {
                id: String,
            }
            let models = resp
                .json::<Models>()
                .await
                .map(|m| m.data.into_iter().map(|e| e.id).collect())
                .unwrap_or_default();
            ProbeResult {
                endpoint: base,
                ok: true,
                latency_ms: Some(latency),
                models,
                error: None,
            }
        }
        Ok(resp) => ProbeResult {
            endpoint: base,
            ok: false,
            latency_ms: Some(latency),
            models: Vec::new(),
            error: Some(format!("HTTP {}", resp.status())),
        },
        Err(e) => ProbeResult {
            endpoint: base,
            ok: false,
            latency_ms: None,
            models: Vec::new(),
            error: Some(if e.is_timeout() {
                "応答なし（timeout）".to_string()
            } else {
                "接続できません".to_string()
            }),
        },
    }
}

/// `/slots` の JSON 配列から `n_ctx` と `is_processing` を取り出す（純関数）。
#[must_use]
pub fn parse_slots_json(raw: &str) -> ResidentMetrics {
    #[derive(Deserialize)]
    struct SlotEntry {
        n_ctx: Option<u64>,
        is_processing: Option<bool>,
    }
    let Ok(slots) = serde_json::from_str::<Vec<SlotEntry>>(raw) else {
        return ResidentMetrics::default();
    };
    if slots.is_empty() {
        return ResidentMetrics::default();
    }
    let n_ctx = slots.iter().find_map(|s| s.n_ctx);
    let any_flag = slots.iter().any(|s| s.is_processing.is_some());
    let is_processing = any_flag.then(|| slots.iter().any(|s| s.is_processing == Some(true)));
    ResidentMetrics {
        n_ctx,
        is_processing,
        ..ResidentMetrics::default()
    }
}

fn parse_prom_nonneg_f64(raw: &str) -> Option<f64> {
    let v = raw.parse::<f64>().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

fn prom_u64(raw: &str) -> Option<u64> {
    parse_prom_nonneg_f64(raw).map(|v| v.round() as u64)
}

fn prom_secs_to_ms(raw: &str) -> Option<u64> {
    parse_prom_nonneg_f64(raw).map(|v| (v * 1000.0).round() as u64)
}

/// `llama-server` Prometheus `/metrics` のテキストをパースする（純関数）。
/// 実測済みの 7 指標のみを拾い、コメント・未知指標・非有限値は無視する。
#[must_use]
pub fn parse_prometheus_metrics(raw: &str) -> ResidentMetrics {
    let mut m = ResidentMetrics::default();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (name, rest) = if let Some(brace_start) = trimmed.find('{') {
            let Some(brace_end) = trimmed[brace_start..].find('}') else {
                continue;
            };
            let end_idx = brace_start + brace_end + 1;
            (&trimmed[..brace_start], trimmed[end_idx..].trim_start())
        } else {
            let Some((n, r)) = trimmed.split_once(char::is_whitespace) else {
                continue;
            };
            (n, r.trim_start())
        };
        let Some(value_str) = rest.split_whitespace().next() else {
            continue;
        };
        match name {
            "llamacpp:prompt_tokens_total" => {
                if let Some(v) = prom_u64(value_str) {
                    m.prompt_tokens_total = Some(v);
                }
            }
            "llamacpp:prompt_tokens_cached_total" => {
                if let Some(v) = prom_u64(value_str) {
                    m.prompt_tokens_cached_total = Some(v);
                }
            }
            "llamacpp:prompt_seconds_total" => {
                if let Some(v) = prom_secs_to_ms(value_str) {
                    m.prompt_ms_total = Some(v);
                }
            }
            "llamacpp:tokens_predicted_total" => {
                if let Some(v) = prom_u64(value_str) {
                    m.tokens_predicted_total = Some(v);
                }
            }
            "llamacpp:tokens_predicted_seconds_total" => {
                if let Some(v) = prom_secs_to_ms(value_str) {
                    m.predicted_ms_total = Some(v);
                }
            }
            "llamacpp:requests_processing" => {
                if let Some(v) = prom_u64(value_str) {
                    m.requests_processing = Some(v);
                }
            }
            "llamacpp:requests_deferred" => {
                if let Some(v) = prom_u64(value_str) {
                    m.requests_deferred = Some(v);
                }
            }
            _ => {}
        }
    }
    m
}

/// 自前 `llama-server` の `/slots` と `/metrics` をベストエフォートで取得する（loopback 専用）。
/// どちらかが失敗・非対応でもエラーにせず取れた項目だけ返す。
pub async fn probe_resident_metrics(base_url: &str, timeout: Duration) -> Option<ResidentMetrics> {
    let url = validate_loopback_url(base_url)?;
    let base = normalized_base(&url);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .ok()?;
    let mut merged = ResidentMetrics::default();
    if let Ok(resp) = client
        .get(format!("{base}/slots"))
        .timeout(timeout)
        .send()
        .await
        && resp.status().is_success()
        && let Ok(text) = resp.text().await
    {
        merged.merge_from(parse_slots_json(&text));
    }
    if let Ok(resp) = client
        .get(format!("{base}/metrics"))
        .timeout(timeout)
        .send()
        .await
        && resp.status().is_success()
        && let Ok(text) = resp.text().await
    {
        merged.merge_from(parse_prometheus_metrics(&text));
    }
    (!merged.is_empty()).then_some(merged)
}

/// 状態・役割・probe から、人と Agent がすぐ打てる次の一手を組み立てる（calculation）。
#[must_use]
pub fn diagnose(
    status: Option<&ResidentStatus>,
    roles: RoleStates,
    probe: Option<&ProbeResult>,
    pins_synced: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    if !roles.is_effective(BokkaRole::SessionNaming) {
        out.push(
            "「セッションの命名」が解除されています。任せるなら: vp bokka role session-naming on"
                .to_string(),
        );
        return out;
    }
    match status {
        None => out.push(
            "常駐の状態が未記録です（daemon が歩荷くんの常駐を始めていません）。daemon を起動するか、手元で vp bokka serve を実行してください"
                .to_string(),
        ),
        Some(s) => match s.state {
            ResidentState::Ready => {}
            ResidentState::Starting => {
                out.push("モデルを読み込み中です。数十秒後に vp bokka status で再確認してください".to_string());
            }
            ResidentState::Idle => out.push(
                "アイドル自動アンロード中です。次の推論で自動的に起き直します（常時ウォームにするなら VP_BOKKA_IDLE_TTL_SECS=0）"
                    .to_string(),
            ),
            ResidentState::Disabled => out.push(
                "「セッションの命名」が OFF のため常駐を止めています。任せるなら: vp bokka role session-naming on"
                    .to_string(),
            ),
            ResidentState::Stopped => out.push(
                "supervisor が止まっています。daemon を起動するか vp bokka serve を実行してください".to_string(),
            ),
            ResidentState::Unavailable => {
                out.push(format!("用意できません: {}", s.message));
                if let Some(step) = s.next_step.as_deref() {
                    out.push(format!("次の一手: {step}"));
                }
            }
        },
    }
    if let Some(p) = probe
        && !p.ok
    {
        out.push(format!(
            "推論先 {} が応答しません（{}）",
            p.endpoint,
            p.error.as_deref().unwrap_or("不明")
        ));
    }
    if let Some(p) = probe
        && p.ok
        && select_chat_model(&p.models).is_none()
    {
        out.push(
            "推論先にチャットモデルが載っていません。PLaMo の chat / instruct を読み込んでください"
                .to_string(),
        );
    }
    if !pins_synced {
        out.push("pin 済みモデルが山小屋に揃っていません: vp bokka sync".to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn plamo3_chat_beats_plamo_translate_and_qwen_gemma_are_fallbacks() {
        // 実機の LM Studio の並び（翻訳専用が先に来る）でも PLaMo-3 chat を選ぶ。
        let lmstudio = s(&[
            "text-embedding-nomic-embed-text-v1.5",
            "qwen3.8-27b-mlx",
            "plamo-2-translate",
            "openai/gpt-oss-20b",
            "way-sft-plamo-3-8b-chat",
        ]);
        assert_eq!(
            select_chat_model(&lmstudio).as_deref(),
            Some("way-sft-plamo-3-8b-chat")
        );
        // PLaMo が無ければ Qwen / Gemma。
        assert_eq!(
            select_chat_model(&s(&["openai/gpt-oss-20b", "gemma-3-4b"])).as_deref(),
            Some("gemma-3-4b")
        );
        // 翻訳専用モデルは汎用チャット選択から除外される。
        assert_eq!(
            select_chat_model(&s(&["plamo-2-translate", "llama-3.2-3b"])).as_deref(),
            Some("llama-3.2-3b")
        );
        assert_eq!(select_chat_model(&s(&["plamo-2-translate"])), None);
        assert_eq!(chat_model_rank("plamo-2-translate"), None);
        assert_eq!(chat_model_rank("pfnet/plamo-3-translate-2b"), None);
        assert_eq!(chat_model_rank("plamo-3-translate-0.8b-GGUF"), None);
        assert!(is_translation_model_id("plamo-2-translate"));
        assert!(is_translation_model_id("pfnet/plamo-3-translate-2b"));
        assert!(is_translation_model_id("PLaMo-3-TRANSLATE-0.8b-GGUF"));
        assert!(!is_translation_model_id("pfnet/plamo-3-0.8b-fin-instruct"));
        assert_eq!(select_chat_model(&s(&["bge-m3", "text-embedding-3"])), None);
        assert_eq!(chat_model_rank("pfnet/plamo-3-0.8b-fin-instruct"), Some(0));
    }

    #[test]
    fn select_chat_model_excludes_mmproj_projectors() {
        assert_eq!(chat_model_rank("mmproj-plamo-3-8b-chat"), None);
        assert_eq!(chat_model_rank("mmproj-Qwen3-VL-4B"), None);
        assert_eq!(chat_model_rank("mmproj-model-f16"), None);
        assert_eq!(
            select_chat_model(&s(&["mmproj-plamo-3-8b-chat", "qwen3-4b"])).as_deref(),
            Some("qwen3-4b")
        );
        assert_eq!(
            select_chat_model(&s(&["mmproj-Qwen3-VL-4B", "llama-3.2-3b"])).as_deref(),
            Some("llama-3.2-3b")
        );
        assert_eq!(select_chat_model(&s(&["mmproj-model-f16", "bge-m3"])), None);
    }

    #[test]
    fn embed_model_prefers_plamo_embedding() {
        assert_eq!(
            select_embed_model(&s(&[
                "text-embedding-nomic-embed-text-v1.5",
                "pfnet/plamo-embedding-1b",
                "plamo-3-8b-chat"
            ]))
            .as_deref(),
            Some("pfnet/plamo-embedding-1b")
        );
        assert_eq!(
            select_embed_model(&s(&["x-rerank", "nomic-embed"])).as_deref(),
            Some("nomic-embed")
        );
        assert_eq!(select_embed_model(&s(&["plamo-3-chat"])), None);
    }

    #[test]
    fn loopback_validation_rejects_remote_and_userinfo() {
        assert!(validate_loopback_url("http://127.0.0.1:1234").is_some());
        assert!(validate_loopback_url("http://localhost:8080/").is_some());
        assert!(validate_loopback_url("http://[::1]:1234").is_some());
        assert!(validate_loopback_url("https://api.openai.com").is_none());
        assert!(validate_loopback_url("http://user:pw@127.0.0.1:1234").is_none());
        assert!(validate_loopback_url("http://127.0.0.1:1234/?x=1").is_none());
        assert!(validate_loopback_url("ftp://127.0.0.1").is_none());
        assert!(validate_loopback_url("").is_none());
    }

    #[test]
    fn discover_gguf_ranks_plamo_first_and_skips_mmproj_and_embeddings() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("models");
        let mk = |rel: &str, size: usize| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![0u8; size]).unwrap();
        };
        mk(
            "mmnga/plamo-2-translate-gguf/plamo-2-translate-Q6_K.gguf",
            10,
        );
        mk(
            "Unigohan/Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M.gguf",
            30,
        );
        mk("lmstudio-community/Qwen3-4B-GGUF/Qwen3-4B-Q4_K_M.gguf", 5);
        mk("lmstudio-community/Qwen3-4B-GGUF/mmproj-Qwen3-4B.gguf", 1);
        mk(
            "nomic/nomic-embed-text-v1.5-GGUF/nomic-embed-text-v1.5.Q8_0.gguf",
            1,
        );
        mk("x/readme.md", 1);

        let found = discover_gguf(&[root.clone(), tmp.path().join("missing")]);
        let names: Vec<&str> = found.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M",
                "Qwen3-4B-GGUF/Qwen3-4B-Q4_K_M",
            ]
        );
        assert_eq!(found[0].alias(), "Way-plamo3-Q4_K_M");
        assert_eq!(found[0].bytes, 30);

        let overview_found = discover_gguf_for_overview(&[root, tmp.path().join("missing")]);
        let overview_names: Vec<&str> = overview_found.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            overview_names,
            vec![
                "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M",
                "Qwen3-4B-GGUF/Qwen3-4B-Q4_K_M",
                "plamo-2-translate-gguf/plamo-2-translate-Q6_K",
            ]
        );
    }

    fn assert_preferred_quant(size: u64, expected: &str) {
        let quants = ["Q2_K", "Q3_K_M", "Q4_K_M", "Q5_K_M", "Q6_K", "Q8_0", "f16"];
        let mut candidates: Vec<_> = quants
            .iter()
            .enumerate()
            .map(|(i, quant)| {
                let stem = format!("plamo-3-0.8b-fin-instruct.{quant}");
                GgufCandidate {
                    path: PathBuf::from(format!("/models/plamo/{stem}.gguf")),
                    name: stem,
                    bytes: size + i as u64,
                }
            })
            .collect();
        sort_gguf_candidates(&mut candidates);
        assert!(candidates[0].name.ends_with(expected), "{candidates:?}");
    }

    #[test]
    fn sort_gguf_prefers_quality_for_small_models() {
        assert_preferred_quant(2 * 1024 * 1024 * 1024 - 5, "Q8_0");
    }

    #[test]
    fn sort_gguf_prefers_balanced_quant_for_large_models() {
        assert_preferred_quant(2 * 1024 * 1024 * 1024 + 1, "Q4_K_M");
    }

    #[test]
    fn sort_gguf_keeps_models_ordered_by_rank_then_representative_size() {
        let candidate = |dir: &str, stem: &str, bytes| GgufCandidate {
            path: PathBuf::from(format!("/{dir}/{stem}.gguf")),
            name: format!("{dir}/{stem}"),
            bytes,
        };
        let mut candidates = vec![
            candidate("a", "plamo-instruct.Q2_K", 10),
            candidate("a", "plamo-instruct.Q8_0", 50),
            candidate("b", "plamo-instruct.Q4_K_M", 20),
            candidate("a", "plamo-other.Q4_K_M", 30),
            candidate("c", "Qwen3-Q8_0", 1),
        ];
        sort_gguf_candidates(&mut candidates);
        assert_eq!(
            candidates
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "a/plamo-instruct.Q8_0",
                "a/plamo-instruct.Q2_K",
                "b/plamo-instruct.Q4_K_M",
                "a/plamo-other.Q4_K_M",
                "c/Qwen3-Q8_0",
            ]
        );
    }

    fn base_inputs() -> PlanInputs {
        PlanInputs {
            resident_port: DEFAULT_RESIDENT_PORT,
            ..PlanInputs::default()
        }
    }

    fn cand() -> GgufCandidate {
        GgufCandidate {
            path: PathBuf::from("/m/Way-plamo3-Q4_K_M.gguf"),
            name: "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M".into(),
            bytes: 1,
        }
    }

    #[test]
    fn plan_prefers_override_then_resident_then_probed_then_spawn() {
        // override は loopback 検証必須。
        let mut i = base_inputs();
        i.override_url = Some("https://example.com".into());
        i.probed_url = Some("http://127.0.0.1:1234".into());
        assert!(
            matches!(plan_backend(&i), BackendPlan::Unavailable { reason, .. } if reason.contains("loopback"))
        );

        i.override_url = Some("http://127.0.0.1:9999/".into());
        assert!(
            matches!(plan_backend(&i), BackendPlan::Unavailable { reason, .. } if reason.contains("応答しません"))
        );
        i.override_alive = true;
        assert_eq!(
            plan_backend(&i),
            BackendPlan::Existing {
                base_url: "http://127.0.0.1:9999".into(),
                source: ExistingSource::Override
            }
        );

        let mut i = base_inputs();
        i.resident_alive = true;
        i.probed_url = Some("http://127.0.0.1:1234".into());
        assert!(matches!(
            plan_backend(&i),
            BackendPlan::Existing {
                source: ExistingSource::Resident,
                ..
            }
        ));

        let mut i = base_inputs();
        i.probed_url = Some("http://127.0.0.1:1234".into());
        i.llama_server = Some("/opt/homebrew/bin/llama-server".into());
        i.gguf = vec![cand()];
        assert!(matches!(
            plan_backend(&i),
            BackendPlan::Existing {
                source: ExistingSource::Probed,
                ..
            }
        ));

        i.probed_url = None;
        assert_eq!(
            plan_backend(&i),
            BackendPlan::SpawnLlama {
                bin: "/opt/homebrew/bin/llama-server".into(),
                model: cand(),
                port: DEFAULT_RESIDENT_PORT
            }
        );
    }

    #[test]
    fn plan_falls_back_to_lms_and_then_explains_next_step() {
        let mut i = base_inputs();
        i.llama_server = Some("/x/llama-server".into());
        assert!(
            matches!(plan_backend(&i), BackendPlan::Unavailable { next_step, .. } if next_step.contains("VP_BOKKA_GGUF"))
        );
        i.lms = Some("/h/.lmstudio/bin/lms".into());
        assert_eq!(
            plan_backend(&i),
            BackendPlan::StartLms {
                bin: "/h/.lmstudio/bin/lms".into()
            }
        );
        let i = base_inputs();
        assert!(
            matches!(plan_backend(&i), BackendPlan::Unavailable { next_step, .. } if next_step.contains("llama-server"))
        );
    }

    #[test]
    fn llama_args_bind_loopback_only() {
        let args = llama_server_args(&cand(), 39_281);
        let host = args.iter().position(|a| a == "--host").unwrap();
        assert_eq!(args[host + 1], "127.0.0.1");
        assert!(args.contains(&"39281".to_string()));
        assert!(args.contains(&"Way-plamo3-Q4_K_M".to_string()));
        assert!(args.contains(&"--metrics".to_string()));
    }

    #[test]
    fn settings_from_env_default_warm_and_parse_overrides() {
        let none = ResidentSettings::from_env_with(|_| None);
        assert!(none.enabled);
        assert_eq!(none.port, DEFAULT_RESIDENT_PORT);
        assert_eq!(none.idle_ttl_secs, 0, "既定は常時ウォーム");

        let env = |k: &str| match k {
            ENV_RESIDENT => Some("off".to_string()),
            ENV_RESIDENT_PORT => Some("40000".to_string()),
            ENV_IDLE_TTL_SECS => Some("600".to_string()),
            ENV_GGUF => Some("/m/a.gguf".to_string()),
            _ => None,
        };
        let s = ResidentSettings::from_env_with(env);
        assert!(!s.enabled);
        assert_eq!(s.port, 40_000);
        assert_eq!(s.idle_ttl_secs, 600);
        assert_eq!(s.gguf_override, Some(PathBuf::from("/m/a.gguf")));
    }

    #[test]
    fn detect_llama_server_honors_env_then_known_paths() {
        let exists = |p: &Path| p == Path::new("/opt/homebrew/bin/llama-server");
        assert_eq!(
            detect_llama_server(|_| None, exists),
            Some(PathBuf::from("/opt/homebrew/bin/llama-server"))
        );
        let env = |k: &str| (k == ENV_LLAMA_SERVER).then(|| "/nope/llama-server".to_string());
        assert_eq!(
            detect_llama_server(env, exists),
            None,
            "明示指定が無ければ探さない"
        );
        assert_eq!(detect_lms(Some(Path::new("/h")), |_| false), None);
    }

    #[test]
    fn resolve_infer_base_url_order() {
        let ready = {
            let mut s = ResidentStatus::new(ResidentState::Ready, "llama-server", "ok");
            s.endpoint = Some("http://127.0.0.1:39281".into());
            s
        };
        assert_eq!(
            resolve_infer_base_url(
                Some("http://127.0.0.1:7"),
                Some("http://127.0.0.1:8"),
                Some(&ready)
            ),
            "http://127.0.0.1:7"
        );
        assert_eq!(
            resolve_infer_base_url(None, Some("http://127.0.0.1:8"), Some(&ready)),
            "http://127.0.0.1:8"
        );
        assert_eq!(
            resolve_infer_base_url(None, None, Some(&ready)),
            "http://127.0.0.1:39281"
        );
        let mut starting = ready.clone();
        starting.state = ResidentState::Starting;
        assert_eq!(
            resolve_infer_base_url(None, None, Some(&starting)),
            "http://127.0.0.1:1234"
        );
    }

    #[test]
    fn status_roundtrip_and_diagnose_next_steps() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(read_status(tmp.path()).is_none());
        let mut st = ResidentStatus::new(ResidentState::Unavailable, "none", "見つかりません");
        st.next_step = Some("brew install llama.cpp".into());
        write_status(tmp.path(), &st).unwrap();
        let back = read_status(tmp.path()).unwrap();
        assert_eq!(back, st);

        let lines = diagnose(Some(&back), RoleStates::default(), None, true);
        assert!(lines.iter().any(|l| l.contains("brew install llama.cpp")));

        let off = RoleStates {
            session_naming: false,
            topic_shift: true,
            ..RoleStates::default()
        };
        let lines = diagnose(Some(&back), off, None, true);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("vp bokka role session-naming on"));

        let mut ready = ResidentStatus::new(ResidentState::Ready, "existing", "ok");
        ready.endpoint = Some("http://127.0.0.1:1234".into());
        let probe = ProbeResult {
            endpoint: "http://127.0.0.1:1234".into(),
            ok: true,
            latency_ms: Some(3),
            models: s(&["way-sft-plamo-3-8b-chat"]),
            error: None,
        };
        assert!(diagnose(Some(&ready), RoleStates::default(), Some(&probe), true).is_empty());
        let lines = diagnose(Some(&ready), RoleStates::default(), Some(&probe), false);
        assert!(lines.iter().any(|l| l.contains("vp bokka sync")));
        assert!(diagnose(None, RoleStates::default(), None, true)[0].contains("vp bokka serve"));
    }

    #[test]
    fn resident_status_available_models_serde_backward_compatible() {
        let mut st = ResidentStatus::new(ResidentState::Ready, "external", "ok");
        st.available_models = s(&["way-sft-plamo-3-8b-chat", "qwen3.8-27b-mlx"]);
        let json = serde_json::to_string(&st).unwrap();
        assert!(json.contains("\"available_models\""));
        let decoded: ResidentStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.available_models, st.available_models);

        // 空のときは省略され、旧形式 JSON（フィールド無し）からも復元できる
        let mut empty = ResidentStatus::new(ResidentState::Ready, "external", "ok");
        empty.available_models.clear();
        let empty_json = serde_json::to_string(&empty).unwrap();
        assert!(!empty_json.contains("available_models"));
        let decoded_legacy: ResidentStatus = serde_json::from_str(&empty_json).unwrap();
        assert!(decoded_legacy.available_models.is_empty());
    }

    #[test]
    fn match_server_model_rank_handles_safe_forms_and_rejects_false_matches() {
        // 0: 完全一致 / 1: 小文字完全一致
        assert_eq!(
            match_server_model_rank("Qwen3-1.7B-pfn-qfin", "Qwen3-1.7B-pfn-qfin"),
            Some(0)
        );
        assert_eq!(
            match_server_model_rank("Qwen3-1.7B-pfn-qfin", "qwen3-1.7b-pfn-qfin"),
            Some(1)
        );
        // 2: 末尾セグメント正規化 / GGUF 親ディレクトリ正規化
        assert_eq!(
            match_server_model_rank("Qwen3-1.7B-pfn-qfin", "pfnet/Qwen3-1.7B-pfn-qfin-gguf"),
            Some(2)
        );
        assert_eq!(
            match_server_model_rank(
                "way-sft-plamo-3-8b-chat",
                "Unigohan/Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M.gguf"
            ),
            Some(2)
        );
        assert_eq!(
            match_server_model_rank(
                "Way-plamo3-Q4_K_M",
                "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M"
            ),
            Some(2)
        );
        // 3: 量子化/フォーマットサフィックス除去（'-' / '.' / '_' 区切り）
        assert_eq!(
            match_server_model_rank("Qwen3-1.7B-pfn-qfin-Q4_K_M", "pfnet/Qwen3-1.7B-pfn-qfin"),
            Some(3)
        );
        assert_eq!(
            match_server_model_rank(
                "lmstudio-community/qwen2.5-7b-instruct",
                "Qwen2.5-7B-Instruct.Q4_K_M"
            ),
            Some(3)
        );
        assert_eq!(
            match_server_model_rank(
                "lmstudio-community/qwen2.5-7b-instruct",
                "Qwen2.5-7B-Instruct_Q4_K_M"
            ),
            Some(3)
        );

        // 誤マッチ拒否ケース
        assert_eq!(
            match_server_model_rank("qwen/qwen3-4b-thinking-2507", "Qwen/Qwen3-4B"),
            None
        );
        assert_eq!(match_server_model_rank("qwen3-14b", "org/qwen3-1"), None);
        assert_eq!(
            match_server_model_rank("plamo-3", "pfnet/plamo-3-0.8b-fin-instruct"),
            None
        );
        assert_eq!(
            match_server_model_rank("way-sft-plamo-3-8b-chat", "pfnet/plamo-3-8b-chat"),
            None
        );
        assert_eq!(
            match_server_model_rank("qwen3-8b-q4_k_m", "models/Q4_K_M.gguf"),
            None
        );
        assert_eq!(match_server_model_rank("foo", "foo/.gguf"), None);
        assert_eq!(match_server_model_rank("foo", "org/my-foo-model"), None);
        assert_eq!(
            match_server_model_rank("text-embedding-plamo-3-0.8b", "plamo-3-0.8b"),
            None
        );
        assert_eq!(
            match_server_model_rank("bge-reranker-base", "bge-base"),
            None
        );
        assert_eq!(
            match_server_model_rank(
                "mmproj-plamo-3-8b-chat",
                "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M"
            ),
            None
        );
        // 空 GGUF 親（"-gguf/x"）も親照合に使わない
        assert_eq!(match_server_model_rank("other", "-gguf/x"), None);
        // 翻訳専用と非翻訳モデルのクロス誤マッチを禁止
        assert_eq!(
            match_server_model_rank("plamo-3-translate-2b", "plamo-3-2b"),
            None
        );

        // resolve_chat_model_id は完全一致を quant 一致より優先し、embedding / mmproj / rerank を除外
        let avail = s(&[
            "pfnet/plamo-embedding-1b",
            "mmproj-qwen3-4b.gguf",
            "bge-reranker-base",
            "Qwen3-4B-Q4_K_M",
            "Qwen3-4B",
        ]);
        assert_eq!(
            resolve_chat_model_id(&avail, "Qwen3-4B").as_deref(),
            Some("Qwen3-4B")
        );
        assert_eq!(resolve_chat_model_id(&avail, "mmproj-qwen3-4b"), None);
        assert_eq!(
            resolve_chat_model_id(&avail, "pfnet/plamo-embedding-1b"),
            None
        );
        assert_eq!(resolve_chat_model_id(&avail, "bge-reranker-base"), None);
    }

    #[test]
    fn parse_slots_json_extracts_ctx_and_processing() {
        let raw = r#"[{"id":0,"n_ctx":4096,"speculative":false,"is_processing":false}]"#;
        let m = parse_slots_json(raw);
        assert_eq!(m.n_ctx, Some(4096));
        assert_eq!(m.is_processing, Some(false));

        let busy = r#"[{"id":0,"n_ctx":4096,"is_processing":false},{"id":1,"n_ctx":4096,"is_processing":true}]"#;
        assert_eq!(parse_slots_json(busy).is_processing, Some(true));

        assert!(parse_slots_json("not json").is_empty());
        assert!(parse_slots_json("[]").is_empty());
    }

    #[test]
    fn parse_prometheus_metrics_extracts_verified_llamacpp_counters() {
        let raw = r#"
# HELP llamacpp:prompt_tokens_total Number of prompt tokens processed.
# TYPE llamacpp:prompt_tokens_total counter
llamacpp:prompt_tokens_total 1058
llamacpp:prompt_tokens_cached_total{model="sarashina"} 256
llamacpp:prompt_seconds_total 1.25 1700000000
llamacpp:tokens_predicted_total 42
llamacpp:tokens_predicted_seconds_total 0.875
llamacpp:requests_processing 1
llamacpp:requests_deferred 0
llamacpp:unknown_future_metric 999
llamacpp:prompt_tokens_total NaN
"#;
        let m = parse_prometheus_metrics(raw);
        assert_eq!(
            m.prompt_tokens_total,
            Some(1058),
            "NaN must not clobber valid value"
        );
        assert_eq!(m.prompt_tokens_cached_total, Some(256));
        assert_eq!(m.prompt_ms_total, Some(1250));
        assert_eq!(m.tokens_predicted_total, Some(42));
        assert_eq!(m.predicted_ms_total, Some(875));
        assert_eq!(m.requests_processing, Some(1));
        assert_eq!(m.requests_deferred, Some(0));
    }

    #[test]
    fn touch_and_publish_are_process_wide() {
        publish_endpoint(Some("http://127.0.0.1:39281".into()));
        assert_eq!(
            current_endpoint().as_deref(),
            Some("http://127.0.0.1:39281")
        );
        publish_endpoint(None);
        assert_eq!(current_endpoint(), None);

        let st = ResidentStatus::new(ResidentState::Ready, "llama-server", "ok");
        publish_status(Some(st.clone()));
        assert_eq!(current_status(), Some(st));
        publish_status(None);
        assert_eq!(current_status(), None);

        touch();
        assert!(last_use_secs() > 0);
    }

    #[tokio::test]
    async fn probe_refuses_non_loopback_without_network() {
        let r = probe_models("https://example.com", Duration::from_millis(10)).await;
        assert!(!r.ok);
        assert!(r.error.unwrap().contains("loopback"));
        assert!(
            probe_resident_metrics("https://example.com", Duration::from_millis(10))
                .await
                .is_none()
        );
    }
}
