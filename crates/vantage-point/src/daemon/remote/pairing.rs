//! Creo ID に届かない現場用のペアリングトークン（予備経路）。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::private_file;

pub(crate) const CREDENTIAL_PREFIX: &str = "pair:";
const SECRET_BYTES: usize = 32;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Pairing {
    secret: String,
    pub(crate) created_at: String,
}

impl Pairing {
    /// `unison.auth` に提示する文字列。
    pub(crate) fn credential(&self) -> String {
        format!("{CREDENTIAL_PREFIX}{}", self.secret)
    }

    pub(super) fn digest(&self) -> [u8; 32] {
        secret_digest(&self.secret)
    }
}

pub(super) fn secret_digest(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

pub(crate) fn path(dir: &Path) -> PathBuf {
    dir.join("remote-pair.json")
}

pub(crate) fn load(path: &Path) -> Result<Option<Pairing>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("{} を読めません", path.display())),
    };
    let pairing: Pairing = serde_json::from_slice(&bytes)
        .with_context(|| format!("{} が壊れています", path.display()))?;
    // 手で空にされた secret が `pair:` 単体に一致しないよう、生成時の形だけを受ける。
    let well_formed = pairing.secret.len() == SECRET_BYTES * 2
        && pairing.secret.bytes().all(|b| b.is_ascii_hexdigit());
    anyhow::ensure!(well_formed, "{} の secret が不正です", path.display());
    Ok(Some(pairing))
}

/// 既存のトークンがあれば同じものを返す（再表示で既にペアリングした端末を切らない）。
pub(crate) fn load_or_create(path: &Path) -> Result<Pairing> {
    if let Some(pairing) = load(path)? {
        private_file::tighten(path)?;
        return Ok(pairing);
    }
    let mut bytes = [0u8; SECRET_BYTES];
    aws_lc_rs::rand::fill(&mut bytes).map_err(|_| anyhow::anyhow!("OS の乱数を取得できません"))?;
    let pairing = Pairing {
        secret: bytes.iter().map(|b| format!("{b:02x}")).collect(),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    private_file::write(path, &serde_json::to_vec_pretty(&pairing)?)?;
    Ok(pairing)
}

/// 消したら true。無ければ false。
pub(crate) fn revoke(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("{} を消せません", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_256bit_stable_until_revoked_then_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(dir.path());
        let first = load_or_create(&path).unwrap().credential();
        assert_eq!(first.len(), CREDENTIAL_PREFIX.len() + 64);
        assert_eq!(first, load_or_create(&path).unwrap().credential());
        assert!(revoke(&path).unwrap());
        assert!(!revoke(&path).unwrap());
        assert_ne!(first, load_or_create(&path).unwrap().credential());
    }

    #[test]
    fn malformed_secret_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(dir.path());
        std::fs::write(&path, r#"{"secret":"","created_at":""}"#).unwrap();
        assert!(load(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn token_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = path(dir.path());
        load_or_create(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
