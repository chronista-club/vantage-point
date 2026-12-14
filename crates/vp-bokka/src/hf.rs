//! Hugging Face Hub API クライアント & HTTP Range レジューム荷揚げダウンローダー。

use std::fs;
use std::path::Path;

use futures::StreamExt;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_RANGE, RANGE};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::error::{BokkaError, Result};
use crate::repo_id::{
    DEFAULT_REVISION, RepoId, SiblingDisposition, classify_sibling_path, encode_url_path,
};
use crate::store::{part_path_for, sha256_file};

/// HF API から取得・検証済みのリモートモデルメタデータ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteModelMeta {
    pub repo_id: String,
    pub revision: String,
    pub commit_sha: String,
    pub gated: bool,
    pub total_bytes: u64,
    pub files: Vec<RemoteFileSpec>,
    pub skipped_files: Vec<String>,
}

/// 荷揚げ対象の 1 リモートファイル情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFileSpec {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// 1 ファイルのダウンロード結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadedFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub bytes_transferred: u64,
    pub resumed_from: u64,
    pub fallback_from_range: bool,
    pub skipped: bool,
}

#[derive(Debug, Deserialize)]
struct RawHfModelInfo {
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    gated: serde_json::Value,
    #[serde(default)]
    siblings: Vec<RawHfSibling>,
}

#[derive(Debug, Deserialize)]
struct RawHfSibling {
    rfilename: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    lfs: Option<RawHfLfs>,
}

#[derive(Debug, Deserialize)]
struct RawHfLfs {
    #[serde(default)]
    oid: Option<String>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

/// Hugging Face API / ファイル取得用クライアント。
/// `base_url` を差し替えることでローカル mock HTTP サーバーに対する完全オフライン検証ができる。
#[derive(Debug, Clone)]
pub struct HfClient {
    http: reqwest::Client,
    base_url: String,
    token: Option<String>,
}

impl HfClient {
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Result<Self> {
        let base_url = base_url.into().trim().trim_end_matches('/').to_string();
        let http = reqwest::Client::builder()
            .user_agent(format!("vp-bokka/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|source| BokkaError::HttpTransport {
                url: base_url.clone(),
                source,
            })?;
        Ok(Self {
            http,
            base_url,
            token: token.filter(|t| !t.trim().is_empty()),
        })
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    #[must_use]
    pub fn model_web_url(&self, repo_id: &RepoId) -> String {
        format!("{}/{}", self.base_url, repo_id)
    }

    #[must_use]
    pub fn api_model_url(&self, repo_id: &RepoId, revision: &str) -> String {
        if revision == DEFAULT_REVISION {
            format!("{}/api/models/{}?blobs=true", self.base_url, repo_id)
        } else {
            format!(
                "{}/api/models/{}/revision/{}?blobs=true",
                self.base_url,
                repo_id,
                encode_url_path(revision)
            )
        }
    }

    #[must_use]
    pub fn file_resolve_url(&self, repo_id: &RepoId, git_ref: &str, rel_path: &str) -> String {
        format!(
            "{}/{}/resolve/{}/{}",
            self.base_url,
            repo_id,
            encode_url_path(git_ref),
            encode_url_path(rel_path)
        )
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(ref tok) = self.token {
            req.bearer_auth(tok)
        } else {
            req
        }
    }

    /// モデルメタデータ（commit `sha`・`siblings`）を取得・検証する。
    pub async fn fetch_model_meta(
        &self,
        repo_id: &RepoId,
        revision: &str,
    ) -> Result<RemoteModelMeta> {
        let url = self.api_model_url(repo_id, revision);
        let resp = self
            .apply_auth(self.http.get(&url))
            .send()
            .await
            .map_err(|source| BokkaError::HttpTransport {
                url: url.clone(),
                source,
            })?;

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(BokkaError::GatedOrUnauthorized {
                repo_id: repo_id.as_str(),
                status: status.as_u16(),
                url: self.model_web_url(repo_id),
            });
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(240).collect();
            return Err(BokkaError::HttpStatus {
                status: status.as_u16(),
                url,
                message: snippet,
            });
        }

        let raw: RawHfModelInfo = resp.json().await.map_err(|e| BokkaError::ApiParse {
            url: url.clone(),
            message: e.to_string(),
        })?;

        let commit_sha = raw
            .sha
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BokkaError::ApiParse {
                url: url.clone(),
                message: "レスポンスに 'sha' フィールドがありません".into(),
            })?;

        let gated = parse_gated_flag(&raw.gated);

        let mut files = Vec::new();
        let mut skipped_files = Vec::new();
        for sib in raw.siblings {
            match classify_sibling_path(&sib.rfilename) {
                SiblingDisposition::Unsafe(reason) => {
                    return Err(BokkaError::UnsafeRemotePath {
                        path: sib.rfilename,
                        reason,
                    });
                }
                SiblingDisposition::Skip => {
                    skipped_files.push(sib.rfilename);
                }
                SiblingDisposition::Include => {
                    let size = sib.lfs.as_ref().and_then(|l| l.size).or(sib.size);
                    let sha256 = extract_lfs_sha256(sib.lfs.as_ref());
                    files.push(RemoteFileSpec {
                        path: sib.rfilename,
                        size,
                        sha256,
                    });
                }
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        skipped_files.sort();

        let total_bytes = files
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.size.unwrap_or(0)));

        Ok(RemoteModelMeta {
            repo_id: repo_id.as_str(),
            revision: revision.to_string(),
            commit_sha,
            gated,
            total_bytes,
            files,
            skipped_files,
        })
    }

    /// 1 ファイルを `.part` へストリーミングダウンロードし、Range レジューム・サイズ・SHA-256 を検証して本名へ rename する。
    pub async fn download_file_resumable(
        &self,
        repo_id: &RepoId,
        git_ref: &str,
        spec: &RemoteFileSpec,
        dest: &Path,
    ) -> Result<DownloadedFile> {
        let url = self.file_resolve_url(repo_id, git_ref, &spec.path);
        let part_path = part_path_for(dest);

        // .part が symlink なら拒否
        let mut existing_len = match fs::symlink_metadata(&part_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(BokkaError::PathEscape {
                        path: part_path,
                        root: dest.parent().unwrap_or(dest).to_path_buf(),
                    });
                }
                meta.len()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => {
                return Err(BokkaError::Io {
                    context: format!(".part 確認 ({})", part_path.display()),
                    source: e,
                });
            }
        };

        // 既存 .part が期待サイズを超過していたら破棄、一致していたらそのまま検証を試みる
        if let Some(expected_size) = spec.size {
            if existing_len > expected_size {
                let _ = fs::remove_file(&part_path);
                existing_len = 0;
            } else if existing_len == expected_size && existing_len > 0 {
                let part_clone = part_path.clone();
                let (actual_size, actual_sha) =
                    tokio::task::spawn_blocking(move || sha256_file(&part_clone))
                        .await
                        .map_err(|e| BokkaError::Io {
                            context: "SHA-256 計算タスク失敗".into(),
                            source: std::io::Error::other(e.to_string()),
                        })??;
                let sha_ok = spec
                    .sha256
                    .as_deref()
                    .is_none_or(|exp| actual_sha.eq_ignore_ascii_case(exp));
                if actual_size == expected_size && sha_ok {
                    fs::rename(&part_path, dest).map_err(|e| BokkaError::Io {
                        context: format!(
                            ".part 確定 rename ({} -> {})",
                            part_path.display(),
                            dest.display()
                        ),
                        source: e,
                    })?;
                    return Ok(DownloadedFile {
                        path: spec.path.clone(),
                        size: actual_size,
                        sha256: actual_sha,
                        bytes_transferred: 0,
                        resumed_from: existing_len,
                        fallback_from_range: false,
                        skipped: false,
                    });
                }
                let _ = fs::remove_file(&part_path);
                existing_len = 0;
            }
        }

        let mut resumed_from = 0u64;
        let mut fallback_from_range = false;
        let mut bytes_transferred = 0u64;

        // 416 Range Not Satisfiable 時は .part を捨てて先頭から 1 回だけリトライする
        for attempt in 0..2 {
            let mut req = self.apply_auth(self.http.get(&url));
            let sent_range = existing_len > 0;
            if sent_range {
                req = req.header(RANGE, format!("bytes={existing_len}-"));
            }

            let resp = req
                .send()
                .await
                .map_err(|source| BokkaError::HttpTransport {
                    url: url.clone(),
                    source,
                })?;
            let status = resp.status();

            if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                return Err(BokkaError::GatedOrUnauthorized {
                    repo_id: repo_id.as_str(),
                    status: status.as_u16(),
                    url: self.model_web_url(repo_id),
                });
            }

            if status == StatusCode::RANGE_NOT_SATISFIABLE && sent_range && attempt == 0 {
                let _ = fs::remove_file(&part_path);
                existing_len = 0;
                fallback_from_range = true;
                continue;
            }

            let append_mode = match status {
                StatusCode::PARTIAL_CONTENT => {
                    if !sent_range {
                        return Err(BokkaError::InvalidRangeResponse {
                            url: url.clone(),
                            message:
                                "Range 未送信にもかかわらず 206 Partial Content を受信しました"
                                    .into(),
                        });
                    }
                    let cr = resp.headers().get(CONTENT_RANGE).ok_or_else(|| {
                        BokkaError::InvalidRangeResponse {
                            url: url.clone(),
                            message: "206 Partial Content に Content-Range ヘッダがありません"
                                .into(),
                        }
                    })?;
                    let cr_str = cr.to_str().unwrap_or("");
                    let start = parse_content_range_start(cr_str).ok_or_else(|| {
                        BokkaError::InvalidRangeResponse {
                            url: url.clone(),
                            message: format!("Content-Range を解釈できません: '{cr_str}'"),
                        }
                    })?;
                    if start != existing_len {
                        return Err(BokkaError::InvalidRangeResponse {
                            url: url.clone(),
                            message: format!(
                                "Content-Range 開始位置不一致: 要求={existing_len}, 応答={start} ('{cr_str}')"
                            ),
                        });
                    }
                    resumed_from = existing_len;
                    true
                }
                StatusCode::OK => {
                    if sent_range {
                        fallback_from_range = true;
                    }
                    resumed_from = 0;
                    false
                }
                _ => {
                    let body = resp.text().await.unwrap_or_default();
                    let snippet: String = body.chars().take(240).collect();
                    return Err(BokkaError::HttpStatus {
                        status: status.as_u16(),
                        url,
                        message: snippet,
                    });
                }
            };

            let mut file = if append_mode {
                tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&part_path)
                    .await
            } else {
                tokio::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&part_path)
                    .await
            }
            .map_err(|e| BokkaError::Io {
                context: format!(".part オープン ({})", part_path.display()),
                source: e,
            })?;

            let mut stream = resp.bytes_stream();
            while let Some(chunk_res) = stream.next().await {
                let chunk = chunk_res.map_err(|source| BokkaError::HttpTransport {
                    url: url.clone(),
                    source,
                })?;
                file.write_all(&chunk).await.map_err(|e| BokkaError::Io {
                    context: format!(".part 書き込み ({})", part_path.display()),
                    source: e,
                })?;
                bytes_transferred = bytes_transferred.saturating_add(chunk.len() as u64);
            }
            file.flush().await.map_err(|e| BokkaError::Io {
                context: format!(".part flush ({})", part_path.display()),
                source: e,
            })?;
            file.sync_all().await.map_err(|e| BokkaError::Io {
                context: format!(".part fsync ({})", part_path.display()),
                source: e,
            })?;
            drop(file);
            break;
        }

        // 全バイトの正確なサイズと SHA-256 を検証（レジューム分も含めて先頭から計測）
        let part_clone = part_path.clone();
        let (actual_size, actual_sha256) =
            tokio::task::spawn_blocking(move || sha256_file(&part_clone))
                .await
                .map_err(|e| BokkaError::Io {
                    context: "SHA-256 計算タスク失敗".into(),
                    source: std::io::Error::other(e.to_string()),
                })??;

        if let Some(expected_size) = spec.size
            && actual_size != expected_size
        {
            let _ = fs::remove_file(&part_path);
            return Err(BokkaError::SizeMismatch {
                path: spec.path.clone(),
                expected: expected_size,
                actual: actual_size,
            });
        }

        if let Some(expected_sha) = spec.sha256.as_deref()
            && !actual_sha256.eq_ignore_ascii_case(expected_sha)
        {
            let _ = fs::remove_file(&part_path);
            return Err(BokkaError::ChecksumMismatch {
                path: spec.path.clone(),
                expected: expected_sha.to_ascii_lowercase(),
                actual: actual_sha256,
            });
        }

        fs::rename(&part_path, dest).map_err(|e| BokkaError::Io {
            context: format!(
                ".part 本名 rename ({} -> {})",
                part_path.display(),
                dest.display()
            ),
            source: e,
        })?;

        Ok(DownloadedFile {
            path: spec.path.clone(),
            size: actual_size,
            sha256: actual_sha256,
            bytes_transferred,
            resumed_from,
            fallback_from_range,
            skipped: false,
        })
    }
}

fn parse_gated_flag(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(s) => {
            let t = s.trim();
            !t.is_empty() && !t.eq_ignore_ascii_case("false")
        }
        _ => false,
    }
}

fn extract_lfs_sha256(lfs: Option<&RawHfLfs>) -> Option<String> {
    let lfs = lfs?;
    let candidate = lfs.sha256.as_deref().or(lfs.oid.as_deref())?;
    let trimmed = candidate.trim();
    let hex = trimmed.strip_prefix("sha256:").unwrap_or(trimmed);
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

/// `Content-Range: bytes <start>-<end>/<total>` から `<start>` を取り出す。
pub(crate) fn parse_content_range_start(header: &str) -> Option<u64> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (range_part, _total) = rest.split_once('/')?;
    let (start_str, _end_str) = range_part.split_once('-')?;
    start_str.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_range_header_start() {
        assert_eq!(parse_content_range_start("bytes 100-199/200"), Some(100));
        assert_eq!(parse_content_range_start("bytes 0-9/*"), Some(0));
        assert_eq!(parse_content_range_start("bytes */200"), None);
        assert_eq!(parse_content_range_start("items 0-5/10"), None);
    }

    #[test]
    fn extracts_lfs_sha256_from_sha256_or_oid() {
        let valid_hex = "a".repeat(64);
        let lfs1 = RawHfLfs {
            oid: None,
            sha256: Some(valid_hex.to_uppercase()),
            size: Some(10),
        };
        assert_eq!(extract_lfs_sha256(Some(&lfs1)), Some(valid_hex.clone()));

        let lfs2 = RawHfLfs {
            oid: Some(format!("sha256:{valid_hex}")),
            sha256: None,
            size: Some(10),
        };
        assert_eq!(extract_lfs_sha256(Some(&lfs2)), Some(valid_hex));

        let bad = RawHfLfs {
            oid: Some("not-a-sha".into()),
            sha256: None,
            size: None,
        };
        assert_eq!(extract_lfs_sha256(Some(&bad)), None);
    }

    #[test]
    fn parses_gated_flag_variants() {
        assert!(!parse_gated_flag(&serde_json::json!(false)));
        assert!(!parse_gated_flag(&serde_json::json!(null)));
        assert!(!parse_gated_flag(&serde_json::json!("false")));
        assert!(parse_gated_flag(&serde_json::json!(true)));
        assert!(parse_gated_flag(&serde_json::json!("auto")));
        assert!(parse_gated_flag(&serde_json::json!("manual")));
    }
}
