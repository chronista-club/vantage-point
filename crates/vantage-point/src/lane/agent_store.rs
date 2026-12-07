use std::path::Path;

use super::session_store::SessionStore;

fn is_valid_stand(agent: &str) -> bool {
    !agent.is_empty()
        && agent
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

const STORE: SessionStore = SessionStore::new("lane_stands", is_valid_stand);

pub fn record_in(base: &Path, repo: &str, lane: &str, agent: &str) -> std::io::Result<()> {
    STORE.record_in(base, repo, lane, agent)
}

pub fn last_in(base: &Path, repo: &str, lane: &str) -> Option<String> {
    STORE.last_in(base, repo, lane)
}

pub fn clear_in(base: &Path, repo: &str, lane: &str) -> std::io::Result<()> {
    STORE.clear_in(base, repo, lane)
}

pub fn record(repo: &str, lane: &str, agent: &str) -> std::io::Result<()> {
    record_in(&crate::config::vp_state_dir(), repo, lane, agent)
}

pub fn last(repo: &str, lane: &str) -> Option<String> {
    last_in(&crate::config::vp_state_dir(), repo, lane)
}

pub fn clear(repo: &str, lane: &str) -> std::io::Result<()> {
    clear_in(&crate::config::vp_state_dir(), repo, lane)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_and_last_roundtrip_with_absent_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(last_in(tmp.path(), "vp", "feat-x"), None, "未記録は None");
        record_in(tmp.path(), "vp", "feat-x", "codex").expect("record");
        assert_eq!(
            last_in(tmp.path(), "vp", "feat-x").as_deref(),
            Some("codex")
        );
        record_in(tmp.path(), "vp", "feat-x", "grok").expect("record 2");
        assert_eq!(last_in(tmp.path(), "vp", "feat-x").as_deref(), Some("grok"));
    }

    #[test]
    fn validation_accepts_known_stands_and_rejects_garbage() {
        for s in ["claude", "codex", "grok", "shell", "hd", "cursor", "agy"] {
            assert!(is_valid_stand(s), "現行/legacy agent は通る: {s}");
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        record_in(tmp.path(), "vp", "w1", "good-agent").expect("record");
        record_in(tmp.path(), "vp", "w1", "bad agent'; rm").expect("形式外は no-op");
        assert_eq!(
            last_in(tmp.path(), "vp", "w1").as_deref(),
            Some("good-agent"),
            "形式外の上書きから正常な記録が守られる"
        );
    }

    #[test]
    fn clear_is_idempotent_and_scoped() {
        let tmp = tempfile::tempdir().expect("tempdir");
        record_in(tmp.path(), "vp", "a", "codex").expect("record");
        record_in(tmp.path(), "vp", "b", "grok").expect("record");
        clear_in(tmp.path(), "vp", "a").expect("clear");
        clear_in(tmp.path(), "vp", "a").expect("二重 clear は no-op");
        assert_eq!(last_in(tmp.path(), "vp", "a"), None);
        assert_eq!(last_in(tmp.path(), "vp", "b").as_deref(), Some("grok"));
    }
}
