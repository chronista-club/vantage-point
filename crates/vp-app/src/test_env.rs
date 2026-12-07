//! test 専用: process-global な env var を差し替える test の直列化 + RAII 復元。
//! ⚠️ ロックは env var ごとに crate 全体で 1 個（module ごとに static を置くと実体が別になり排他しない）。

use std::ffi::OsString;

static STATE_DIR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// drop で env を戻す。`_lock` は `Drop::drop` の後に破棄されるので、復元中もロックは保持されている。
pub(crate) struct StateDirGuard {
    tmp: tempfile::TempDir,
    prev: Option<OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl StateDirGuard {
    #[allow(dead_code)]
    pub(crate) fn path(&self) -> &std::path::Path {
        self.tmp.path()
    }
}

impl Drop for StateDirGuard {
    fn drop(&mut self) {
        // SAFETY: ロック保持中（guard の drop 中なので _lock はまだ生きている）= この env var を
        // 触るのは本 guard だけ。
        unsafe {
            match self.prev.take() {
                Some(v) => std::env::set_var("XDG_STATE_HOME", v),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
        }
    }
}

pub(crate) fn state_dir() -> StateDirGuard {
    let lock = STATE_DIR_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let tmp = tempfile::tempdir().expect("tempdir");
    let prev = std::env::var_os("XDG_STATE_HOME");
    // SAFETY: STATE_DIR_LOCK 保持中 = この env var を触るのは本 guard だけ。
    unsafe { std::env::set_var("XDG_STATE_HOME", tmp.path()) };
    StateDirGuard {
        tmp,
        prev,
        _lock: lock,
    }
}
