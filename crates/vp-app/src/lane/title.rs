//! cc session の display name（custom-title）を `~/.claude/projects/<encoded-cwd>/*.jsonl` から読む。
//! cc の `/rename` は OSC を出さないので JSONL を読むしかない。
//! ⚠️ `projects` は Claude Code 側の固有名（外部 contract）。VP の語彙変更（project→repo）に追従させない。

use std::path::{Path, PathBuf};

pub fn encode_cwd(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| match c {
            '/' | '.' => '-',
            other => other,
        })
        .collect()
}

pub fn jsonl_dir_for_cwd(cwd: &Path) -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let encoded = encode_cwd(cwd);
    Some(home.join(".claude").join("projects").join(encoded))
}

pub fn latest_jsonl(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(PathBuf, std::time::SystemTime)> = None;
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let modified = match entry.metadata().and_then(|m| m.modified()) {
            Ok(t) => t,
            Err(_) => continue,
        };
        match &best {
            Some((_, t)) if modified <= *t => {}
            _ => best = Some((path, modified)),
        }
    }
    best.map(|(p, _)| p)
}

pub fn extract_custom_title(jsonl: &Path) -> Option<String> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(jsonl).ok()?;
    let reader = BufReader::new(file);
    let mut last_title: Option<String> = None;
    for line in reader.lines().map_while(Result::ok) {
        if !line.contains("\"custom-title\"") {
            continue;
        }
        let v: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("type").and_then(|t| t.as_str()) != Some("custom-title") {
            continue;
        }
        if let Some(title) = v.get("customTitle").and_then(|t| t.as_str()) {
            last_title = Some(title.to_string());
        }
    }
    last_title
}

/// ⚠️ 最新 mtime = その session という推定。同 cwd に複数 session があると他人の title を拾いうるので、
/// conversation id が分かる時は [`resolve_title_for_conversation`] を使う。
pub fn resolve_title_for_cwd(cwd: &Path) -> Option<String> {
    let dir = jsonl_dir_for_cwd(cwd)?;
    let jsonl = latest_jsonl(&dir)?;
    extract_custom_title(&jsonl)
}

pub fn resolve_title_for_conversation(cwd: &Path, conversation: &str) -> Option<String> {
    if conversation.is_empty()
        || !conversation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let dir = jsonl_dir_for_cwd(cwd)?;
    let jsonl = dir.join(format!("{conversation}.jsonl"));
    if !jsonl.is_file() {
        return None;
    }
    extract_custom_title(&jsonl)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    #[test]
    fn encode_cwd_replaces_slash_and_dot() {
        let p = Path::new("/Users/makoto/repos/vantage-point");
        assert_eq!(encode_cwd(p), "-Users-makoto-repos-vantage-point");
    }

    #[test]
    fn jsonl_dir_points_at_claude_projects() {
        let dir = jsonl_dir_for_cwd(Path::new("/Users/x/repos/y")).unwrap();
        assert!(dir.ends_with(".claude/projects/-Users-x-repos-y"));
    }

    #[test]
    fn encode_cwd_handles_dotted_segments() {
        let p = Path::new("/Users/makoto/.config/vp/foo");
        assert_eq!(encode_cwd(p), "-Users-makoto--config-vp-foo");
    }

    #[test]
    fn extract_custom_title_picks_last_entry() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("session.jsonl");
        let mut f = fs::File::create(&jsonl).unwrap();
        writeln!(
            f,
            r#"{{"type":"last-prompt","leafUuid":"abc","sessionId":"s1"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"custom-title","customTitle":"old-name","sessionId":"s1"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","message":{{"role":"user","content":"hi"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"custom-title","customTitle":"new-name","sessionId":"s1"}}"#
        )
        .unwrap();
        drop(f);

        let title = extract_custom_title(&jsonl);
        assert_eq!(title.as_deref(), Some("new-name"));
    }

    #[test]
    fn extract_custom_title_returns_none_without_entry() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("plain.jsonl");
        let mut f = fs::File::create(&jsonl).unwrap();
        writeln!(
            f,
            r#"{{"type":"user","message":{{"role":"user","content":"hi"}}}}"#
        )
        .unwrap();
        drop(f);

        assert!(extract_custom_title(&jsonl).is_none());
    }

    #[test]
    fn conversation_title_parts_and_input_guard() {
        let dir = std::env::temp_dir().join(format!("vp-title-conv-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut fa = fs::File::create(dir.join("aaaa-1111.jsonl")).unwrap();
        writeln!(fa, r#"{{"type":"custom-title","customTitle":"会話A"}}"#).unwrap();
        let mut fb = fs::File::create(dir.join("bbbb-2222.jsonl")).unwrap();
        writeln!(fb, r#"{{"type":"custom-title","customTitle":"会話B"}}"#).unwrap();
        assert_eq!(
            extract_custom_title(&dir.join("aaaa-1111.jsonl")).as_deref(),
            Some("会話A")
        );
        assert_eq!(
            resolve_title_for_conversation(std::path::Path::new("/tmp/x"), "../evil"),
            None
        );
        assert_eq!(
            resolve_title_for_conversation(std::path::Path::new("/tmp/x"), ""),
            None
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn latest_jsonl_picks_newest() {
        let dir = tempfile::tempdir().unwrap();
        let older = dir.path().join("older.jsonl");
        let newer = dir.path().join("newer.jsonl");
        fs::write(&older, "{}").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&newer, "{}").unwrap();
        fs::write(dir.path().join("noise.txt"), "x").unwrap();

        let picked = latest_jsonl(dir.path()).unwrap();
        assert_eq!(picked, newer);
    }

    #[test]
    fn latest_jsonl_empty_dir_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(latest_jsonl(dir.path()).is_none());
    }
}
