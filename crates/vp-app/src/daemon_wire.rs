use serde::Deserialize;

use crate::lane_address::LaneAddressWire;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoStatus {
    /// 未確認は停止扱いが安全側（起動済と誤表示すると spinner が回り続ける）。
    #[default]
    Stopped,
    Starting,
    Running,
    Stopping,
    Error,
}

impl RepoStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            RepoStatus::Stopped => "stopped",
            RepoStatus::Starting => "starting",
            RepoStatus::Running => "running",
            RepoStatus::Stopping => "stopping",
            RepoStatus::Error => "error",
        }
    }

    pub fn is_alive(&self) -> bool {
        matches!(
            self,
            RepoStatus::Starting | RepoStatus::Running | RepoStatus::Stopping
        )
    }
}

/// `deny_unknown_fields` にしない — daemon が `kind` / `port` を載せてきても無視して読む。
#[derive(Debug, Clone, Default, serde::Serialize, Deserialize)]
pub struct RepoInfo {
    pub name: String,
    pub path: String,
    /// daemon は `process_status` で送るので alias で受け、sidebar JS が読む `state` で serialize する。
    #[serde(default, alias = "process_status")]
    pub state: RepoStatus,
    #[serde(default)]
    pub active_lane: Option<String>,
    /// Lanes `ATLASES` 昇格のローカル設定（daemon の `repos.kdl` `atlas` 属性）。`None` = `.vp.kdl` に従う、
    /// `Some("")` = 明示的に解除、それ以外 = その Atlas 指定で昇格。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub atlas: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct DaemonHealthInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_path: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub hub: String,
    #[serde(default)]
    pub hub_nodes: Vec<crate::pane::HubNode>,
    #[serde(default)]
    pub hub_auth: String,
    #[serde(default)]
    pub auth_targets: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub processes: Vec<RepoPresence>,
    #[serde(default)]
    pub update_available: bool,
    #[serde(default)]
    pub idle_timeout_minutes: u64,
    /// 旧 daemon は持たない（`None` のまま = webview が既定で動く）。
    #[serde(default)]
    pub new_pane: Option<crate::pane::NewPanePrefs>,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub actions: Vec<crate::pane::ActionItem>,
    /// 0 = 旧 daemon / 未取得で「当てない」印。
    #[serde(default)]
    pub actions_rev: u32,
    #[serde(default)]
    pub actions_atlases: Vec<crate::pane::ActionAtlas>,
    #[serde(default)]
    pub actions_scope: String,
    #[serde(default)]
    pub actions_sidebar_settings: serde_json::Value,
    #[serde(default)]
    pub actions_sidebar_error: String,
    #[serde(default)]
    pub actions_error: String,
    #[serde(default)]
    pub actions_imported: bool,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct RepoPresence {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub presence: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct RunningRepo {
    #[serde(default)]
    pub repo_name: String,
    #[serde(default)]
    pub port: u16,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LaneInfo {
    pub address: LaneAddressWire,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub sub_status: Option<SubStatusWire>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub engine_session_id: Option<String>,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub sessions: Option<LaneSessionsWire>,
    #[serde(default)]
    pub flow_state: Option<String>,
}

fn default_mode() -> String {
    "tui".to_string()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LaneSessionsWire {
    #[serde(default = "default_root_session")]
    pub root: u32,
    #[serde(default = "default_root_session")]
    pub focused: u32,
    #[serde(default)]
    pub sessions: Vec<LaneSessionEntryWire>,
}

/// daemon の `conversation::AttachmentSupport`。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachmentSupportWire {
    pub media_types: Vec<String>,
    /// 1 件の上限。
    pub max_bytes: u64,
    /// 1 発話の合計の上限（画像も数える）。
    pub max_total_bytes: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LaneSessionEntryWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub key: u32,
    #[serde(default)]
    pub agent: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub conversation: Option<String>,
    #[serde(default)]
    pub chat_capable: bool,
    #[serde(default)]
    pub image_capable: bool,
    /// 画像のほかに添えられるファイル。None なら画像だけ、または添付なし。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_support: Option<AttachmentSupportWire>,
    #[serde(default)]
    pub model_choices: Vec<ChoiceWire>,
    #[serde(default)]
    pub effort_choices: Vec<ChoiceWire>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_style_choices: Vec<ChoiceWire>,
    #[serde(default)]
    pub settings: Option<serde_json::Value>,
    #[serde(default)]
    pub permission_choices: Vec<ChoiceWire>,
    #[serde(default)]
    pub last_activity_at: Option<f64>,
    #[serde(default)]
    pub last_response_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<LaneProgressWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_config: Option<serde_json::Value>,
    /// 利用者が明示的に付けた session 名（daemon の registry が正本）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LaneProgressWire {
    pub phase: String,
    pub now: Option<String>,
    #[serde(default)]
    pub error: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChoiceWire {
    pub value: String,
    pub label: String,
}

fn default_root_session() -> u32 {
    1
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SubStatusWire {
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub dirty_count: usize,
    #[serde(default)]
    pub ahead: u32,
    #[serde(default)]
    pub behind: u32,
    #[serde(default)]
    pub has_upstream: bool,
    #[serde(default)]
    pub last_commit: String,
    #[serde(default)]
    pub is_merged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tier_reasons: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct AgentInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_info_deserializes_process_status_alias() {
        let json = r#"{"name":"vp","path":"/repos/vp","process_status":"running"}"#;
        let info: RepoInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.state, RepoStatus::Running);
    }

    #[test]
    fn repo_info_ignores_retired_kind_and_port() {
        let json = r#"{"kind":"runtime","name":"vp","path":"/repos/vp","process_status":"running",
            "port":33000,"enabled":true,"active_lane":"vp/lane/lead"}"#;
        let info: RepoInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.name, "vp");
        assert_eq!(info.state, RepoStatus::Running);
        assert_eq!(info.active_lane.as_deref(), Some("vp/lane/lead"));
    }

    #[test]
    fn repo_info_defaults_to_stopped_when_status_absent() {
        let json = r#"{"name":"vp","path":"/repos/vp"}"#;
        let info: RepoInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.state, RepoStatus::Stopped);
    }

    #[test]
    fn repo_info_serializes_as_state_key() {
        let info = RepoInfo {
            state: RepoStatus::Running,
            ..RepoInfo::default()
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains(r#""state":"running""#), "got: {json}");
        assert!(!json.contains("process_status"), "got: {json}");
    }
}

#[cfg(test)]
mod diff_tier_tests {
    use super::*;
    #[test]
    fn sub_status_retains_diff_classification_and_accepts_old_producer() {
        let old: SubStatusWire = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(
            serde_json::to_value(old)
                .unwrap()
                .get("diff_tier")
                .is_none()
        );
        let new: SubStatusWire =
            serde_json::from_value(serde_json::json!({"diff_tier":"C", "tier_reasons":["wire"]}))
                .unwrap();
        let json = serde_json::to_value(new).unwrap();
        assert_eq!(json["diff_tier"], "C");
        assert_eq!(json["tier_reasons"], serde_json::json!(["wire"]));
    }
}
