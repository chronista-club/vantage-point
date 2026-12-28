//! Bokka Base の `Lab` タブ（モデル比較ラボ）。
//!
//! - **推論先（loopback 厳守）**: `bokka_chat::build_chat_completions_url` と
//!   `vp_bokka::resident::resolve_infer_base_url` / `probe_models` を再利用し、
//!   リダイレクト・プロキシを無効化した `reqwest::Client` のみを使う。
//! - **比較実行**: `Sequential`（既定・メモリ安全・正確な tok/s）と `Parallel`（並列）を切り替え可能。
//!   未ロードのモデルはそのカラムだけエラーにして残りの比較を継続する。
//! - **Thinking 分離**: `<think>...</think>`（未閉じ・prefill 型含む）と `delta.reasoning_content` を
//!   思考テキストと本文へリアルタイム分離する。
//! - **Profile 連携**: `<vp_config_dir>/bokka-profiles.kdl` を symlink 拒否・サイズ上限付きで読み込み、
//!   「推奨モデルに設定」で既存プロファイルや `system` / `label` / `description` / `max-tokens` を壊さず
//!   atomic write（Unix 0700/0600）で `preferred_model` を更新する。

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use club_kdl::{Document, Node};
use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName, CreoIconSize, CreoPill,
    CreoPillSize, CreoPillVariant, CreoSurface, CreoTextarea, CreoTheme, SurfaceElevation,
    SurfacePadding, TextareaSubmitMode, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder,
};
use vp_bokka::overview::BokkaOverview;
use vp_bokka::resident::{
    ENV_INFER_URL, chat_model_rank, current_endpoint, normalize_status_liveness, normalized_base,
    probe_models, read_status, resolve_infer_base_url, touch, validate_loopback_url,
};

use vp_bokka::chat::{build_chat_completions_url, resolve_chat_model_with_hint};

use super::VpShell;
use super::bokka_chat::{LAB_UNLOADED_MODEL_HINT, format_elapsed_ms};
use super::bokka_models::{BokkaBaseTab, model_lab_key};
use super::world_center::split_models_by_kind;

pub(crate) const MAX_LAB_MODELS: usize = 4;
pub(crate) const MAX_LAB_RESPONSE_BYTES: usize = 128 * 1024;
const MAX_SSE_LINE_BYTES: usize = 64 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_ERROR_BODY_CHARS: usize = 240;
const MAX_BANNER_MESSAGE_CHARS: usize = 240;
const DEFAULT_MAX_TOKENS: u32 = 1024;

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(60);
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(5);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(120);

const TRUNCATED_RESPONSE_MSG: &str = "応答が上限サイズ（128 KiB）に達したため切り上げました";
const STOPPED_RESPONSE_MSG: &str = "比較実行を停止しました";
const EMPTY_RESPONSE_MSG: &str = "空の応答が返されました（思考ブロックのみ、または出力なし）";

// ── Profile レジストリ（vantage_point::bokka_acp_profiles と同一スキーマ）─────────────────────

pub(crate) const PROFILES_FILE_NAME: &str = "bokka-profiles.kdl";
pub(crate) const DEFAULT_PROFILE_ID: &str = "default";
pub(crate) const MAX_PROFILE_ID_LEN: usize = 64;
pub(crate) const MAX_LABEL_CHARS: usize = 64;
pub(crate) const MAX_DESCRIPTION_CHARS: usize = 256;
pub(crate) const MAX_MODEL_HINT_LEN: usize = 256;
pub(crate) const MAX_SYSTEM_PROMPT_BYTES: usize = 16 * 1024;
pub(crate) const MAX_PROFILES_FILE_BYTES: u64 = 256 * 1024;
pub(crate) const MIN_PROFILE_MAX_TOKENS: u32 = 64;
pub(crate) const MAX_PROFILE_MAX_TOKENS: u32 = 8192;

const DEFAULT_SYSTEM_PROMPT: &str = "あなたは歩荷くん（Vantage Point に常駐するローカルアシスタント）です。\
簡潔で丁寧な日本語で応答してください。設計の相談・手順の整理・メモの要約など、\
要点を分かりやすく構造化して答えてください。";

const WRITER_SYSTEM_PROMPT: &str = "あなたは整文ボッカ（文章推敲・要約に特化したローカルアシスタント）です。\
文章の要約・言い換え・PR 本文やドキュメントの下書き・日本語の推敲を担当します。\
元の意図や事実を損なわず、読みやすく簡潔な日本語に整えて返答してください。";

const CODER_SYSTEM_PROMPT: &str = "あなたはコードボッカ（コードリーディング・設計相談に特化したローカルアシスタント）です。\
コードの意図解説・設計トレードオフの整理・短いスニペットの提案を担当します。\
根拠と注意点を簡潔に構造化して日本語で返答してください。";

const NAMER_SYSTEM_PROMPT: &str = "あなたは命名ボッカ（短く的確な命名に特化したローカルアシスタント）です。\
セッションタイトル・ブランチ名・変数名・短いラベル案の提案を担当します。\
余計な前置きを省き、簡潔な候補を箇条書きで列挙してください。";

static PROFILE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 1 つの Bokka プロファイル定義（`bokka-profiles.kdl` と互換）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LabProfile {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) description: String,
    pub(crate) system_prompt: String,
    pub(crate) preferred_model: Option<String>,
    pub(crate) max_tokens: Option<u32>,
}

impl LabProfile {
    #[must_use]
    pub(crate) fn effective_max_tokens(&self, default: u32) -> u32 {
        self.max_tokens.map_or(default, clamp_max_tokens)
    }
}

/// 組み込み既定プロファイル 4 種（順序固定）。
#[must_use]
pub(crate) fn builtin_profiles() -> Vec<LabProfile> {
    vec![
        LabProfile {
            id: DEFAULT_PROFILE_ID.to_string(),
            label: "歩荷くん".to_string(),
            description: "Vantage Point 常駐のローカル相棒。簡潔・丁寧な日本語で雑談・思考整理・作業メモを支援。".to_string(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            preferred_model: None,
            max_tokens: None,
        },
        LabProfile {
            id: "writer".to_string(),
            label: "整文ボッカ".to_string(),
            description: "文章の要約・言い換え・PR/ドキュメント下書き・日本語推敲に特化。".to_string(),
            system_prompt: WRITER_SYSTEM_PROMPT.to_string(),
            preferred_model: None,
            max_tokens: None,
        },
        LabProfile {
            id: "coder".to_string(),
            label: "コードボッカ".to_string(),
            description: "コードリーディング・設計相談・短いスニペット解説に特化。".to_string(),
            system_prompt: CODER_SYSTEM_PROMPT.to_string(),
            preferred_model: None,
            max_tokens: None,
        },
        LabProfile {
            id: "namer".to_string(),
            label: "命名ボッカ".to_string(),
            description: "セッションタイトル・ブランチ名・変数名・短いラベル案出しに特化。".to_string(),
            system_prompt: NAMER_SYSTEM_PROMPT.to_string(),
            preferred_model: None,
            max_tokens: None,
        },
    ]
}

#[must_use]
pub(crate) fn is_valid_profile_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PROFILE_ID_LEN {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

#[must_use]
pub(crate) fn is_valid_model_hint(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= MAX_MODEL_HINT_LEN
        && model.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@' | '+')
        })
}

#[must_use]
pub(crate) fn clamp_max_tokens(value: u32) -> u32 {
    value.clamp(MIN_PROFILE_MAX_TOKENS, MAX_PROFILE_MAX_TOKENS)
}

#[must_use]
pub(crate) fn default_profiles_path() -> PathBuf {
    vp_paths::vp_config_dir().join(PROFILES_FILE_NAME)
}

fn normalize_single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn truncate_profile_field(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// 組み込み + `<vp_config_dir>/bokka-profiles.kdl` のレジストリ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LabProfileRegistry {
    profiles: Vec<LabProfile>,
}

impl Default for LabProfileRegistry {
    fn default() -> Self {
        Self::builtin()
    }
}

impl LabProfileRegistry {
    #[must_use]
    pub(crate) fn builtin() -> Self {
        Self {
            profiles: builtin_profiles(),
        }
    }

    #[must_use]
    pub(crate) fn load_from_path(path: &Path) -> Self {
        match read_profiles_file_safe(path) {
            Ok(Some(content)) => match Self::from_kdl(&content) {
                Ok(reg) => reg,
                Err(e) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "bokka-profiles.kdl パース失敗のため組み込み既定を使います"
                    );
                    Self::builtin()
                }
            },
            Ok(None) => Self::builtin(),
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "bokka-profiles.kdl 読込拒否/失敗のため組み込み既定を使います"
                );
                Self::builtin()
            }
        }
    }

    pub(crate) fn from_kdl(content: &str) -> Result<Self, String> {
        if content.trim().is_empty() {
            return Ok(Self::builtin());
        }
        let doc =
            Document::parse(content).map_err(|e| format!("bokka-profiles.kdl パース失敗: {e}"))?;
        let mut profiles = builtin_profiles();
        for node in doc.nodes() {
            if node.name() != "profile" {
                continue;
            }
            let Some(id) = node.arg(0).and_then(|v| v.as_string()) else {
                continue;
            };
            if !is_valid_profile_id(id) {
                continue;
            }
            let existing = profiles.iter().find(|p| p.id == id);
            let Some(profile) = parse_profile_node(node, id, existing) else {
                continue;
            };
            if let Some(slot) = profiles.iter_mut().find(|p| p.id == profile.id) {
                *slot = profile;
            } else {
                profiles.push(profile);
            }
        }
        Ok(Self { profiles })
    }

    #[must_use]
    pub(crate) fn profiles(&self) -> &[LabProfile] {
        &self.profiles
    }

    #[must_use]
    pub(crate) fn get(&self, id: &str) -> Option<&LabProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    #[must_use]
    pub(crate) fn default_profile(&self) -> &LabProfile {
        self.get(DEFAULT_PROFILE_ID)
            .unwrap_or_else(|| &self.profiles[0])
    }

    #[must_use]
    pub(crate) fn resolve(&self, id: Option<&str>) -> &LabProfile {
        id.and_then(|name| self.get(name))
            .unwrap_or_else(|| self.default_profile())
    }
}

fn parse_profile_node(
    node: &Node<'_>,
    id: &str,
    existing: Option<&LabProfile>,
) -> Option<LabProfile> {
    let system_prompt = if let Some(child) = node.child("system") {
        let text = child.arg(0).and_then(|v| v.as_string())?;
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_SYSTEM_PROMPT_BYTES {
            return None;
        }
        trimmed.to_string()
    } else if let Some(prop) = node.prop("system") {
        let text = prop.as_string()?;
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_SYSTEM_PROMPT_BYTES {
            return None;
        }
        trimmed.to_string()
    } else {
        existing?.system_prompt.clone()
    };

    let label = match node.prop("label") {
        Some(v) => {
            let raw = v.as_string()?;
            let normalized = normalize_single_line(raw);
            if normalized.is_empty() {
                existing.map_or_else(|| id.to_string(), |p| p.label.clone())
            } else {
                truncate_profile_field(&normalized, MAX_LABEL_CHARS)
            }
        }
        None => existing.map_or_else(|| id.to_string(), |p| p.label.clone()),
    };

    let description = match node.prop("description") {
        Some(v) => {
            let raw = v.as_string()?;
            truncate_profile_field(&normalize_single_line(raw), MAX_DESCRIPTION_CHARS)
        }
        None => existing.map_or_else(String::new, |p| p.description.clone()),
    };

    let preferred_model = match node.prop("model") {
        Some(v) if v.is_null() => None,
        Some(v) => {
            let raw = v.as_string()?.trim();
            if raw.is_empty() {
                None
            } else if is_valid_model_hint(raw) {
                Some(raw.to_string())
            } else {
                return None;
            }
        }
        None => existing.and_then(|p| p.preferred_model.clone()),
    };

    let max_tokens = match node.prop("max-tokens") {
        Some(v) if v.is_null() => None,
        Some(v) => {
            let raw = v.as_integer()?;
            Some(raw.clamp(
                i128::from(MIN_PROFILE_MAX_TOKENS),
                i128::from(MAX_PROFILE_MAX_TOKENS),
            ) as u32)
        }
        None => existing.and_then(|p| p.max_tokens),
    };

    Some(LabProfile {
        id: id.to_string(),
        label,
        description,
        system_prompt,
        preferred_model,
        max_tokens,
    })
}

/// KDL v2 文字列リテラル生成を `club_kdl` 本体の formatter に委譲する。
#[must_use]
fn kdl_string_literal(value: &str) -> String {
    club_kdl::Value::String(std::borrow::Cow::Borrowed(value)).to_string()
}

/// 行が装飾なしの自動追記 `profile <id> model=<model>` オーバーライド行（正規形完全一致）であればその `id` を返す。
fn parse_standalone_model_override_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") {
        return None;
    }
    let doc = Document::parse(trimmed).ok()?;
    let nodes = doc.nodes();
    if nodes.len() != 1 {
        return None;
    }
    let node = &nodes[0];
    let entries = node.entries();
    if node.name() != "profile"
        || node.ty().is_some()
        || !node.children().is_empty()
        || entries.len() != 2
        || entries.iter().any(|e| e.ty().is_some())
    {
        return None;
    }
    let id = if entries[0].name().is_none() {
        entries[0].value().as_string()?
    } else {
        return None;
    };
    if !is_valid_profile_id(id) || entries[1].name() != Some("model") {
        return None;
    }
    let model = entries[1].value().as_string()?;
    let canonical = format!(
        "profile {} model={}",
        kdl_string_literal(id),
        kdl_string_literal(model)
    );
    if trimmed != canonical {
        return None;
    }
    Some(id.to_string())
}

/// 各行の内容部分（末尾の `\r\n` / `\n` を除く）のバイト範囲を返す。
fn line_byte_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        let rel_nl = bytes[start..].iter().position(|&b| b == b'\n');
        let (raw_end, next_start) = match rel_nl {
            Some(pos) => (start + pos, start + pos + 1),
            None => (bytes.len(), bytes.len()),
        };
        let content_end = if raw_end > start && bytes[raw_end - 1] == b'\r' {
            raw_end - 1
        } else {
            raw_end
        };
        ranges.push((start, content_end));
        start = next_start;
    }
    ranges
}

fn append_model_override_line(existing_text: &str, profile_id: &str, model_hint: &str) -> String {
    let override_line = format!(
        "profile {} model={}",
        kdl_string_literal(profile_id),
        kdl_string_literal(model_hint)
    );
    if existing_text.is_empty() {
        return format!("{override_line}\n");
    }
    let mut out = existing_text.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&override_line);
    out.push('\n');
    out
}

/// 既存 KDL テキストを非破壊で更新し、末尾の自動追記オーバーライド行を差し替えるか 1 行追記する。
///
/// - 末尾から連続する正規形単独の `profile <id> model=<model>` 行の範囲内でのみ同一 ID の行を
///   バイト範囲スライスで差し替えるため、CRLF 改行・コメント・`/-`・複数行文字列 `"""..."""`・
///   ブロック内・未知ノード/属性を 1 バイトも壊さない。
fn apply_model_override_nondestructive(
    existing_text: &str,
    profile_id: &str,
    model_hint: &str,
) -> String {
    if existing_text.is_empty() {
        return append_model_override_line(existing_text, profile_id, model_hint);
    }

    let override_line = format!(
        "profile {} model={}",
        kdl_string_literal(profile_id),
        kdl_string_literal(model_hint)
    );
    let mut replace_range: Option<(usize, usize)> = None;
    for (start, end) in line_byte_ranges(existing_text).into_iter().rev() {
        let line = &existing_text[start..end];
        if line.trim().is_empty() {
            continue;
        }
        let Some(line_id) = parse_standalone_model_override_line(line) else {
            break;
        };
        if line_id == profile_id {
            replace_range = Some((start, end));
            break;
        }
    }

    if let Some((start, end)) = replace_range {
        let mut out = String::with_capacity(existing_text.len() + override_line.len());
        out.push_str(&existing_text[..start]);
        out.push_str(&override_line);
        out.push_str(&existing_text[end..]);
        out
    } else {
        append_model_override_line(existing_text, profile_id, model_hint)
    }
}

fn read_profiles_file_safe(path: &Path) -> Result<Option<String>, String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(meta) = std::fs::symlink_metadata(parent)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err(format!(
            "親ディレクトリ {} が symlink または通常ディレクトリではありません",
            parent.display()
        ));
    }

    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("metadata 取得失敗 ({}): {e}", path.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "{} が symlink または通常ファイルではありません",
            path.display()
        ));
    }
    if meta.len() > MAX_PROFILES_FILE_BYTES {
        return Err(format!(
            "{} がサイズ上限（{} bytes）を超えています",
            path.display(),
            MAX_PROFILES_FILE_BYTES
        ));
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("ファイルオープン失敗 ({}): {e}", path.display()))?;
    let opened_meta = file
        .metadata()
        .map_err(|e| format!("オープン後 metadata 取得失敗 ({}): {e}", path.display()))?;
    if !opened_meta.is_file() || opened_meta.len() > MAX_PROFILES_FILE_BYTES {
        return Err(format!(
            "{} が通常ファイル以外またはサイズ上限超過です",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PROFILES_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("読み込み失敗 ({}): {e}", path.display()))?;
    if bytes.len() as u64 > MAX_PROFILES_FILE_BYTES {
        return Err(format!(
            "{} が読み込み中にサイズ上限を超えました",
            path.display()
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| format!("{} が有効な UTF-8 ではありません: {e}", path.display()))
}

fn ensure_safe_config_dir(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "設定ディレクトリ {} が symlink または通常ディレクトリではありません",
                    dir.display()
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("設定ディレクトリ作成失敗 ({}): {e}", dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
            Ok(())
        }
        Err(e) => Err(format!("設定ディレクトリ確認失敗 ({}): {e}", dir.display())),
    }
}

fn atomic_write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_safe_config_dir(parent)?;

    if let Ok(meta) = std::fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(format!(
            "保存先 {} が symlink または通常ファイルではありません",
            path.display()
        ));
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bokka-profiles.kdl");
    let seq = PROFILE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), seq));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("一時ファイル書込失敗 ({}): {e}", tmp.display()));
    }

    // rename 直前に保存先が symlink へ差し替えられていないか再確認
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "保存先 {} が symlink または通常ファイルではありません",
            path.display()
        ));
    }

    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "atomic rename 失敗 ({} -> {}): {e}",
            tmp.display(),
            path.display()
        ));
    }

    Ok(())
}

/// 指定プロファイルの `preferred_model` を `<path>`（`bokka-profiles.kdl`）へ非破壊で安全に保存する。
///
/// - 既存本文（コメント・`/-`・複数行 `"""..."""`・未知ノード/属性・他プロファイル）を壊さず、
///   末尾の自動追記行を差し替えるか 1 行追記する。
/// - 親ディレクトリ・保存先ファイルの symlink を拒否し、Unix では `0700` / `0600` 権限で atomic write する。
/// - 既存ファイルが破損 KDL / 非 UTF-8 の場合や、対象 `profile_id` が未定義の場合は `Err` を返す。
pub(crate) fn update_profile_preferred_model(
    path: &Path,
    profile_id: &str,
    model_hint: &str,
) -> Result<LabProfileRegistry, String> {
    let trimmed_model = model_hint.trim();
    if !is_valid_profile_id(profile_id) {
        return Err(format!("不正なプロファイル ID です: {profile_id}"));
    }
    if !is_valid_model_hint(trimmed_model) {
        return Err(format!(
            "モデル名「{trimmed_model}」は bokka-profiles.kdl の推奨モデル形式として保存できません"
        ));
    }

    let existing_text = read_profiles_file_safe(path)?.unwrap_or_default();
    let existing_registry = LabProfileRegistry::from_kdl(&existing_text).map_err(|e| {
        format!("既存の bokka-profiles.kdl が破損しているため上書きを中止しました: {e}")
    })?;
    if existing_registry.get(profile_id).is_none() {
        return Err(format!(
            "プロファイル「{profile_id}」は組み込みまたは既存ファイルに存在しません"
        ));
    }

    let mut next_kdl =
        apply_model_override_nondestructive(&existing_text, profile_id, trimmed_model);
    if next_kdl.len() as u64 > MAX_PROFILES_FILE_BYTES {
        return Err("bokka-profiles.kdl のサイズが上限（256 KiB）を超えます".to_string());
    }

    let mut next_registry = LabProfileRegistry::from_kdl(&next_kdl)?;
    if next_registry
        .get(profile_id)
        .and_then(|p| p.preferred_model.as_deref())
        != Some(trimmed_model)
    {
        // 複数行 `/-` 直下に該当行があった等で差し替えが効かなかった場合は、元本文末尾への単純追記にフォールバックする
        next_kdl = append_model_override_line(&existing_text, profile_id, trimmed_model);
        if next_kdl.len() as u64 > MAX_PROFILES_FILE_BYTES {
            return Err("bokka-profiles.kdl のサイズが上限（256 KiB）を超えます".to_string());
        }
        next_registry = LabProfileRegistry::from_kdl(&next_kdl)?;
        if next_registry
            .get(profile_id)
            .and_then(|p| p.preferred_model.as_deref())
            != Some(trimmed_model)
        {
            return Err(format!(
                "更新後の bokka-profiles.kdl にプロファイル「{profile_id}」の推奨モデルが反映されませんでした"
            ));
        }
    }

    atomic_write_private_file(path, next_kdl.as_bytes())?;
    Ok(next_registry)
}

// ── 実行モード・プリセット・バナー ──────────────────────────────────────────────────────────

/// 比較実行モード。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LabExecMode {
    /// 直列順次実行（既定: ローカルメモリ安全・正確な tok/s）。
    #[default]
    Sequential,
    /// 並列実行。
    Parallel,
}

impl LabExecMode {
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Sequential => "直列",
            Self::Parallel => "並列",
        }
    }
}

/// お題プリセットチップ。
#[derive(Debug, Clone, Copy)]
pub(crate) struct LabPromptPreset {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    pub(crate) icon: CreoIconName,
    pub(crate) prompt: &'static str,
}

pub(crate) const LAB_PROMPT_PRESETS: &[LabPromptPreset] = &[
    LabPromptPreset {
        id: "summarize",
        label: "要約",
        icon: CreoIconName::List,
        prompt: "次のメモを箇条書き 3 行で要約してください。\n\
・認証周りのリファクタリングを来週着手する予定\n\
・既存のトークン保存形式は後方互換を保つ必要がある\n\
・テスト用にローカルモックサーバーを追加して CI で常時検証したい",
    },
    LabPromptPreset {
        id: "code",
        label: "コード",
        icon: CreoIconName::Code,
        prompt: "Rust でスライスの先頭 N 要素だけを安全に平均する関数を書き、\
空スライスや N == 0 の扱い・注意点を簡潔に解説してください。",
    },
    LabPromptPreset {
        id: "naming",
        label: "命名",
        icon: CreoIconName::Sparkles,
        prompt: "「複数のローカルモデルに同じお題を投げて速度と品質を横並び比較する機能」に\
ぴったりなブランチ slug（英小文字・ハイフン）と日本語ラベルを各 3 案出してください。",
    },
    LabPromptPreset {
        id: "rewrite",
        label: "整文",
        icon: CreoIconName::File,
        prompt: "次のメモを丁寧で簡潔な PR 説明文（概要・変更点・確認事項）に整えてください。\n\
「lab タブ作った。モデル並べて比較できる。tok/s とか TTFT 出るようにした。\
recommended model も保存できる。」",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LabBannerTone {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LabBanner {
    pub(crate) tone: LabBannerTone,
    pub(crate) message: String,
}

impl LabBanner {
    #[must_use]
    pub(crate) fn info(message: impl Into<String>) -> Self {
        Self {
            tone: LabBannerTone::Info,
            message: truncate_chars(&message.into(), MAX_BANNER_MESSAGE_CHARS),
        }
    }

    #[must_use]
    pub(crate) fn success(message: impl Into<String>) -> Self {
        Self {
            tone: LabBannerTone::Success,
            message: truncate_chars(&message.into(), MAX_BANNER_MESSAGE_CHARS),
        }
    }

    #[must_use]
    pub(crate) fn error(message: impl Into<String>) -> Self {
        Self {
            tone: LabBannerTone::Error,
            message: truncate_chars(&message.into(), MAX_BANNER_MESSAGE_CHARS),
        }
    }
}

// ── Thinking 分離 & SSE パーサ ─────────────────────────────────────────────────────────────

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

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn push_thought_segment(thought: &mut String, seg: &str) {
    let trimmed = seg.trim_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return;
    }
    if !thought.is_empty() {
        thought.push('\n');
    }
    thought.push_str(trimmed);
}

/// モデルの生出力（`raw_content`）と別チャネルの `reasoning_content` を
/// `(thought, content)` へリアルタイム分離する（純粋）。
///
/// - `<think>...</think>`（大文字小文字無視・複数ブロック・未閉じ `<think>`）を分離する。
/// - prefill 型モデルの `</think>` のみ先行出現にも対応する。
/// - 末尾の未完開始タグ（例: `<thi`）は本文に漏らさず一時保留する。
#[must_use]
pub(crate) fn split_think_and_content(raw_content: &str, raw_reasoning: &str) -> (String, String) {
    const OPEN: &str = "<think>";
    const CLOSE: &str = "</think>";

    let mut thought = String::new();
    push_thought_segment(&mut thought, raw_reasoning);

    let mut content = String::with_capacity(raw_content.len());
    let mut rest = raw_content;
    let mut stripped_leading = false;
    let mut saw_think = false;

    while !rest.is_empty() {
        let open_pos = find_ascii_ci(rest, OPEN);
        let close_pos = find_ascii_ci(rest, CLOSE);

        match (open_pos, close_pos) {
            // prefill 型（先頭に <think> 無しで </think> が来る）は最初の 1 回のみ思考として救済する
            (None, Some(cp)) if !saw_think => {
                push_thought_segment(&mut thought, &rest[..cp]);
                saw_think = true;
                if content.trim().is_empty() {
                    content.clear();
                    stripped_leading = true;
                }
                rest = &rest[cp + CLOSE.len()..];
            }
            (Some(op), Some(cp)) if !saw_think && cp < op => {
                push_thought_segment(&mut thought, &rest[..cp]);
                saw_think = true;
                if content.trim().is_empty() {
                    content.clear();
                    stripped_leading = true;
                }
                rest = &rest[cp + CLOSE.len()..];
            }
            // 思考ブロック完了後に本文へリテラル出現する </think> はそのまま残す
            (Some(op), Some(cp)) if saw_think && cp < op => {
                content.push_str(&rest[..cp + CLOSE.len()]);
                rest = &rest[cp + CLOSE.len()..];
            }
            (None, Some(cp)) => {
                content.push_str(&rest[..cp + CLOSE.len()]);
                rest = &rest[cp + CLOSE.len()..];
            }
            (Some(op), _) => {
                content.push_str(&rest[..op]);
                saw_think = true;
                let after_open = &rest[op + OPEN.len()..];
                if let Some(cp) = find_ascii_ci(after_open, CLOSE) {
                    push_thought_segment(&mut thought, &after_open[..cp]);
                    if content.trim().is_empty() {
                        stripped_leading = true;
                    }
                    rest = &after_open[cp + CLOSE.len()..];
                } else {
                    push_thought_segment(&mut thought, after_open);
                    let final_content = if stripped_leading {
                        content.trim_start().to_string()
                    } else {
                        content
                    };
                    return (thought, final_content);
                }
            }
            (None, None) => {
                if let Some(partial_start) = find_trailing_open_prefix(rest, OPEN) {
                    content.push_str(&rest[..partial_start]);
                } else {
                    content.push_str(rest);
                }
                break;
            }
        }
    }

    let final_content = if stripped_leading {
        content.trim_start().to_string()
    } else {
        content
    };
    (thought, final_content)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LabSseEvent {
    ContentDelta(String),
    ThoughtDelta(String),
    Usage { completion_tokens: u64 },
    Error(String),
    Done,
}

#[derive(Debug, Default)]
pub(crate) struct LabSseParser {
    pending: Vec<u8>,
    dropping_long_line: bool,
    done: bool,
}

impl LabSseParser {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn push_bytes(&mut self, chunk: &[u8]) -> Vec<LabSseEvent> {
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
                let parsed = self.parse_line(&line);
                let mut stop = false;
                for ev in parsed {
                    if matches!(ev, LabSseEvent::Done | LabSseEvent::Error(_)) {
                        stop = true;
                    }
                    events.push(ev);
                }
                if stop {
                    self.pending.clear();
                    break;
                }
            } else {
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

    pub(crate) fn finish(&mut self) -> Vec<LabSseEvent> {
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
        self.parse_line(&line)
    }

    fn parse_line(&mut self, line: &str) -> Vec<LabSseEvent> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            return Vec::new();
        }
        let Some(raw_payload) = trimmed.strip_prefix("data:") else {
            return Vec::new();
        };
        let payload = raw_payload.strip_prefix(' ').unwrap_or(raw_payload).trim();
        if payload == "[DONE]" {
            self.done = true;
            return vec![LabSseEvent::Done];
        }
        let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) else {
            return Vec::new();
        };
        if let Some(err_val) = json.get("error").filter(|v| !v.is_null()) {
            self.done = true;
            let msg = err_val
                .get("message")
                .and_then(|v| v.as_str())
                .or_else(|| err_val.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| err_val.to_string());
            return vec![LabSseEvent::Error(truncate_error_body(&msg))];
        }
        let mut out = Vec::new();
        if let Some(delta) = json
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("delta"))
        {
            if let Some(reasoning) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(|v| v.as_str())
                && !reasoning.is_empty()
            {
                out.push(LabSseEvent::ThoughtDelta(reasoning.to_string()));
            }
            if let Some(content) = delta.get("content").and_then(|v| v.as_str())
                && !content.is_empty()
            {
                out.push(LabSseEvent::ContentDelta(content.to_string()));
            }
        }
        if let Some(completion_tokens) = json
            .get("usage")
            .and_then(|u| u.get("completion_tokens"))
            .and_then(|v| v.as_u64())
        {
            out.push(LabSseEvent::Usage { completion_tokens });
        }
        out
    }
}

fn truncate_error_body(text: &str) -> String {
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&compact, MAX_ERROR_BODY_CHARS)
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

// ── メトリクス & カラム状態機械 ─────────────────────────────────────────────────────────────

/// 1 カラム分の推論メトリクス。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LabMetrics {
    pub(crate) ttft_ms: Option<u64>,
    pub(crate) last_token_ms: Option<u64>,
    pub(crate) elapsed_ms: Option<u64>,
    pub(crate) output_tokens: u64,
    pub(crate) exact_tokens: bool,
}

impl LabMetrics {
    /// ゼロ除算・NaN・Inf・1 トークン/単一チャンクのスパイク防御付き tok/s。
    ///
    /// `output_tokens >= 2` かつ `last_token_ms > ttft_ms` のときのみデコード区間速度
    /// `(output_tokens - 1) / (last_token_ms - ttft_ms)` を使い、それ以外は総時間ベースに倒す。
    #[must_use]
    pub(crate) fn tok_per_sec(&self) -> Option<f64> {
        if self.output_tokens == 0 {
            return None;
        }
        let tps = if self.output_tokens >= 2
            && let (Some(ttft), Some(last)) = (self.ttft_ms, self.last_token_ms)
            && last > ttft
        {
            let secs = ((last - ttft) as f64) / 1000.0;
            ((self.output_tokens - 1) as f64) / secs
        } else {
            let elapsed = self.elapsed_ms?;
            if elapsed == 0 {
                return None;
            }
            let secs = (elapsed as f64) / 1000.0;
            (self.output_tokens as f64) / secs
        };
        (tps.is_finite() && tps >= 0.0).then_some(tps)
    }

    #[must_use]
    pub(crate) fn format_ttft(&self) -> String {
        self.ttft_ms
            .map_or_else(|| "—".to_string(), format_elapsed_ms)
    }

    #[must_use]
    pub(crate) fn format_total(&self) -> String {
        self.elapsed_ms
            .map_or_else(|| "—".to_string(), format_elapsed_ms)
    }

    #[must_use]
    pub(crate) fn format_tok_per_sec(&self) -> String {
        match self.tok_per_sec() {
            Some(tps) if self.exact_tokens => format!("{tps:.1} tok/s"),
            Some(tps) => format!("~{tps:.1} tok/s"),
            None => "—".to_string(),
        }
    }
}

/// SSE の `usage.completion_tokens` が無いときの軽量トークン推定（純粋）。
#[must_use]
pub(crate) fn estimate_output_tokens(raw_content: &str, raw_reasoning: &str, chunks: u64) -> u64 {
    let total_chars = raw_content.chars().count() + raw_reasoning.chars().count();
    if total_chars == 0 {
        return 0;
    }
    let char_est = (total_chars as u64).div_ceil(3);
    chunks.max(char_est)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LabColumnStatus {
    Idle,
    Running,
    Done,
    Stopped,
    Error,
}

impl LabColumnStatus {
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Idle => "待機",
            Self::Running => "実行中",
            Self::Done => "完了",
            Self::Stopped => "停止",
            Self::Error => "エラー",
        }
    }

    #[must_use]
    pub(crate) const fn pill_variant(self) -> CreoPillVariant {
        match self {
            Self::Idle => CreoPillVariant::Neutral,
            Self::Running => CreoPillVariant::Info,
            Self::Done => CreoPillVariant::Success,
            Self::Stopped => CreoPillVariant::Warning,
            Self::Error => CreoPillVariant::Error,
        }
    }
}

/// 比較カードの 1 カラム分の状態。
#[derive(Debug, Clone)]
pub(crate) struct LabColumnState {
    pub(crate) model_key: String,
    pub(crate) resolved_model: Option<String>,
    pub(crate) status: LabColumnStatus,
    pub(crate) raw_content: String,
    pub(crate) raw_reasoning: String,
    pub(crate) thought: String,
    pub(crate) content: String,
    pub(crate) thought_expanded: bool,
    pub(crate) truncated: bool,
    pub(crate) chunk_count: u64,
    pub(crate) metrics: LabMetrics,
    pub(crate) error: Option<String>,
}

impl LabColumnState {
    #[must_use]
    pub(crate) fn new(model_key: String) -> Self {
        Self {
            model_key,
            resolved_model: None,
            status: LabColumnStatus::Idle,
            raw_content: String::new(),
            raw_reasoning: String::new(),
            thought: String::new(),
            content: String::new(),
            thought_expanded: false,
            truncated: false,
            chunk_count: 0,
            metrics: LabMetrics::default(),
            error: None,
        }
    }

    fn total_raw_bytes(&self) -> usize {
        self.raw_content
            .len()
            .saturating_add(self.raw_reasoning.len())
    }

    fn refresh_split(&mut self) {
        let (thought, content) = split_think_and_content(&self.raw_content, &self.raw_reasoning);
        self.thought = thought;
        self.content = content;
    }

    fn refresh_estimated_tokens(&mut self) {
        if !self.metrics.exact_tokens {
            self.metrics.output_tokens =
                estimate_output_tokens(&self.raw_content, &self.raw_reasoning, self.chunk_count);
        }
    }

    #[must_use]
    pub(crate) fn display_name(&self) -> &str {
        self.resolved_model.as_deref().unwrap_or(&self.model_key)
    }

    /// 表示用の `Total` メトリクス文字列。
    /// 未開始・解決エラー、または本文・思考とも空で `0ms` のときは `—` を返す。
    #[must_use]
    pub(crate) fn format_total_metric(&self) -> String {
        let unstarted_or_resolve_error = self.status == LabColumnStatus::Error
            && self.metrics.ttft_ms.is_none()
            && (self.resolved_model.is_none() || self.metrics.elapsed_ms.is_none());
        let zero_ms_empty = self.metrics.elapsed_ms == Some(0)
            && self.content.is_empty()
            && self.thought.is_empty();
        if unstarted_or_resolve_error || zero_ms_empty {
            "—".to_string()
        } else {
            self.metrics.format_total()
        }
    }
}

/// Lab 比較対象チップの表示分類（純粋・テスト容易）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LabModelChoices {
    /// 推論サーバーにロード済み（`Active`）かつ汎用チャット可能なモデルキー（選択・トグル可）。
    pub(crate) selectable_active: Vec<String>,
    /// 未ロード（山小屋 `.safetensors` のみ等）の汎用チャットモデルキー（非選択・案内用）。
    pub(crate) unloaded_chat: Vec<String>,
    /// 翻訳専用モデルキー（汎用チャット比較対象外・案内用）。
    pub(crate) translation_only: Vec<String>,
}

/// `overview.models` を Lab 比較対象・未ロード・翻訳専用に分類する（単一正本）。
#[must_use]
pub(crate) fn classify_lab_model_choices(overview: &BokkaOverview) -> LabModelChoices {
    let (chat_models, _embed_models) = split_models_by_kind(&overview.models);
    let mut out = LabModelChoices::default();
    for row in chat_models {
        let key = model_lab_key(row);
        if super::bokka_models::is_translation_model_row(row) {
            if !out.translation_only.contains(&key) {
                out.translation_only.push(key);
            }
        } else if super::bokka_models::is_lab_selectable_row(row) {
            if !out.selectable_active.contains(&key) {
                out.selectable_active.push(key);
            }
        } else if !out.unloaded_chat.contains(&key) {
            out.unloaded_chat.push(key);
        }
    }
    out.unloaded_chat
        .retain(|k| !out.selectable_active.contains(k));
    out.selectable_active
        .sort_by_key(|k| chat_model_rank(k).unwrap_or(u8::MAX));
    out.unloaded_chat
        .sort_by_key(|k| chat_model_rank(k).unwrap_or(u8::MAX));
    out
}

/// Models タブの `lab_selected_models` を Lab 表示順（`Active` 優先 → `chat_model_rank` 順）で
/// ソートし、汎用チャット非対応モデル（翻訳専用・embedding・`mmproj`）を除外して
/// 最大 `MAX_LAB_MODELS` 件を切り出す。
#[must_use]
pub(crate) fn cap_selected_models(
    selected: &BTreeSet<String>,
    active_keys: &BTreeSet<String>,
) -> (Vec<String>, usize) {
    let mut ordered: Vec<String> = selected
        .iter()
        .filter(|k| chat_model_rank(k).is_some())
        .cloned()
        .collect();
    ordered.sort_by_key(|k| {
        (
            !active_keys.contains(k),
            chat_model_rank(k).unwrap_or(u8::MAX),
            k.clone(),
        )
    });
    let total = ordered.len();
    ordered.truncate(MAX_LAB_MODELS);
    let overflow = total.saturating_sub(ordered.len());
    (ordered, overflow)
}

/// GPUI 非依存のモデル比較ラボ状態機械（ユニットテスト対象）。
#[derive(Debug)]
pub(crate) struct BokkaLabCore {
    pub(crate) exec_mode: LabExecMode,
    pub(crate) profiles: LabProfileRegistry,
    pub(crate) selected_profile_id: String,
    pub(crate) run_gen: u64,
    pub(crate) running: bool,
    pub(crate) run_prompt: String,
    pub(crate) run_profile_id: String,
    pub(crate) columns: Vec<LabColumnState>,
    pub(crate) banner: Option<LabBanner>,
    cancel_token: Option<Arc<AtomicBool>>,
}

impl Default for BokkaLabCore {
    fn default() -> Self {
        Self {
            exec_mode: LabExecMode::Sequential,
            profiles: LabProfileRegistry::builtin(),
            selected_profile_id: DEFAULT_PROFILE_ID.to_string(),
            run_gen: 0,
            running: false,
            run_prompt: String::new(),
            run_profile_id: DEFAULT_PROFILE_ID.to_string(),
            columns: Vec::new(),
            banner: None,
            cancel_token: None,
        }
    }
}

/// `begin_run` が返す 1 回分の比較実行スナップショット。
#[derive(Debug, Clone)]
pub(crate) struct LabRunTicket {
    pub(crate) generation: u64,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) models: Vec<String>,
    pub(crate) profile: LabProfile,
    pub(crate) mode: LabExecMode,
}

impl BokkaLabCore {
    #[must_use]
    pub(crate) fn with_profiles(profiles: LabProfileRegistry) -> Self {
        Self {
            profiles,
            ..Self::default()
        }
    }

    pub(crate) fn set_profiles(&mut self, profiles: LabProfileRegistry) {
        self.profiles = profiles;
        if self.profiles.get(&self.selected_profile_id).is_none() {
            self.selected_profile_id = DEFAULT_PROFILE_ID.to_string();
        }
    }

    pub(crate) fn select_profile(&mut self, profile_id: &str) {
        if self.profiles.get(profile_id).is_some() {
            self.selected_profile_id = profile_id.to_string();
        }
    }

    #[must_use]
    pub(crate) fn active_profile(&self) -> &LabProfile {
        self.profiles.resolve(Some(&self.selected_profile_id))
    }

    /// 比較実行を開始する。進行中の実行があれば先にキャンセルして世代を進める。
    pub(crate) fn begin_run(
        &mut self,
        prompt: &str,
        selected_models: &BTreeSet<String>,
        active_models: &BTreeSet<String>,
    ) -> Result<LabRunTicket, String> {
        let trimmed_prompt = prompt.trim();
        if trimmed_prompt.is_empty() {
            return Err("比較するプロンプトを入力してください".to_string());
        }
        let (models, overflow) = cap_selected_models(selected_models, active_models);
        if models.is_empty() {
            return Err(
                "比較対象モデルが選択されていません。モデルチップまたは Models タブで選んでください。"
                    .to_string(),
            );
        }

        if let Some(prev) = self.cancel_token.take() {
            prev.store(true, Ordering::Release);
        }

        self.run_gen = self.run_gen.wrapping_add(1);
        let generation = self.run_gen;
        let cancel = Arc::new(AtomicBool::new(false));
        let profile = self.active_profile().clone();
        let mode = self.exec_mode;

        self.running = true;
        self.run_prompt = trimmed_prompt.to_string();
        self.run_profile_id = profile.id.clone();
        self.columns = models.iter().cloned().map(LabColumnState::new).collect();
        self.cancel_token = Some(Arc::clone(&cancel));
        self.banner = if overflow > 0 {
            Some(LabBanner::info(format!(
                "比較対象は最大 {MAX_LAB_MODELS} モデルまでのため、先頭 {MAX_LAB_MODELS} 件で実行します（超過 {overflow} 件はスキップ）"
            )))
        } else {
            None
        };

        Ok(LabRunTicket {
            generation,
            cancel,
            models,
            profile,
            mode,
        })
    }

    pub(crate) fn mark_column_started(&mut self, generation: u64, idx: usize) -> bool {
        if self.run_gen != generation || !self.running {
            return false;
        }
        let Some(col) = self.columns.get_mut(idx) else {
            return false;
        };
        col.status = LabColumnStatus::Running;
        true
    }

    pub(crate) fn set_column_resolved_model(
        &mut self,
        generation: u64,
        idx: usize,
        model: String,
    ) -> bool {
        if self.run_gen != generation || !self.running {
            return false;
        }
        let Some(col) = self.columns.get_mut(idx) else {
            return false;
        };
        col.resolved_model = Some(model);
        true
    }

    pub(crate) fn apply_column_thought_delta(
        &mut self,
        generation: u64,
        idx: usize,
        chunk: &str,
        elapsed_since_start_ms: u64,
    ) -> bool {
        if self.run_gen != generation || !self.running {
            return false;
        }
        let Some(col) = self.columns.get_mut(idx) else {
            return false;
        };
        if col.truncated || chunk.is_empty() {
            return false;
        }
        if col.metrics.ttft_ms.is_none() {
            col.metrics.ttft_ms = Some(elapsed_since_start_ms);
        }
        let remaining = MAX_LAB_RESPONSE_BYTES.saturating_sub(col.total_raw_bytes());
        if remaining == 0 {
            col.truncated = true;
            return false;
        }
        if chunk.len() > remaining {
            let prefix = truncate_utf8_prefix(chunk, remaining);
            col.raw_reasoning.push_str(prefix);
            col.truncated = true;
        } else {
            col.raw_reasoning.push_str(chunk);
        }
        col.chunk_count = col.chunk_count.saturating_add(1);
        col.metrics.last_token_ms = Some(elapsed_since_start_ms);
        col.metrics.elapsed_ms = Some(elapsed_since_start_ms);
        col.refresh_split();
        col.refresh_estimated_tokens();
        true
    }

    pub(crate) fn apply_column_content_delta(
        &mut self,
        generation: u64,
        idx: usize,
        chunk: &str,
        elapsed_since_start_ms: u64,
    ) -> bool {
        if self.run_gen != generation || !self.running {
            return false;
        }
        let Some(col) = self.columns.get_mut(idx) else {
            return false;
        };
        if col.truncated || chunk.is_empty() {
            return false;
        }
        if col.metrics.ttft_ms.is_none() {
            col.metrics.ttft_ms = Some(elapsed_since_start_ms);
        }
        let remaining = MAX_LAB_RESPONSE_BYTES.saturating_sub(col.total_raw_bytes());
        if remaining == 0 {
            col.truncated = true;
            return false;
        }
        if chunk.len() > remaining {
            let prefix = truncate_utf8_prefix(chunk, remaining);
            col.raw_content.push_str(prefix);
            col.truncated = true;
        } else {
            col.raw_content.push_str(chunk);
        }
        col.chunk_count = col.chunk_count.saturating_add(1);
        col.metrics.last_token_ms = Some(elapsed_since_start_ms);
        col.metrics.elapsed_ms = Some(elapsed_since_start_ms);
        col.refresh_split();
        col.refresh_estimated_tokens();
        true
    }

    pub(crate) fn apply_column_usage(
        &mut self,
        generation: u64,
        idx: usize,
        completion_tokens: u64,
    ) -> bool {
        if self.run_gen != generation {
            return false;
        }
        let Some(col) = self.columns.get_mut(idx) else {
            return false;
        };
        if completion_tokens == 0 && col.total_raw_bytes() > 0 {
            return false;
        }
        col.metrics.output_tokens = completion_tokens;
        col.metrics.exact_tokens = true;
        true
    }

    pub(crate) fn finish_column(
        &mut self,
        generation: u64,
        idx: usize,
        status: LabColumnStatus,
        elapsed_ms: u64,
        error: Option<String>,
    ) -> bool {
        if self.run_gen != generation {
            return false;
        }
        let Some(col) = self.columns.get_mut(idx) else {
            return false;
        };
        col.metrics.elapsed_ms = Some(elapsed_ms);
        col.refresh_split();
        col.refresh_estimated_tokens();

        if status == LabColumnStatus::Done {
            if col.truncated {
                col.status = LabColumnStatus::Done;
                col.error = Some(TRUNCATED_RESPONSE_MSG.to_string());
            } else if col.content.trim().is_empty() && col.thought.trim().is_empty() {
                col.status = LabColumnStatus::Error;
                col.error = Some(EMPTY_RESPONSE_MSG.to_string());
            } else if col.content.trim().is_empty() {
                col.status = LabColumnStatus::Done;
                col.error = Some("思考ブロックのみ出力されました".to_string());
            } else {
                col.status = LabColumnStatus::Done;
                col.error = error;
            }
        } else {
            col.status = status;
            col.error = error;
        }
        true
    }

    pub(crate) fn finish_run(&mut self, generation: u64) -> bool {
        if self.run_gen != generation || !self.running {
            return false;
        }
        self.running = false;
        self.cancel_token = None;
        for col in &mut self.columns {
            if matches!(col.status, LabColumnStatus::Idle | LabColumnStatus::Running) {
                col.status = LabColumnStatus::Stopped;
            }
        }
        true
    }

    pub(crate) fn stop_run(&mut self) -> bool {
        if !self.running && self.cancel_token.is_none() {
            return false;
        }
        if let Some(cancel) = self.cancel_token.take() {
            cancel.store(true, Ordering::Release);
        }
        self.run_gen = self.run_gen.wrapping_add(1);
        self.running = false;
        for col in &mut self.columns {
            if matches!(col.status, LabColumnStatus::Idle | LabColumnStatus::Running) {
                col.status = LabColumnStatus::Stopped;
                if col.error.is_none() {
                    col.error = Some(STOPPED_RESPONSE_MSG.to_string());
                }
            }
        }
        self.banner = Some(LabBanner::info(STOPPED_RESPONSE_MSG));
        true
    }

    /// ワーカー異常終了・チャネル切断時に `Running` / `Idle` 固着を解消する。
    pub(crate) fn recover_stale_run(&mut self, generation: u64, message: &str) -> bool {
        if self.run_gen != generation || !self.running {
            return false;
        }
        self.running = false;
        self.cancel_token = None;
        for col in &mut self.columns {
            if matches!(col.status, LabColumnStatus::Idle | LabColumnStatus::Running) {
                col.status = LabColumnStatus::Error;
                col.error = Some(message.to_string());
            }
        }
        self.banner = Some(LabBanner::error(message));
        true
    }

    pub(crate) fn clear_results(&mut self) {
        if let Some(cancel) = self.cancel_token.take() {
            cancel.store(true, Ordering::Release);
        }
        self.run_gen = self.run_gen.wrapping_add(1);
        self.running = false;
        self.run_prompt.clear();
        self.run_profile_id.clear();
        self.columns.clear();
        self.banner = None;
    }

    pub(crate) fn toggle_thought_expanded(&mut self, idx: usize) {
        if let Some(col) = self.columns.get_mut(idx) {
            col.thought_expanded = !col.thought_expanded;
        }
    }
}

// ── バックグラウンド比較実行エンジン ────────────────────────────────────────────────────────

enum LabStreamEvent {
    ColumnStarted(usize),
    ColumnResolvedModel(usize, String),
    ColumnThoughtDelta {
        idx: usize,
        chunk: String,
        elapsed_ms: u64,
    },
    ColumnContentDelta {
        idx: usize,
        chunk: String,
        elapsed_ms: u64,
    },
    ColumnUsage {
        idx: usize,
        completion_tokens: u64,
    },
    ColumnFinished {
        idx: usize,
        status: LabColumnStatus,
        elapsed_ms: u64,
        error: Option<String>,
    },
    RunFinished,
}

#[must_use]
pub(crate) fn build_lab_request_body(
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
    max_tokens: u32,
) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_prompt },
        ],
        "stream": true,
        "stream_options": { "include_usage": true },
        "max_tokens": clamp_max_tokens(max_tokens),
    })
}

async fn run_lab_comparison(
    models: Vec<String>,
    prompt: String,
    profile: LabProfile,
    mode: LabExecMode,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<LabStreamEvent>,
) {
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

    let completions_url = match build_chat_completions_url(&base_url) {
        Ok(url) => url,
        Err(err) => {
            for idx in 0..models.len() {
                let _ = tx
                    .send(LabStreamEvent::ColumnFinished {
                        idx,
                        status: LabColumnStatus::Error,
                        elapsed_ms: 0,
                        error: Some(err.clone()),
                    })
                    .await;
            }
            let _ = tx.send(LabStreamEvent::RunFinished).await;
            return;
        }
    };
    let Some(validated_url) = validate_loopback_url(&base_url) else {
        let err = format!("推論先 {base_url} は loopback ではないため送信しません");
        for idx in 0..models.len() {
            let _ = tx
                .send(LabStreamEvent::ColumnFinished {
                    idx,
                    status: LabColumnStatus::Error,
                    elapsed_ms: 0,
                    error: Some(err.clone()),
                })
                .await;
        }
        let _ = tx.send(LabStreamEvent::RunFinished).await;
        return;
    };
    let validated_base = normalized_base(&validated_url);

    let probe = probe_models(&validated_base, PROBE_TIMEOUT).await;
    if cancel.load(Ordering::Acquire) {
        return;
    }
    if !probe.ok {
        let reason = probe.error.unwrap_or_else(|| "応答なし".to_string());
        let err = format!(
            "ローカル推論サーバー ({validated_base}) に接続できません（{reason}）。Bokka Base の常駐状態を確認してください。"
        );
        for idx in 0..models.len() {
            let _ = tx
                .send(LabStreamEvent::ColumnFinished {
                    idx,
                    status: LabColumnStatus::Error,
                    elapsed_ms: 0,
                    error: Some(err.clone()),
                })
                .await;
        }
        let _ = tx.send(LabStreamEvent::RunFinished).await;
        return;
    }

    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            let err = format!("HTTP クライアント初期化失敗: {e}");
            for idx in 0..models.len() {
                let _ = tx
                    .send(LabStreamEvent::ColumnFinished {
                        idx,
                        status: LabColumnStatus::Error,
                        elapsed_ms: 0,
                        error: Some(err.clone()),
                    })
                    .await;
            }
            let _ = tx.send(LabStreamEvent::RunFinished).await;
            return;
        }
    };

    let available_models = Arc::new(probe.models);
    let max_tokens = profile.effective_max_tokens(DEFAULT_MAX_TOKENS);

    match mode {
        LabExecMode::Sequential => {
            for (idx, model_key) in models.into_iter().enumerate() {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                run_single_column(
                    idx,
                    model_key,
                    Arc::clone(&available_models),
                    client.clone(),
                    completions_url.clone(),
                    profile.system_prompt.clone(),
                    prompt.clone(),
                    max_tokens,
                    Arc::clone(&cancel),
                    tx.clone(),
                )
                .await;
            }
        }
        LabExecMode::Parallel => {
            let mut join_set = tokio::task::JoinSet::new();
            for (idx, model_key) in models.into_iter().enumerate() {
                let available_models = Arc::clone(&available_models);
                let client = client.clone();
                let url = completions_url.clone();
                let sys = profile.system_prompt.clone();
                let user = prompt.clone();
                let cancel = Arc::clone(&cancel);
                let tx = tx.clone();
                join_set.spawn(async move {
                    run_single_column(
                        idx,
                        model_key,
                        available_models,
                        client,
                        url,
                        sys,
                        user,
                        max_tokens,
                        cancel,
                        tx,
                    )
                    .await;
                });
            }
            while join_set.join_next().await.is_some() {
                if cancel.load(Ordering::Acquire) {
                    join_set.abort_all();
                    return;
                }
            }
        }
    }

    if !cancel.load(Ordering::Acquire) {
        let _ = tx.send(LabStreamEvent::RunFinished).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_single_column(
    idx: usize,
    model_key: String,
    available_models: Arc<Vec<String>>,
    client: reqwest::Client,
    completions_url: String,
    system_prompt: String,
    user_prompt: String,
    max_tokens: u32,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<LabStreamEvent>,
) {
    if cancel.load(Ordering::Acquire) {
        return;
    }
    let _ = tx.send(LabStreamEvent::ColumnStarted(idx)).await;
    let started = Instant::now();
    let elapsed_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let resolved_model = match resolve_chat_model_with_hint(
        &available_models,
        Some(&model_key),
        LAB_UNLOADED_MODEL_HINT,
    ) {
        Ok(m) => m,
        Err(err) => {
            let _ = tx
                .send(LabStreamEvent::ColumnFinished {
                    idx,
                    status: LabColumnStatus::Error,
                    elapsed_ms: 0,
                    error: Some(err),
                })
                .await;
            return;
        }
    };
    if tx
        .send(LabStreamEvent::ColumnResolvedModel(
            idx,
            resolved_model.clone(),
        ))
        .await
        .is_err()
    {
        return;
    }

    touch();
    let body = build_lab_request_body(&resolved_model, &system_prompt, &user_prompt, max_tokens);
    let send_res = tokio::time::timeout(
        HEADER_TIMEOUT,
        client.post(&completions_url).json(&body).send(),
    )
    .await;
    let mut resp = match send_res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let _ = tx
                .send(LabStreamEvent::ColumnFinished {
                    idx,
                    status: LabColumnStatus::Error,
                    elapsed_ms: elapsed_ms(),
                    error: Some(format!("ローカル推論リクエスト失敗: {e}")),
                })
                .await;
            return;
        }
        Err(_) => {
            let _ = tx
                .send(LabStreamEvent::ColumnFinished {
                    idx,
                    status: LabColumnStatus::Error,
                    elapsed_ms: elapsed_ms(),
                    error: Some("応答ヘッダ待機がタイムアウトしました".to_string()),
                })
                .await;
            return;
        }
    };

    if !resp.status().is_success() {
        let code = resp.status();
        let text = read_error_body_capped(resp, MAX_ERROR_BODY_BYTES).await;
        let detail = truncate_error_body(&text);
        let msg = if detail.is_empty() {
            format!("推論サーバーがエラーを返しました (HTTP {code})")
        } else {
            format!("推論サーバーがエラーを返しました (HTTP {code}): {detail}")
        };
        let _ = tx
            .send(LabStreamEvent::ColumnFinished {
                idx,
                status: LabColumnStatus::Error,
                elapsed_ms: elapsed_ms(),
                error: Some(msg),
            })
            .await;
        return;
    }

    let mut parser = LabSseParser::new();
    let mut raw_bytes = 0usize;
    loop {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        match tokio::time::timeout(CHUNK_TIMEOUT, resp.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                for ev in parser.push_bytes(&bytes) {
                    match ev {
                        LabSseEvent::ThoughtDelta(delta) => {
                            raw_bytes = raw_bytes.saturating_add(delta.len());
                            if tx
                                .send(LabStreamEvent::ColumnThoughtDelta {
                                    idx,
                                    chunk: delta,
                                    elapsed_ms: elapsed_ms(),
                                })
                                .await
                                .is_err()
                            {
                                return;
                            }
                            if raw_bytes >= MAX_LAB_RESPONSE_BYTES {
                                let _ = tx
                                    .send(LabStreamEvent::ColumnFinished {
                                        idx,
                                        status: LabColumnStatus::Done,
                                        elapsed_ms: elapsed_ms(),
                                        error: Some(TRUNCATED_RESPONSE_MSG.to_string()),
                                    })
                                    .await;
                                return;
                            }
                        }
                        LabSseEvent::ContentDelta(delta) => {
                            raw_bytes = raw_bytes.saturating_add(delta.len());
                            if tx
                                .send(LabStreamEvent::ColumnContentDelta {
                                    idx,
                                    chunk: delta,
                                    elapsed_ms: elapsed_ms(),
                                })
                                .await
                                .is_err()
                            {
                                return;
                            }
                            if raw_bytes >= MAX_LAB_RESPONSE_BYTES {
                                let _ = tx
                                    .send(LabStreamEvent::ColumnFinished {
                                        idx,
                                        status: LabColumnStatus::Done,
                                        elapsed_ms: elapsed_ms(),
                                        error: Some(TRUNCATED_RESPONSE_MSG.to_string()),
                                    })
                                    .await;
                                return;
                            }
                        }
                        LabSseEvent::Usage { completion_tokens } => {
                            let _ = tx
                                .send(LabStreamEvent::ColumnUsage {
                                    idx,
                                    completion_tokens,
                                })
                                .await;
                        }
                        LabSseEvent::Error(err) => {
                            let _ = tx
                                .send(LabStreamEvent::ColumnFinished {
                                    idx,
                                    status: LabColumnStatus::Error,
                                    elapsed_ms: elapsed_ms(),
                                    error: Some(format!("推論サーバーエラー: {err}")),
                                })
                                .await;
                            return;
                        }
                        LabSseEvent::Done => {
                            let _ = tx
                                .send(LabStreamEvent::ColumnFinished {
                                    idx,
                                    status: LabColumnStatus::Done,
                                    elapsed_ms: elapsed_ms(),
                                    error: None,
                                })
                                .await;
                            return;
                        }
                    }
                }
            }
            Ok(Ok(None)) => {
                for ev in parser.finish() {
                    match ev {
                        LabSseEvent::ThoughtDelta(delta) => {
                            let _ = tx
                                .send(LabStreamEvent::ColumnThoughtDelta {
                                    idx,
                                    chunk: delta,
                                    elapsed_ms: elapsed_ms(),
                                })
                                .await;
                        }
                        LabSseEvent::ContentDelta(delta) => {
                            let _ = tx
                                .send(LabStreamEvent::ColumnContentDelta {
                                    idx,
                                    chunk: delta,
                                    elapsed_ms: elapsed_ms(),
                                })
                                .await;
                        }
                        LabSseEvent::Usage { completion_tokens } => {
                            let _ = tx
                                .send(LabStreamEvent::ColumnUsage {
                                    idx,
                                    completion_tokens,
                                })
                                .await;
                        }
                        LabSseEvent::Error(err) => {
                            let _ = tx
                                .send(LabStreamEvent::ColumnFinished {
                                    idx,
                                    status: LabColumnStatus::Error,
                                    elapsed_ms: elapsed_ms(),
                                    error: Some(format!("推論サーバーエラー: {err}")),
                                })
                                .await;
                            return;
                        }
                        LabSseEvent::Done => {}
                    }
                }
                let _ = tx
                    .send(LabStreamEvent::ColumnFinished {
                        idx,
                        status: LabColumnStatus::Done,
                        elapsed_ms: elapsed_ms(),
                        error: None,
                    })
                    .await;
                return;
            }
            Ok(Err(e)) => {
                let _ = tx
                    .send(LabStreamEvent::ColumnFinished {
                        idx,
                        status: LabColumnStatus::Error,
                        elapsed_ms: elapsed_ms(),
                        error: Some(format!("ストリーミング受信が中断しました: {e}")),
                    })
                    .await;
                return;
            }
            Err(_) => {
                let _ = tx
                    .send(LabStreamEvent::ColumnFinished {
                        idx,
                        status: LabColumnStatus::Error,
                        elapsed_ms: elapsed_ms(),
                        error: Some(
                            "ローカル推論サーバーからの応答がタイムアウトしました".to_string(),
                        ),
                    })
                    .await;
                return;
            }
        }
    }
}

// ── GPUI 状態ラッパ & 操作 ──────────────────────────────────────────────────────────────────

pub(crate) struct BokkaLabState {
    pub(crate) core: BokkaLabCore,
    pub(crate) prompt_input: Entity<CreoTextarea>,
    pub(crate) profiles_write_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) profiles_save_rev: u64,
    pub(crate) profiles_saving: bool,
    profiles_path: PathBuf,
    active_run_abort: Option<tokio::task::AbortHandle>,
}

impl Drop for BokkaLabState {
    fn drop(&mut self) {
        if let Some(cancel) = self.core.cancel_token.take() {
            cancel.store(true, Ordering::Release);
        }
        if let Some(handle) = self.active_run_abort.take() {
            handle.abort();
        }
    }
}

impl BokkaLabState {
    pub(crate) fn new(cx: &mut Context<VpShell>) -> Self {
        let profiles_path = default_profiles_path();
        let profiles = LabProfileRegistry::load_from_path(&profiles_path);

        let weak = cx.weak_entity();
        let prompt_input = cx.new(|cx| {
            CreoTextarea::new(
                "比較したいお題を入力してください（お題プリセットも使えます）…",
                cx,
            )
            .with_submit_mode(TextareaSubmitMode::NewlineOnEnter)
            .with_rows(3, Some(8))
            .on_submit(move |_text, window, cx| {
                let weak = weak.clone();
                window.defer(cx, move |_window, cx| {
                    let _ = weak.update(cx, |shell, cx| {
                        if shell.bokka_lab.prompt_input.read(cx).is_composing()
                            || shell.bokka_lab.core.running
                        {
                            return;
                        }
                        shell.start_bokka_lab_run(cx);
                    });
                });
            })
        });

        let mut last_empty = true;
        cx.observe(&prompt_input, move |_, ta, cx| {
            let is_empty = ta.read(cx).text().trim().is_empty();
            if is_empty != last_empty {
                last_empty = is_empty;
                cx.notify();
            }
        })
        .detach();

        Self {
            core: BokkaLabCore::with_profiles(profiles),
            prompt_input,
            profiles_write_lock: Arc::new(tokio::sync::Mutex::new(())),
            profiles_save_rev: 0,
            profiles_saving: false,
            profiles_path,
            active_run_abort: None,
        }
    }

    fn abort_active_run(&mut self) {
        if let Some(handle) = self.active_run_abort.take() {
            handle.abort();
        }
    }
}

impl VpShell {
    pub(crate) fn set_bokka_lab_exec_mode(&mut self, mode: LabExecMode, cx: &mut Context<Self>) {
        self.bokka_lab.core.exec_mode = mode;
        cx.notify();
    }

    pub(crate) fn toggle_bokka_lab_model_capped(
        &mut self,
        model_key: &str,
        cx: &mut Context<Self>,
    ) {
        let already_selected = self.bokka_models.core.is_lab_selected(model_key);
        if !already_selected && self.bokka_models.core.lab_selected_models.len() >= MAX_LAB_MODELS {
            self.bokka_lab.core.banner = Some(LabBanner::info(format!(
                "比較対象は最大 {MAX_LAB_MODELS} モデルまで選択できます（既存のモデルを解除してから追加してください）"
            )));
            cx.notify();
            return;
        }
        let _ = self.bokka_models.core.toggle_lab_model(model_key);
        self.bokka_lab.core.banner = None;
        cx.notify();
    }

    pub(crate) fn apply_bokka_lab_preset(
        &mut self,
        prompt: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = prompt.to_string();
        self.bokka_lab
            .prompt_input
            .update(cx, |ta, cx| ta.set_text(value, window, cx));
        self.bokka_lab.core.banner = None;
        cx.notify();
    }

    pub(crate) fn stop_bokka_lab_run(&mut self, cx: &mut Context<Self>) {
        if self.bokka_lab.core.stop_run() {
            self.bokka_lab.abort_active_run();
            cx.notify();
        }
    }

    pub(crate) fn clear_bokka_lab_results(&mut self, cx: &mut Context<Self>) {
        self.bokka_lab.abort_active_run();
        self.bokka_lab.core.clear_results();
        cx.notify();
    }

    pub(crate) fn start_bokka_lab_run(&mut self, cx: &mut Context<Self>) {
        if self.bokka_lab.core.running {
            return;
        }
        let prompt = self.bokka_lab.prompt_input.read(cx).text().to_string();
        let selected = self.bokka_models.core.lab_selected_models.clone();
        let active = self.world_panel.active_chat_model_keys();
        let ticket = match self.bokka_lab.core.begin_run(&prompt, &selected, &active) {
            Ok(started) => started,
            Err(msg) => {
                self.bokka_lab.core.banner = Some(LabBanner::error(msg));
                cx.notify();
                return;
            }
        };
        self.bokka_lab.abort_active_run();
        let generation = ticket.generation;

        let (tx, rx) = async_channel::unbounded::<LabStreamEvent>();
        let join = self.runtime.rt_handle.spawn(run_lab_comparison(
            ticket.models,
            prompt.trim().to_string(),
            ticket.profile,
            ticket.mode,
            ticket.cancel,
            tx,
        ));
        self.bokka_lab.active_run_abort = Some(join.abort_handle());

        cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let keep_going = this
                    .update(cx, |shell, cx| match ev {
                        LabStreamEvent::ColumnStarted(idx) => {
                            if shell.bokka_lab.core.mark_column_started(generation, idx) {
                                cx.notify();
                            }
                            true
                        }
                        LabStreamEvent::ColumnResolvedModel(idx, model) => {
                            if shell
                                .bokka_lab
                                .core
                                .set_column_resolved_model(generation, idx, model)
                            {
                                cx.notify();
                            }
                            true
                        }
                        LabStreamEvent::ColumnThoughtDelta {
                            idx,
                            chunk,
                            elapsed_ms,
                        } => {
                            if shell
                                .bokka_lab
                                .core
                                .apply_column_thought_delta(generation, idx, &chunk, elapsed_ms)
                            {
                                cx.notify();
                            }
                            true
                        }
                        LabStreamEvent::ColumnContentDelta {
                            idx,
                            chunk,
                            elapsed_ms,
                        } => {
                            if shell
                                .bokka_lab
                                .core
                                .apply_column_content_delta(generation, idx, &chunk, elapsed_ms)
                            {
                                cx.notify();
                            }
                            true
                        }
                        LabStreamEvent::ColumnUsage {
                            idx,
                            completion_tokens,
                        } => {
                            if shell.bokka_lab.core.apply_column_usage(
                                generation,
                                idx,
                                completion_tokens,
                            ) {
                                cx.notify();
                            }
                            true
                        }
                        LabStreamEvent::ColumnFinished {
                            idx,
                            status,
                            elapsed_ms,
                            error,
                        } => {
                            if shell
                                .bokka_lab
                                .core
                                .finish_column(generation, idx, status, elapsed_ms, error)
                            {
                                cx.notify();
                            }
                            true
                        }
                        LabStreamEvent::RunFinished => {
                            if shell.bokka_lab.core.finish_run(generation) {
                                shell.bokka_lab.active_run_abort = None;
                                cx.notify();
                            }
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }

            // チャネル切断 / ワーカー異常終了時の固着復旧
            let _ = this.update(cx, |shell, cx| {
                if shell
                    .bokka_lab
                    .core
                    .recover_stale_run(generation, "比較実行が予期せず中断しました")
                {
                    shell.bokka_lab.active_run_abort = None;
                    cx.notify();
                }
            });
        })
        .detach();

        cx.notify();
    }

    pub(crate) fn save_bokka_lab_preferred_model(
        &mut self,
        profile_id: String,
        model_key: String,
        cx: &mut Context<Self>,
    ) {
        if self.bokka_lab.profiles_saving {
            return;
        }
        let Some(profile) = self.bokka_lab.core.profiles.get(&profile_id).cloned() else {
            self.bokka_lab.core.banner = Some(LabBanner::error(format!(
                "推奨モデルの保存失敗: プロファイル「{profile_id}」が見つかりません"
            )));
            cx.notify();
            return;
        };
        let profile_label = profile.label.clone();
        let path = self.bokka_lab.profiles_path.clone();
        let lock = Arc::clone(&self.bokka_lab.profiles_write_lock);

        self.bokka_lab.profiles_save_rev = self.bokka_lab.profiles_save_rev.wrapping_add(1);
        let save_rev = self.bokka_lab.profiles_save_rev;
        self.bokka_lab.profiles_saving = true;
        cx.notify();

        let saved_model_label = model_key.clone();
        let (tx, rx) = async_channel::bounded::<Result<LabProfileRegistry, String>>(1);
        self.runtime.rt_handle.spawn(async move {
            let _guard = lock.lock().await;
            let pid = profile_id;
            let mk = model_key;
            let res = tokio::task::spawn_blocking(move || {
                update_profile_preferred_model(&path, &pid, &mk)
            })
            .await
            .map_err(|e| format!("保存タスク異常終了: {e}"))
            .and_then(|inner| inner);
            let _ = tx.send(res).await;
        });

        cx.spawn(async move |this, cx| {
            let res = match rx.recv().await {
                Ok(r) => r,
                Err(_) => Err("保存タスクが結果を返さずに終了しました".to_string()),
            };
            let _ = this.update(cx, |shell, cx| {
                if shell.bokka_lab.profiles_save_rev != save_rev {
                    return;
                }
                shell.bokka_lab.profiles_saving = false;
                match res {
                    Ok(registry) => {
                        shell.bokka_lab.core.set_profiles(registry);
                        shell.bokka_lab.core.banner = Some(LabBanner::success(format!(
                            "「{profile_label}」の推奨モデルを {saved_model_label} に保存しました（bokka-profiles.kdl）"
                        )));
                    }
                    Err(err) => {
                        shell.bokka_lab.core.banner =
                            Some(LabBanner::error(format!("推奨モデルの保存失敗: {err}")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

// ── UI 描画 ──────────────────────────────────────────────────────────────────────────────────

pub(crate) fn render_bokka_lab_tab(
    shell: &VpShell,
    overview: &BokkaOverview,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> Vec<AnyElement> {
    let core = &shell.bokka_lab.core;
    let mut sections: Vec<AnyElement> = Vec::new();

    // 操作結果バナー
    if let Some(banner) = core.banner.as_ref() {
        let (icon, accent) = match banner.tone {
            LabBannerTone::Info => (CreoIconName::Info, theme.semantic_info),
            LabBannerTone::Success => (CreoIconName::Check, theme.semantic_success),
            LabBannerTone::Error => (CreoIconName::Warning, theme.semantic_error),
        };
        sections.push(
            div()
                .id("bokka-lab-banner")
                .w_full()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(accent))
                .bg(to_rgba(theme.surface_bg_subtle))
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            div().flex_shrink_0().child(
                                CreoIcon::new(icon)
                                    .size(CreoIconSize::Xs)
                                    .color(to_hsla(accent)),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(banner.message.clone())),
                        ),
                )
                .child(
                    div().flex_shrink_0().child(
                        CreoButton::new("bokka-lab-banner-dismiss", "閉じる")
                            .variant(CreoButtonVariant::Ghost)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(|shell, _ev, _win, cx| {
                                shell.bokka_lab.core.banner = None;
                                cx.notify();
                            })),
                    ),
                )
                .into_any_element(),
        );
    }

    sections.push(render_controls_card(shell, overview, theme, cx));

    if core.columns.is_empty() {
        sections.push(render_empty_comparison_card(theme));
    } else {
        sections.push(render_comparison_grid(shell, theme, cx));
    }

    sections
}

fn render_controls_card(
    shell: &VpShell,
    overview: &BokkaOverview,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let core = &shell.bokka_lab.core;
    let running = core.running;
    let selected_set = &shell.bokka_models.core.lab_selected_models;
    let selected_count = selected_set.len();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);

    // 実行モード切替（直列 / 並列）
    let mut mode_toggle = div()
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .p(logical_px(2.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .bg(to_rgba(theme.surface_bg_subtle));
    for mode in [LabExecMode::Sequential, LabExecMode::Parallel] {
        let active = core.exec_mode == mode;
        let btn_id = match mode {
            LabExecMode::Sequential => "bokka-lab-mode-seq",
            LabExecMode::Parallel => "bokka-lab-mode-par",
        };
        let label = match mode {
            LabExecMode::Sequential => "直列（推奨）",
            LabExecMode::Parallel => "並列",
        };
        let mut chip = div()
            .id(btn_id)
            .px(logical_px(8.0))
            .py(logical_px(3.0))
            .rounded(logical_px(tokens::RADIUS_S))
            .bg(to_rgba(if active {
                theme.brand_primary_subtle
            } else {
                theme.surface_surface
            }))
            .border_1()
            .border_color(to_rgba(if active {
                theme.brand_primary
            } else {
                theme.surface_border_subtle
            }))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .font_weight(if active {
                gpui::FontWeight::MEDIUM
            } else {
                gpui::FontWeight::NORMAL
            })
            .text_color(to_rgba(if active {
                theme.text_primary
            } else {
                theme.text_secondary
            }))
            .child(label);
        if !running {
            chip = chip
                .cursor_pointer()
                .hover(move |s| if active { s } else { s.bg(hover_bg) })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.set_bokka_lab_exec_mode(mode, cx);
                }));
        }
        mode_toggle = mode_toggle.child(chip);
    }

    // 比較対象モデルチップ（Active な汎用チャットモデルのみ選択可能・最大 4 モデル）
    let choices = classify_lab_model_choices(overview);

    let mut model_chips = div()
        .w_full()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS));

    if choices.selectable_active.is_empty() {
        model_chips = model_chips.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(
                    "推論サーバーにロード済みの汎用チャットモデルがありません。LM Studio 等にモデルをロードするとここに表示されます。",
                ),
        );
    } else {
        for (idx, model_key) in choices.selectable_active.iter().enumerate() {
            let is_selected = selected_set.contains(model_key);
            let toggle_key = model_key.clone();
            let mut chip = div()
                .id(SharedString::from(format!("bokka-lab-model-chip-{idx}")))
                .px(logical_px(8.0))
                .py(logical_px(4.0))
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(if is_selected {
                    theme.brand_primary
                } else {
                    theme.surface_border_subtle
                }))
                .bg(to_rgba(if is_selected {
                    theme.brand_primary_subtle
                } else {
                    theme.surface_surface
                }))
                .flex()
                .items_center()
                .gap(logical_px(5.0))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(if is_selected {
                    theme.text_primary
                } else {
                    theme.text_secondary
                }))
                .child(
                    CreoIcon::new(if is_selected {
                        CreoIconName::Check
                    } else {
                        CreoIconName::Plus
                    })
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(if is_selected {
                        theme.brand_primary
                    } else {
                        theme.text_tertiary
                    })),
                )
                .child(SharedString::from(model_key.clone()));

            if !running {
                chip = chip
                    .cursor_pointer()
                    .hover(move |s| if is_selected { s } else { s.bg(hover_bg) })
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.toggle_bokka_lab_model_capped(&toggle_key, cx);
                    }));
            }
            model_chips = model_chips.child(chip);
        }
    }

    let mut model_notes = div().w_full().flex().flex_col().gap(logical_px(2.0));
    let mut has_model_notes = false;
    if !choices.unloaded_chat.is_empty() {
        has_model_notes = true;
        model_notes = model_notes.child(
            div()
                .w_full()
                .flex()
                .items_start()
                .gap(logical_px(4.0))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(
                    div().flex_shrink_0().pt(logical_px(1.0)).child(
                        CreoIcon::new(CreoIconName::Info)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.text_tertiary)),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .child(SharedString::from(format!(
                            "未ロード（比較対象外）: {} — .safetensors 等の保存のみモデルは、LM Studio 等に GGUF / MLX 版をロードすると比較対象に追加されます。",
                            choices.unloaded_chat.join(", ")
                        ))),
                ),
        );
    }
    if !choices.translation_only.is_empty() {
        has_model_notes = true;
        model_notes = model_notes.child(
            div()
                .w_full()
                .flex()
                .items_start()
                .gap(logical_px(4.0))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(
                    div().flex_shrink_0().pt(logical_px(1.0)).child(
                        CreoIcon::new(CreoIconName::Info)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.text_tertiary)),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .child(SharedString::from(format!(
                            "翻訳専用（汎用チャット比較対象外）: {} — 翻訳専用テンプレートのため空応答になりやすく、比較対象から除外しています。",
                            choices.translation_only.join(", ")
                        ))),
                ),
        );
    }

    // Profile 選択チップ
    let active_profile = core.active_profile();
    let active_profile_id = active_profile.id.clone();
    let active_profile_desc = active_profile.description.clone();
    let active_profile_pref = active_profile.preferred_model.clone();

    let mut profile_chips = div()
        .w_full()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS));
    for (idx, profile) in core.profiles.profiles().iter().enumerate() {
        let is_active = profile.id == active_profile_id;
        let select_id = profile.id.clone();
        let mut chip = div()
            .id(SharedString::from(format!("bokka-lab-profile-{idx}")))
            .px(logical_px(8.0))
            .py(logical_px(4.0))
            .rounded(logical_px(tokens::RADIUS_S))
            .border_1()
            .border_color(to_rgba(if is_active {
                theme.brand_primary
            } else {
                theme.surface_border_subtle
            }))
            .bg(to_rgba(if is_active {
                theme.brand_primary_subtle
            } else {
                theme.surface_surface
            }))
            .flex()
            .items_center()
            .gap(logical_px(5.0))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .font_weight(if is_active {
                gpui::FontWeight::MEDIUM
            } else {
                gpui::FontWeight::NORMAL
            })
            .text_color(to_rgba(if is_active {
                theme.text_primary
            } else {
                theme.text_secondary
            }))
            .child(SharedString::from(format!(
                "{} ({})",
                profile.label, profile.id
            )));

        if let Some(ref pref) = profile.preferred_model {
            chip = chip.child(
                CreoPill::new(SharedString::from(pref.clone()))
                    .variant(if is_active {
                        CreoPillVariant::Brand
                    } else {
                        CreoPillVariant::Neutral
                    })
                    .size(CreoPillSize::S),
            );
        }

        if !running {
            chip = chip
                .cursor_pointer()
                .hover(move |s| if is_active { s } else { s.bg(hover_bg) })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.bokka_lab.core.select_profile(&select_id);
                    cx.notify();
                }));
        }
        profile_chips = profile_chips.child(chip);
    }

    // お題プリセットチップ
    let mut preset_chips = div()
        .w_full()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("お題プリセット:"),
        );
    for preset in LAB_PROMPT_PRESETS {
        let fill_prompt = preset.prompt;
        let mut chip = div()
            .id(SharedString::from(format!(
                "bokka-lab-preset-{}",
                preset.id
            )))
            .px(logical_px(8.0))
            .py(logical_px(3.0))
            .rounded(logical_px(tokens::RADIUS_S))
            .border_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .bg(to_rgba(theme.surface_surface))
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_secondary))
            .child(
                CreoIcon::new(preset.icon)
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(theme.text_tertiary)),
            )
            .child(preset.label);
        if !running {
            chip = chip
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |shell, _ev, win, cx| {
                    shell.apply_bokka_lab_preset(fill_prompt, win, cx);
                }));
        }
        preset_chips = preset_chips.child(chip);
    }

    let prompt_empty = shell
        .bokka_lab
        .prompt_input
        .read(cx)
        .text()
        .trim()
        .is_empty();
    let run_disabled = running || prompt_empty || selected_count == 0;
    let has_results = !core.columns.is_empty();

    let mut profile_meta = div()
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(theme.text_tertiary))
        .child(SharedString::from(active_profile_desc));
    if let Some(pref) = active_profile_pref {
        profile_meta = profile_meta.child(SharedString::from(format!(" · 現在の推奨: {pref}")));
    }

    CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_S))
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoIcon::new(CreoIconName::Flask)
                                .size(CreoIconSize::S)
                                .color(to_hsla(theme.brand_primary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child("モデル比較ラボ"),
                        )
                        .child(
                            CreoPill::new(SharedString::from(format!(
                                "{selected_count}/{MAX_LAB_MODELS}"
                            )))
                            .variant(if selected_count > 0 {
                                CreoPillVariant::Brand
                            } else {
                                CreoPillVariant::Neutral
                            })
                            .size(CreoPillSize::S),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(mode_toggle)
                        .child(
                            CreoButton::new("bokka-lab-open-models", "Models")
                                .variant(CreoButtonVariant::Ghost)
                                .size(CreoButtonSize::S)
                                .on_click(cx.listener(|shell, _ev, _win, cx| {
                                    shell.select_bokka_base_tab(BokkaBaseTab::Models, cx);
                                })),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(4.0))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_secondary))
                        .child(SharedString::from(format!(
                            "比較対象モデル（最大 {MAX_LAB_MODELS}）"
                        ))),
                )
                .child(model_chips)
                .when(has_model_notes, |d| d.child(model_notes)),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(4.0))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_secondary))
                        .child("プロファイル（system prompt / 推奨モデル）"),
                )
                .child(profile_chips)
                .child(profile_meta),
        )
        .child(preset_chips)
        .child(shell.bokka_lab.prompt_input.clone())
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(format!(
                            "loopback のみ · 実行モード: {} · 推定値は ~tok/s で表示",
                            core.exec_mode.label()
                        ))),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoButton::new("bokka-lab-clear", "クリア")
                                .variant(CreoButtonVariant::Ghost)
                                .size(CreoButtonSize::S)
                                .disabled(!has_results && !running)
                                .on_click(cx.listener(|shell, _ev, _win, cx| {
                                    shell.clear_bokka_lab_results(cx);
                                })),
                        )
                        .when(running, |d| {
                            d.child(
                                CreoButton::new("bokka-lab-stop", "停止")
                                    .variant(CreoButtonVariant::Secondary)
                                    .size(CreoButtonSize::S)
                                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                                        shell.stop_bokka_lab_run(cx);
                                    })),
                            )
                        })
                        .child(
                            CreoButton::new(
                                "bokka-lab-run",
                                if running {
                                    "比較実行中…"
                                } else {
                                    "比較実行"
                                },
                            )
                            .variant(CreoButtonVariant::Primary)
                            .size(CreoButtonSize::S)
                            .disabled(run_disabled)
                            .on_click(cx.listener(
                                |shell, _ev, _win, cx| {
                                    shell.start_bokka_lab_run(cx);
                                },
                            )),
                        ),
                ),
        )
        .into_any_element()
}

fn render_empty_comparison_card(theme: &CreoTheme) -> AnyElement {
    CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::L)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(
            CreoIcon::new(CreoIconName::Flask)
                .size(CreoIconSize::Custom(logical_px(22.0)))
                .color(to_hsla(theme.text_tertiary)),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_primary))
                .child("同じお題でローカルモデルを比較できます"),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(
                    "上のモデルチップとプロファイルを選び、お題を入力して「比較実行」を押すと TTFT / tok/s / 応答が横並びで表示されます。",
                ),
        )
        .into_any_element()
}

fn render_comparison_grid(
    shell: &VpShell,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let core = &shell.bokka_lab.core;
    let run_gen = core.run_gen;
    let target_profile_id = if core.run_profile_id.is_empty() {
        core.active_profile().id.as_str()
    } else {
        core.run_profile_id.as_str()
    };
    let target_profile = core.profiles.resolve(Some(target_profile_id));
    let target_profile_id_owned = target_profile.id.clone();
    let target_profile_label = target_profile.label.clone();
    let target_pref = target_profile.preferred_model.as_deref();
    let profiles_saving = shell.bokka_lab.profiles_saving;
    let hover_bg = to_rgba(theme.surface_bg_emphasis);

    let grid_header = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(6.0))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child("比較結果")
                .child(
                    CreoPill::new(SharedString::from(format!(
                        "実行プロファイル: {} ({})",
                        target_profile_label, target_profile_id_owned
                    )))
                    .variant(CreoPillVariant::Neutral)
                    .size(CreoPillSize::S),
                ),
        )
        .when_some(target_pref, |d, pref| {
            d.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(format!("現在の推奨: {pref}"))),
            )
        });

    let mut grid = div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_stretch()
        .gap(logical_px(tokens::SPACING_S));

    for (idx, col) in core.columns.iter().enumerate() {
        let model_name = col.display_name().to_string();
        let save_model_key = col
            .resolved_model
            .as_deref()
            .filter(|m| is_valid_model_hint(m))
            .unwrap_or(&col.model_key)
            .to_string();
        let save_profile_id = target_profile_id_owned.clone();
        let chat_model = col
            .resolved_model
            .clone()
            .unwrap_or_else(|| col.model_key.clone());
        let chat_prompt = core.run_prompt.clone();
        let chat_response = col.content.clone();
        let chat_elapsed = col.metrics.elapsed_ms;
        let copy_text = col.content.clone();
        let is_preferred = target_pref.is_some_and(|pref| {
            Some(pref) == col.resolved_model.as_deref() || pref == col.model_key.as_str()
        });
        let can_chat = col.status == LabColumnStatus::Done
            && !chat_prompt.trim().is_empty()
            && !chat_response.trim().is_empty();
        let can_copy = !copy_text.is_empty();
        let can_save_pref = col.status == LabColumnStatus::Done
            && !is_preferred
            && !profiles_saving
            && is_valid_model_hint(&save_model_key);

        let header = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(6.0))
                    .min_w_0()
                    .child(
                        CreoIcon::new(CreoIconName::Cpu)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.brand_primary)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(to_rgba(theme.text_primary))
                            .child(SharedString::from(model_name)),
                    ),
            )
            .child(
                CreoPill::new(col.status.label())
                    .variant(col.status.pill_variant())
                    .size(CreoPillSize::S),
            );

        let metrics_row = div()
            .w_full()
            .px(logical_px(8.0))
            .py(logical_px(4.0))
            .rounded(logical_px(tokens::RADIUS_S))
            .bg(to_rgba(theme.surface_bg_subtle))
            .border_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .items_center()
            .flex_wrap()
            .gap(logical_px(tokens::SPACING_S))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .child(render_metric_item("TTFT", col.metrics.format_ttft(), theme))
            .child(render_metric_item(
                "tok/s",
                col.metrics.format_tok_per_sec(),
                theme,
            ))
            .child(render_metric_item(
                "Total",
                col.format_total_metric(),
                theme,
            ));

        let mut card = CreoSurface::new()
            .elevation(SurfaceElevation::Card)
            .padding(SurfacePadding::M)
            .map_div(|d| {
                d.flex_1()
                    .min_w(logical_px(280.0))
                    .flex()
                    .flex_col()
                    .gap(logical_px(tokens::SPACING_XS))
            })
            .child(header)
            .child(metrics_row);

        // 折り畳み Thinking ボックス（thought 非空時のみ表示）
        if !col.thought.is_empty() {
            let expanded = col.thought_expanded;
            let toggle_idx = idx;
            let mut thought_box = div()
                .w_full()
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .bg(to_rgba(theme.surface_bg_subtle))
                .flex()
                .flex_col()
                .child(
                    div()
                        .id(SharedString::from(format!("bokka-lab-think-toggle-{idx}")))
                        .cursor_pointer()
                        .px(logical_px(8.0))
                        .py(logical_px(4.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        // 箱の隅に接する hover の地は、枠の内縁の半径で丸める
                        .rounded_t(logical_px(tokens::RADIUS_S - 1.0))
                        .when(!expanded, |d| {
                            d.rounded_b(logical_px(tokens::RADIUS_S - 1.0))
                        })
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.bokka_lab.core.toggle_thought_expanded(toggle_idx);
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(logical_px(4.0))
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .child(
                                    CreoIcon::new(if expanded {
                                        CreoIconName::ChevronDown
                                    } else {
                                        CreoIconName::ChevronRight
                                    })
                                    .size(CreoIconSize::Xs)
                                    .color(to_hsla(theme.text_tertiary)),
                                )
                                .child("Thinking"),
                        )
                        .child(
                            div()
                                .text_size(logical_px(10.0))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(SharedString::from(format!(
                                    "{} 文字",
                                    col.thought.chars().count()
                                ))),
                        ),
                );
            if expanded {
                thought_box = thought_box.child(
                    div()
                        .id(SharedString::from(format!(
                            "bokka-lab-think-body-{run_gen}-{idx}"
                        )))
                        .w_full()
                        .max_h(logical_px(160.0))
                        .overflow_y_scroll()
                        .px(logical_px(8.0))
                        .pb(logical_px(6.0))
                        .whitespace_normal()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(col.thought.clone())),
                );
            }
            card = card.child(thought_box);
        }

        // 本文エリア（最大高さ付きスクロール）
        let body_element = if !col.content.is_empty() {
            div()
                .id(SharedString::from(format!(
                    "bokka-lab-body-{run_gen}-{idx}"
                )))
                .w_full()
                .flex_1()
                .min_h(logical_px(100.0))
                .max_h(logical_px(360.0))
                .overflow_y_scroll()
                .whitespace_normal()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(col.content.clone()))
                .into_any_element()
        } else {
            let placeholder = match col.status {
                LabColumnStatus::Idle => "順番待ち…",
                LabColumnStatus::Running => "応答を待っています…",
                LabColumnStatus::Stopped => "停止しました",
                LabColumnStatus::Error => "出力なし",
                LabColumnStatus::Done => "出力なし",
            };
            div()
                .w_full()
                .flex_1()
                .min_h(logical_px(100.0))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(placeholder)
                .into_any_element()
        };
        card = card.child(body_element);

        if let Some(err) = col.error.as_deref().filter(|s| !s.is_empty()) {
            let accent = match col.status {
                LabColumnStatus::Error => theme.semantic_error,
                LabColumnStatus::Stopped => theme.semantic_warning,
                _ => theme.text_secondary,
            };
            card = card.child(
                div()
                    .w_full()
                    .px(logical_px(8.0))
                    .py(logical_px(4.0))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .bg(to_rgba(theme.surface_bg_subtle))
                    .flex()
                    .items_start()
                    .gap(logical_px(6.0))
                    .child(
                        div().flex_shrink_0().mt(logical_px(2.0)).child(
                            CreoIcon::new(CreoIconName::Warning)
                                .size(CreoIconSize::Xs)
                                .color(to_hsla(accent)),
                        ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_secondary))
                            .child(SharedString::from(err.to_string())),
                    ),
            );
        }

        // フッターアクション
        let footer = div()
            .w_full()
            .pt(logical_px(tokens::SPACING_XS))
            .border_t_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .items_center()
            .flex_wrap()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                CreoButton::new(
                    SharedString::from(format!("bokka-lab-pref-{idx}")),
                    if is_preferred {
                        "推奨モデル済み"
                    } else {
                        "推奨モデルに設定"
                    },
                )
                .variant(if is_preferred {
                    CreoButtonVariant::Ghost
                } else {
                    CreoButtonVariant::Secondary
                })
                .size(CreoButtonSize::S)
                .disabled(!can_save_pref)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.save_bokka_lab_preferred_model(
                        save_profile_id.clone(),
                        save_model_key.clone(),
                        cx,
                    );
                })),
            )
            .child(
                CreoButton::new(
                    SharedString::from(format!("bokka-lab-chat-{idx}")),
                    "Chat で続ける",
                )
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .disabled(!can_chat)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    if shell.bokka_lab.core.running {
                        shell.stop_bokka_lab_run(cx);
                    }
                    shell.start_session_from_lab_turn(
                        chat_prompt.clone(),
                        chat_response.clone(),
                        chat_model.clone(),
                        chat_elapsed,
                        cx,
                    );
                })),
            )
            .child(
                CreoButton::new(
                    SharedString::from(format!("bokka-lab-copy-{idx}")),
                    "コピー",
                )
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .disabled(!can_copy)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                    shell.bokka_lab.core.banner =
                        Some(LabBanner::info("応答本文をクリップボードにコピーしました"));
                    cx.notify();
                })),
            );

        card = card.child(footer);
        grid = grid.child(card);
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(grid_header)
        .child(grid)
        .into_any_element()
}

fn render_metric_item(label: &'static str, value: String, theme: &CreoTheme) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .child(div().text_color(to_rgba(theme.text_tertiary)).child(label))
        .child(
            div()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(value)),
        )
        .into_any_element()
}

// ── ユニットテスト ──────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn model_set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn split_think_and_content_handles_tags_prefill_unclosed_and_reasoning_channel() {
        // 標準 <think>...</think>
        let (thought, content) =
            split_think_and_content("<think>思考中\n整理</think>\n最終回答", "");
        assert_eq!(thought, "思考中\n整理");
        assert_eq!(content, "最終回答");

        // 大文字小文字無視・複数ブロック
        let (thought2, content2) =
            split_think_and_content("<THINK>a</THINK>前半<think>b</think>後半", "");
        assert_eq!(thought2, "a\nb");
        assert_eq!(content2, "前半後半");

        // prefill 型（</think> のみ先行）
        let (thought3, content3) = split_think_and_content("先行思考</think>  回答本文", "");
        assert_eq!(thought3, "先行思考");
        assert_eq!(content3, "回答本文");

        // 未閉じ <think>（ストリーミング途中）
        let (thought4, content4) = split_think_and_content("<think>途中の思考", "");
        assert_eq!(thought4, "途中の思考");
        assert_eq!(content4, "");

        // 末尾の未完開始タグ <thi は本文に出さない
        let (thought5, content5) = split_think_and_content("本文<thi", "");
        assert_eq!(thought5, "");
        assert_eq!(content5, "本文");

        // delta.reasoning_content チャネル併用
        let (thought6, content6) =
            split_think_and_content("<think>tag thought</think>答え", "delta thought");
        assert_eq!(thought6, "delta thought\ntag thought");
        assert_eq!(content6, "答え");

        // 思考ブロック完了後の本文にリテラル出現する </think> は削除しない
        let (thought7, content7) = split_think_and_content(
            "<think>思考</think>回答: 閉じタグ </think> で区切ります",
            "",
        );
        assert_eq!(thought7, "思考");
        assert_eq!(content7, "回答: 閉じタグ </think> で区切ります");

        // prefill 型先行 </think> 処理後の 2 回目のリテラル </think> も本文に残す
        let (thought8, content8) =
            split_think_and_content("先行</think>本文中の </think> リテラル", "");
        assert_eq!(thought8, "先行");
        assert_eq!(content8, "本文中の </think> リテラル");
    }

    #[test]
    fn lab_sse_parser_extracts_reasoning_content_usage_and_errors() {
        let mut parser = LabSseParser::new();
        let raw = concat!(
            ": keep-alive\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"考える\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"答え\"}}]}\n",
            "data: {\"choices\":[],\"usage\":{\"completion_tokens\":42}}\n",
            "data: [DONE]\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ignored\"}}]}\n",
        );
        assert_eq!(
            parser.push_bytes(raw.as_bytes()),
            vec![
                LabSseEvent::ThoughtDelta("考える".to_string()),
                LabSseEvent::ContentDelta("答え".to_string()),
                LabSseEvent::Usage {
                    completion_tokens: 42
                },
                LabSseEvent::Done,
            ]
        );

        let mut p_err = LabSseParser::new();
        assert_eq!(
            p_err.push_bytes(b"data: {\"error\":{\"message\":\"boom\"}}\n"),
            vec![LabSseEvent::Error("boom".to_string())]
        );
    }

    #[test]
    fn metrics_guard_zero_division_and_mark_estimated_vs_exact() {
        let zero = LabMetrics::default();
        assert_eq!(zero.tok_per_sec(), None);
        assert_eq!(zero.format_tok_per_sec(), "—");
        assert_eq!(zero.format_ttft(), "—");
        assert_eq!(zero.format_total(), "—");

        let zero_elapsed = LabMetrics {
            ttft_ms: Some(0),
            last_token_ms: Some(0),
            elapsed_ms: Some(0),
            output_tokens: 10,
            exact_tokens: true,
        };
        assert_eq!(zero_elapsed.tok_per_sec(), None);

        // 1 トークン応答はスパイクさせず総時間ベースで算出する
        let one_token = LabMetrics {
            ttft_ms: Some(500),
            last_token_ms: Some(501),
            elapsed_ms: Some(501),
            output_tokens: 1,
            exact_tokens: true,
        };
        let tps_one = one_token.tok_per_sec().unwrap();
        assert!(tps_one < 5.0, "expected total-time rate, got {tps_one}");

        // 単一チャンク応答（last_token_ms == ttft_ms）も総時間ベースで算出する
        let single_chunk = LabMetrics {
            ttft_ms: Some(500),
            last_token_ms: Some(500),
            elapsed_ms: Some(500),
            output_tokens: 25,
            exact_tokens: false,
        };
        assert_eq!(single_chunk.format_tok_per_sec(), "~50.0 tok/s");

        // 複数チャンク応答は (output_tokens - 1) / (last_token_ms - ttft_ms) で算出する
        let exact = LabMetrics {
            ttft_ms: Some(200),
            last_token_ms: Some(1_200),
            elapsed_ms: Some(1_500),
            output_tokens: 31,
            exact_tokens: true,
        };
        assert_eq!(exact.format_ttft(), "200ms");
        assert_eq!(exact.format_total(), "1.5s");
        assert_eq!(exact.format_tok_per_sec(), "30.0 tok/s");
    }

    #[test]
    fn lab_total_metric_shows_dash_for_unstarted_and_zero_ms_empty_errors() {
        let mut unstarted = LabColumnState::new("m1".into());
        unstarted.status = LabColumnStatus::Error;
        assert_eq!(unstarted.format_total_metric(), "—");

        let mut zero_ms_empty = LabColumnState::new("m2".into());
        zero_ms_empty.status = LabColumnStatus::Error;
        zero_ms_empty.metrics.elapsed_ms = Some(0);
        assert_eq!(zero_ms_empty.format_total_metric(), "—");

        let mut zero_ms_with_output = LabColumnState::new("m3".into());
        zero_ms_with_output.status = LabColumnStatus::Done;
        zero_ms_with_output.metrics.elapsed_ms = Some(0);
        zero_ms_with_output.content = "ok".into();
        assert_eq!(zero_ms_with_output.format_total_metric(), "0ms");

        let mut timed_err = LabColumnState::new("m4".into());
        timed_err.status = LabColumnStatus::Error;
        timed_err.resolved_model = Some("m4".into());
        timed_err.metrics.elapsed_ms = Some(420);
        assert_eq!(timed_err.format_total_metric(), "420ms");

        // 1ms 以上かかったモデル解決エラー（resolved_model == None / ttft_ms == None）も Total — にする
        let mut resolve_err = LabColumnState::new("m5".into());
        resolve_err.status = LabColumnStatus::Error;
        resolve_err.metrics.elapsed_ms = Some(15);
        assert_eq!(resolve_err.format_total_metric(), "—");
    }

    #[test]
    fn lab_unloaded_model_error_uses_lab_specific_guidance() {
        let available = vec!["qwen3.8-27b-mlx".to_string()];
        let err = resolve_chat_model_with_hint(
            &available,
            Some("pfnet/plamo-3-0.8b-fin-instruct"),
            LAB_UNLOADED_MODEL_HINT,
        )
        .expect_err("unloaded model must error");
        assert!(err.contains("LM Studio"));
        assert!(err.contains("上の比較対象チップから外してください"));
        assert!(!err.contains("ヘッダーの「×」"));
    }

    #[test]
    fn classify_lab_model_choices_separates_active_unloaded_and_translation() {
        use vp_bokka::overview::{ModelPill, ModelRow};
        let overview = BokkaOverview {
            config_path: std::path::PathBuf::from("/tmp/bokka.kdl"),
            config_error: None,
            models_dir: std::path::PathBuf::from("/tmp/models"),
            resident: None,
            models: vec![
                ModelRow {
                    name: "pfnet/plamo-3-0.8b-fin-instruct".into(),
                    repo_id: Some("pfnet/plamo-3-0.8b-fin-instruct".into()),
                    pill: ModelPill::Synced,
                    bytes: 1_000,
                    source: "pin".into(),
                },
                ModelRow {
                    name: "pfnet/Qwen3-1.7B-pfn-qfin".into(),
                    repo_id: Some("pfnet/Qwen3-1.7B-pfn-qfin".into()),
                    pill: ModelPill::Unmanaged,
                    bytes: 2_000,
                    source: "shelter".into(),
                },
                ModelRow {
                    name: "qwen3.8-27b-mlx".into(),
                    repo_id: None,
                    pill: ModelPill::Active,
                    bytes: 0,
                    source: "server".into(),
                },
                ModelRow {
                    name: "way-sft-plamo-3-8b-chat".into(),
                    repo_id: None,
                    pill: ModelPill::Active,
                    bytes: 0,
                    source: "server".into(),
                },
                ModelRow {
                    name: "plamo-2-translate".into(),
                    repo_id: None,
                    pill: ModelPill::Active,
                    bytes: 0,
                    source: "server".into(),
                },
                ModelRow {
                    name: "pfnet/plamo-3-translate-2b".into(),
                    repo_id: Some("pfnet/plamo-3-translate-2b".into()),
                    pill: ModelPill::Synced,
                    bytes: 3_000,
                    source: "pin".into(),
                },
                ModelRow {
                    name: "text-embedding-nomic-embed-text-v1.5".into(),
                    repo_id: None,
                    pill: ModelPill::Active,
                    bytes: 0,
                    source: "server".into(),
                },
                ModelRow {
                    name: "mmproj-Qwen3-VL-4B.gguf".into(),
                    repo_id: None,
                    pill: ModelPill::Active,
                    bytes: 0,
                    source: "server".into(),
                },
            ],
            pins_synced: true,
            roles: Vec::new(),
        };

        let choices = classify_lab_model_choices(&overview);
        assert_eq!(
            choices.selectable_active,
            vec!["way-sft-plamo-3-8b-chat", "qwen3.8-27b-mlx"]
        );
        assert_eq!(
            choices.unloaded_chat,
            vec![
                "pfnet/plamo-3-0.8b-fin-instruct",
                "pfnet/Qwen3-1.7B-pfn-qfin"
            ]
        );
        assert_eq!(
            choices.translation_only,
            vec!["plamo-2-translate", "pfnet/plamo-3-translate-2b"]
        );
    }

    #[test]
    fn core_state_transitions_generation_guard_stop_and_stale_recovery() {
        let mut core = BokkaLabCore::default();
        assert_eq!(core.exec_mode, LabExecMode::Sequential);

        // 空プロンプト / モデル未選択は拒否
        let empty_active = BTreeSet::new();
        assert!(
            core.begin_run("   ", &model_set(&["a"]), &empty_active)
                .is_err()
        );
        assert!(
            core.begin_run("hi", &BTreeSet::new(), &empty_active)
                .is_err()
        );

        // 5 汎用チャットモデル指定時は Active 優先 + chat_model_rank 順で先頭 4 件にキャップされ info バナーが出る
        // 翻訳専用モデル（plamo-2-translate）は選択に含まれていても除外される
        let five = model_set(&[
            "aaa-unloaded",
            "openai/gpt-oss-20b",
            "qwen3.8-27b-mlx",
            "way-sft-plamo-3-8b-chat",
            "llama-3.2-3b-instruct",
            "plamo-2-translate",
        ]);
        let active = model_set(&[
            "openai/gpt-oss-20b",
            "qwen3.8-27b-mlx",
            "way-sft-plamo-3-8b-chat",
            "llama-3.2-3b-instruct",
            "plamo-2-translate",
        ]);
        let t1 = core.begin_run("比較お題", &five, &active).unwrap();
        let gen1 = t1.generation;
        let cancel1 = t1.cancel;
        assert_eq!(t1.models.len(), MAX_LAB_MODELS);
        assert_eq!(
            t1.models,
            vec![
                "way-sft-plamo-3-8b-chat",
                "qwen3.8-27b-mlx",
                "llama-3.2-3b-instruct",
                "openai/gpt-oss-20b",
            ]
        );
        assert!(!t1.models.iter().any(|m| m.contains("translate")));
        assert_eq!(t1.mode, LabExecMode::Sequential);
        assert!(core.banner.is_some());
        assert!(core.running);

        assert!(core.mark_column_started(gen1, 0));
        assert!(core.set_column_resolved_model(gen1, 0, "m1-resolved".into()));
        assert!(core.apply_column_thought_delta(gen1, 0, "思考", 120));
        assert!(core.apply_column_content_delta(gen1, 0, "回答本文", 250));
        // 本文受信後に completion_tokens == 0 が来ても exact_tokens を確定しない
        assert!(!core.apply_column_usage(gen1, 0, 0));
        assert!(!core.columns[0].metrics.exact_tokens);
        assert!(core.apply_column_usage(gen1, 0, 12));
        assert!(core.finish_column(gen1, 0, LabColumnStatus::Done, 620, None));
        assert_eq!(core.columns[0].metrics.ttft_ms, Some(120));
        assert_eq!(core.columns[0].metrics.last_token_ms, Some(250));
        assert_eq!(core.columns[0].metrics.output_tokens, 12);
        assert!(core.columns[0].metrics.exact_tokens);
        assert_eq!(core.columns[0].status, LabColumnStatus::Done);

        // 別世代のイベントは無視
        assert!(!core.apply_column_content_delta(gen1.wrapping_add(99), 0, "stale", 999));
        assert_eq!(core.columns[0].content, "回答本文");

        // 異常終了（チャネル切断）時に Running / Idle が固着しない
        assert!(core.mark_column_started(gen1, 1));
        assert!(core.recover_stale_run(gen1, "予期せず中断"));
        assert!(!core.running);
        assert_eq!(core.columns[0].status, LabColumnStatus::Done);
        assert_eq!(core.columns[1].status, LabColumnStatus::Error);
        assert_eq!(core.columns[2].status, LabColumnStatus::Error);

        // 並列モード切替 + 停止でキャンセルフラグが立ち Running が Stopped になる
        core.exec_mode = LabExecMode::Parallel;
        let t2 = core
            .begin_run("並列お題", &model_set(&["m1", "m2"]), &empty_active)
            .unwrap();
        let gen2 = t2.generation;
        let cancel2 = t2.cancel;
        assert_eq!(t2.mode, LabExecMode::Parallel);
        assert!(core.mark_column_started(gen2, 0));
        assert!(core.stop_run());
        assert!(cancel2.load(Ordering::Acquire));
        assert!(!cancel1.load(Ordering::Acquire));
        assert!(!core.running);
        assert_eq!(core.columns[0].status, LabColumnStatus::Stopped);
        // 直列停止後の未着手 Idle カラムも Stopped に遷移する
        assert_eq!(core.columns[1].status, LabColumnStatus::Stopped);

        // 停止後の古い世代イベントは無視
        assert!(!core.apply_column_content_delta(gen2, 0, "late", 500));

        // clear_results で run_profile_id もクリアされる
        core.clear_results();
        assert!(core.run_profile_id.is_empty());
    }

    #[test]
    fn core_enforces_max_response_bytes_and_handles_empty_done() {
        let mut core = BokkaLabCore::default();
        let generation = core
            .begin_run("limit test", &model_set(&["m1"]), &BTreeSet::new())
            .unwrap()
            .generation;
        assert!(core.mark_column_started(generation, 0));
        let big = "a".repeat(MAX_LAB_RESPONSE_BYTES + 100);
        assert!(core.apply_column_content_delta(generation, 0, &big, 100));
        assert!(core.columns[0].truncated);
        assert_eq!(core.columns[0].raw_content.len(), MAX_LAB_RESPONSE_BYTES);
        assert!(!core.apply_column_content_delta(generation, 0, "more", 200));
        assert!(core.finish_column(generation, 0, LabColumnStatus::Done, 300, None));
        assert_eq!(
            core.columns[0].error.as_deref(),
            Some(TRUNCATED_RESPONSE_MSG)
        );

        let gen2 = core
            .begin_run("empty test", &model_set(&["m1"]), &BTreeSet::new())
            .unwrap()
            .generation;
        assert!(core.mark_column_started(gen2, 0));
        assert!(core.finish_column(gen2, 0, LabColumnStatus::Done, 100, None));
        assert_eq!(core.columns[0].status, LabColumnStatus::Error);
    }

    #[test]
    fn update_profile_preferred_model_is_nondestructive_and_rejects_invalid_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(PROFILES_FILE_NAME);

        // 初回作成（組み込み coder の推奨モデル設定）
        let reg1 = update_profile_preferred_model(&path, "coder", "qwen3-8b").unwrap();
        assert_eq!(
            reg1.get("coder").unwrap().preferred_model.as_deref(),
            Some("qwen3-8b")
        );

        // コメント・/-・複数行 """..."""・U+2028・未知属性を含む既存ファイル
        let seed = concat!(
            "// ユーザー設定コメント\n",
            "/- disabled-node \"kept\"\n",
            "custom-meta \"keep\" flag=#true\n",
            "profile \"my-helper\" label=\"企画ボッカ\" description=\"メモ\\u{2028}整理\" extra=\"stay\" max-tokens=512 model=\"old-m\" {\n",
            "    system \"\"\"\n",
            "    1行目\n",
            "    \"2行目\"\\\\終\n",
            "    \"\"\"\n",
            "}\n",
            "profile \"coder\" model=\"qwen3-8b\"\n",
        );
        std::fs::write(&path, seed).unwrap();

        let reg2 =
            update_profile_preferred_model(&path, "writer", "pfnet/plamo-3-0.8b-fin-instruct")
                .unwrap();
        let saved2 = std::fs::read_to_string(&path).unwrap();
        assert!(saved2.starts_with(seed), "existing bytes must be preserved");
        assert_eq!(
            reg2.get("writer").unwrap().preferred_model.as_deref(),
            Some("pfnet/plamo-3-0.8b-fin-instruct")
        );
        assert_eq!(
            reg2.get("coder").unwrap().preferred_model.as_deref(),
            Some("qwen3-8b")
        );
        let helper = reg2.get("my-helper").unwrap();
        assert_eq!(helper.label, "企画ボッカ");
        assert_eq!(helper.description, "メモ 整理");
        assert_eq!(helper.max_tokens, Some(512));
        assert_eq!(helper.preferred_model.as_deref(), Some("old-m"));
        assert_eq!(helper.system_prompt, "1行目\n\"2行目\"\\終");

        // 2 回連続更新で末尾追記行が肥大化せず差し替わる
        let reg3 = update_profile_preferred_model(&path, "writer", "qwen3-4b").unwrap();
        let saved3 = std::fs::read_to_string(&path).unwrap();
        assert!(saved3.starts_with(seed));
        assert_eq!(
            saved3
                .lines()
                .filter(|l| parse_standalone_model_override_line(l).as_deref() == Some("writer"))
                .count(),
            1
        );
        assert_eq!(
            reg3.get("writer").unwrap().preferred_model.as_deref(),
            Some("qwen3-4b")
        );
        assert_eq!(LabProfileRegistry::load_from_path(&path), reg3);

        // club_kdl リテラル経由の U+2028 ラウンドトリップ検証
        let lit = kdl_string_literal("a\u{2028}b\u{2029}c\u{0085}d\u{feff}e");
        let sample = format!("n {lit}");
        let parsed = Document::parse(&sample).unwrap();
        assert_eq!(
            parsed.nodes()[0].arg(0).and_then(|v| v.as_string()),
            Some("a\u{2028}b\u{2029}c\u{0085}d\u{feff}e")
        );

        // インラインコメント・/- 属性・型注釈付きのユーザー手書き行は置換せず保護して下に追記する
        let commented_path = tmp.path().join("commented.kdl");
        let commented_seed = concat!(
            "profile \"writer\" model=\"old\" // ユーザーメモ\n",
            "profile \"coder\" model=\"old\" /- max-tokens=2048\n",
        );
        std::fs::write(&commented_path, commented_seed).unwrap();
        let reg_c = update_profile_preferred_model(&commented_path, "writer", "qwen3-8b").unwrap();
        let saved_c = std::fs::read_to_string(&commented_path).unwrap();
        assert!(saved_c.starts_with(commented_seed));
        assert_eq!(
            reg_c.get("writer").unwrap().preferred_model.as_deref(),
            Some("qwen3-8b")
        );
        assert!(parse_standalone_model_override_line("(myty)profile writer model=old").is_none());
        assert!(parse_standalone_model_override_line("profile writer model=old // note").is_none());
        assert!(
            parse_standalone_model_override_line("profile writer model=old /- max-tokens=2048")
                .is_none()
        );

        // CRLF ファイルへの 2 回連続更新で既存行の \r\n が保持される
        let crlf_path = tmp.path().join("crlf.kdl");
        let crlf_seed = "// header\r\nprofile coder model=qwen3-4b\r\n";
        std::fs::write(&crlf_path, crlf_seed).unwrap();
        let _ = update_profile_preferred_model(&crlf_path, "coder", "qwen3-8b").unwrap();
        let _ = update_profile_preferred_model(&crlf_path, "coder", "qwen3-14b").unwrap();
        let saved_crlf = std::fs::read_to_string(&crlf_path).unwrap();
        assert_eq!(saved_crlf, "// header\r\nprofile coder model=qwen3-14b\r\n");

        // 複数行 /- 直下に該当行があってもフォールバック追記で正常に保存でき、元行も破壊しない
        let slashdash_path = tmp.path().join("slashdash.kdl");
        let slashdash_seed = "/-\nprofile writer model=old\n";
        std::fs::write(&slashdash_path, slashdash_seed).unwrap();
        let reg_sd = update_profile_preferred_model(&slashdash_path, "writer", "qwen3-8b").unwrap();
        let saved_sd = std::fs::read_to_string(&slashdash_path).unwrap();
        assert!(saved_sd.starts_with(slashdash_seed));
        assert_eq!(
            reg_sd.get("writer").unwrap().preferred_model.as_deref(),
            Some("qwen3-8b")
        );

        // 未定義プロファイル ID と不正モデルヒントは拒否
        assert!(update_profile_preferred_model(&path, "no-such-profile", "qwen3-8b").is_err());
        assert!(update_profile_preferred_model(&path, "writer", "bad model!").is_err());

        // 破損 KDL は上書き中止
        let corrupt = tmp.path().join("corrupt.kdl");
        std::fs::write(&corrupt, b"profile \"oops\" {").unwrap();
        assert!(update_profile_preferred_model(&corrupt, "default", "qwen3-8b").is_err());
        assert_eq!(std::fs::read(&corrupt).unwrap(), b"profile \"oops\" {");

        // symlink 拒否（Unix）
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let target = tmp.path().join("target.kdl");
            std::fs::write(&target, b"").unwrap();
            let sym = tmp.path().join("link.kdl");
            std::os::unix::fs::symlink(&target, &sym).unwrap();
            assert!(update_profile_preferred_model(&sym, "default", "qwen3-8b").is_err());
            assert_eq!(
                LabProfileRegistry::load_from_path(&sym),
                LabProfileRegistry::builtin()
            );
        }
    }
}
