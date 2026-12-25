use serde::{Deserialize, Serialize};

use super::address::LaneAddress;
use crate::lane::lane_id::LaneId;
use crate::lane::session_registry::{SessionKey, SessionMode};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneState {
    Spawning,
    #[default]
    Running,
    Exiting,
    Dead,
}

/// worktree の durable lifecycle（PtySlot の生死とは別軸）。repo push が descriptor を
/// round-trip して clobber しないよう、descriptor とは別 table に永続する。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneLifecycle {
    Provisioning,
    #[default]
    Ready,
    Dead,
}

impl LaneLifecycle {
    pub fn as_str(&self) -> &'static str {
        match self {
            LaneLifecycle::Provisioning => "provisioning",
            LaneLifecycle::Ready => "ready",
            LaneLifecycle::Dead => "dead",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "provisioning" => LaneLifecycle::Provisioning,
            "dead" => LaneLifecycle::Dead,
            _ => LaneLifecycle::Ready,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Diff<I, P> {
    Add { payload: P },
    Remove { id: I },
    Update { payload: P },
}

pub type LaneDiff = Diff<LaneAddress, LaneInfo>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "scope")]
// variant の size 差は大きいが broadcast channel を流れるだけで滞留しないので Box 化しない。
#[allow(clippy::large_enum_variant)]
pub enum SystemEvent {
    Lane(LaneDiff),
    /// 帳簿由来の snapshot 投影の変化。個々の lane は変わらないので偽の `Lane(Diff::*)` を流さない。
    LanesProjectionChanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneInfo {
    /// 旧 wire payload（id 欄なし）は空 [`LaneId`] になり、serialize 時は再び省略される。
    #[serde(default, skip_serializing_if = "LaneId::is_empty")]
    pub id: LaneId,
    pub address: LaneAddress,
    pub state: LaneState,
    pub agent: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_status: Option<crate::lane::commands::SubStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// ⚠️ claude 専用: delivery_actor が `claude -p --resume <id>` に使うので他 engine の id を入れない。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<LaneSessionsView>,
    /// daemon が vp-app への snapshot 送信時に enrich する derive 値。repo / db では常に `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_state: Option<crate::flow::FlowState>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneSessionsView {
    pub root: SessionKey,
    pub focused: SessionKey,
    pub sessions: Vec<LaneSessionView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneSessionView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub key: SessionKey,
    pub agent: String,
    pub mode: SessionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(default)]
    pub chat_capable: bool,
    #[serde(default)]
    pub image_capable: bool,
    /// 画像のほかに添えられるファイル。None なら画像だけ、または添付なし。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_support: Option<crate::conversation::AttachmentSupport>,
    #[serde(default)]
    pub model_choices: Vec<crate::conversation::engine::Choice>,
    #[serde(default)]
    pub effort_choices: Vec<crate::conversation::engine::Choice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_style_choices: Vec<crate::conversation::engine::Choice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<crate::conversation::EngineSettings>,
    #[serde(default)]
    pub permission_choices: Vec<crate::conversation::engine::Choice>,
    /// registry からの投影時点では常に None で、in-memory 実体から供給点（snapshot / LaneDiff push）が埋める。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_response_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<crate::conversation::progress::ConversationProgressView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_config: Option<crate::conversation::acp_config::AcpConfigView>,
    /// 利用者が明示的に付けた session 名（registry の `SessionEntry.title` の投影）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// 活動のたびに snapshot 指紋を乱さないための量子化粒度 (ms)。
const ACTIVITY_WIRE_GRANULARITY_MS: u64 = 60_000;

pub(super) fn quantize_activity_ms(ms: u64) -> u64 {
    ms - ms % ACTIVITY_WIRE_GRANULARITY_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_info_worker_status_alias_rejected() {
        let json = r#"{
            "address": {"repo": "vp", "kind": "sub", "name": "foo"},
            "kind": "sub",
            "name": "foo",
            "state": "running",
            "agent": "claude",
            "created_at": "2026-05-26T00:00:00Z",
            "cwd": "/tmp",
            "worker_status": {"branch": "lead", "ahead": 0, "behind": 0, "is_merged": false, "has_changes": false}
        }"#;
        let info: LaneInfo = serde_json::from_str(json).expect("パース自体は成功する");
        assert!(
            info.sub_status.is_none(),
            "worker_status キーは sub_status に流れ込まない (alias 削除済)"
        );
    }

    #[test]
    fn lane_info_decodes_legacy_payload_with_tmux_field() {
        let legacy = r#"{
            "address": {"repo": "vp", "kind": "lead"},
            "kind": "lead",
            "state": "running",
            "agent": "claude",
            "created_at": "2026-05-01T00:00:00Z",
            "cwd": "/tmp",
            "tmux": [{"agent": "claude", "session": "vp-vp-root-conversation", "mode": "tmux"}]
        }"#;
        let info: LaneInfo = serde_json::from_str(legacy).expect("legacy payload decodes");
        assert_eq!(info.address, LaneAddress::root("vp"));
    }

    #[test]
    fn lane_diff_add_serde_round_trip() {
        let info = LaneInfo {
            id: Default::default(),
            address: LaneAddress::sub("vp", "sub"),
            state: LaneState::Running,
            agent: "hd".to_string(),
            created_at: "2026-05-01T00:00:00Z".to_string(),
            pid: Some(12345),
            cwd: "/tmp".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        let diff: LaneDiff = Diff::Add {
            payload: info.clone(),
        };
        let json = serde_json::to_string(&diff).unwrap();
        assert!(json.contains("\"kind\":\"add\""), "got: {}", json);
        assert!(json.contains("\"payload\""), "got: {}", json);

        let restored: LaneDiff = serde_json::from_str(&json).unwrap();
        match restored {
            Diff::Add { payload } => {
                assert_eq!(payload.address, info.address);
            }
            _ => panic!("expected Diff::Add"),
        }
    }

    #[test]
    fn lane_diff_remove_serde_round_trip() {
        let addr = LaneAddress::sub("vp", "osc");
        let diff: LaneDiff = Diff::Remove { id: addr.clone() };
        let json = serde_json::to_string(&diff).unwrap();
        assert!(json.contains("\"kind\":\"remove\""), "got: {}", json);
        assert!(json.contains("\"id\""), "got: {}", json);

        let restored: LaneDiff = serde_json::from_str(&json).unwrap();
        match restored {
            Diff::Remove { id } => assert_eq!(id, addr),
            _ => panic!("expected Diff::Remove"),
        }
    }

    #[test]
    fn system_event_lane_serde_flattens_inner_diff() {
        let info = LaneInfo {
            id: Default::default(),
            address: LaneAddress::root("vp"),
            state: LaneState::Running,
            agent: "hd".to_string(),
            created_at: "2026-05-01T00:00:00Z".to_string(),
            pid: None,
            cwd: "/tmp".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        let event = SystemEvent::Lane(Diff::Add {
            payload: info.clone(),
        });
        let json = serde_json::to_string(&event).unwrap();
        assert!(
            json.contains("\"scope\":\"lane\""),
            "scope tag missing, got: {}",
            json
        );
        assert!(
            json.contains("\"kind\":\"add\""),
            "inner kind missing, got: {}",
            json
        );

        let restored: SystemEvent = serde_json::from_str(&json).unwrap();
        match restored {
            SystemEvent::Lane(Diff::Add { payload }) => {
                assert_eq!(payload.address, info.address);
            }
            _ => panic!("expected SystemEvent::Lane(Diff::Add)"),
        }
    }

    #[test]
    fn quantize_activity_ms_floors_to_minute() {
        assert_eq!(quantize_activity_ms(0), 0);
        assert_eq!(quantize_activity_ms(59_999), 0);
        assert_eq!(quantize_activity_ms(60_000), 60_000);
        assert_eq!(quantize_activity_ms(1_756_300_123_456), 1_756_300_080_000);
    }
}
