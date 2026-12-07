use std::path::{Path, PathBuf};

use super::event::ConversationEvent;

pub const MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ReplayLogTap {
    pub repo: String,
    pub label: String,
}

const STORE_DIR: &str = "conversation_replay";

fn log_file_in(base: &Path, repo: &str, label: &str) -> PathBuf {
    super::jsonl_store::file_in(base, STORE_DIR, repo, label)
}

pub fn append_in(
    base: &Path,
    repo: &str,
    label: &str,
    event: &ConversationEvent,
) -> std::io::Result<()> {
    super::jsonl_store::append_in(base, STORE_DIR, repo, label, event)
}

pub fn load_in(base: &Path, repo: &str, label: &str) -> Vec<ConversationEvent> {
    super::jsonl_store::read_all_in(base, STORE_DIR, repo, label)
}

pub fn clear_in(base: &Path, repo: &str, label: &str) -> std::io::Result<()> {
    super::jsonl_store::clear_in(base, STORE_DIR, repo, label)
}

pub fn truncate_if_needed_in(
    base: &Path,
    repo: &str,
    label: &str,
    max_bytes: u64,
) -> std::io::Result<()> {
    let path = log_file_in(base, repo, label);
    let len = match std::fs::metadata(&path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if len <= max_bytes {
        return Ok(());
    }

    let data = std::fs::read(&path)?;
    let mut line_starts = vec![0usize];
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' && i + 1 < data.len() {
            line_starts.push(i + 1);
        }
    }
    let mut start = *line_starts.last().unwrap_or(&0);
    for &s in line_starts.iter().rev() {
        if (data.len() - s) as u64 <= max_bytes {
            start = s;
        } else {
            break;
        }
    }
    std::fs::write(&path, &data[start..])
}

pub fn append(repo: &str, label: &str, event: &ConversationEvent) -> std::io::Result<()> {
    append_in(&crate::config::vp_state_dir(), repo, label, event)
}

pub fn load(repo: &str, label: &str) -> Vec<ConversationEvent> {
    load_in(&crate::config::vp_state_dir(), repo, label)
}

pub fn clear(repo: &str, label: &str) -> std::io::Result<()> {
    clear_in(&crate::config::vp_state_dir(), repo, label)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn chunk(text: &str) -> ConversationEvent {
        ConversationEvent::MessageChunk {
            text: text.to_string(),
        }
    }

    fn turn() -> ConversationEvent {
        ConversationEvent::TurnCompleted {
            session_id: "s".to_string(),
            cost_usd: None,
            context_tokens: None,
            context_window: None,
        }
    }

    #[test]
    fn append_and_load_roundtrip_preserves_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        append_in(tmp.path(), "vp", "root", &chunk("hello ")).expect("append 1");
        append_in(tmp.path(), "vp", "root", &chunk("world")).expect("append 2");
        append_in(tmp.path(), "vp", "root", &turn()).expect("append 3");

        let events = load_in(tmp.path(), "vp", "root");
        assert_eq!(events, vec![chunk("hello "), chunk("world"), turn()]);

        assert!(load_in(tmp.path(), "vp", "root#2").is_empty());
    }

    #[test]
    fn load_skips_corrupt_lines() {
        let tmp = tempfile::tempdir().expect("tempdir");
        append_in(tmp.path(), "vp", "root", &chunk("good1")).expect("append");
        let path = log_file_in(tmp.path(), "vp", "root");
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("open");
            f.write_all(b"not json at all\n").expect("write garbage");
            f.write_all(b"{\"kind\":\"message_chunk\",\"text\":\"good2\"}\n")
                .expect("write good2");
            f.write_all(b"{\"kind\":\"message_chunk\",\"text\":\"par")
                .expect("write partial");
        }
        let events = load_in(tmp.path(), "vp", "root");
        assert_eq!(
            events,
            vec![chunk("good1"), chunk("good2")],
            "壊れた行と partial 末尾行を除いて読める分だけ返す"
        );
    }

    #[test]
    fn clear_removes_and_is_idempotent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        append_in(tmp.path(), "vp", "root", &chunk("x")).expect("append");
        clear_in(tmp.path(), "vp", "root").expect("clear");
        assert!(load_in(tmp.path(), "vp", "root").is_empty());
        clear_in(tmp.path(), "vp", "root").expect("二重 clear は Ok");
    }

    #[test]
    fn truncate_keeps_trailing_complete_lines() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for i in 0..10 {
            append_in(tmp.path(), "vp", "root", &chunk(&format!("msg-{i:02}"))).expect("append");
        }
        let before = load_in(tmp.path(), "vp", "root");
        assert_eq!(before.len(), 10);

        truncate_if_needed_in(tmp.path(), "vp", "root", 100).expect("truncate");
        let after = load_in(tmp.path(), "vp", "root");

        assert!(after.len() < before.len(), "上限超過で古い行が捨てられる");
        assert!(!after.is_empty(), "最低 1 行は残る");
        assert_eq!(after.last(), Some(&chunk("msg-09")));
        let path = log_file_in(tmp.path(), "vp", "root");
        assert!(std::fs::metadata(&path).expect("meta").len() <= 100);

        let n = after.len();
        truncate_if_needed_in(tmp.path(), "vp", "root", 100).expect("truncate again");
        assert_eq!(load_in(tmp.path(), "vp", "root").len(), n);
        truncate_if_needed_in(tmp.path(), "vp", "absent", 100).expect("不在は no-op");
    }

    #[test]
    fn truncate_keeps_last_line_even_if_over_limit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        append_in(tmp.path(), "vp", "root", &chunk("old")).expect("append old");
        append_in(tmp.path(), "vp", "root", &chunk(&"z".repeat(500))).expect("append big");
        truncate_if_needed_in(tmp.path(), "vp", "root", 100).expect("truncate");
        let after = load_in(tmp.path(), "vp", "root");
        assert_eq!(after.len(), 1, "最新の 1 行だけ残る");
        assert_eq!(after[0], chunk(&"z".repeat(500)));
    }

    #[test]
    fn file_name_sanitizes_and_lives_under_conversation_replay() {
        let p = log_file_in(Path::new("/base"), "creo.memories", "root#2");
        assert_eq!(
            p,
            Path::new("/base/conversation_replay/creo-memories__root#2.jsonl")
        );
        let p = log_file_in(Path::new("/base"), "a/b", "../evil");
        assert_eq!(p, Path::new("/base/conversation_replay/a-b__---evil.jsonl"));
    }
}
