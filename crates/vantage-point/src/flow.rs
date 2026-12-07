use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum DiffTier {
    A,
    B,
    C,
}

#[derive(Debug, Clone)]
pub struct DiffFileStat {
    pub path: String,
    pub insertions: usize,
    pub deletions: usize,
    pub binary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffClassification {
    pub tier: DiffTier,
    pub reasons: Vec<String>,
    pub review_required: String,
    pub pr_mode: String,
    pub merge_authority: String,
    pub changed_files: usize,
    pub insertions: usize,
    pub deletions: usize,
}

pub fn classify_diff(files: &[DiffFileStat]) -> Option<DiffClassification> {
    if files.is_empty() {
        return None;
    }
    let mut reasons: Vec<String> = files
        .iter()
        .filter_map(|f| risky_diff_path(&f.path).map(|reason| format!("{reason} ({})", f.path)))
        .collect();
    let implementation: Vec<_> = files
        .iter()
        .filter(|f| !is_diff_support_file(&f.path))
        .collect();
    let impl_lines: usize = implementation
        .iter()
        .map(|f| f.insertions + f.deletions)
        .sum();
    if implementation.len() >= 6 || impl_lines > 300 {
        reasons.push(format!(
            "大規模な実装変更 ({} impl files, {} lines)",
            implementation.len(),
            impl_lines
        ));
    }
    let tier = if !reasons.is_empty() {
        DiffTier::C
    } else if implementation.is_empty() {
        reasons.push("ドキュメント・テスト専用ファイルのみ".into());
        DiffTier::A
    } else if implementation.len() == 1 && impl_lines <= 80 && !implementation[0].binary {
        reasons.push(format!(
            "単一実装ファイルの局所変更 (1 impl file, +{}/-{} lines)",
            implementation[0].insertions, implementation[0].deletions
        ));
        DiffTier::A
    } else {
        reasons.push(format!(
            "複数実装ファイル・大きな変更・行数不明の binary ({} impl files, {} lines)",
            implementation.len(),
            impl_lines
        ));
        DiffTier::B
    };
    let (review, pr, authority) = match tier {
        DiffTier::A => ("none", "ready", "lead"),
        DiffTier::B => ("moody-blues", "ready", "lead"),
        DiffTier::C => ("santa", "draft", "user"),
    };
    Some(DiffClassification {
        tier,
        reasons,
        review_required: review.into(),
        pr_mode: pr.into(),
        merge_authority: authority.into(),
        changed_files: files.len(),
        insertions: files.iter().map(|f| f.insertions).sum(),
        deletions: files.iter().map(|f| f.deletions).sum(),
    })
}

fn risky_diff_path(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if path.starts_with("crates/vantage-point/src/daemon/") {
        Some("daemon lifecycle に触れている")
    } else if path.starts_with("crates/vantage-point/src/protocol/")
        || matches!(
            path,
            "crates/vp-app/src/daemon_wire.rs"
                | "crates/vantage-point/src/capability/wiremsg_store.rs"
        )
    {
        Some("protocol / wire の形に触れている")
    } else if path.starts_with("vendor/") || path == "Cargo.toml" {
        Some("共有依存・複数 repo の境界に触れている")
    } else if path.starts_with(".mise/tasks/app/swap")
        || path.starts_with(".mise/tasks/release/")
        || path.starts_with(".github/workflows/")
        || matches!(name, "AGENTS.md" | "CLAUDE.md")
    {
        Some("安全装置・出荷パイプライン・エージェント規約に触れている")
    } else if matches!(
        path,
        "crates/vantage-point/src/lane/session_registry.rs"
            | "crates/vantage-point/src/settings_file.rs"
    ) {
        Some("永続化スキーマ・設定正本に触れている")
    } else if matches!(
        path,
        "crates/vantage-point/src/roto_setup_sync.rs"
            | "crates/vantage-point/src/roto_setup_lnx.rs"
            | "crates/vantage-point/src/commands/midi.rs"
            | "crates/vantage-point/src/roto_midi.rs"
            | "crates/vantage-point/src/nanokontrol_sysex.rs"
            | "crates/vantage-point/src/midi_use.rs"
            | "crates/vantage-point/src/devices.rs"
    ) {
        Some("実機への書き込み経路に触れている")
    } else {
        None
    }
}

fn is_diff_support_file(path: &str) -> bool {
    path.starts_with("docs/")
        || path.ends_with(".md")
        || path.ends_with(".test.ts")
        || path.ends_with(".test.tsx")
        || path
            .split('/')
            .any(|p| matches!(p, "tests" | "testdata" | "fixtures"))
}

#[cfg(test)]
#[path = "flow/diff_tests.rs"]
mod diff_tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlowState {
    Idle,
    Working,
    HitlPending,
    AwaitingUser,
    Completed,
    Stuck,
}

impl FlowState {
    pub fn label(self) -> &'static str {
        match self {
            FlowState::Idle => "⏸ idle",
            FlowState::Working => "🤖 auto-running",
            FlowState::HitlPending => "🤝 hitl-pending",
            FlowState::AwaitingUser => "🙋 needs-you",
            FlowState::Completed => "✅ completed",
            FlowState::Stuck => "⚠ stuck",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowStateDerivation {
    pub state: FlowState,
    pub control_surrender: bool,
    pub state_reason: String,
    pub last_state_transition_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgDirection {
    FromSub,
    FromLead,
}

#[derive(Debug, Clone)]
pub struct LatestMsgView {
    pub from_addr: String,
    pub body_kind: Option<String>,
    pub created_at_ms: i64,
}

impl LatestMsgView {
    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        let from_addr = value.get("from")?.as_str()?.to_string();
        let body_kind = value
            .pointer("/body/kind")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let created_at_ms = value
            .get("created_at")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        Some(Self {
            from_addr,
            body_kind,
            created_at_ms,
        })
    }

    fn direction(&self, sub_addr: &str) -> MsgDirection {
        let from_canon = crate::capability::wiremsg_store::WireMessage::canonicalize_query_agent(
            &self.from_addr,
        );
        let sub_canon =
            crate::capability::wiremsg_store::WireMessage::canonicalize_query_agent(sub_addr);
        if from_canon == sub_canon {
            MsgDirection::FromSub
        } else {
            MsgDirection::FromLead
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SubStatusView {
    pub dirty: bool,
    pub has_commit: bool,
}

impl SubStatusView {
    pub fn from_json(value: &serde_json::Value) -> Self {
        let dirty_count = value
            .get("dirty_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let last_commit = value
            .get("last_commit")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty() && *s != "-");
        Self {
            dirty: dirty_count > 0,
            has_commit: last_commit.is_some(),
        }
    }
}

pub fn derive_flow_state(
    latest: Option<&LatestMsgView>,
    sub_status: SubStatusView,
    sub_addr: &str,
    pending_needs_user: Option<&LatestMsgView>,
) -> FlowStateDerivation {
    // 後続の progress で latest が変わっても、未 ack のユーザ回答待ちを消さない。
    if let Some(nu) = pending_needs_user {
        return FlowStateDerivation {
            state: FlowState::AwaitingUser,
            control_surrender: false,
            state_reason: "sub posted needs_user, awaiting the user's answer (unacked)".to_string(),
            last_state_transition_at: Some(nu.created_at_ms),
        };
    }

    let Some(m) = latest else {
        return FlowStateDerivation {
            state: FlowState::Idle,
            control_surrender: true,
            state_reason: "no wire activity yet".to_string(),
            last_state_transition_at: None,
        };
    };

    let dir = m.direction(sub_addr);
    let kind_normalized = m
        .body_kind
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let kind = kind_normalized.as_str();

    let (state, reason) = match (dir, kind, sub_status.dirty, sub_status.has_commit) {
        (MsgDirection::FromSub, "question", _, _) => (
            FlowState::HitlPending,
            "sub posted question, awaiting root reply".to_string(),
        ),
        (MsgDirection::FromSub, "complete" | "completion" | "done" | "ready", _, _) => {
            (FlowState::Completed, "sub reported complete".to_string())
        }
        (MsgDirection::FromLead, "task", _, _) => (
            FlowState::Working,
            "root sent task, sub not yet replied".to_string(),
        ),
        (MsgDirection::FromLead, _, true, false) => (
            FlowState::Stuck,
            format!(
                "root {} but sub has dirty changes and no commit",
                if kind.is_empty() { "msg" } else { kind }
            ),
        ),
        (MsgDirection::FromSub, "ack" | "decision" | "request", _, _) => (
            FlowState::Working,
            format!("sub posted {kind}, working autonomously"),
        ),
        (MsgDirection::FromLead, "approve" | "modify" | "clarify", _, _) => (
            FlowState::Working,
            format!("root replied {kind}, sub resumes"),
        ),
        _ => (
            FlowState::Working,
            format!(
                "fallback (dir={:?}, kind={kind}, dirty={}, has_commit={})",
                dir, sub_status.dirty, sub_status.has_commit
            ),
        ),
    };

    let control_surrender =
        matches!(state, FlowState::Working | FlowState::Completed) && dir == MsgDirection::FromSub;

    FlowStateDerivation {
        state,
        control_surrender,
        state_reason: reason,
        last_state_transition_at: Some(m.created_at_ms),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lead_msg(kind: &str) -> LatestMsgView {
        LatestMsgView {
            from_addr: "agent@vp".to_string(),
            body_kind: Some(kind.to_string()),
            created_at_ms: 1_000,
        }
    }
    fn sub_msg(kind: &str) -> LatestMsgView {
        LatestMsgView {
            from_addr: "agent@vp/feat".to_string(),
            body_kind: Some(kind.to_string()),
            created_at_ms: 2_000,
        }
    }
    const SUB_ADDR: &str = "agent@vp/feat";

    #[test]
    fn idle_when_no_wire_activity() {
        let d = derive_flow_state(None, SubStatusView::default(), SUB_ADDR, None);
        assert_eq!(d.state, FlowState::Idle);
        assert!(d.control_surrender, "Idle は control 手放し済");
        assert!(d.last_state_transition_at.is_none());
    }

    #[test]
    fn working_when_main_task_only() {
        let m = lead_msg("task");
        let d = derive_flow_state(Some(&m), SubStatusView::default(), SUB_ADDR, None);
        assert_eq!(d.state, FlowState::Working);
        assert!(
            !d.control_surrender,
            "root task 直後は sub 側 ack 待ち、 control 未 surrender"
        );
    }

    #[test]
    fn hitl_pending_when_sub_question() {
        let m = sub_msg("question");
        let d = derive_flow_state(Some(&m), SubStatusView::default(), SUB_ADDR, None);
        assert_eq!(d.state, FlowState::HitlPending);
        assert!(!d.control_surrender, "HitlPending は root 介入待ち");
    }

    #[test]
    fn completed_when_sub_complete() {
        let m = sub_msg("complete");
        let d = derive_flow_state(Some(&m), SubStatusView::default(), SUB_ADDR, None);
        assert_eq!(d.state, FlowState::Completed);
        assert!(
            d.control_surrender,
            "Completed は sub が control 保持したまま"
        );
    }

    #[test]
    fn completed_accepts_case_and_whitespace_synonyms() {
        for syn in ["completion", "Completion", " done ", "READY", "ready"] {
            let m = sub_msg(syn);
            let d = derive_flow_state(Some(&m), SubStatusView::default(), SUB_ADDR, None);
            assert_eq!(d.state, FlowState::Completed, "synonym={syn}");
            assert!(d.control_surrender, "synonym={syn}");
        }
    }

    #[test]
    fn stuck_when_main_msg_then_dirty_no_commit() {
        let m = lead_msg("modify");
        let s = SubStatusView {
            dirty: true,
            has_commit: false,
        };
        let d = derive_flow_state(Some(&m), s, SUB_ADDR, None);
        assert_eq!(d.state, FlowState::Stuck);
    }

    #[test]
    fn working_when_sub_ack_or_decision_or_request() {
        for k in ["ack", "decision", "request"] {
            let m = sub_msg(k);
            let d = derive_flow_state(Some(&m), SubStatusView::default(), SUB_ADDR, None);
            assert_eq!(d.state, FlowState::Working, "kind={k}");
            assert!(
                d.control_surrender,
                "sub 側 from = control surrender 中: {k}"
            );
        }
    }

    #[test]
    fn working_when_main_approve_or_modify_or_clarify() {
        for k in ["approve", "modify", "clarify"] {
            let m = lead_msg(k);
            let d = derive_flow_state(Some(&m), SubStatusView::default(), SUB_ADDR, None);
            assert_eq!(d.state, FlowState::Working, "kind={k}");
            assert!(!d.control_surrender, "root reply 直後: {k}");
        }
    }

    #[test]
    fn last_state_transition_at_returns_msg_created_at() {
        let m = sub_msg("ack");
        let d = derive_flow_state(Some(&m), SubStatusView::default(), SUB_ADDR, None);
        assert_eq!(d.last_state_transition_at, Some(2_000));
    }

    #[test]
    fn awaiting_user_when_pending_needs_user() {
        let nu = sub_msg("needs_user");
        let d = derive_flow_state(None, SubStatusView::default(), SUB_ADDR, Some(&nu));
        assert_eq!(d.state, FlowState::AwaitingUser);
        assert!(!d.control_surrender, "AwaitingUser はユーザ介入待ち");
        assert_eq!(
            d.last_state_transition_at,
            Some(2_000),
            "遷移時刻は needs_user wire の created_at"
        );
    }

    #[test]
    fn awaiting_user_takes_priority_over_latest_cascade() {
        let nu = LatestMsgView {
            from_addr: SUB_ADDR.to_string(),
            body_kind: Some("needs_user".to_string()),
            created_at_ms: 1_500,
        };
        for k in ["ack", "complete", "decision"] {
            let latest = sub_msg(k);
            let d = derive_flow_state(Some(&latest), SubStatusView::default(), SUB_ADDR, Some(&nu));
            assert_eq!(d.state, FlowState::AwaitingUser, "latest kind={k} でも優先");
            assert_eq!(d.last_state_transition_at, Some(1_500));
        }
    }

    #[test]
    fn needs_user_ack_clears_awaiting_user() {
        let latest = sub_msg("needs_user");
        let d = derive_flow_state(Some(&latest), SubStatusView::default(), SUB_ADDR, None);
        assert_eq!(d.state, FlowState::Working);
    }

    #[test]
    fn label_returns_emoji() {
        assert!(FlowState::Idle.label().contains("idle"));
        assert!(FlowState::Working.label().contains("auto-running"));
        assert!(FlowState::HitlPending.label().contains("hitl-pending"));
        assert!(FlowState::AwaitingUser.label().contains("needs-you"));
        assert!(FlowState::Completed.label().contains("completed"));
        assert!(FlowState::Stuck.label().contains("stuck"));
    }

    #[test]
    fn flow_state_serde_is_snake_case() {
        assert_eq!(
            serde_json::to_value(FlowState::AwaitingUser).unwrap(),
            serde_json::json!("awaiting_user")
        );
        assert_eq!(
            serde_json::to_value(FlowState::HitlPending).unwrap(),
            serde_json::json!("hitl_pending")
        );
    }

    #[test]
    fn derive_flow_state_recognizes_sub_aliases_as_from_sub() {
        for alias in ["vp/lane/feat", "vp/feat", "agent@vp/lane/feat"] {
            let complete = LatestMsgView {
                from_addr: alias.to_string(),
                body_kind: Some("complete".to_string()),
                created_at_ms: 3_000,
            };
            let d = derive_flow_state(Some(&complete), SubStatusView::default(), SUB_ADDR, None);
            assert_eq!(d.state, FlowState::Completed, "alias={alias}");
            assert!(d.control_surrender, "alias={alias}");

            let acked_nu = LatestMsgView {
                from_addr: alias.to_string(),
                body_kind: Some("needs_user".to_string()),
                created_at_ms: 3_100,
            };
            let dirty_no_commit = SubStatusView {
                dirty: true,
                has_commit: false,
            };
            let d2 = derive_flow_state(Some(&acked_nu), dirty_no_commit, SUB_ADDR, None);
            assert_eq!(
                d2.state,
                FlowState::Working,
                "sub 自身の送信が FromLead 誤判定で Stuck に化けてはならない (alias={alias})"
            );
        }
    }
}
