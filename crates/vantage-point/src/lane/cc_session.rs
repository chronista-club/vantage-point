use std::path::{Path, PathBuf};

// resume の ID は shell の single quote 内に埋め込むため、読み書き両側で検証する。
pub fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

// projects は Claude Code の保存先名であり、VP の repo という語彙に合わせて改名しない。
pub fn transcript_path(session_id: &str) -> Option<PathBuf> {
    transcript_path_in(&dirs::home_dir()?, session_id)
}

fn transcript_path_in(home: &Path, session_id: &str) -> Option<PathBuf> {
    if !is_valid_session_id(session_id) {
        return None;
    }
    let projects = home.join(".claude").join("projects");
    let target = format!("{session_id}.jsonl");
    std::fs::read_dir(&projects)
        .ok()?
        .flatten()
        .map(|e| e.path().join(&target))
        .find(|p| p.exists())
}

// 発話ゼロでも meta-only transcript は作られ、user 行には local command も入る。
// 会話の継続判定には assistant 行を使う。
pub fn transcript_has_conversation(session_id: &str) -> bool {
    dirs::home_dir().is_some_and(|home| transcript_has_conversation_in(&home, session_id))
}

fn transcript_has_conversation_in(home: &Path, session_id: &str) -> bool {
    transcript_path_in(home, session_id).is_some_and(|p| file_has_assistant_line(&p))
}

// 添付内容にも任意テキストが入るため、部分文字列一致でなく JSON の top-level type を確認する。
fn file_has_assistant_line(path: &Path) -> bool {
    use std::io::BufRead;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .any(|line| {
            serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|v| {
                    v.get("type")
                        .and_then(|t| t.as_str().map(|s| s == "assistant"))
                })
                .unwrap_or(false)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_validation_rejects_underscore_and_injection() {
        assert!(is_valid_session_id("good-id"));
        assert!(is_valid_session_id("94427c81-1234-4abc"));
        assert!(!is_valid_session_id(""), "空は不可");
        assert!(!is_valid_session_id("has_underscore"), "_ は不可");
        assert!(!is_valid_session_id("bad id'; rm"), "quote 破りは reject");
    }

    #[test]
    fn transcript_path_scans_claude_projects_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".claude/projects/-Users-x-repos-y");
        std::fs::create_dir_all(&dir).unwrap();
        let id = "94427c81-aaaa-4abc-bbbb-000000000000";
        std::fs::write(dir.join(format!("{id}.jsonl")), "{}").unwrap();

        let found =
            transcript_path_in(tmp.path(), id).expect("projects 配下の transcript が引ける");
        assert!(found.ends_with(format!("-Users-x-repos-y/{id}.jsonl")));
        assert!(transcript_path_in(tmp.path(), "no-such-id").is_none());
        assert!(transcript_path_in(tmp.path(), "bad_id").is_none());
    }

    #[test]
    fn has_conversation_requires_an_assistant_line() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".claude/projects/-Users-x-repos-y");
        std::fs::create_dir_all(&dir).unwrap();
        let write = |id: &str, body: &str| {
            std::fs::write(dir.join(format!("{id}.jsonl")), body).unwrap();
        };

        let phantom = "11111111-aaaa-4abc-bbbb-000000000000";
        write(
            phantom,
            concat!(
                "{\"type\":\"mode\",\"mode\":\"normal\"}\n",
                "{\"type\":\"user\",\"message\":{\"content\":\"<command-name>/model</command-name>\"}}\n",
            ),
        );
        assert!(
            !transcript_has_conversation_in(tmp.path(), phantom),
            "meta-only（発話ゼロ）は継続対象でない"
        );

        let embedded = "22222222-aaaa-4abc-bbbb-000000000000";
        write(
            embedded,
            "{\"type\":\"attachment\",\"content\":\"{\\\"type\\\":\\\"assistant\\\"}\"}\n",
        );
        assert!(
            !transcript_has_conversation_in(tmp.path(), embedded),
            "埋め込み文字列は会話でない"
        );

        let real = "33333333-aaaa-4abc-bbbb-000000000000";
        write(
            real,
            concat!(
                "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n",
                "{\"type\":\"assistant\",\"message\":{\"content\":[]}}\n",
            ),
        );
        assert!(transcript_has_conversation_in(tmp.path(), real));

        assert!(!transcript_has_conversation_in(tmp.path(), "no-such-id"));
    }
}
