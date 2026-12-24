//! turn を起こさない `control_request`（`file_suggestions` / `mcp_*`）の応答の読み取り。
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_ERROR_CHARS: usize = 300;

/// `mcp_status` の 1 件。応答の `config`（env・ヘッダ・起動引数）は秘密値を含み得るので写さない。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerStatus {
    pub name: String,
    /// `connected` / `failed` / `needs-auth` / `pending` / `disabled`。
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default)]
    pub tools: usize,
}

pub(crate) fn mcp_servers(response: &Value) -> Option<Vec<McpServerStatus>> {
    let servers = response["mcpServers"].as_array()?;
    Some(
        servers
            .iter()
            .filter_map(|s| {
                let text = |key: &str| s[key].as_str().filter(|t| !t.is_empty());
                Some(McpServerStatus {
                    name: text("name")?.to_string(),
                    status: text("status")?.to_string(),
                    error: text("error").map(|e| e.chars().take(MAX_ERROR_CHARS).collect()),
                    scope: text("scope").map(str::to_string),
                    tools: s["tools"].as_array().map_or(0, Vec::len),
                })
            })
            .collect(),
    )
}

/// 候補の path（ディレクトリは末尾 `/`）。cwd の外は絶対 path で届く。
pub(crate) fn suggested_paths(response: &Value) -> Option<Vec<String>> {
    let items = response["suggestions"].as_array()?;
    Some(
        items
            .iter()
            .filter_map(|s| s["path"].as_str())
            .filter(|p| !p.is_empty() && !p.chars().any(char::is_control))
            .map(str::to_string)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// claude 2.1.355 の応答の形。
    #[test]
    fn mcp_status_drops_the_config_that_may_hold_secrets() {
        let servers = mcp_servers(&json!({"mcpServers": [
            {"name": "good", "status": "connected", "serverInfo": {"name": "good", "version": "1"},
             "config": {"type": "stdio", "command": "x", "env": {"TOKEN": "s3cret"}},
             "transport": "stdio", "scope": "project", "source": "project",
             "tools": [{"name": "ping", "annotations": {}}]},
            {"name": "broken", "status": "failed", "error": "ENOENT", "config": {}},
            {"status": "failed"}
        ]}))
        .unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!((servers[0].tools, servers[1].tools), (1, 0));
        assert_eq!(servers[1].error.as_deref(), Some("ENOENT"));
        assert!(!serde_json::to_string(&servers).unwrap().contains("s3cret"));
        assert_eq!(mcp_servers(&json!({})), None);
    }

    #[test]
    fn suggestions_keep_the_order_of_the_cli() {
        let response = json!({"suggestions": [
            {"path": "docs/日本語 メモ.md"}, {"path": "src/"}, {"path": "a\nb"}, {}
        ], "cwd": "/x"});
        assert_eq!(
            suggested_paths(&response).unwrap(),
            ["docs/日本語 メモ.md", "src/"]
        );
        assert_eq!(suggested_paths(&json!({})), None);
    }
}
