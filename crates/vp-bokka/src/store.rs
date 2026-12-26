//! 山小屋ストレージ（`~/.cache/vpcode/models/`）と台帳マニフェスト（`.bokka.json`）。
//!
//! - モデルは `<models_dir>/<org>__<model>/` に symlink 層なしで直置きする。
//! - 同期完了時に `<model_dir>/.bokka.json` を temp → fsync → rename で atomic write する。
//! - 非管理ディレクトリ（`.bokka.json` なし）も `ls` で壊さず列挙し、`rm` は管理対象のみ（または `--force` +
//!   `models_dir` 直下の子ディレクトリ jail 検証済み）に限定する。

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{BokkaError, Result};
use crate::repo_id::{RepoId, SiblingDisposition, classify_sibling_path, validate_child_dir_name};

/// 管理モデル直下に置く台帳マニフェストのファイル名。
pub const LEDGER_FILE_NAME: &str = ".bokka.json";

/// `.bokka.json` スキーマバージョン。
pub const LEDGER_SCHEMA_VERSION: u32 = 1;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 台帳マニフェストに記録する 1 ファイル分の情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// `<model_dir>/.bokka.json` の本体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLedger {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub repo_id: String,
    pub revision: String,
    pub commit_sha: String,
    pub total_bytes: u64,
    pub synced_at: DateTime<Utc>,
    pub files: Vec<LedgerFile>,
}

const fn default_schema_version() -> u32 {
    LEDGER_SCHEMA_VERSION
}

/// `vp bokka ls` が返す 1 ディレクトリ分のローカルモデル情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalModelEntry {
    pub dir_name: String,
    pub path: PathBuf,
    pub managed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    pub total_bytes: u64,
    pub file_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrupt_manifest: Option<String>,
}

/// `vp bokka rm` の実行結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RmResult {
    pub target: String,
    pub dir_name: String,
    pub path: PathBuf,
    pub managed: bool,
    pub forced: bool,
    pub removed: bool,
}

/// 一時ファイル + fsync + rename による atomic write。
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| BokkaError::Io {
        context: format!("親ディレクトリ作成 ({})", parent.display()),
        source: e,
    })?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("bokka");
    let (tmp, mut f) = create_tmp(parent, file_name)?;

    let write_res = (|| -> std::io::Result<()> {
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(BokkaError::Io {
            context: format!("一時ファイル書き込み ({})", tmp.display()),
            source: e,
        });
    }
    drop(f);

    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(BokkaError::Io {
            context: format!("atomic rename ({} -> {})", tmp.display(), path.display()),
            source: e,
        });
    }

    Ok(())
}

#[cfg(test)]
pub(crate) fn next_tmp_seq() -> u64 {
    TMP_SEQ.load(Ordering::Relaxed)
}

/// 一時ファイルを必ず新規に作る。名前は予測できるので、先に置かれた symlink を辿らない。
fn create_tmp(parent: &Path, file_name: &str) -> Result<(PathBuf, fs::File)> {
    const ATTEMPTS: usize = 16;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => return Ok((tmp, f)),
            // 落ちたプロセスの残骸（pid の再利用）や、先に置かれたもの。触らず次の番号へ。
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < ATTEMPTS => {}
            Err(e) => {
                return Err(BokkaError::Io {
                    context: format!("一時ファイル作成 ({})", tmp.display()),
                    source: e,
                });
            }
        }
    }
}

/// ファイルを 64 KiB 単位でストリーミング読込し、`(byte_len, hex_sha256)` を計算する。
pub fn sha256_file(path: &Path) -> Result<(u64, String)> {
    let mut file = fs::File::open(path).map_err(|e| BokkaError::Io {
        context: format!("SHA-256 計測用オープン ({})", path.display()),
        source: e,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| BokkaError::Io {
            context: format!("SHA-256 読み込み ({})", path.display()),
            source: e,
        })?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok((total, hex_lower(&digest)))
}

/// バイト列を小文字 16 進文字列へ変換する。
#[must_use]
pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// モデルの配置先ディレクトリ `<models_dir>/<org>__<model>` を返す。
#[must_use]
pub fn model_dir_for(models_dir: &Path, repo_id: &RepoId) -> PathBuf {
    models_dir.join(repo_id.dir_name())
}

/// `<model_dir>/.bokka.json` を読み込む。無ければ `Ok(None)`。
/// symlink による外部ファイル読み込みは拒否する。
pub fn read_ledger(model_dir: &Path) -> Result<Option<ModelLedger>> {
    let ledger_path = model_dir.join(LEDGER_FILE_NAME);
    let meta = match fs::symlink_metadata(&ledger_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(BokkaError::Io {
                context: format!("台帳メタデータ読取 ({})", ledger_path.display()),
                source: e,
            });
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(BokkaError::PathEscape {
            path: ledger_path,
            root: model_dir.to_path_buf(),
        });
    }
    let text = fs::read_to_string(&ledger_path).map_err(|e| BokkaError::Io {
        context: format!("台帳読込 ({})", ledger_path.display()),
        source: e,
    })?;
    let ledger: ModelLedger = serde_json::from_str(&text).map_err(|e| BokkaError::Json {
        context: format!("台帳 JSON 解析 ({})", ledger_path.display()),
        source: e,
    })?;
    Ok(Some(ledger))
}

/// `<model_dir>/.bokka.json` を atomic write する（`files` はパス順ソート）。
pub fn write_ledger_atomic(model_dir: &Path, ledger: &ModelLedger) -> Result<()> {
    let mut sorted = ledger.clone();
    sorted.schema_version = LEDGER_SCHEMA_VERSION;
    sorted.files.sort_by(|a, b| a.path.cmp(&b.path));
    let json = serde_json::to_string_pretty(&sorted).map_err(|e| BokkaError::Json {
        context: format!("台帳 JSON 生成 ({})", model_dir.display()),
        source: e,
    })?;
    let mut bytes = json.into_bytes();
    bytes.push(b'\n');
    atomic_write_bytes(&model_dir.join(LEDGER_FILE_NAME), &bytes)
}

/// モデル配置先ディレクトリ内で `rel_path` の書き込み先を jail 検証付きで解決する。
///
/// - `classify_sibling_path` で相対パスの安全性を検証
/// - 途中ディレクトリ・既存ファイルに symlink が混入していれば拒否
/// - 親ディレクトリを作成した上で `dunce::canonicalize` し、`model_dir` 配下であることを保証
pub fn resolve_jailed_dest(model_dir: &Path, rel_path: &str) -> Result<PathBuf> {
    match classify_sibling_path(rel_path) {
        SiblingDisposition::Include => {}
        SiblingDisposition::Skip => {
            return Err(BokkaError::UnsafeRemotePath {
                path: rel_path.to_string(),
                reason: "荷揚げ対象外の予約/不要ファイルパス".into(),
            });
        }
        SiblingDisposition::Unsafe(reason) => {
            return Err(BokkaError::UnsafeRemotePath {
                path: rel_path.to_string(),
                reason,
            });
        }
    }

    fs::create_dir_all(model_dir).map_err(|e| BokkaError::Io {
        context: format!("モデルディレクトリ作成 ({})", model_dir.display()),
        source: e,
    })?;

    // model_dir 自体が symlink なら拒否
    let dir_meta = fs::symlink_metadata(model_dir).map_err(|e| BokkaError::Io {
        context: format!("モデルディレクトリ確認 ({})", model_dir.display()),
        source: e,
    })?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(BokkaError::PathEscape {
            path: model_dir.to_path_buf(),
            root: model_dir.to_path_buf(),
        });
    }

    let canonical_root = dunce::canonicalize(model_dir).map_err(|e| BokkaError::Io {
        context: format!("モデルディレクトリ正規化 ({})", model_dir.display()),
        source: e,
    })?;

    let segments: Vec<&str> = rel_path.split('/').collect();
    let (dir_segments, file_name) = segments
        .split_last()
        .map(|(last, rest)| (rest, *last))
        .ok_or_else(|| BokkaError::UnsafeRemotePath {
            path: rel_path.to_string(),
            reason: "空のパス".into(),
        })?;

    // 途中サブディレクトリを 1 段ずつ検証・作成（既存 symlink を踏まない）
    let mut cur = canonical_root.clone();
    for seg in dir_segments {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(BokkaError::PathEscape {
                        path: cur,
                        root: canonical_root,
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|err| BokkaError::Io {
                    context: format!("サブディレクトリ作成 ({})", cur.display()),
                    source: err,
                })?;
            }
            Err(e) => {
                return Err(BokkaError::Io {
                    context: format!("サブディレクトリ確認 ({})", cur.display()),
                    source: e,
                });
            }
        }
    }

    let canonical_parent = dunce::canonicalize(&cur).map_err(|e| BokkaError::Io {
        context: format!("親ディレクトリ正規化 ({})", cur.display()),
        source: e,
    })?;
    if !canonical_parent.starts_with(&canonical_root) {
        return Err(BokkaError::PathEscape {
            path: canonical_parent,
            root: canonical_root,
        });
    }

    let dest = canonical_parent.join(file_name);
    if let Ok(meta) = fs::symlink_metadata(&dest)
        && meta.file_type().is_symlink()
    {
        return Err(BokkaError::PathEscape {
            path: dest,
            root: canonical_root,
        });
    }

    Ok(dest)
}

/// 既存の通常ファイルのみを jail 検証付きで解決する（ディレクトリを一切作成しない）。
///
/// 旧台帳からの不要ファイル掃除用。存在しない・symlink・脱出パスは `None` を返す。
#[must_use]
pub fn resolve_jailed_existing_file(model_dir: &Path, rel_path: &str) -> Option<PathBuf> {
    if classify_sibling_path(rel_path) != SiblingDisposition::Include {
        return None;
    }
    let dir_meta = fs::symlink_metadata(model_dir).ok()?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return None;
    }
    let canonical_root = dunce::canonicalize(model_dir).ok()?;

    let mut cur = canonical_root.clone();
    let segments: Vec<&str> = rel_path.split('/').collect();
    let (file_name, dir_segments) = segments.split_last()?;
    for seg in dir_segments {
        cur.push(seg);
        let meta = fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return None;
        }
    }
    let canonical_parent = dunce::canonicalize(&cur).ok()?;
    if !canonical_parent.starts_with(&canonical_root) {
        return None;
    }
    let target = canonical_parent.join(file_name);
    let meta = fs::symlink_metadata(&target).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    Some(target)
}

/// `<dest>` に対応する一時ダウンロード先 `<file_name>.part` パスを返す。
#[must_use]
pub fn part_path_for(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

/// 山小屋ストレージ直下のモデルディレクトリ（管理対象・非管理対象とも）を列挙する。
pub fn list_models(models_dir: &Path) -> Result<Vec<LocalModelEntry>> {
    if !models_dir.exists() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(models_dir).map_err(|e| BokkaError::Io {
        context: format!("山小屋ディレクトリ走査 ({})", models_dir.display()),
        source: e,
    })?;

    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| BokkaError::Io {
            context: format!("エントリ読取 ({})", models_dir.display()),
            source: e,
        })?;
        let ft = entry.file_type().map_err(|e| BokkaError::Io {
            context: format!("ファイル種別確認 ({})", entry.path().display()),
            source: e,
        })?;
        // symlink や通常ファイルはスキップ（実ディレクトリのみ対象）
        if !ft.is_dir() {
            continue;
        }
        let dir_name = match entry.file_name().into_string() {
            Ok(s) => s,
            Err(_) => continue,
        };
        if dir_name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        match read_ledger(&path) {
            Ok(Some(ledger)) => {
                out.push(LocalModelEntry {
                    dir_name,
                    path,
                    managed: true,
                    repo_id: Some(ledger.repo_id),
                    revision: Some(ledger.revision),
                    commit_sha: Some(ledger.commit_sha),
                    total_bytes: ledger.total_bytes,
                    file_count: ledger.files.len(),
                    synced_at: Some(ledger.synced_at),
                    corrupt_manifest: None,
                });
            }
            Ok(None) => {
                let (total_bytes, file_count) = dir_stats_no_symlinks(&path);
                out.push(LocalModelEntry {
                    dir_name,
                    path,
                    managed: false,
                    repo_id: None,
                    revision: None,
                    commit_sha: None,
                    total_bytes,
                    file_count,
                    synced_at: None,
                    corrupt_manifest: None,
                });
            }
            Err(err) => {
                let (total_bytes, file_count) = dir_stats_no_symlinks(&path);
                out.push(LocalModelEntry {
                    dir_name,
                    path,
                    managed: false,
                    repo_id: None,
                    revision: None,
                    commit_sha: None,
                    total_bytes,
                    file_count,
                    synced_at: None,
                    corrupt_manifest: Some(err.to_string()),
                });
            }
        }
    }

    out.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
    Ok(out)
}

/// symlink を辿らずにディレクトリ内の合計バイト数・通常ファイル数を集計する。
fn dir_stats_no_symlinks(root: &Path) -> (u64, usize) {
    let mut stack = vec![root.to_path_buf()];
    let mut total_bytes = 0u64;
    let mut file_count = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                file_count += 1;
                if let Ok(meta) = entry.metadata() {
                    total_bytes = total_bytes.saturating_add(meta.len());
                }
            }
        }
    }
    (total_bytes, file_count)
}

/// 山小屋からモデルディレクトリを削除する。
///
/// - `target` が `<org>/<model>` なら `RepoId::parse` で検証し `<org>__<model>` を対象にする。
/// - `/` を含まない場合は `validate_child_dir_name` で単一子ディレクトリ名として検証する（非管理モデルの `--force` 削除用）。
/// - `models_dir` 直下の実ディレクトリであること（symlink・脱出不可）を `dunce::canonicalize` で厳格検証。
/// - 既定では `.bokka.json` を持つ管理対象のみ削除可能。非管理対象は `force == true` 明示時のみ許可。
pub fn remove_model(models_dir: &Path, target: &str, force: bool) -> Result<RmResult> {
    let dir_name = if target.contains('/') {
        RepoId::parse(target)?.dir_name()
    } else {
        validate_child_dir_name(target)?
    };

    if !models_dir.exists() {
        return Err(BokkaError::ModelNotFound {
            target: target.to_string(),
            path: models_dir.join(&dir_name),
        });
    }

    let candidate = models_dir.join(&dir_name);
    let meta = match fs::symlink_metadata(&candidate) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(BokkaError::ModelNotFound {
                target: target.to_string(),
                path: candidate,
            });
        }
        Err(e) => {
            return Err(BokkaError::Io {
                context: format!("削除対象メタデータ確認 ({})", candidate.display()),
                source: e,
            });
        }
    };

    if meta.file_type().is_symlink() {
        return Err(BokkaError::PathEscape {
            path: candidate,
            root: models_dir.to_path_buf(),
        });
    }
    if !meta.is_dir() {
        return Err(BokkaError::ModelNotFound {
            target: target.to_string(),
            path: candidate,
        });
    }

    let canonical_root = dunce::canonicalize(models_dir).map_err(|e| BokkaError::Io {
        context: format!("山小屋ルート正規化 ({})", models_dir.display()),
        source: e,
    })?;
    let canonical_target = dunce::canonicalize(&candidate).map_err(|e| BokkaError::Io {
        context: format!("削除対象正規化 ({})", candidate.display()),
        source: e,
    })?;

    // 必ず models_dir の「直下の子」であること（models_dir 自体や外部は絶対不可）
    if canonical_target.parent() != Some(canonical_root.as_path()) {
        return Err(BokkaError::PathEscape {
            path: canonical_target,
            root: canonical_root,
        });
    }

    let managed = match read_ledger(&canonical_target) {
        Ok(Some(_)) => true,
        Ok(None) | Err(_) => false,
    };

    if !managed && !force {
        return Err(BokkaError::UnmanagedModel {
            target: target.to_string(),
            path: canonical_target,
        });
    }

    fs::remove_dir_all(&canonical_target).map_err(|e| BokkaError::Io {
        context: format!("モデルディレクトリ削除 ({})", canonical_target.display()),
        source: e,
    })?;

    Ok(RmResult {
        target: target.to_string(),
        dir_name,
        path: canonical_target,
        managed,
        forced: force && !managed,
        removed: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ledger(repo_id: &str) -> ModelLedger {
        ModelLedger {
            schema_version: LEDGER_SCHEMA_VERSION,
            repo_id: repo_id.to_string(),
            revision: "main".to_string(),
            commit_sha: "abcdef123456".to_string(),
            total_bytes: 12,
            synced_at: Utc::now(),
            files: vec![LedgerFile {
                path: "config.json".to_string(),
                size: 12,
                sha256: "deadbeef".to_string(),
            }],
        }
    }

    #[test]
    fn ls_enumerates_managed_and_unmanaged_without_touching_unmanaged() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path();

        // 管理モデル
        let managed_dir = models_dir.join("pfnet__plamo-embedding-1b");
        fs::create_dir_all(&managed_dir).unwrap();
        fs::write(managed_dir.join("config.json"), b"{\"ok\":true}\n").unwrap();
        write_ledger_atomic(&managed_dir, &sample_ledger("pfnet/plamo-embedding-1b")).unwrap();

        // 既存の非管理モデル（Qwen3-0.6B / Qwen3-4B 相当）
        let unmanaged = models_dir.join("Qwen3-0.6B");
        fs::create_dir_all(&unmanaged).unwrap();
        fs::write(unmanaged.join("weights.safetensors"), b"0123456789").unwrap();

        let items = list_models(models_dir).unwrap();
        assert_eq!(items.len(), 2);

        let qwen = items.iter().find(|i| i.dir_name == "Qwen3-0.6B").unwrap();
        assert!(!qwen.managed);
        assert_eq!(qwen.repo_id, None);
        assert_eq!(qwen.total_bytes, 10);
        assert_eq!(qwen.file_count, 1);

        let plamo = items
            .iter()
            .find(|i| i.dir_name == "pfnet__plamo-embedding-1b")
            .unwrap();
        assert!(plamo.managed);
        assert_eq!(plamo.repo_id.as_deref(), Some("pfnet/plamo-embedding-1b"));
        assert_eq!(plamo.commit_sha.as_deref(), Some("abcdef123456"));
    }

    #[test]
    fn rm_blocks_unmanaged_unless_force_and_allows_managed() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path();

        // 非管理モデル
        let unmanaged = models_dir.join("Qwen3-0.6B");
        fs::create_dir_all(&unmanaged).unwrap();
        fs::write(unmanaged.join("config.json"), b"{}").unwrap();

        // force なしでは拒否
        let err = remove_model(models_dir, "Qwen3-0.6B", false).unwrap_err();
        assert!(matches!(err, BokkaError::UnmanagedModel { .. }));
        assert!(unmanaged.exists(), "拒否時はディレクトリ無傷");

        // force ありなら削除できる
        let res = remove_model(models_dir, "Qwen3-0.6B", true).unwrap();
        assert!(res.removed);
        assert!(res.forced);
        assert!(!unmanaged.exists());

        // 管理モデルは force なしで削除できる
        let managed = models_dir.join("pfnet__plamo-embedding-1b");
        fs::create_dir_all(&managed).unwrap();
        write_ledger_atomic(&managed, &sample_ledger("pfnet/plamo-embedding-1b")).unwrap();
        let res2 = remove_model(models_dir, "pfnet/plamo-embedding-1b", false).unwrap();
        assert!(res2.removed);
        assert!(res2.managed);
        assert!(!res2.forced);
        assert!(!managed.exists());
    }

    #[test]
    fn rm_rejects_traversal_and_outside_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&models_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), b"keep").unwrap();

        assert!(remove_model(&models_dir, "../outside", true).is_err());
        assert!(remove_model(&models_dir, "..", true).is_err());
        assert!(remove_model(&models_dir, ".", true).is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, models_dir.join("evil__link")).unwrap();
            let err = remove_model(&models_dir, "evil/link", true).unwrap_err();
            assert!(matches!(err, BokkaError::PathEscape { .. }));
            assert!(outside.join("precious.txt").exists());
        }
    }

    #[test]
    fn resolve_jailed_dest_allows_nested_and_blocks_traversal_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let model_dir = tmp.path().join("model");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&model_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let ok = resolve_jailed_dest(&model_dir, "1_Pooling/config.json").unwrap();
        assert!(ok.ends_with(Path::new("1_Pooling").join("config.json")));

        assert!(resolve_jailed_dest(&model_dir, "../escape.bin").is_err());
        assert!(resolve_jailed_dest(&model_dir, "/etc/passwd").is_err());
        assert!(resolve_jailed_dest(&model_dir, ".bokka.json").is_err());

        // read-only 解決は存在しない親ディレクトリを勝手に作成しない
        assert!(resolve_jailed_existing_file(&model_dir, "ghost_sub/old.bin").is_none());
        assert!(!model_dir.join("ghost_sub").exists());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, model_dir.join("escape_sub")).unwrap();
            let err = resolve_jailed_dest(&model_dir, "escape_sub/pwn.bin").unwrap_err();
            assert!(matches!(err, BokkaError::PathEscape { .. }));
        }
    }

    #[test]
    fn sha256_file_computes_known_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("hello.bin");
        fs::write(&p, b"hello").unwrap();
        let (len, digest) = sha256_file(&p).unwrap();
        assert_eq!(len, 5);
        assert_eq!(
            digest,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }
}
