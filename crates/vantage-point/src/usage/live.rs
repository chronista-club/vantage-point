//! 稼働中の `ClaudeHost` の名簿。usage の問い合わせに相乗りし、CLI の起動を省く。

use std::sync::{Mutex, PoisonError};

use crate::conversation::ClaudeConfigHandle;

/// host は repo ごとの pool、usage は machine に 1 つなので、process に 1 つの名簿でつなぐ。
pub static CLAUDE_HOSTS: LiveClaudeHosts = LiveClaudeHosts::new();

pub struct LiveClaudeHosts(Mutex<Vec<ClaudeConfigHandle>>);

impl LiveClaudeHosts {
    pub const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    pub fn register(&self, handle: ClaudeConfigHandle) {
        self.alive().push(handle);
    }

    /// 終了した host を外す。
    pub fn prune(&self) {
        drop(self.alive());
    }

    /// 最後に起きた host。
    pub fn latest(&self) -> Option<ClaudeConfigHandle> {
        self.alive().last().cloned()
    }

    fn alive(&self) -> std::sync::MutexGuard<'_, Vec<ClaudeConfigHandle>> {
        let mut hosts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        hosts.retain(|h| !h.is_finished());
        hosts
    }
}

impl Default for LiveClaudeHosts {
    fn default() -> Self {
        Self::new()
    }
}
