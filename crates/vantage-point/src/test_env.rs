//! 環境変数は process-global なので、module ごとに独立した lock では test 間の競合を防げない。

use std::ffi::OsString;

// async test が await 越しに guard を保つため、STATE_DIR_LOCK は tokio の Mutex にする。
static STATE_DIR_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `XDG_STATE_HOME` を tempdir に向けている間だけ生きる guard。
///
/// drop で env を元に戻し、 その後ロックを解放する (順序は field 宣言順)。
pub(crate) struct StateDirGuard {
    tmp: tempfile::TempDir,
    prev: Option<OsString>,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl StateDirGuard {
    pub(crate) fn path(&self) -> &std::path::Path {
        self.tmp.path()
    }

    fn enter(lock: tokio::sync::MutexGuard<'static, ()>) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let prev = std::env::var_os("XDG_STATE_HOME");
        // SAFETY: STATE_DIR_LOCK 保持中 = この env var を触るのは本 guard だけ。
        unsafe { std::env::set_var("XDG_STATE_HOME", tmp.path()) };
        Self {
            tmp,
            prev,
            _lock: lock,
        }
    }
}

impl Drop for StateDirGuard {
    fn drop(&mut self) {
        // SAFETY: enter と同じくロック保持中 (guard の drop 中なので _lock はまだ生きている)。
        unsafe {
            match self.prev.take() {
                Some(v) => std::env::set_var("XDG_STATE_HOME", v),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
        }
    }
}

// blocking_lock は tokio runtime 内で panic するため、runtime の外から呼ぶ。
pub(crate) fn state_dir() -> StateDirGuard {
    StateDirGuard::enter(STATE_DIR_LOCK.blocking_lock())
}

pub(crate) async fn state_dir_async() -> StateDirGuard {
    StateDirGuard::enter(STATE_DIR_LOCK.lock().await)
}

static ENV_VAR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 任意の env var を差し替えている間だけ生きる guard（sync test 用）。drop で元に戻す。
///
/// 例: `GIT_ALLOW_PROTOCOL` は allowlist なので、残すと以降の test の https / ssh を塞ぐ。
pub(crate) struct EnvVarGuard {
    key: &'static str,
    prev: Option<OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        // SAFETY: ENV_VAR_LOCK 保持中（_lock は field 宣言順で後に drop）= この var を触るのは本 guard だけ。
        unsafe {
            match self.prev.take() {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

pub(crate) fn set_var(key: &'static str, value: &str) -> EnvVarGuard {
    let lock = ENV_VAR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var_os(key);
    // SAFETY: ENV_VAR_LOCK 保持中 = この経路で env を触るのは本 guard だけ。
    unsafe { std::env::set_var(key, value) };
    EnvVarGuard {
        key,
        prev,
        _lock: lock,
    }
}
