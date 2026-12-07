//! resume 用の正本は切り詰めない。tool の呼び出しと結果の対が割れると engine に拒否される。

use std::path::Path;

use serde::{Deserialize, Serialize};

const STORE_DIR: &str = "vpcode_transcript";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEnvelope {
    pub id: String,
    pub prev: Option<String>,
    pub ts: u64,
    pub payload: serde_json::Value,
}

pub fn append_in(
    base: &Path,
    repo: &str,
    label: &str,
    envelope: &TranscriptEnvelope,
) -> std::io::Result<()> {
    super::jsonl_store::append_in(base, STORE_DIR, repo, label, envelope)
}

pub fn load_in(base: &Path, repo: &str, label: &str) -> Vec<TranscriptEnvelope> {
    super::jsonl_store::read_all_in(base, STORE_DIR, repo, label)
}

// messages の無い payload は拡張用として読み飛ばし、resume を壊さない。
pub fn load_messages_in(base: &Path, repo: &str, label: &str) -> Vec<serde_json::Value> {
    load_in(base, repo, label)
        .into_iter()
        .filter_map(|env| match env.payload.get("messages") {
            Some(serde_json::Value::Array(msgs)) => Some(msgs.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

pub fn last_id_in(base: &Path, repo: &str, label: &str) -> Option<String> {
    load_in(base, repo, label).into_iter().last().map(|e| e.id)
}

pub fn clear_in(base: &Path, repo: &str, label: &str) -> std::io::Result<()> {
    super::jsonl_store::clear_in(base, STORE_DIR, repo, label)
}

pub fn append(repo: &str, label: &str, envelope: &TranscriptEnvelope) -> std::io::Result<()> {
    append_in(&crate::config::vp_state_dir(), repo, label, envelope)
}

pub fn load_messages(repo: &str, label: &str) -> Vec<serde_json::Value> {
    load_messages_in(&crate::config::vp_state_dir(), repo, label)
}

pub fn last_id(repo: &str, label: &str) -> Option<String> {
    last_id_in(&crate::config::vp_state_dir(), repo, label)
}

pub fn clear(repo: &str, label: &str) -> std::io::Result<()> {
    clear_in(&crate::config::vp_state_dir(), repo, label)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(id: &str, prev: Option<&str>, msgs: serde_json::Value) -> TranscriptEnvelope {
        TranscriptEnvelope {
            id: id.to_string(),
            prev: prev.map(str::to_string),
            ts: 1,
            payload: serde_json::json!({ "messages": msgs }),
        }
    }

    #[test]
    fn flatten_messages_in_arrival_order_and_restore_chain() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let m1 = serde_json::json!([
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "hello"},
        ]);
        let m2 = serde_json::json!([
            {"role": "assistant", "tool_calls": [{"id": "t1"}]},
            {"role": "tool", "tool_call_id": "t1", "content": "ok"},
        ]);
        append_in(tmp.path(), "vp", "main#2", &env("e1", None, m1)).expect("a1");
        append_in(tmp.path(), "vp", "main#2", &env("e2", Some("e1"), m2)).expect("a2");

        let flat = load_messages_in(tmp.path(), "vp", "main#2");
        assert_eq!(flat.len(), 4, "flush 2 本の messages が平坦に連結される");
        assert_eq!(flat[0]["role"], "user");
        assert_eq!(flat[3]["role"], "tool", "到着順が保たれる");
        assert!(flat.iter().all(|m| m.get("payload").is_none()));

        assert_eq!(
            last_id_in(tmp.path(), "vp", "main#2").as_deref(),
            Some("e2")
        );
    }

    #[test]
    fn skips_payload_without_messages_and_clear_is_idempotent() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let odd = TranscriptEnvelope {
            id: "x".into(),
            prev: None,
            ts: 1,
            payload: serde_json::json!({ "future_field": true }),
        };
        append_in(tmp.path(), "vp", "lead", &odd).expect("a");
        assert!(load_messages_in(tmp.path(), "vp", "lead").is_empty());
        clear_in(tmp.path(), "vp", "lead").expect("clear");
        clear_in(tmp.path(), "vp", "lead").expect("clear 冪等");
    }
}
