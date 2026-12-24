//! `control_request: get_context_usage` の応答 → Context メーターの値と内訳。
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ConversationEvent;

/// 内訳の 1 行。`kind` は `used`（合計に入る）/ `deferred`（未ロードで合計に入らない）/ `buffer` / `free`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCategory {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub tokens: u64,
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeContext {
    pub tokens: u64,
    pub window: u64,
    pub categories: Vec<ContextCategory>,
}

impl ClaudeContext {
    pub fn from_response(response: &Value) -> Option<Self> {
        // rawMaxTokens は CLI の percentage の分母（圧縮の方針で model の上限より小さいことがある）。
        let window = ["rawMaxTokens", "maxTokens"]
            .iter()
            .find_map(|key| response[*key].as_u64().filter(|n| *n > 0))?;
        let categories = response["categories"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let text = |key: &str| c[key].as_str().unwrap_or_default().to_string();
                Some(ContextCategory {
                    id: text("id"),
                    name: text("name"),
                    tokens: c["tokens"].as_u64()?,
                    kind: text("kind"),
                })
            })
            .collect();
        Some(Self {
            tokens: response["totalTokens"].as_u64()?,
            window,
            categories,
        })
    }

    pub fn event(&self) -> ConversationEvent {
        ConversationEvent::ContextUsage {
            context_tokens: self.tokens,
            context_window: self.window,
            turn_usage: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// claude 2.1.355 の応答（会話を `--resume` した直後）から、使う項目だけを抜いたもの。
    #[test]
    fn reads_total_window_and_categories() {
        let response = serde_json::json!({
            "categories": [
                {"id":"system_prompt","name":"System prompt","tokens":5747,"color":"promptBorder","kind":"used"},
                {"id":"system_tools","name":"System tools","tokens":9548,"color":"inactive","kind":"used"},
                {"id":"mcp_tools_deferred","name":"MCP tools (deferred)","tokens":224,"color":"inactive","isDeferred":true,"kind":"deferred"},
                {"id":"skills","name":"Skills","tokens":2644,"color":"warning","kind":"used"},
                {"id":"messages","name":"Messages","tokens":144603,"color":"purple_FOR_SUBAGENTS_ONLY","kind":"used"},
                {"id":"autocompact_buffer","name":"Autocompact buffer","tokens":33000,"color":"inactive","kind":"buffer"},
                {"id":"free_space","name":"Free space","tokens":804458,"color":"promptBorder","kind":"free"}
            ],
            "totalTokens": 162542, "maxTokens": 1000000, "rawMaxTokens": 900000, "percentage": 16
        });
        let context = ClaudeContext::from_response(&response).unwrap();
        assert_eq!((context.tokens, context.window), (162_542, 900_000));
        assert_eq!(context.categories.len(), 7);
        let used: u64 = context
            .categories
            .iter()
            .filter(|c| c.kind == "used")
            .map(|c| c.tokens)
            .sum();
        assert_eq!(used, context.tokens, "used の合計が全体と一致する");
    }

    #[test]
    fn unusable_response_is_ignored() {
        for response in [
            Value::Null,
            serde_json::json!({"totalTokens": 1}),
            serde_json::json!({"totalTokens": 1, "rawMaxTokens": 0}),
            serde_json::json!({"rawMaxTokens": 10}),
        ] {
            assert_eq!(ClaudeContext::from_response(&response), None, "{response}");
        }
    }
}
