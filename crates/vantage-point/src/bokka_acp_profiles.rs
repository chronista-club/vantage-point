//! `vp bokka acp` の Profile（役割・キャラ）レジストリ & ユーザー定義 KDL ローダー。
//!
//! - 組み込み既定 4 種（`default` / `writer` / `coder` / `namer`）を順序固定で提供する。
//! - ユーザー定義 `<vp_config_dir>/bokka-profiles.kdl`（KDL v2）を読み込み、
//!   同じ `id` は上書き、新規 `id` は末尾に追加する。
//! - セキュリティ・安全防御:
//!   - 親ディレクトリ・ファイルの symlink 拒否（`symlink_metadata` + Unix `O_NOFOLLOW`）
//!   - ファイルサイズ上限（256 KiB）・`system_prompt` 上限（16 KiB）
//!   - ID 厳格バリデーション（`[a-z0-9][a-z0-9_-]{0,63}`）
//!   - `max-tokens` 範囲クランプ（`64..=8192`）
//!   - 破損 KDL / 不正ノード / 読込失敗時はパニックせず `tracing::warn!` の上で安全にフォールバック

use std::io::Read;
use std::path::{Path, PathBuf};

use club_kdl::{Document, Node};

pub const PROFILES_FILE_NAME: &str = "bokka-profiles.kdl";
pub const DEFAULT_PROFILE_ID: &str = "default";
pub const MAX_PROFILE_ID_LEN: usize = 64;
pub const MAX_LABEL_CHARS: usize = 64;
pub const MAX_DESCRIPTION_CHARS: usize = 256;
pub const MAX_MODEL_HINT_LEN: usize = 256;
pub const MAX_SYSTEM_PROMPT_BYTES: usize = 16 * 1024;
pub const MAX_PROFILES_FILE_BYTES: u64 = 256 * 1024;
pub const MIN_PROFILE_MAX_TOKENS: u32 = 64;
pub const MAX_PROFILE_MAX_TOKENS: u32 = 8192;

pub const DEFAULT_SYSTEM_PROMPT: &str = "あなたは歩荷くん（Vantage Point に常駐するローカルアシスタント）です。\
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

/// Bokka ACP の 1 つのプロファイル（役割・キャラ設定）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BokkaProfile {
    pub id: String,
    pub label: String,
    pub description: String,
    pub system_prompt: String,
    pub preferred_model: Option<String>,
    pub max_tokens: Option<u32>,
}

impl BokkaProfile {
    /// `max_tokens` の実効値（未指定なら `default`、指定済みなら `64..=8192` にクランプ）。
    #[must_use]
    pub fn effective_max_tokens(&self, default: u32) -> u32 {
        self.max_tokens.map_or(default, clamp_max_tokens)
    }

    /// `preferred_model` が利用可能モデル一覧にマッチするなら、そのモデル ID を返す。
    ///
    /// 完全一致 → ASCII 大文字小文字無視の完全一致 → ASCII 大文字小文字無視の部分一致の順で選ぶ。
    #[must_use]
    pub fn resolve_preferred_model(&self, available_models: &[String]) -> Option<String> {
        let hint = self.preferred_model.as_deref()?;
        if let Some(exact) = available_models.iter().find(|m| m.as_str() == hint) {
            return Some(exact.clone());
        }
        let hint_lower = hint.to_ascii_lowercase();
        if let Some(ci_exact) = available_models
            .iter()
            .find(|m| m.to_ascii_lowercase() == hint_lower)
        {
            return Some(ci_exact.clone());
        }
        available_models
            .iter()
            .find(|m| m.to_ascii_lowercase().contains(&hint_lower))
            .cloned()
    }
}

/// プロファイル ID の厳格バリデーション（`[a-z0-9][a-z0-9_-]{0,63}`）。
#[must_use]
pub fn is_valid_profile_id(id: &str) -> bool {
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

/// 推奨モデル指定の形式検証（`BokkaSettings::model` と同じ安全文字集合）。
#[must_use]
pub fn is_valid_model_hint(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= MAX_MODEL_HINT_LEN
        && model.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@' | '+')
        })
}

/// `max_tokens` を `64..=8192` の範囲にクランプする。
#[must_use]
pub fn clamp_max_tokens(value: u32) -> u32 {
    value.clamp(MIN_PROFILE_MAX_TOKENS, MAX_PROFILE_MAX_TOKENS)
}

/// `<vp_config_dir>/bokka-profiles.kdl` の既定パス。
#[must_use]
pub fn default_profiles_path() -> PathBuf {
    vp_paths::vp_config_dir().join(PROFILES_FILE_NAME)
}

/// 組み込み既定プロファイル 4 種（順序固定）。
#[must_use]
pub fn builtin_profiles() -> Vec<BokkaProfile> {
    vec![
        BokkaProfile {
            id: DEFAULT_PROFILE_ID.to_string(),
            label: "歩荷くん".to_string(),
            description: "Vantage Point 常駐のローカル相棒。簡潔・丁寧な日本語で雑談・思考整理・作業メモを支援。".to_string(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            preferred_model: None,
            max_tokens: None,
        },
        BokkaProfile {
            id: "writer".to_string(),
            label: "整文ボッカ".to_string(),
            description: "文章の要約・言い換え・PR/ドキュメント下書き・日本語推敲に特化。".to_string(),
            system_prompt: WRITER_SYSTEM_PROMPT.to_string(),
            preferred_model: None,
            max_tokens: None,
        },
        BokkaProfile {
            id: "coder".to_string(),
            label: "コードボッカ".to_string(),
            description: "コードリーディング・設計相談・短いスニペット解説に特化。".to_string(),
            system_prompt: CODER_SYSTEM_PROMPT.to_string(),
            preferred_model: None,
            max_tokens: None,
        },
        BokkaProfile {
            id: "namer".to_string(),
            label: "命名ボッカ".to_string(),
            description: "セッションタイトル・ブランチ名・変数名・短いラベル案出しに特化。".to_string(),
            system_prompt: NAMER_SYSTEM_PROMPT.to_string(),
            preferred_model: None,
            max_tokens: None,
        },
    ]
}

/// 組み込み + ユーザー定義プロファイルのレジストリ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BokkaProfileRegistry {
    profiles: Vec<BokkaProfile>,
}

impl Default for BokkaProfileRegistry {
    fn default() -> Self {
        Self::builtin()
    }
}

impl BokkaProfileRegistry {
    /// 組み込み既定 4 種のみのレジストリ。
    #[must_use]
    pub fn builtin() -> Self {
        Self {
            profiles: builtin_profiles(),
        }
    }

    /// 既定パス（`<vp_config_dir>/bokka-profiles.kdl`）から読み込む。
    #[must_use]
    pub fn load_default() -> Self {
        Self::load_from_path(&default_profiles_path())
    }

    /// 指定パスから KDL を安全に読み込む。
    ///
    /// - ファイル不在なら静かに組み込み既定を返す。
    /// - 親ディレクトリ/ファイルの symlink・非通常ファイル・サイズ超過・UTF-8/KDL 破損時は
    ///   `tracing::warn!` の上で組み込み既定へ安全フォールバックする。
    #[must_use]
    pub fn load_from_path(path: &Path) -> Self {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Ok(meta) = std::fs::symlink_metadata(parent)
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            tracing::warn!(
                path = %path.display(),
                "bokka-profiles.kdl の親ディレクトリが symlink または非ディレクトリのため組み込み既定を使います"
            );
            return Self::builtin();
        }

        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::builtin(),
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "bokka-profiles.kdl の metadata 取得失敗のため組み込み既定を使います"
                );
                return Self::builtin();
            }
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            tracing::warn!(
                path = %path.display(),
                "bokka-profiles.kdl が symlink または非通常ファイルのため組み込み既定を使います"
            );
            return Self::builtin();
        }
        if meta.len() > MAX_PROFILES_FILE_BYTES {
            tracing::warn!(
                path = %path.display(),
                size = meta.len(),
                limit = MAX_PROFILES_FILE_BYTES,
                "bokka-profiles.kdl がサイズ上限を超えているため組み込み既定を使います"
            );
            return Self::builtin();
        }

        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = match opts.open(path) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "bokka-profiles.kdl のオープン失敗のため組み込み既定を使います"
                );
                return Self::builtin();
            }
        };
        match file.metadata() {
            Ok(opened_meta)
                if opened_meta.is_file() && opened_meta.len() <= MAX_PROFILES_FILE_BYTES => {}
            Ok(opened_meta) => {
                tracing::warn!(
                    path = %path.display(),
                    size = opened_meta.len(),
                    "bokka-profiles.kdl がオープン後に通常ファイル以外またはサイズ上限超過のため組み込み既定を使います"
                );
                return Self::builtin();
            }
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "bokka-profiles.kdl のオープン後 metadata 取得失敗のため組み込み既定を使います"
                );
                return Self::builtin();
            }
        }
        let mut bytes = Vec::new();
        if let Err(e) = file
            .take(MAX_PROFILES_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
        {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "bokka-profiles.kdl の読み込み失敗のため組み込み既定を使います"
            );
            return Self::builtin();
        }
        if bytes.len() as u64 > MAX_PROFILES_FILE_BYTES {
            tracing::warn!(
                path = %path.display(),
                limit = MAX_PROFILES_FILE_BYTES,
                "bokka-profiles.kdl が読み込み中にサイズ上限を超えたため組み込み既定を使います"
            );
            return Self::builtin();
        }
        let content = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "bokka-profiles.kdl が有効な UTF-8 ではないため組み込み既定を使います"
                );
                return Self::builtin();
            }
        };
        match Self::from_kdl(&content) {
            Ok(registry) => registry,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "bokka-profiles.kdl のパース失敗のため組み込み既定を使います"
                );
                Self::builtin()
            }
        }
    }

    /// KDL 文字列から組み込み + ユーザー定義レジストリを構築する。
    ///
    /// - KDL 文法エラーは `Err` を返す（呼出元で組み込み既定へフォールバック）。
    /// - 個別の `profile` ノードが不正（不正 ID / 空または過大 `system` / 不正な型）な場合は
    ///   そのノードだけ `tracing::warn!` してスキップし、他の有効なノードは活かす。
    pub fn from_kdl(content: &str) -> Result<Self, String> {
        if content.trim().is_empty() {
            return Ok(Self::builtin());
        }
        let doc =
            Document::parse(content).map_err(|e| format!("bokka-profiles.kdl パース失敗: {e}"))?;
        let mut profiles = builtin_profiles();
        for node in doc.nodes() {
            if node.name() != "profile" {
                tracing::warn!(
                    node = %node.name(),
                    "bokka-profiles.kdl の未知ノードをスキップします"
                );
                continue;
            }
            let Some(id) = node.arg(0).and_then(|v| v.as_string()) else {
                tracing::warn!(
                    "bokka-profiles.kdl: id 引数が無いまたは文字列ではない profile ノードをスキップします"
                );
                continue;
            };
            if !is_valid_profile_id(id) {
                tracing::warn!(
                    id = %id,
                    "bokka-profiles.kdl: 不正な profile id のためスキップします"
                );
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
    pub fn profiles(&self) -> &[BokkaProfile] {
        &self.profiles
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&BokkaProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    /// `default` プロファイル（組み込みで常に存在する）。
    #[must_use]
    pub fn default_profile(&self) -> &BokkaProfile {
        self.get(DEFAULT_PROFILE_ID)
            .unwrap_or_else(|| &self.profiles[0])
    }

    /// 指定 ID のプロファイルを返す。`None` または未登録なら `default` へフォールバック。
    #[must_use]
    pub fn resolve(&self, id: Option<&str>) -> &BokkaProfile {
        id.and_then(|name| self.get(name))
            .unwrap_or_else(|| self.default_profile())
    }
}

fn normalize_single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize, field: &str, id: &str) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        tracing::warn!(
            id = %id,
            field = %field,
            max_chars = max_chars,
            "bokka-profiles.kdl: 文字列が長すぎるため切り詰めます"
        );
    }
    head
}

fn parse_profile_node(
    node: &Node<'_>,
    id: &str,
    existing: Option<&BokkaProfile>,
) -> Option<BokkaProfile> {
    let system_prompt = if let Some(child) = node.child("system") {
        if node.prop("system").is_some() {
            tracing::warn!(
                id = %id,
                "bokka-profiles.kdl: system 子ノードと属性の両方があるため子ノードを優先します"
            );
        }
        let Some(text) = child.arg(0).and_then(|v| v.as_string()) else {
            tracing::warn!(
                id = %id,
                "bokka-profiles.kdl: system 子ノードに文字列引数が無いためスキップします"
            );
            return None;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            tracing::warn!(
                id = %id,
                "bokka-profiles.kdl: system プロンプトが空のためスキップします"
            );
            return None;
        }
        if trimmed.len() > MAX_SYSTEM_PROMPT_BYTES {
            tracing::warn!(
                id = %id,
                bytes = trimmed.len(),
                limit = MAX_SYSTEM_PROMPT_BYTES,
                "bokka-profiles.kdl: system プロンプトが上限サイズ（16 KiB）を超えているためスキップします"
            );
            return None;
        }
        trimmed.to_string()
    } else if let Some(prop) = node.prop("system") {
        let Some(text) = prop.as_string() else {
            tracing::warn!(
                id = %id,
                "bokka-profiles.kdl: system 属性が文字列ではないためスキップします"
            );
            return None;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            tracing::warn!(
                id = %id,
                "bokka-profiles.kdl: system プロンプトが空のためスキップします"
            );
            return None;
        }
        if trimmed.len() > MAX_SYSTEM_PROMPT_BYTES {
            tracing::warn!(
                id = %id,
                bytes = trimmed.len(),
                limit = MAX_SYSTEM_PROMPT_BYTES,
                "bokka-profiles.kdl: system プロンプトが上限サイズ（16 KiB）を超えているためスキップします"
            );
            return None;
        }
        trimmed.to_string()
    } else if let Some(prev) = existing {
        // 組み込み/先行定義への部分上書きで system 未指定なら既存値を継承する
        prev.system_prompt.clone()
    } else {
        tracing::warn!(
            id = %id,
            "bokka-profiles.kdl: system プロンプトが未指定のためスキップします"
        );
        return None;
    };

    let label = match node.prop("label") {
        Some(v) => {
            let Some(raw) = v.as_string() else {
                tracing::warn!(
                    id = %id,
                    "bokka-profiles.kdl: label 属性が文字列ではないためスキップします"
                );
                return None;
            };
            let normalized = normalize_single_line(raw);
            if normalized.is_empty() {
                existing.map_or_else(|| id.to_string(), |p| p.label.clone())
            } else {
                truncate_chars(&normalized, MAX_LABEL_CHARS, "label", id)
            }
        }
        None => existing.map_or_else(|| id.to_string(), |p| p.label.clone()),
    };

    let description = match node.prop("description") {
        Some(v) => {
            let Some(raw) = v.as_string() else {
                tracing::warn!(
                    id = %id,
                    "bokka-profiles.kdl: description 属性が文字列ではないためスキップします"
                );
                return None;
            };
            let normalized = normalize_single_line(raw);
            truncate_chars(&normalized, MAX_DESCRIPTION_CHARS, "description", id)
        }
        None => existing.map_or_else(String::new, |p| p.description.clone()),
    };

    let preferred_model = match node.prop("model") {
        Some(v) if v.is_null() => None,
        Some(v) => {
            let Some(raw) = v.as_string() else {
                tracing::warn!(
                    id = %id,
                    "bokka-profiles.kdl: model 属性が文字列ではないためスキップします"
                );
                return None;
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if is_valid_model_hint(trimmed) {
                Some(trimmed.to_string())
            } else {
                tracing::warn!(
                    id = %id,
                    model = %trimmed,
                    "bokka-profiles.kdl: model 属性の値が不正なためスキップします"
                );
                return None;
            }
        }
        None => existing.and_then(|p| p.preferred_model.clone()),
    };

    let max_tokens = match node.prop("max-tokens") {
        Some(v) if v.is_null() => None,
        Some(v) => {
            let Some(raw) = v.as_integer() else {
                tracing::warn!(
                    id = %id,
                    "bokka-profiles.kdl: max-tokens 属性が整数ではないためスキップします"
                );
                return None;
            };
            let clamped = raw.clamp(
                i128::from(MIN_PROFILE_MAX_TOKENS),
                i128::from(MAX_PROFILE_MAX_TOKENS),
            ) as u32;
            if i128::from(clamped) != raw {
                tracing::warn!(
                    id = %id,
                    raw = raw,
                    clamped = clamped,
                    "bokka-profiles.kdl: max-tokens を許容範囲（64..=8192）にクランプしました"
                );
            }
            Some(clamped)
        }
        None => existing.and_then(|p| p.max_tokens),
    };

    Some(BokkaProfile {
        id: id.to_string(),
        label,
        description,
        system_prompt,
        preferred_model,
        max_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_profiles_have_fixed_order_and_valid_ids() {
        let reg = BokkaProfileRegistry::builtin();
        let ids: Vec<&str> = reg.profiles().iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["default", "writer", "coder", "namer"]);
        for p in reg.profiles() {
            assert!(is_valid_profile_id(&p.id), "invalid builtin id {}", p.id);
            assert!(!p.label.trim().is_empty());
            assert!(!p.system_prompt.trim().is_empty());
        }
        assert_eq!(reg.resolve(None).id, "default");
        assert_eq!(reg.resolve(Some("missing")).id, "default");
        assert_eq!(reg.resolve(Some("namer")).label, "命名ボッカ");
    }

    #[test]
    fn profile_id_validation_matches_spec() {
        for ok in [
            "default",
            "a",
            "my-helper",
            "my_helper_2",
            "0abc",
            &"a".repeat(64),
        ] {
            assert!(is_valid_profile_id(ok), "should accept {ok:?}");
        }
        for bad in [
            "",
            "-leading-dash",
            "_leading_under",
            "Upper",
            "has space",
            "a/b",
            "../x",
            "日本語",
            &"a".repeat(65),
        ] {
            assert!(!is_valid_profile_id(bad), "should reject {bad:?}");
        }
    }

    #[test]
    fn from_kdl_supports_override_append_child_and_property_syntax_and_clamps_tokens() {
        let kdl = r#"
profile "writer" label="推敲ボッカ" description="カスタム整文" model="plamo-3" max-tokens=99999 {
    system """
    カスタムの整文プロンプトです。
    """
}
profile "my-helper" label="企画ボッカ" description="アイデア整理" system="あなたは企画の壁打ち相手です。" max-tokens=10
"#;
        let reg = BokkaProfileRegistry::from_kdl(kdl).unwrap();
        let ids: Vec<&str> = reg.profiles().iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["default", "writer", "coder", "namer", "my-helper"]
        );

        let writer = reg.get("writer").unwrap();
        assert_eq!(writer.label, "推敲ボッカ");
        assert_eq!(writer.description, "カスタム整文");
        assert_eq!(writer.preferred_model.as_deref(), Some("plamo-3"));
        assert_eq!(writer.max_tokens, Some(MAX_PROFILE_MAX_TOKENS));
        assert_eq!(writer.system_prompt, "カスタムの整文プロンプトです。");

        let helper = reg.get("my-helper").unwrap();
        assert_eq!(helper.label, "企画ボッカ");
        assert_eq!(helper.description, "アイデア整理");
        assert_eq!(helper.preferred_model, None);
        assert_eq!(helper.max_tokens, Some(MIN_PROFILE_MAX_TOKENS));
        assert_eq!(helper.system_prompt, "あなたは企画の壁打ち相手です。");
    }

    #[test]
    fn from_kdl_skips_invalid_nodes_and_keeps_valid_siblings() {
        let huge_prompt = "あ".repeat(MAX_SYSTEM_PROMPT_BYTES); // > 16 KiB
        let kdl = format!(
            r#"
unknown-node "ignored"
profile "BadID" system="ok"
profile "empty-sys" system="   "
profile "no-sys" label="無し"
profile "bad-tokens" max-tokens="lots" system="ok"
profile "bad-model" model="bad model!" system="ok"
profile "too-big" system="{huge_prompt}"
profile "valid-one" label="有効" system="有効なプロンプト"
"#
        );
        let reg = BokkaProfileRegistry::from_kdl(&kdl).unwrap();
        let ids: Vec<&str> = reg.profiles().iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["default", "writer", "coder", "namer", "valid-one"]
        );
        assert_eq!(reg.get("valid-one").unwrap().label, "有効");
    }

    #[test]
    fn from_kdl_rejects_broken_syntax() {
        assert!(BokkaProfileRegistry::from_kdl("profile \"oops\" {").is_err());
    }

    #[test]
    fn from_kdl_partial_override_inherits_unspecified_fields_and_allows_null_reset() {
        let kdl = r#"
profile "coder" model="qwen3-8b" max-tokens=2048
profile "coder" label="コード\n専任" description="一行目\n二行目"
profile "writer" system=""
profile "new-no-sys" label="新規"
"#;
        let reg = BokkaProfileRegistry::from_kdl(kdl).unwrap();
        let builtin_coder = builtin_profiles()
            .into_iter()
            .find(|p| p.id == "coder")
            .unwrap();
        let coder = reg.get("coder").unwrap();
        assert_eq!(coder.system_prompt, builtin_coder.system_prompt);
        assert_eq!(coder.preferred_model.as_deref(), Some("qwen3-8b"));
        assert_eq!(coder.max_tokens, Some(2048));
        assert_eq!(coder.label, "コード 専任");
        assert_eq!(coder.description, "一行目 二行目");

        // 明示的な空 system="" は上書きでもスキップされ既存値を保つ
        let builtin_writer = builtin_profiles()
            .into_iter()
            .find(|p| p.id == "writer")
            .unwrap();
        assert_eq!(
            reg.get("writer").unwrap().system_prompt,
            builtin_writer.system_prompt
        );
        // 新規 ID の system 未指定は引き続きスキップ
        assert!(reg.get("new-no-sys").is_none());

        // #null で明示的にリセットできる
        let reset_kdl = r#"
profile "coder" model="qwen3-8b" max-tokens=2048
profile "coder" model=#null max-tokens=#null
"#;
        let reg_reset = BokkaProfileRegistry::from_kdl(reset_kdl).unwrap();
        let coder_reset = reg_reset.get("coder").unwrap();
        assert_eq!(coder_reset.preferred_model, None);
        assert_eq!(coder_reset.max_tokens, None);
        assert_eq!(coder_reset.system_prompt, builtin_coder.system_prompt);
    }

    #[test]
    fn preferred_model_matches_exact_ci_and_substring() {
        let models = vec![
            "pfnet/plamo-3-0.8b-fin-instruct".to_string(),
            "qwen3-8b".to_string(),
        ];
        let mut p = builtin_profiles().into_iter().next().unwrap();
        p.preferred_model = Some("qwen3-8b".to_string());
        assert_eq!(
            p.resolve_preferred_model(&models).as_deref(),
            Some("qwen3-8b")
        );

        p.preferred_model = Some("QWEN3-8B".to_string());
        assert_eq!(
            p.resolve_preferred_model(&models).as_deref(),
            Some("qwen3-8b")
        );

        p.preferred_model = Some("plamo-3".to_string());
        assert_eq!(
            p.resolve_preferred_model(&models).as_deref(),
            Some("pfnet/plamo-3-0.8b-fin-instruct")
        );

        p.preferred_model = Some("nonexistent".to_string());
        assert_eq!(p.resolve_preferred_model(&models), None);
    }

    #[test]
    fn load_from_path_falls_back_safely_for_missing_corrupt_oversized_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let builtin = BokkaProfileRegistry::builtin();

        // 不在
        assert_eq!(
            BokkaProfileRegistry::load_from_path(&tmp.path().join("missing.kdl")),
            builtin
        );

        // 破損 KDL
        let corrupt = tmp.path().join("corrupt.kdl");
        std::fs::write(&corrupt, b"profile \"x\" {").unwrap();
        assert_eq!(BokkaProfileRegistry::load_from_path(&corrupt), builtin);

        // 無効 UTF-8
        let bad_utf8 = tmp.path().join("bad-utf8.kdl");
        std::fs::write(&bad_utf8, [0xff, 0xfe, 0xfd]).unwrap();
        assert_eq!(BokkaProfileRegistry::load_from_path(&bad_utf8), builtin);

        // サイズ上限超過
        let oversized = tmp.path().join("big.kdl");
        std::fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_PROFILES_FILE_BYTES + 1)
            .unwrap();
        assert_eq!(BokkaProfileRegistry::load_from_path(&oversized), builtin);

        // 正常読み込み
        let good = tmp.path().join("bokka-profiles.kdl");
        std::fs::write(
            &good,
            r#"profile "ideas" label="企画" system="企画の相棒です。""#,
        )
        .unwrap();
        let loaded = BokkaProfileRegistry::load_from_path(&good);
        assert!(loaded.get("ideas").is_some());

        #[cfg(unix)]
        {
            // ファイル symlink 拒否
            let sym_file = tmp.path().join("sym.kdl");
            std::os::unix::fs::symlink(&good, &sym_file).unwrap();
            assert_eq!(BokkaProfileRegistry::load_from_path(&sym_file), builtin);

            // 親ディレクトリ symlink 拒否
            let real_dir = tmp.path().join("real-cfg");
            std::fs::create_dir_all(&real_dir).unwrap();
            std::fs::write(
                real_dir.join("bokka-profiles.kdl"),
                r#"profile "ideas" system="from symlink dir""#,
            )
            .unwrap();
            let sym_dir = tmp.path().join("sym-cfg");
            std::os::unix::fs::symlink(&real_dir, &sym_dir).unwrap();
            assert_eq!(
                BokkaProfileRegistry::load_from_path(&sym_dir.join("bokka-profiles.kdl")),
                builtin
            );
        }
    }
}
