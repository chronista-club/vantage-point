//! 秘密を置くファイルの読み書き。

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};

/// 作成時点から 0600 の一時ファイルに書き、rename で差し替える（途中の内容も緩い権限の瞬間も見せない）。
pub(super) fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("保存先の親ディレクトリが無い")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("{} を作れません", parent.display()))?;
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.with_context(|| format!("{} に書けません", path.display()))
}

/// 既存ファイルの権限が緩んでいたら 0600 に戻す。
pub(super) fn tighten(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            tracing::warn!("{} の権限が緩いので 0600 に戻します", path.display());
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
