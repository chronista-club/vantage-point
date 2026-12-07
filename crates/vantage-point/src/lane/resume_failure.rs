//! 常に exit 1 で次の || へ継ぐ。shell group を使わないのは fish との互換性のため。

use std::io::Write;
use std::path::{Path, PathBuf};

pub fn log_path_in(base: &Path) -> PathBuf {
    base.join("log").join("resume_failures.log")
}

pub fn append_in(base: &Path, repo: &str, lane: &str, attempted: &str) -> std::io::Result<()> {
    let path = log_path_in(base);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(
        f,
        "ts={}\trepo={}\tlane={}\tattempted={}",
        chrono::Utc::now().to_rfc3339(),
        repo,
        lane,
        attempted
    )
}

pub fn append(repo: &str, lane: &str, attempted: &str) -> std::io::Result<()> {
    append_in(&crate::config::vp_state_dir(), repo, lane, attempted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_writes_one_line_per_event() {
        let tmp = tempfile::tempdir().expect("tempdir");
        append_in(tmp.path(), "vp", "root", "abc-123").expect("append 1");
        append_in(tmp.path(), "vp", "root", "continue").expect("append 2");
        let body = std::fs::read_to_string(log_path_in(tmp.path())).expect("read");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2, "1 事象 1 行: {body}");
        assert!(
            lines[0].contains("repo=vp") && lines[0].contains("attempted=abc-123"),
            "{}",
            lines[0]
        );
        assert!(lines[1].contains("attempted=continue"), "{}", lines[1]);
    }
}
