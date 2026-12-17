use super::state::RepoState;

/// bare `"agent"` を `agent@<repo>` に揃える防御層。bare のままだと qualified 宛の返信と一致せず届かない。
fn normalize_agent_addr(addr: &str, self_repo: &str) -> String {
    if addr == "agent" {
        format!("agent@{}", self_repo)
    } else {
        addr.to_string()
    }
}

/// `agent` 指定があるときの `agent_id: "agent"` は sublane 文脈を潰さないよう `agent` に譲る。
fn resolve_relay_query_agent(payload: &serde_json::Value, self_repo: &str) -> Option<String> {
    let fallback_agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_agent = payload
        .get("agent_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && (*s != "agent" || fallback_agent.is_none()))
        .or(fallback_agent)?;
    if raw_agent == "vp-cli"
        || raw_agent.chars().any(char::is_whitespace)
        || raw_agent.starts_with('/')
        || raw_agent.ends_with('/')
        || raw_agent.starts_with('@')
        || raw_agent.ends_with('@')
        || raw_agent.contains("//")
        || raw_agent.contains("@/")
        || raw_agent.matches('@').count() > 1
    {
        return None;
    }
    let normalized = normalize_agent_addr(raw_agent, self_repo);
    let canonical =
        crate::capability::wiremsg_store::WireMessage::canonicalize_query_agent(&normalized);
    if canonical.is_empty()
        || canonical == "vp-cli"
        || canonical.ends_with('@')
        || canonical.ends_with('/')
    {
        None
    } else {
        Some(canonical)
    }
}

pub(crate) async fn handle_wire_send(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let from = payload
        .get("from")
        .and_then(|v| v.as_str())
        .map(|s| normalize_agent_addr(s, &state.repo_name))
        .ok_or_else(|| "wire_send: 'from' required".to_string())?;
    let to: Vec<String> = payload
        .get("to")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| normalize_agent_addr(s, &state.repo_name))
                .collect()
        })
        .unwrap_or_default();
    let mut forwarded = serde_json::json!({
        "from": from,
        "to": to,
    });
    if let Some(body) = payload.get("body") {
        forwarded["body"] = body.clone();
    }
    if let Some(reply_to) = payload.get("reply_to") {
        forwarded["reply_to"] = reply_to.clone();
    }
    super::daemon_wire::call("/api/wire/send", forwarded).await
}

pub(crate) async fn handle_wire_recv(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let agent = resolve_relay_query_agent(&payload, &state.repo_name)
        .ok_or_else(|| "wire_recv: 'agent' required".to_string())?;
    let timeout = payload.get("timeout").and_then(|v| v.as_u64()).unwrap_or(5);
    super::daemon_wire::call(
        "/api/wire/recv",
        serde_json::json!({ "agent": agent, "timeout": timeout }),
    )
    .await
}

pub(crate) async fn handle_wire_thread(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let _ = state;
    let message_id = payload
        .get("message_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_thread: 'message_id' required".to_string())?;
    super::daemon_wire::call(
        "/api/wire/thread",
        serde_json::json!({ "message_id": message_id }),
    )
    .await
}

pub(crate) async fn handle_wire_latest_msg(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .map(|s| normalize_agent_addr(s, &state.repo_name))
        .ok_or_else(|| "wire_latest_msg: 'agent' required".to_string())?;
    super::daemon_wire::call(
        "/api/wire/latest-msg",
        serde_json::json!({ "agent": agent }),
    )
    .await
}

pub(crate) async fn handle_wire_needs_user_pending(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .map(|s| normalize_agent_addr(s, &state.repo_name))
        .ok_or_else(|| "wire_needs_user_pending: 'agent' required".to_string())?;
    super::daemon_wire::call(
        "/api/wire/needs-user-pending",
        serde_json::json!({ "agent": agent }),
    )
    .await
}

pub(crate) async fn handle_wire_unread_count(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let agent = resolve_relay_query_agent(&payload, &state.repo_name)
        .ok_or_else(|| "wire_unread_count: 'agent' required".to_string())?;
    super::daemon_wire::call(
        "/api/wire/unread-count",
        serde_json::json!({ "agent": agent }),
    )
    .await
}

pub(crate) async fn handle_wire_ack(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let message_id = payload
        .get("message_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_ack: 'message_id' required".to_string())?;
    let agent = resolve_relay_query_agent(&payload, &state.repo_name)
        .ok_or_else(|| "wire_ack: 'agent' required".to_string())?;
    super::daemon_wire::call(
        "/api/wire/ack",
        serde_json::json!({ "message_id": message_id, "agent": agent }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::{normalize_agent_addr, resolve_relay_query_agent};
    use serde_json::json;

    #[test]
    fn normalize_bare_agent_to_qualified() {
        assert_eq!(normalize_agent_addr("agent", "vp"), "agent@vp");
    }

    #[test]
    fn normalize_keeps_qualified_and_other_addrs() {
        assert_eq!(normalize_agent_addr("agent@vp", "vp"), "agent@vp");
        assert_eq!(normalize_agent_addr("agent@other", "vp"), "agent@other");
        assert_eq!(normalize_agent_addr("agent@vp/sub", "vp"), "agent@vp/sub");
        assert_eq!(normalize_agent_addr("board@vp", "vp"), "board@vp");
    }

    #[test]
    fn resolve_relay_query_agent_trims_both_fields_and_prioritizes_agent_id() {
        assert_eq!(
            resolve_relay_query_agent(
                &json!({"agent": "agent@vantage-point", "agent_id": "creo-memories/lane/lead"}),
                "vantage-point"
            )
            .as_deref(),
            Some("agent@creo-memories")
        );
        assert_eq!(
            resolve_relay_query_agent(
                &json!({"agent": "  creo-memories  ", "agent_id": "   "}),
                "vantage-point"
            )
            .as_deref(),
            Some("agent@creo-memories")
        );
        assert_eq!(
            resolve_relay_query_agent(&json!({"agent": "agent"}), "vantage-point").as_deref(),
            Some("agent@vantage-point")
        );
        assert_eq!(
            resolve_relay_query_agent(
                &json!({"agent": "agent@vantage-point/sub1", "agent_id": "agent"}),
                "vantage-point"
            )
            .as_deref(),
            Some("agent@vantage-point/sub1")
        );
        assert_eq!(
            resolve_relay_query_agent(&json!({"agent": "   "}), "vantage-point"),
            None
        );
        assert_eq!(
            resolve_relay_query_agent(&json!({"agent_id": ""}), "vantage-point"),
            None
        );
        for invalid in [
            "vp-cli",
            "/bad",
            "bad/",
            "@bad",
            "bad@",
            "a//b",
            "agent@/lead",
            "a@b@c",
            "creo-memories /lead",
            "foo bar",
        ] {
            assert_eq!(
                resolve_relay_query_agent(&json!({"agent_id": invalid}), "vantage-point"),
                None,
                "invalid agent_id should be rejected: {invalid}"
            );
        }

        assert_eq!(
            resolve_relay_query_agent(
                &json!({"agent_id": "ses_1CXK2Q8WPAUUueD7jdRJCt"}),
                "vantage-point"
            )
            .as_deref(),
            Some("ses_1CXK2Q8WPAUUueD7jdRJCt")
        );
        assert_eq!(
            resolve_relay_query_agent(&json!({"agent_id": "agy@JCt"}), "vantage-point").as_deref(),
            Some("agy@JCt")
        );
    }
}
