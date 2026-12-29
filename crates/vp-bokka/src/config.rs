//! `bokka.kdl` 設定ファイルの読み書き・既定カタログ・`init` / `pin` / `unpin` 操作。

use std::path::{Path, PathBuf};

use club_kdl::{KdlDeserialize, KdlSerialize};
use serde::{Deserialize, Serialize};

use crate::error::{BokkaError, Result};
use crate::repo_id::{DEFAULT_REVISION, RepoId, validate_revision};
use crate::store::atomic_write_bytes;

/// `vp bokka init` で生成する既定の 4 モデル。
pub const DEFAULT_PINS: &[&str] = &[
    "pfnet/plamo-embedding-1b",
    "pfnet/plamo-3-0.8b-fin-instruct",
    "pfnet/plamo-3-translate-2b",
    "pfnet/Qwen3-1.7B-pfn-qfin",
];

/// `vp bokka check --all` で参照する `pfnet` 主要ローカルモデルカタログ。
pub const PFNET_CATALOG: &[&str] = &[
    "pfnet/plamo-embedding-1b",
    "pfnet/plamo-3-0.8b-fin-instruct",
    "pfnet/plamo-3-translate-2b",
    "pfnet/Qwen3-1.7B-pfn-qfin",
    "pfnet/plamo-2-translate",
];

/// UI のおすすめカタログで案内する日本語圏 PLaMo-3 GGUF / Embedding 候補。
pub const RECOMMENDED_JP_CATALOG: &[&str] = &[
    "Unigohan/Way-sft-plamo-3-8b-chat-GGUF",
    "pfnet/plamo-3-translate-0.8b-GGUF",
    "pfnet/plamo-3-translate-2b-GGUF",
    "mradermacher/plamo-3-0.8b-fin-instruct-GGUF",
    "mradermacher/plamo-3-8b-fin-instruct-GGUF",
    "pfnet/plamo-embedding-1b",
];

/// 既定の Hugging Face ベース URL。
pub const DEFAULT_HF_BASE_URL: &str = "https://huggingface.co";

/// `bokka.kdl` 内の 1 つの `pin` エントリ。
///
/// ```kdl
/// pin "pfnet/plamo-embedding-1b"
/// pin "pfnet/plamo-3-0.8b-fin-instruct" revision="main"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, KdlDeserialize, KdlSerialize)]
#[kdl(name = "pin")]
pub struct PinEntry {
    #[kdl(argument)]
    pub repo_id: String,
    #[kdl(property)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

impl PinEntry {
    #[must_use]
    pub fn new(repo_id: impl Into<String>, revision: Option<String>) -> Self {
        Self {
            repo_id: repo_id.into(),
            revision,
        }
    }

    /// 明示 revision が無ければ既定の `"main"` を返す。
    #[must_use]
    pub fn effective_revision(&self) -> &str {
        self.revision.as_deref().unwrap_or(DEFAULT_REVISION)
    }
}

/// `bokka.kdl` 内の `resident` 設定（常駐ローカル推論で優先する `.gguf` 等）。
///
/// ```kdl
/// resident gguf="/path/to/sarashina2.2-3b-instruct-v0.1-Q4_K_M.gguf"
/// ```
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, KdlDeserialize, KdlSerialize,
)]
#[kdl(name = "resident")]
pub struct ResidentEntry {
    #[kdl(property)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gguf: Option<String>,
}

/// `bokka.kdl` ドキュメント全体。
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, KdlDeserialize, KdlSerialize,
)]
#[kdl(document)]
pub struct BokkaConfig {
    #[kdl(children, name = "pin")]
    pub pins: Vec<PinEntry>,
    /// 歩荷くんに任せる役割の ON / OFF（[`crate::roles`]）。無い役割は既定 ON。
    #[kdl(children, name = "role")]
    #[serde(default)]
    pub roles: Vec<crate::roles::RoleEntry>,
    /// 常駐ローカル推論の設定（未指定時は自動探索）。
    #[kdl(children, name = "resident")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resident: Vec<ResidentEntry>,
}

impl BokkaConfig {
    /// 既定の 4 モデルを pin した初期設定を返す。
    #[must_use]
    pub fn default_preset() -> Self {
        Self {
            pins: DEFAULT_PINS
                .iter()
                .map(|id| PinEntry::new(*id, None))
                .collect(),
            roles: Vec::new(),
            resident: Vec::new(),
        }
    }

    /// `resident gguf="..."` が指定されていれば最後の非空値を返す。
    #[must_use]
    pub fn resident_gguf(&self) -> Option<PathBuf> {
        self.resident
            .iter()
            .rev()
            .find_map(|entry| {
                entry
                    .gguf
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(PathBuf::from)
    }

    /// KDL 文字列を解析し、全エントリの `repo_id` / `revision` を検証する。
    pub fn parse_kdl(content: &str, source_path: &Path) -> Result<Self> {
        if content.trim().is_empty() {
            return Ok(Self::default());
        }
        let raw: Self = club_kdl::from_str(content).map_err(|e| BokkaError::ConfigParse {
            path: source_path.to_path_buf(),
            message: e.to_string(),
        })?;

        let mut deduped: Vec<PinEntry> = Vec::with_capacity(raw.pins.len());
        for entry in raw.pins {
            let repo_id = RepoId::parse(&entry.repo_id)?;
            let revision = match entry.revision {
                Some(rev) => Some(validate_revision(&rev)?),
                None => None,
            };
            let normalized = PinEntry {
                repo_id: repo_id.as_str(),
                revision,
            };
            if let Some(existing) = deduped.iter_mut().find(|p| p.repo_id == normalized.repo_id) {
                existing.revision = normalized.revision;
            } else {
                deduped.push(normalized);
            }
        }
        // 役割は未知の id を捨てて 1 役割 1 行にそろえる（後勝ち）。
        let roles = if raw.roles.is_empty() {
            Vec::new()
        } else {
            crate::roles::RoleStates::from_entries(&raw.roles).to_entries()
        };
        let resident: Vec<ResidentEntry> = raw
            .resident
            .into_iter()
            .filter_map(|entry| {
                entry
                    .gguf
                    .map(|g| g.trim().to_string())
                    .filter(|g| !g.is_empty())
                    .map(|gguf| ResidentEntry { gguf: Some(gguf) })
            })
            .collect();
        Ok(Self {
            pins: deduped,
            roles,
            resident,
        })
    }

    /// 整形済み KDL 文字列へシリアライズする。
    pub fn to_kdl(&self) -> Result<String> {
        club_kdl::to_string_pretty(self).map_err(|e| BokkaError::ConfigParse {
            path: PathBuf::from("bokka.kdl"),
            message: format!("シリアライズ失敗: {e}"),
        })
    }

    /// ファイルから読み込む。ファイルが存在しなければ `Ok(None)`。
    pub fn load(path: &Path) -> Result<Option<Self>> {
        match std::fs::read_to_string(path) {
            Ok(content) => Self::parse_kdl(&content, path).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(BokkaError::Io {
                context: format!("bokka.kdl 読み込み ({})", path.display()),
                source: e,
            }),
        }
    }

    /// ファイルへ atomic write（temp + fsync + rename）で保存する。
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let body = self.to_kdl()?;
        atomic_write_bytes(path, body.as_bytes())
    }
}

/// `bokka.kdl` から読んだ `resident gguf="..."` の状態。
/// 編集中の一時的な構文エラーで稼働中の `llama-server` を落とさないため、未設定と破損を分ける。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResidentGgufSetting {
    Unset,
    Set(PathBuf),
    Invalid,
}

/// `bokka.kdl` から `resident gguf="..."` を読む（未設定・不在は `Unset`、読込/構文エラーは `Invalid`）。
#[must_use]
pub fn load_resident_gguf_state(config_path: &Path) -> ResidentGgufSetting {
    match BokkaConfig::load(config_path) {
        Ok(Some(cfg)) => match cfg.resident_gguf() {
            Some(path) => ResidentGgufSetting::Set(path),
            None => ResidentGgufSetting::Unset,
        },
        Ok(None) => ResidentGgufSetting::Unset,
        Err(_) => ResidentGgufSetting::Invalid,
    }
}

/// `vp bokka init` の実行結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitResult {
    pub path: PathBuf,
    pub created: bool,
    pub overwritten: bool,
    pub already_exists: bool,
    pub pins: Vec<PinEntry>,
}

/// `vp bokka pin` の実行結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinResult {
    pub path: PathBuf,
    pub repo_id: String,
    pub revision: String,
    pub updated: bool,
    pub total_pins: usize,
}

/// `vp bokka unpin` の実行結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpinResult {
    pub path: PathBuf,
    pub repo_id: String,
    pub removed: bool,
    pub total_pins: usize,
}

/// 既定 4 モデルの `bokka.kdl` を生成する。
/// 既に存在し `force == false` の場合は上書きせず `already_exists: true` を返す。
pub fn init_config(path: &Path, force: bool) -> Result<InitResult> {
    let existed = path.exists();
    let existing = if existed {
        BokkaConfig::load(path).ok().flatten()
    } else {
        None
    };
    // 役割だけ書かれたファイル（World Peek のトグルで作られる）は pin が空なので、既定 pin を足してよい。
    let has_pins = existing.as_ref().is_some_and(|c| !c.pins.is_empty());
    if existed && !force && (has_pins || existing.is_none()) {
        let existing = existing.unwrap_or_default();
        return Ok(InitResult {
            path: path.to_path_buf(),
            created: false,
            overwritten: false,
            already_exists: true,
            pins: existing.pins,
        });
    }
    let mut cfg = BokkaConfig::default_preset();
    // 役割と常駐 GGUF 設定は pin の初期化で失わない。
    if let Some(existing) = existing {
        cfg.roles = existing.roles;
        cfg.resident = existing.resident;
    }
    cfg.save_atomic(path)?;
    Ok(InitResult {
        path: path.to_path_buf(),
        created: !existed,
        overwritten: existed && force,
        already_exists: false,
        pins: cfg.pins,
    })
}

/// `repo_id` を `bokka.kdl` に pin する（既存なら revision を更新）。
pub fn pin_model(path: &Path, repo_id_raw: &str, revision_raw: Option<&str>) -> Result<PinResult> {
    let repo_id = RepoId::parse(repo_id_raw)?;
    let revision = match revision_raw {
        Some(rev) => Some(validate_revision(rev)?),
        None => None,
    };

    let mut cfg = BokkaConfig::load(path)?.unwrap_or_default();
    let repo_str = repo_id.as_str();
    let effective_rev = revision.as_deref().unwrap_or(DEFAULT_REVISION).to_string();

    let updated = if let Some(existing) = cfg.pins.iter_mut().find(|p| p.repo_id == repo_str) {
        existing.revision = revision;
        true
    } else {
        cfg.pins.push(PinEntry {
            repo_id: repo_str.clone(),
            revision,
        });
        false
    };

    cfg.save_atomic(path)?;
    Ok(PinResult {
        path: path.to_path_buf(),
        repo_id: repo_str,
        revision: effective_rev,
        updated,
        total_pins: cfg.pins.len(),
    })
}

/// `repo_id` を `bokka.kdl` から解除する。
pub fn unpin_model(path: &Path, repo_id_raw: &str) -> Result<UnpinResult> {
    let repo_id = RepoId::parse(repo_id_raw)?;
    let repo_str = repo_id.as_str();

    let Some(mut cfg) = BokkaConfig::load(path)? else {
        return Ok(UnpinResult {
            path: path.to_path_buf(),
            repo_id: repo_str,
            removed: false,
            total_pins: 0,
        });
    };

    let before = cfg.pins.len();
    cfg.pins.retain(|p| p.repo_id != repo_str);
    let removed = cfg.pins.len() != before;
    if removed {
        cfg.save_atomic(path)?;
    }

    Ok(UnpinResult {
        path: path.to_path_buf(),
        repo_id: repo_str,
        removed,
        total_pins: cfg.pins.len(),
    })
}

/// `bokka.kdl` パス解決（純粋関数、env 読取関数を注入可能）。
pub fn resolve_config_path_with<F>(env_get: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(v) = env_get("VP_BOKKA_CONFIG") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    vp_paths::vp_config_dir().join("bokka.kdl")
}

/// 山小屋ストレージ（`~/.cache/vpcode/models`）パス解決（純粋関数）。
pub fn resolve_models_dir_with<F>(env_get: F, home_dir: Option<PathBuf>) -> Result<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(v) = env_get("VP_BOKKA_MODELS_DIR") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let home = home_dir.ok_or(BokkaError::HomeDirUnavailable)?;
    Ok(home.join(".cache").join("vpcode").join("models"))
}

/// HF ベース URL 解決（純粋関数）。末尾の `/` は削る。
pub fn resolve_hf_base_url_with<F>(env_get: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(v) = env_get("VP_BOKKA_HF_BASE_URL") {
        let trimmed = v.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_HF_BASE_URL.to_string()
}

/// HF 認証トークン解決（`HF_TOKEN` 優先、無ければ `HUGGING_FACE_HUB_TOKEN`）。
pub fn resolve_hf_token_with<F>(env_get: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    for key in ["HF_TOKEN", "HUGGING_FACE_HUB_TOKEN"] {
        if let Some(v) = env_get(key) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kdl_round_trip_with_and_without_revision() {
        let kdl = r#"
// 歩荷くん pin リスト
pin "pfnet/plamo-embedding-1b"
pin "pfnet/plamo-3-0.8b-fin-instruct" revision="main"
pin "pfnet/plamo-3-translate-2b" revision="v1.0"
pin "pfnet/Qwen3-1.7B-pfn-qfin"
"#;
        let cfg = BokkaConfig::parse_kdl(kdl, Path::new("bokka.kdl")).unwrap();
        assert_eq!(cfg.pins.len(), 4);
        assert_eq!(cfg.pins[0].repo_id, "pfnet/plamo-embedding-1b");
        assert_eq!(cfg.pins[0].revision, None);
        assert_eq!(cfg.pins[0].effective_revision(), "main");
        assert_eq!(cfg.pins[1].revision.as_deref(), Some("main"));
        assert_eq!(cfg.pins[2].revision.as_deref(), Some("v1.0"));

        let serialized = cfg.to_kdl().unwrap();
        let reparsed = BokkaConfig::parse_kdl(&serialized, Path::new("bokka.kdl")).unwrap();
        assert_eq!(reparsed, cfg);
    }

    #[test]
    fn kdl_parse_rejects_traversal_repo_id_and_bad_revision() {
        assert!(BokkaConfig::parse_kdl(r#"pin "../etc/passwd""#, Path::new("bokka.kdl")).is_err());
        assert!(
            BokkaConfig::parse_kdl(
                r#"pin "pfnet/plamo-embedding-1b" revision="../secret""#,
                Path::new("bokka.kdl"),
            )
            .is_err()
        );
    }

    #[test]
    fn init_does_not_overwrite_without_force_and_overwrites_with_force() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("bokka.kdl");

        let first = init_config(&cfg_path, false).unwrap();
        assert!(first.created);
        assert!(!first.overwritten);
        assert!(!first.already_exists);
        assert_eq!(first.pins.len(), 4);

        // カスタム pin に書き換える
        pin_model(&cfg_path, "org/custom-model", Some("v2")).unwrap();

        // force なし init は上書きしない
        let second = init_config(&cfg_path, false).unwrap();
        assert!(!second.created);
        assert!(!second.overwritten);
        assert!(second.already_exists);
        assert_eq!(second.pins.len(), 5);

        // force あり init は既定 4 モデルで上書きする
        let third = init_config(&cfg_path, true).unwrap();
        assert!(!third.created);
        assert!(third.overwritten);
        assert!(!third.already_exists);
        assert_eq!(third.pins.len(), 4);
    }

    #[test]
    fn pin_and_unpin_workflow() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("nested").join("bokka.kdl");

        let p1 = pin_model(&cfg_path, "pfnet/plamo-embedding-1b", None).unwrap();
        assert!(!p1.updated);
        assert_eq!(p1.total_pins, 1);

        let p2 = pin_model(&cfg_path, "pfnet/plamo-embedding-1b", Some("v1")).unwrap();
        assert!(p2.updated);
        assert_eq!(p2.revision, "v1");
        assert_eq!(p2.total_pins, 1);

        let u1 = unpin_model(&cfg_path, "pfnet/plamo-embedding-1b").unwrap();
        assert!(u1.removed);
        assert_eq!(u1.total_pins, 0);

        let u2 = unpin_model(&cfg_path, "pfnet/plamo-embedding-1b").unwrap();
        assert!(!u2.removed);
    }

    #[test]
    fn env_resolution_precedence() {
        let cfg = resolve_config_path_with(|k| {
            (k == "VP_BOKKA_CONFIG").then(|| "/tmp/custom-bokka.kdl".into())
        });
        assert_eq!(cfg, PathBuf::from("/tmp/custom-bokka.kdl"));

        let default_cfg = resolve_config_path_with(|_| None);
        assert!(default_cfg.ends_with("bokka.kdl"));

        let models = resolve_models_dir_with(
            |k| (k == "VP_BOKKA_MODELS_DIR").then(|| "/tmp/hut".into()),
            Some(PathBuf::from("/home/u")),
        )
        .unwrap();
        assert_eq!(models, PathBuf::from("/tmp/hut"));

        let default_models =
            resolve_models_dir_with(|_| None, Some(PathBuf::from("/home/u"))).unwrap();
        assert_eq!(
            default_models,
            PathBuf::from("/home/u")
                .join(".cache")
                .join("vpcode")
                .join("models")
        );

        assert!(resolve_models_dir_with(|_| None, None).is_err());

        let token1 = resolve_hf_token_with(|k| match k {
            "HF_TOKEN" => Some("tok-primary".into()),
            "HUGGING_FACE_HUB_TOKEN" => Some("tok-fallback".into()),
            _ => None,
        });
        assert_eq!(token1.as_deref(), Some("tok-primary"));

        let token2 = resolve_hf_token_with(|k| match k {
            "HUGGING_FACE_HUB_TOKEN" => Some("tok-fallback".into()),
            _ => None,
        });
        assert_eq!(token2.as_deref(), Some("tok-fallback"));

        let base = resolve_hf_base_url_with(|k| {
            (k == "VP_BOKKA_HF_BASE_URL").then(|| "http://127.0.0.1:9999/".into())
        });
        assert_eq!(base, "http://127.0.0.1:9999");
    }

    #[test]
    fn resident_gguf_roundtrips_and_loads_safely() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bokka.kdl");
        assert_eq!(load_resident_gguf_state(&path), ResidentGgufSetting::Unset);

        let kdl = "pin \"pfnet/plamo-embedding-1b\"\nresident gguf=\"/models/sarashina.gguf\"\n";
        let cfg = BokkaConfig::parse_kdl(kdl, &path).unwrap();
        assert_eq!(
            cfg.resident_gguf(),
            Some(PathBuf::from("/models/sarashina.gguf"))
        );
        cfg.save_atomic(&path).unwrap();
        assert_eq!(
            load_resident_gguf_state(&path),
            ResidentGgufSetting::Set(PathBuf::from("/models/sarashina.gguf"))
        );

        // init_config（通常・--force）でも resident 設定を保つ。
        std::fs::write(&path, "resident gguf=\"/models/sarashina.gguf\"\n").unwrap();
        init_config(&path, false).unwrap();
        assert_eq!(
            load_resident_gguf_state(&path),
            ResidentGgufSetting::Set(PathBuf::from("/models/sarashina.gguf"))
        );
        init_config(&path, true).unwrap();
        assert_eq!(
            load_resident_gguf_state(&path),
            ResidentGgufSetting::Set(PathBuf::from("/models/sarashina.gguf"))
        );

        // 破損ファイルは Invalid として返し、未設定（削除）と区別する。
        std::fs::write(&path, "resident {{{ broken").unwrap();
        assert_eq!(
            load_resident_gguf_state(&path),
            ResidentGgufSetting::Invalid
        );
    }
}
