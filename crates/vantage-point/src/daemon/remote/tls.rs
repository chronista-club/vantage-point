//! Remote listener の永続自己署名証明書。client は leaf の指紋で pin するので、作り直しは再ペアリングを意味する。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rustls::sign::CertifiedKey;
use sha2::{Digest, Sha256};
use unison::network::CertSource;

use super::private_file;

const CERT_FILE: &str = "remote-tls.crt.pem";
const KEY_FILE: &str = "remote-tls.key.pem";
const LOCK_FILE: &str = "remote-tls.lock";

pub(crate) struct RemoteTls {
    certified_key: Arc<CertifiedKey>,
    /// leaf 証明書 DER の SHA-256（小文字 hex 64 文字）。iOS client との契約。
    pub(crate) cert_sha256: String,
}

impl RemoteTls {
    /// 検証済みの実体を渡す。ファイルを読み直させると、表示した指紋と提示する証明書がずれ得る。
    pub(super) fn cert_source(&self) -> CertSource {
        CertSource::Provided {
            certified_key: Arc::clone(&self.certified_key),
        }
    }
}

pub(crate) fn cert_sha256(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn paths(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join(CERT_FILE), dir.join(KEY_FILE))
}

/// 既にある証明書を読む。無ければ `None`。
pub(crate) fn load(dir: &Path) -> Result<Option<RemoteTls>> {
    let (cert_path, key_path) = paths(dir);
    if !cert_path.exists() || !key_path.exists() {
        return Ok(None);
    }
    private_file::tighten(&key_path)?;
    let certified_key = CertSource::FromFile {
        cert_path: cert_path.clone(),
        key_path,
    }
    .resolve()?;
    certified_key
        .keys_match()
        .with_context(|| format!("{} と秘密鍵が対になっていません", cert_path.display()))?;
    let leaf = certified_key
        .end_entity_cert()
        .context("leaf 証明書が無い")?;
    let cert_sha256 = cert_sha256(leaf);
    Ok(Some(RemoteTls {
        certified_key,
        cert_sha256,
    }))
}

/// 読むか、どちらかのファイルが無ければ作る。壊れている時は勝手に作り直さず Err（pin が黙って変わるため）。
pub(crate) fn load_or_create(dir: &Path) -> Result<RemoteTls> {
    std::fs::create_dir_all(dir)?;
    // daemon と `vp remote pair` が同時に作ると、片方の表示した指紋が無効になる。
    let lock = std::fs::File::create(dir.join(LOCK_FILE))?;
    lock.lock().context("証明書のロックを取れません")?;
    if let Some(tls) = load(dir)? {
        return Ok(tls);
    }
    let (cert_path, key_path) = paths(dir);
    let mut params = rcgen::CertificateParams::new(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ])?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "VP Remote World");
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let cert = params.self_signed(&key)?;
    // 鍵 → 証明書の順。間で落ちても「証明書が無い」状態なので次回に対で作り直される。
    let _ = std::fs::remove_file(&cert_path);
    private_file::write(&key_path, key.serialize_pem().as_bytes())?;
    private_file::write(&cert_path, cert.pem().as_bytes())?;
    load(dir)?.context("作成した証明書を読み戻せません")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;

    #[test]
    fn certificate_is_created_once_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).unwrap().is_none());
        let first = load_or_create(dir.path()).unwrap();
        let second = load_or_create(dir.path()).unwrap();
        assert_eq!(first.cert_sha256, second.cert_sha256);
    }

    #[test]
    fn fingerprint_is_lowercase_hex_sha256_of_leaf_der() {
        let dir = tempfile::tempdir().unwrap();
        let tls = load_or_create(dir.path()).unwrap();
        let der = CertificateDer::from_pem_file(dir.path().join(CERT_FILE)).unwrap();
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &der);
        let expected: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(tls.cert_sha256, expected);
        assert_eq!(expected.len(), 64);
    }

    #[test]
    fn corrupt_or_mismatched_files_are_an_error_not_a_silent_repin() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        load_or_create(dir.path()).unwrap();
        load_or_create(other.path()).unwrap();
        std::fs::copy(other.path().join(KEY_FILE), dir.path().join(KEY_FILE)).unwrap();
        assert!(load_or_create(dir.path()).is_err(), "対でない鍵");
        std::fs::write(dir.path().join(CERT_FILE), "garbage").unwrap();
        assert!(load_or_create(dir.path()).is_err(), "壊れた証明書");
    }

    #[cfg(unix)]
    #[test]
    fn private_key_is_0600_and_loose_mode_is_repaired() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join(KEY_FILE);
        let mode = || std::fs::metadata(&key).unwrap().permissions().mode() & 0o777;
        load_or_create(dir.path()).unwrap();
        assert_eq!(mode(), 0o600);
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        load(dir.path()).unwrap();
        assert_eq!(mode(), 0o600);
    }
}
