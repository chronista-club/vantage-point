use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct AgentInfo {
    pub name: String,
    pub description: String,
    /// chat 系 UI はこれで shell を除外する（作れても submit がエラーになる tab を出さない）。
    pub chat_capable: bool,
}

pub fn list_agents() -> Vec<AgentInfo> {
    let mut agents: Vec<AgentInfo> = crate::conversation::EngineKind::ALL
        .iter()
        // 完成度が整うまで vpcode の選択導線を一時的に隠す。既存 session の engine 認識は保持。
        .filter(|k| **k != crate::conversation::EngineKind::Vpcode)
        .map(|k| AgentInfo {
            name: k.agent_name().to_string(),
            description: k.description().to_string(),
            chat_capable: k.chat_capable(),
        })
        .collect();
    agents.push(AgentInfo {
        name: "shell".to_string(),
        description: "VP Agent: bare login shell 🤚 — shell のみ（旧 TheHand）".to_string(),
        chat_capable: false,
    });
    agents
}

pub(crate) async fn handle_stands_list() -> Result<serde_json::Value, String> {
    let agents = list_agents();
    // `+` メニューは押した瞬間にこの応答で描く。設定を同じ応答に載せれば、設定の到着順に依存しない。
    let new_pane = crate::settings_file::SettingsFile::load().new_pane_effective();
    Ok(serde_json::json!({ "agents": agents, "new_pane": new_pane }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_stands_returns_builtin() {
        let agents = list_agents();
        let names: Vec<&str> = agents.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "claude", "codex", "grok", "opencode", "agy", "muse", "bokka", "shell"
            ]
        );
        assert!(agents.iter().all(|s| !s.description.is_empty()));
    }

    #[test]
    fn chat_capable_follows_engine_capability_table() {
        let agents = list_agents();
        let cap = |name: &str| agents.iter().find(|s| s.name == name).unwrap().chat_capable;
        assert!(cap("claude"));
        assert!(cap("codex"));
        assert!(cap("grok"), "grok は常駐 AcpAgentHost（doc 42）");
        assert!(
            cap("opencode"),
            "opencode は grok と同じ常駐 AcpAgentHost（doc 43）"
        );
        assert!(cap("agy"), "agy は常駐 AcpAgentHost（doc 88）");
        assert!(!cap("shell"), "shell は engine なし（shell のみ）");
    }

    #[tokio::test]
    async fn stands_list_returns_stands_array() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let res = dispatch_repo_method(&state, "agents_list", serde_json::json!({}))
            .await
            .expect("agents_list dispatch");
        assert!(
            res.get("agents").map(|s| s.is_array()).unwrap_or(false),
            "agents_list は {{agents:[...]}} 形で返る: {res}"
        );
        assert_eq!(
            res["new_pane"],
            serde_json::to_value(crate::settings_file::SettingsFile::load().new_pane_effective())
                .unwrap(),
            "`+` メニュー用に設定の実効値も同じ応答で返す: {res}"
        );
    }
}
