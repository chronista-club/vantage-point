//! # `vp-bokka` — 歩荷くん
//!
//! ローカル SLM / Embedding（PLaMo-3 世代・`pfnet/plamo-embedding-1b`・`pfnet/Qwen3-1.7B-pfn-qfin` 等）を
//! Hugging Face から山小屋（`~/.cache/vpcode/models/`）へ直置き荷揚げ・台帳管理する軽量 sub-crate。
//!
//! `vpcode` 側の「`~/.cache/vpcode/models/` を mmap で読むだけ・ダウンロード機構を持たない」境界を守り、
//! ネットワーク取得・Range レジューム・SHA-256 検証・台帳（`.bokka.json`）管理を VP 側へ隔離する。

pub mod chat;
pub mod companions;
pub mod config;
pub mod error;
pub mod frontier;
pub mod hf;
pub mod overview;
pub mod repo_id;
pub mod resident;
pub mod roles;
pub mod schedule;
pub mod scheduler;
pub mod store;

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use chrono::Utc;
use serde::{Deserialize, Serialize};

pub use config::{
    BokkaConfig, DEFAULT_HF_BASE_URL, DEFAULT_PINS, InitResult, PFNET_CATALOG, PinEntry, PinResult,
    RECOMMENDED_JP_CATALOG, UnpinResult,
};
pub use error::{BokkaError, Result};
pub use hf::{DownloadedFile, HfClient, RemoteFileSpec, RemoteModelMeta};
pub use repo_id::{DEFAULT_REVISION, RepoId, format_bytes, validate_revision};
pub use roles::{
    BokkaRole, RoleEntry, RoleStates, SessionNamingBrain, load_role_states, set_role_enabled,
    set_session_naming_brain,
};
pub use store::{
    LEDGER_FILE_NAME, LEDGER_SCHEMA_VERSION, LedgerFile, LocalModelEntry, ModelLedger, RmResult,
};

/// 実行環境の解決結果（設定パス・山小屋パス・HF 接続先・トークン）。
#[derive(Debug, Clone)]
pub struct BokkaEnv {
    pub config_path: PathBuf,
    pub models_dir: PathBuf,
    pub hf_base_url: String,
    pub hf_token: Option<String>,
}

impl BokkaEnv {
    /// 環境変数と XDG / ホームディレクトリから実行環境を解決する。
    ///
    /// - `VP_BOKKA_CONFIG` → 未指定時は `vp_paths::vp_config_dir().join("bokka.kdl")`
    /// - `VP_BOKKA_MODELS_DIR` → 未指定時は `<home>/.cache/vpcode/models`
    /// - `VP_BOKKA_HF_BASE_URL` → 未指定時は `https://huggingface.co`
    /// - `HF_TOKEN` → 未指定時は `HUGGING_FACE_HUB_TOKEN`
    pub fn from_env() -> Result<Self> {
        let env_get = |k: &str| std::env::var(k).ok();
        let config_path = config::resolve_config_path_with(env_get);
        let models_dir = config::resolve_models_dir_with(env_get, dirs::home_dir())?;
        let hf_base_url = config::resolve_hf_base_url_with(env_get);
        let hf_token = config::resolve_hf_token_with(env_get);
        Ok(Self {
            config_path,
            models_dir,
            hf_base_url,
            hf_token,
        })
    }

    #[must_use]
    pub fn new(
        config_path: PathBuf,
        models_dir: PathBuf,
        hf_base_url: impl Into<String>,
        hf_token: Option<String>,
    ) -> Self {
        Self {
            config_path,
            models_dir,
            hf_base_url: hf_base_url.into().trim().trim_end_matches('/').to_string(),
            hf_token,
        }
    }
}

/// `vp bokka check` のモデル状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    UpToDate,
    UpdateAvailable,
    NotInstalled,
    GatedLocked,
    Error,
}

impl CheckStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UpToDate => "up_to_date",
            Self::UpdateAvailable => "update_available",
            Self::NotInstalled => "not_installed",
            Self::GatedLocked => "gated_locked",
            Self::Error => "error",
        }
    }
}

/// `vp bokka check` の 1 モデル分の判定結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckEntry {
    pub repo_id: String,
    pub revision: String,
    pub pinned: bool,
    pub status: CheckStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_file_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// `vp bokka check` 全体の結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckReport {
    pub config_path: PathBuf,
    pub models_dir: PathBuf,
    pub include_catalog: bool,
    pub entries: Vec<CheckEntry>,
}

/// `pull` / `sync` 実行中の進捗イベント（CLI の stderr 進捗表示などに利用）。
#[derive(Debug, Clone)]
pub enum PullProgress<'a> {
    ModelStarted {
        repo_id: &'a str,
        revision: &'a str,
        commit_sha: &'a str,
        file_count: usize,
        total_bytes: u64,
    },
    FileSkipped {
        repo_id: &'a str,
        path: &'a str,
        size: u64,
    },
    FileDownloading {
        repo_id: &'a str,
        path: &'a str,
        size: Option<u64>,
    },
    FileDone {
        repo_id: &'a str,
        file: &'a DownloadedFile,
    },
}

/// `vp bokka pull` の 1 モデル分の結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullReport {
    pub repo_id: String,
    pub revision: String,
    pub commit_sha: String,
    pub model_dir: PathBuf,
    pub dry_run: bool,
    pub total_bytes: u64,
    pub bytes_transferred: u64,
    pub files: Vec<DownloadedFile>,
    pub skipped_repo_files: Vec<String>,
}

/// `vp bokka sync` 全体の結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub config_path: PathBuf,
    pub models_dir: PathBuf,
    pub dry_run: bool,
    pub models: Vec<PullReport>,
}

/// 歩荷くんファサード。CLI やテストから全操作を提供する。
#[derive(Debug, Clone)]
pub struct Bokka {
    env: BokkaEnv,
    hf: HfClient,
}

impl Bokka {
    pub fn from_env() -> Result<Self> {
        let env = BokkaEnv::from_env()?;
        Self::new(env)
    }

    pub fn new(env: BokkaEnv) -> Result<Self> {
        let hf = HfClient::new(env.hf_base_url.clone(), env.hf_token.clone())?;
        Ok(Self { env, hf })
    }

    #[must_use]
    pub fn env(&self) -> &BokkaEnv {
        &self.env
    }

    pub fn init(&self, force: bool) -> Result<InitResult> {
        config::init_config(&self.env.config_path, force)
    }

    pub fn pin(&self, repo_id: &str, revision: Option<&str>) -> Result<PinResult> {
        config::pin_model(&self.env.config_path, repo_id, revision)
    }

    pub fn unpin(&self, repo_id: &str) -> Result<UnpinResult> {
        config::unpin_model(&self.env.config_path, repo_id)
    }

    pub fn ls(&self) -> Result<Vec<LocalModelEntry>> {
        store::list_models(&self.env.models_dir)
    }

    pub fn rm(&self, target: &str, force: bool) -> Result<RmResult> {
        store::remove_model(&self.env.models_dir, target, force)
    }

    /// pin 済みモデル（`include_catalog == true` なら `PFNET_CATALOG` も合流）のリモート更新状態を確認する。
    pub async fn check(&self, include_catalog: bool) -> Result<CheckReport> {
        let cfg = BokkaConfig::load(&self.env.config_path)?.unwrap_or_default();
        let mut targets: Vec<(RepoId, String, bool)> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();

        for pin in &cfg.pins {
            let id = RepoId::parse(&pin.repo_id)?;
            let rev = pin.effective_revision().to_string();
            if seen.insert(id.as_str()) {
                targets.push((id, rev, true));
            }
        }

        if include_catalog {
            for &cat_id in PFNET_CATALOG {
                let id = RepoId::parse(cat_id)?;
                if seen.insert(id.as_str()) {
                    targets.push((id, DEFAULT_REVISION.to_string(), false));
                }
            }
        }

        let mut entries = Vec::with_capacity(targets.len());
        for (repo_id, revision, pinned) in targets {
            entries.push(self.check_one(&repo_id, &revision, pinned).await);
        }

        Ok(CheckReport {
            config_path: self.env.config_path.clone(),
            models_dir: self.env.models_dir.clone(),
            include_catalog,
            entries,
        })
    }

    async fn check_one(&self, repo_id: &RepoId, revision: &str, pinned: bool) -> CheckEntry {
        let model_dir = store::model_dir_for(&self.env.models_dir, repo_id);
        let local_ledger = store::read_ledger(&model_dir).ok().flatten();
        let local_sha = local_ledger.as_ref().map(|l| l.commit_sha.clone());

        match self.hf.fetch_model_meta(repo_id, revision).await {
            Ok(meta) => {
                let mut status = match local_sha.as_deref() {
                    Some(lsha) if lsha == meta.commit_sha => CheckStatus::UpToDate,
                    Some(_) => CheckStatus::UpdateAvailable,
                    None => CheckStatus::NotInstalled,
                };
                let mut message = None;
                // HF API は Gated リポジトリでもメタデータ自体は 200 (gated: "auto" | "manual") で返すことがある。
                // 未取得 / 更新あり状態でトークン未設定なら gated_locked として事前に案内する。
                if meta.gated && self.env.hf_token.is_none() && status != CheckStatus::UpToDate {
                    status = CheckStatus::GatedLocked;
                    message = Some(format!(
                        "Gated リポジトリです ({})。ライセンスに同意の上、環境変数 HF_TOKEN（または HUGGING_FACE_HUB_TOKEN）を設定してください。",
                        self.hf.model_web_url(repo_id)
                    ));
                }
                CheckEntry {
                    repo_id: repo_id.as_str(),
                    revision: revision.to_string(),
                    pinned,
                    status,
                    local_sha,
                    remote_sha: Some(meta.commit_sha),
                    remote_total_bytes: Some(meta.total_bytes),
                    remote_file_count: Some(meta.files.len()),
                    message,
                }
            }
            Err(err @ BokkaError::GatedOrUnauthorized { .. }) => CheckEntry {
                repo_id: repo_id.as_str(),
                revision: revision.to_string(),
                pinned,
                status: CheckStatus::GatedLocked,
                local_sha,
                remote_sha: None,
                remote_total_bytes: None,
                remote_file_count: None,
                message: Some(err.to_string()),
            },
            Err(err) => CheckEntry {
                repo_id: repo_id.as_str(),
                revision: revision.to_string(),
                pinned,
                status: CheckStatus::Error,
                local_sha,
                remote_sha: None,
                remote_total_bytes: None,
                remote_file_count: None,
                message: Some(err.to_string()),
            },
        }
    }

    /// 指定した 1 モデルを山小屋へ荷揚げする。
    pub async fn pull(
        &self,
        repo_id_raw: &str,
        revision_raw: Option<&str>,
        dry_run: bool,
    ) -> Result<PullReport> {
        self.pull_with_progress(repo_id_raw, revision_raw, dry_run, |_| {})
            .await
    }

    /// 進捗コールバック付きで 1 モデルを荷揚げする。
    pub async fn pull_with_progress<F>(
        &self,
        repo_id_raw: &str,
        revision_raw: Option<&str>,
        dry_run: bool,
        mut on_progress: F,
    ) -> Result<PullReport>
    where
        F: FnMut(PullProgress<'_>),
    {
        let repo_id = RepoId::parse(repo_id_raw)?;
        let revision = match revision_raw {
            Some(r) => validate_revision(r)?,
            None => DEFAULT_REVISION.to_string(),
        };

        let meta = self.hf.fetch_model_meta(&repo_id, &revision).await?;
        let model_dir = store::model_dir_for(&self.env.models_dir, &repo_id);
        let prev_ledger = store::read_ledger(&model_dir).ok().flatten();

        on_progress(PullProgress::ModelStarted {
            repo_id: &meta.repo_id,
            revision: &meta.revision,
            commit_sha: &meta.commit_sha,
            file_count: meta.files.len(),
            total_bytes: meta.total_bytes,
        });

        let mut downloaded_files = Vec::with_capacity(meta.files.len());
        let mut bytes_transferred = 0u64;

        for spec in &meta.files {
            if dry_run {
                let already_ok = check_existing_file_up_to_date(
                    &model_dir.join(&spec.path),
                    spec,
                    prev_ledger.as_ref(),
                    &meta.commit_sha,
                )
                .await;
                let (size, sha256, skipped) = match already_ok {
                    Some((sz, sha)) => (sz, sha, true),
                    None => (
                        spec.size.unwrap_or(0),
                        spec.sha256.clone().unwrap_or_default(),
                        false,
                    ),
                };
                downloaded_files.push(DownloadedFile {
                    path: spec.path.clone(),
                    size,
                    sha256,
                    bytes_transferred: 0,
                    resumed_from: 0,
                    fallback_from_range: false,
                    skipped,
                });
                continue;
            }

            let dest = store::resolve_jailed_dest(&model_dir, &spec.path)?;

            if let Some((size, sha256)) =
                check_existing_file_up_to_date(&dest, spec, prev_ledger.as_ref(), &meta.commit_sha)
                    .await
            {
                on_progress(PullProgress::FileSkipped {
                    repo_id: &meta.repo_id,
                    path: &spec.path,
                    size,
                });
                downloaded_files.push(DownloadedFile {
                    path: spec.path.clone(),
                    size,
                    sha256,
                    bytes_transferred: 0,
                    resumed_from: 0,
                    fallback_from_range: false,
                    skipped: true,
                });
                continue;
            }

            on_progress(PullProgress::FileDownloading {
                repo_id: &meta.repo_id,
                path: &spec.path,
                size: spec.size,
            });

            // 取得元 ref は API が返した commit_sha を使い、ダウンロード中のリポジトリ更新による混在を防ぐ
            let file_res = self
                .hf
                .download_file_resumable(&repo_id, &meta.commit_sha, spec, &dest)
                .await?;
            bytes_transferred = bytes_transferred.saturating_add(file_res.bytes_transferred);
            on_progress(PullProgress::FileDone {
                repo_id: &meta.repo_id,
                file: &file_res,
            });
            downloaded_files.push(file_res);
        }

        let total_bytes = downloaded_files
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.size));

        if !dry_run {
            // 以前の管理台帳に載っていたが新コミットから消えた古いファイルがあれば安全に掃除する
            if let Some(ref prev) = prev_ledger {
                let new_paths: BTreeSet<&str> =
                    downloaded_files.iter().map(|f| f.path.as_str()).collect();
                for old in &prev.files {
                    if !new_paths.contains(old.path.as_str())
                        && let Some(old_dest) =
                            store::resolve_jailed_existing_file(&model_dir, &old.path)
                    {
                        let _ = fs::remove_file(&old_dest);
                    }
                }
            }

            let ledger = ModelLedger {
                schema_version: LEDGER_SCHEMA_VERSION,
                repo_id: meta.repo_id.clone(),
                revision: meta.revision.clone(),
                commit_sha: meta.commit_sha.clone(),
                total_bytes,
                synced_at: Utc::now(),
                files: downloaded_files
                    .iter()
                    .map(|f| LedgerFile {
                        path: f.path.clone(),
                        size: f.size,
                        sha256: f.sha256.clone(),
                    })
                    .collect(),
            };
            store::write_ledger_atomic(&model_dir, &ledger)?;
        }

        Ok(PullReport {
            repo_id: meta.repo_id,
            revision: meta.revision,
            commit_sha: meta.commit_sha,
            model_dir,
            dry_run,
            total_bytes,
            bytes_transferred,
            files: downloaded_files,
            skipped_repo_files: meta.skipped_files,
        })
    }

    /// `bokka.kdl` に pin された全モデルを同期する。
    pub async fn sync(&self, dry_run: bool) -> Result<SyncReport> {
        self.sync_with_progress(dry_run, |_| {}).await
    }

    /// 進捗コールバック付きで pin 済み全モデルを同期する。
    pub async fn sync_with_progress<F>(
        &self,
        dry_run: bool,
        mut on_progress: F,
    ) -> Result<SyncReport>
    where
        F: FnMut(PullProgress<'_>),
    {
        let cfg = BokkaConfig::load(&self.env.config_path)?.unwrap_or_default();
        let mut models = Vec::with_capacity(cfg.pins.len());
        for pin in &cfg.pins {
            let report = self
                .pull_with_progress(&pin.repo_id, pin.revision.as_deref(), dry_run, |ev| {
                    on_progress(ev)
                })
                .await?;
            models.push(report);
        }
        Ok(SyncReport {
            config_path: self.env.config_path.clone(),
            models_dir: self.env.models_dir.clone(),
            dry_run,
            models,
        })
    }
}

/// 既に配置済みの通常ファイルが最新と一致しているか検査する。
async fn check_existing_file_up_to_date(
    dest: &std::path::Path,
    spec: &RemoteFileSpec,
    prev_ledger: Option<&ModelLedger>,
    remote_commit_sha: &str,
) -> Option<(u64, String)> {
    let meta = fs::symlink_metadata(dest).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    if let Some(expected_size) = spec.size
        && meta.len() != expected_size
    {
        return None;
    }

    if let Some(expected_sha) = spec.sha256.as_deref() {
        let p = dest.to_path_buf();
        let (actual_size, actual_sha) = tokio::task::spawn_blocking(move || store::sha256_file(&p))
            .await
            .ok()?
            .ok()?;
        if actual_sha.eq_ignore_ascii_case(expected_sha) {
            return Some((actual_size, actual_sha));
        }
        return None;
    }

    // 非 LFS ファイル（config.json 等）は前回台帳の commit_sha が一致し、ローカル実体の SHA-256 も一致するときのみスキップ
    let ledger = prev_ledger?;
    if ledger.commit_sha != remote_commit_sha {
        return None;
    }
    let prev_file = ledger.files.iter().find(|f| f.path == spec.path)?;
    if meta.len() != prev_file.size {
        return None;
    }
    let p = dest.to_path_buf();
    let (actual_size, actual_sha) = tokio::task::spawn_blocking(move || store::sha256_file(&p))
        .await
        .ok()?
        .ok()?;
    if actual_size == prev_file.size && actual_sha.eq_ignore_ascii_case(&prev_file.sha256) {
        Some((actual_size, actual_sha))
    } else {
        None
    }
}
