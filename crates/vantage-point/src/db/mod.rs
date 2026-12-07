use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use surrealdb::Surreal;
use surrealdb::engine::any::Any;

mod board;
mod lane;
mod ledger;
mod node;
mod repos;
mod schema;

const NS: &str = "vp";

const DB_NAME: &str = "vp";

fn db_root() -> PathBuf {
    crate::config::vp_data_dir().join("db")
}

pub fn db_data_dir_for_machine() -> PathBuf {
    db_root().join("machine")
}

pub fn reclaim_legacy_repo_dbs_in(root: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0usize;
    for e in entries.flatten() {
        let path = e.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with("sp_") {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => removed += 1,
            Err(err) => {
                tracing::warn!("旧 repo DB の回収に失敗（残置）: {} err={err}", name);
            }
        }
    }
    removed
}

pub fn reclaim_legacy_repo_dbs() -> usize {
    reclaim_legacy_repo_dbs_in(&db_root())
}

pub struct VpDb {
    db: Surreal<Any>,
}

pub type SharedVpDb = Arc<VpDb>;

impl VpDb {
    pub async fn connect_embedded(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| anyhow::anyhow!("DB data dir 作成失敗 ({}): {}", data_dir.display(), e))?;
        let endpoint = format!("surrealkv://{}", data_dir.display());

        // LOCK の一時的な衝突だけ再試行し、wire store が無効のまま起動を続けることを避ける。
        const MAX_ATTEMPTS: u32 = 8;
        let mut last_err = None;
        for attempt in 1..=MAX_ATTEMPTS {
            match surrealdb::engine::any::connect(&endpoint).await {
                Ok(db) => {
                    db.use_ns(NS).use_db(DB_NAME).await?;
                    if attempt > 1 {
                        tracing::info!(
                            "SurrealDB 接続成功 (embedded: {}, lock 取得まで {} 回試行)",
                            endpoint,
                            attempt
                        );
                    } else {
                        tracing::info!("SurrealDB 接続成功 (embedded: {})", endpoint);
                    }
                    return Ok(Self { db });
                }
                Err(e) => {
                    let is_lock = {
                        let m = e.to_string();
                        m.contains("locked") || m.contains("LOCK")
                    };
                    if !is_lock {
                        // lock 以外の失敗は retry しても無駄なので即座に返す
                        return Err(anyhow::anyhow!(
                            "SurrealDB embedded 接続失敗 ({}): {}",
                            endpoint,
                            e
                        ));
                    }
                    last_err = Some(e);
                    if attempt < MAX_ATTEMPTS {
                        if Self::clear_stale_lock(data_dir) {
                            tracing::warn!(
                                "stale LOCK を削除 (live holder 不在) → 即 retry: {}",
                                endpoint
                            );
                            continue;
                        }
                        let wait = std::time::Duration::from_millis(250 * attempt as u64);
                        tracing::warn!(
                            "SurrealDB lock 衝突 ({}/{} 回目)、 {:?} 後に retry: {}",
                            attempt,
                            MAX_ATTEMPTS,
                            wait,
                            endpoint
                        );
                        tokio::time::sleep(wait).await;
                    }
                }
            }
        }
        Err(anyhow::anyhow!(
            "SurrealDB embedded 接続失敗 ({}): lock 衝突が {} 回 retry 後も解消せず (holder 生存): {}",
            endpoint,
            MAX_ATTEMPTS,
            last_err.map(|e| e.to_string()).unwrap_or_default()
        ))
    }

    // crash 後の LOCK は、非ブロッキング flock を取得できた時だけ stale と判断して削除する。
    #[cfg(unix)]
    fn clear_stale_lock(data_dir: &Path) -> bool {
        use std::os::unix::io::AsRawFd;
        let lock_path = data_dir.join("LOCK");
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        else {
            return false;
        };
        let fd = file.as_raw_fd();
        // SAFETY: fd は直上で open した有効な fd。 非ブロッキング排他 flock を試す。
        //   取得成功 = 他プロセスが握っていない = stale。
        let acquired = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if !acquired {
            return false;
        }
        // unlink より先に flock を解放すると、他の holder が取得した LOCK を削除しうる。
        let removed = std::fs::remove_file(&lock_path).is_ok();
        drop(file);
        removed
    }

    #[cfg(not(unix))]
    fn clear_stale_lock(_data_dir: &Path) -> bool {
        false
    }

    pub async fn connect_mem() -> Result<Self> {
        let db = surrealdb::engine::any::connect("mem://").await?;
        db.use_ns(NS).use_db(DB_NAME).await?;
        Ok(Self { db })
    }

    pub async fn health(&self) -> bool {
        self.db.query("RETURN true").await.is_ok()
    }

    pub fn inner(&self) -> &Surreal<Any> {
        &self.db
    }
}

#[cfg(test)]
pub(crate) async fn make_test_db() -> VpDb {
    let db = VpDb::connect_mem().await.unwrap();
    db.define_schema().await.unwrap();
    db
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaim_legacy_repo_dbs_removes_only_sp_dirs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        for d in ["machine", "sp_vp", "sp_nexus", "backups"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("sp_vp").join("00000.sst"), b"data").unwrap();
        std::fs::write(root.join("sp_not_a_dir"), b"x").unwrap();

        assert_eq!(reclaim_legacy_repo_dbs_in(root), 2);

        assert!(root.join("machine").exists(), "machine は残る");
        assert!(root.join("backups").exists(), "無関係な dir は残る");
        assert!(root.join("sp_not_a_dir").exists(), "file は対象外");
        assert!(!root.join("sp_vp").exists(), "sp_ dir は中身ごと消える");
        assert!(!root.join("sp_nexus").exists());
        let leftovers: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir() && e.file_name().to_string_lossy().starts_with("sp_"))
            .collect();
        assert!(leftovers.is_empty(), "sp_ dir が残っていない");

        assert_eq!(reclaim_legacy_repo_dbs_in(root), 0, "冪等");
    }

    #[test]
    fn test_db_data_dir_is_single_daemon_dir() {
        let daemon = db_data_dir_for_machine();

        assert!(
            daemon.starts_with(crate::config::vp_data_dir()),
            "DB dir は vp_data_dir() 配下であるべき: {}",
            daemon.display()
        );
        assert!(
            daemon.parent().is_some_and(|p| p.ends_with("db")),
            "DB dir の親は 'db' であるべき: {}",
            daemon.display()
        );
        assert!(
            daemon.ends_with("machine"),
            "DB dir は 'machine' で終わるべき: {}",
            daemon.display()
        );
    }

    #[test]
    fn test_constants() {
        assert_eq!(NS, "vp");
        assert_eq!(DB_NAME, "vp");
    }

    #[cfg(unix)]
    #[test]
    fn clear_stale_lock_removes_unheld_and_skips_missing() {
        let tmp = std::env::temp_dir().join(format!("vp-stale-lock-a-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let lock = tmp.join("LOCK");

        std::fs::write(&lock, b"stale").unwrap();
        assert!(
            super::VpDb::clear_stale_lock(&tmp),
            "unheld LOCK は stale 判定で削除されるべき"
        );
        assert!(!lock.exists(), "stale LOCK ファイルが削除されているべき");

        assert!(
            !super::VpDb::clear_stale_lock(&tmp),
            "LOCK 不在時は false（何もしない）"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[cfg(unix)]
    #[test]
    fn clear_stale_lock_keeps_held_lock() {
        use std::os::unix::io::AsRawFd;
        let tmp = std::env::temp_dir().join(format!("vp-stale-lock-b-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let lock = tmp.join("LOCK");

        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false) // flock を握るだけ。既存内容は無関係なので truncate しない（clippy::suspicious_open_options）
            .open(&lock)
            .unwrap();
        let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(r, 0, "テスト前提: flock 取得成功");

        assert!(
            !super::VpDb::clear_stale_lock(&tmp),
            "live holder の LOCK は削除しない"
        );
        assert!(lock.exists(), "held LOCK ファイルは残るべき");

        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        drop(f);
        std::fs::remove_dir_all(&tmp).ok();
    }
}
