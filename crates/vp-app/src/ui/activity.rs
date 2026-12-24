//! 表示用の活動語。権限や flow の判定には使わず、自由文の一部からも推測しない。
use crate::chat::model::{ChatItem, ChatState, SubagentTaskView};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Activity {
    Thinking,
    Exploring,
    Implementing,
    Testing,
    Checking,
    Reviewing,
    Waiting,
}

impl Activity {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Thinking => "thinking",
            Self::Exploring => "exploring",
            Self::Implementing => "implementing",
            Self::Testing => "testing",
            Self::Checking => "checking",
            Self::Reviewing => "reviewing",
            Self::Waiting => "waiting",
        }
    }

    pub(crate) fn reported(word: &str) -> Option<Self> {
        use Activity::*;
        [
            Thinking,
            Exploring,
            Implementing,
            Testing,
            Checking,
            Reviewing,
            Waiting,
        ]
        .into_iter()
        .find(|a| a.label() == word)
    }
}

fn command(line: &str) -> Option<Activity> {
    let line = line.trim();
    let word = line.split_whitespace().next()?;
    let program = word.rsplit('/').next()?;
    if matches!(program, "zsh" | "bash" | "sh") {
        let rest = line[word.len()..].trim_start();
        let flag = rest.split_whitespace().next()?;
        if !matches!(flag, "-c" | "-lc") {
            return None;
        }
        let body = rest[flag.len()..].trim();
        let body = body
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .or_else(|| body.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
            .unwrap_or(body);
        return simple_command(body);
    }
    simple_command(line)
}

fn simple_command(line: &str) -> Option<Activity> {
    use Activity::*;
    if line.contains([';', '|', '&', '\n']) {
        return None;
    }
    let mut words = line.split_whitespace();
    let mut exe = words.next()?;
    if exe == "taskpolicy" && words.next() == Some("-c") && words.next() == Some("utility") {
        exe = words.next()?;
    }
    let exe = exe.rsplit('/').next()?;
    let mut arg = words.next();
    if matches!(exe, "mise" | "bun" | "npm" | "pnpm") && arg == Some("run") {
        arg = words.next();
    }
    match (exe, arg) {
        ("cargo" | "mbx" | "mise" | "npm" | "bun" | "pnpm" | "go", Some("test" | "nextest"))
        | ("pytest" | "vitest" | "jest", _) => Some(Testing),
        (
            "cargo" | "mbx" | "mise" | "npm" | "bun" | "pnpm",
            Some("check" | "clippy" | "lint" | "typecheck" | "fmt"),
        ) => Some(Checking),
        ("codex", Some("review")) => Some(Reviewing),
        ("rg" | "grep" | "fd" | "ls" | "cat", _)
        | ("git", Some("log" | "show" | "diff" | "status")) => Some(Exploring),
        ("gh", Some("pr" | "run")) if words.any(|w| matches!(w, "--watch" | "watch")) => {
            Some(Waiting)
        }
        _ => None,
    }
}

fn tool(name: &str) -> Option<Activity> {
    use Activity::*;
    match name {
        "Read"
        | "Grep"
        | "Glob"
        | "read_file"
        | "list_dir"
        | "web_search"
        | "search_file_content" => Some(Exploring),
        "Edit" | "Write" | "MultiEdit" | "apply_patch" | "write_file" | "replace" => {
            Some(Implementing)
        }
        "wait_agent" | "wait" => Some(Waiting),
        "review" | "code_review" => Some(Reviewing),
        "test" | "run_tests" => Some(Testing),
        "lint" | "typecheck" | "check" => Some(Checking),
        _ => None,
    }
}

pub(crate) fn current(chat: &ChatState) -> Option<Activity> {
    current_with_tool(chat).0
}

/// 現ターンの活動語と、稼働中の先頭ツール名（subagent 起動ツールより親ツールを優先）を同じ走査で返す。
pub(crate) fn current_with_tool(chat: &ChatState) -> (Option<Activity>, Option<&str>) {
    if !chat.is_streaming {
        return (None, None);
    }
    // 本文を出さない思考は、token の概算だけが届く。
    if chat.claude_live.is_thinking() {
        return (Some(Activity::Thinking), None);
    }
    // 子の開始行と完了済みの並列ツールを飛ばす。前の思考断片は再表示しない。
    if matches!(
        chat.current_turn_items().next(),
        Some(ChatItem::Thinking { .. })
    ) {
        return (Some(Activity::Thinking), None);
    }
    let mut subagent_tool: Option<&str> = None;
    for item in chat.current_turn_items() {
        let ChatItem::Tool {
            name,
            input,
            done: false,
            interrupted: false,
            task,
            subagent,
            ..
        } = item
        else {
            continue;
        };
        if crate::chat::model::AGENT_TOOL_NAMES.contains(&name.as_str())
            || task.is_some()
            || !subagent.is_empty()
        {
            subagent_tool = subagent_tool.or(Some(name.as_str()));
            continue;
        }
        let act = match name.as_str() {
            "shell" | "Bash" | "bash" | "run_command" | "exec_command" => input
                .get("command")
                .or_else(|| input.get("CommandLine"))
                .and_then(|v| v.as_str())
                .and_then(command),
            _ => tool(name),
        };
        return (act, Some(name.as_str()));
    }
    (None, subagent_tool)
}

pub(crate) fn child(task: &SubagentTaskView) -> Option<Activity> {
    if task.status != "running" {
        return None;
    }
    // last_tool_name は完了後も残る履歴。親から確認できる子の役割だけを使う。
    match task.subagent_type.as_deref()?.to_ascii_lowercase().as_str() {
        "reviewer" | "code_reviewer" | "code-reviewer" | "moody-blues" => Some(Activity::Reviewing),
        "explorer" | "explore" => Some(Activity::Exploring),
        "checker" | "sticky-fingers" => Some(Activity::Checking),
        "tester" => Some(Activity::Testing),
        "implementer" => Some(Activity::Implementing),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn activity_projection_uses_executable_not_arbitrary_arguments() {
        for (line, expected) in [
            ("cargo test", Some(Activity::Testing)),
            ("taskpolicy -c utility mbx clippy", Some(Activity::Checking)),
            ("codex review", Some(Activity::Reviewing)),
            ("gh pr checks 1 --watch", Some(Activity::Waiting)),
            ("rg 'review'", Some(Activity::Exploring)),
            ("echo cargo test", None),
            ("cargo check && cargo test", None),
        ] {
            assert_eq!(command(line), expected, "{line}");
        }
    }
}

#[cfg(test)]
mod concurrency {
    use super::*;
    use serde_json::json;
    #[test]
    fn activity_projection_live_history_retains_role() {
        let mut chat = ChatState::new();
        chat.fold_event(&json!({"kind":"codex_history","thread_id":"thread","in_flight":true,"events":[
            {"kind":"tool_call","id":"c","name":"Agent","input":{}},
            {"kind":"subagent_task","parent_tool_use_id":"c","task_id":"a","status":"running","subagent_type":"reviewer"},
            {"kind":"tool_call","id":"w","name":"wait_agent","input":{}}
        ]}));
        let rows = chat.subagent_overviews(crate::chat::model::SubagentListFilter::Running);
        assert_eq!(rows[0].subagent_type.as_deref(), Some("reviewer"));
        assert_eq!(current(&chat), Some(Activity::Waiting));
    }

    #[test]
    fn activity_projection_closed_thought_stays_closed() {
        let mut chat = ChatState::new();
        chat.fold_event(&json!({"kind":"thought_chunk","text":"old"}));
        chat.fold_event(&json!({"kind":"turn_completed"}));
        chat.is_streaming = true;
        assert_eq!(current(&chat), None);
        chat.fold_event(&json!({"kind":"thought_chunk","text":"new"}));
        assert_eq!(current(&chat), Some(Activity::Thinking));
    }

    #[test]
    fn activity_projection_parallel_tools_and_subagents_do_not_hide_the_parent() {
        let mut chat = ChatState::default();
        chat.fold_event(
            &json!({"kind":"tool_call","id":"p","name":"shell","input":{"command":"cargo test"}}),
        );
        chat.fold_event(&json!({"kind":"tool_call","id":"c","name":"Agent"}));
        assert_eq!(current(&chat), Some(Activity::Testing));
        chat.fold_event(&json!({"kind":"tool_call","id":"f","name":"Read"}));
        assert_eq!(current(&chat), Some(Activity::Exploring));
        chat.fold_event(&json!({"kind":"tool_call_update","tool_use_id":"f"}));
        assert_eq!(current(&chat), Some(Activity::Testing));
        chat.fold_event(&json!({"kind":"turn_completed"}));
        chat.fold_event(&json!({"kind":"message_chunk","text":"next"}));
        assert_eq!(current(&chat), None);
    }
}
