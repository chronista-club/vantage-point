#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CcState {
    Idle,
    Busy,
    Waiting,
}

#[derive(Debug, Clone)]
pub(crate) struct CcSession {
    pub cwd: String,
    pub state: CcState,
}

/// 未知 status は Busy に倒す（誤 nudge より誤待機の方が無害 — tick で再判定される）。
pub(crate) fn parse_agents_json(raw: &str) -> Option<Vec<CcSession>> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let arr = v.as_array()?;
    let mut out = Vec::new();
    for item in arr {
        if item.get("kind").and_then(|k| k.as_str()) != Some("interactive") {
            continue;
        }
        let Some(cwd) = item.get("cwd").and_then(|c| c.as_str()) else {
            continue;
        };
        let state = match item.get("status").and_then(|s| s.as_str()) {
            Some("idle") => CcState::Idle,
            Some("waiting") => CcState::Waiting,
            _ => CcState::Busy,
        };
        out.push(CcSession {
            cwd: cwd.to_string(),
            state,
        });
    }
    Some(out)
}

pub(crate) fn state_for_cwd(sessions: &[CcSession], cwd: &str) -> Option<CcState> {
    sessions.iter().find(|s| s.cwd == cwd).map(|s| s.state)
}

/// delivery pulse を block しないよう 5s timeout。失敗は None（degraded fallback）。
pub(crate) async fn poll_cc_activity() -> Option<Vec<CcSession>> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new("claude")
            .args(["agents", "--json"])
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_agents_json(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_extracts_interactive_sessions() {
        let json = r#"[
            {"pid":null,"cwd":"/r/nexus","kind":"background","sessionId":"bg-1","state":"blocked","id":"x","name":"t"},
            {"pid":123,"cwd":"/r/vp","kind":"interactive","sessionId":"s-1","status":"idle"},
            {"pid":124,"cwd":"/r/nexus","kind":"interactive","sessionId":"s-2","status":"busy"},
            {"pid":125,"cwd":"/r/hub","kind":"interactive","sessionId":"s-3","status":"waiting"},
            {"pid":126,"cwd":"/r/odd","kind":"interactive","sessionId":"s-4","status":"brand-new-state"}
        ]"#;
        let sessions = parse_agents_json(json).expect("parse");
        assert_eq!(sessions.len(), 4, "interactive のみ (background は対象外)");
        assert_eq!(sessions[0].cwd, "/r/vp");
        assert_eq!(sessions[0].state, CcState::Idle);
        assert_eq!(sessions[1].state, CcState::Busy);
        assert_eq!(sessions[2].state, CcState::Waiting);
        assert_eq!(sessions[3].state, CcState::Busy);
    }

    #[test]
    fn parse_rejects_malformed() {
        assert!(parse_agents_json("not json").is_none());
        assert!(parse_agents_json(r#"{"agents":[]}"#).is_none());
        assert_eq!(parse_agents_json("[]").expect("空配列は valid").len(), 0);
    }

    #[test]
    fn activity_lookup_matches_by_cwd() {
        let sessions = vec![CcSession {
            cwd: "/r/vp".into(),
            state: CcState::Idle,
        }];
        assert_eq!(state_for_cwd(&sessions, "/r/vp"), Some(CcState::Idle));
        assert_eq!(state_for_cwd(&sessions, "/r/other"), None);
    }
}
