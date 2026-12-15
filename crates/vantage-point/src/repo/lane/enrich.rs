//! ⚠️ [`refresh_engine_session_id`]（disk の registry）と [`apply_session_activity`]（in-memory 実体）は
//! 入力が別なので必ず対で呼ぶ。片方だけだと活動時刻が None のままになる。

use std::collections::HashMap;

use super::info::{LaneInfo, LaneSessionView, LaneSessionsView, quantize_activity_ms};
use crate::conversation::EngineKind;
use crate::lane::session_registry::{self, SessionKey};

pub(crate) fn refresh_engine_session_id(info: &mut LaneInfo) {
    let lane_label = crate::repo::agent_spawner::lane_label(&info.address);
    let reg = crate::lane::session_registry::load(&info.address.repo, lane_label, &info.agent);
    let root = reg.sessions.iter().find(|s| s.key == reg.root);
    info.engine_session_id = root.and_then(|s| s.conversation.clone());
    info.agent_name = root.map(|s| s.agent.clone());
    info.cc_session_id = root
        .filter(|s| {
            matches!(
                crate::conversation::EngineKind::from_agent(&s.agent),
                Some(crate::conversation::EngineKind::Claude)
            )
        })
        .and_then(|s| s.conversation.clone());
    info.sessions = Some(sessions_view_from_registry(&reg));
}

/// `publish_lanes` は snapshot の指紋が変わった時だけ push するので、活動時刻は分粒度に量子化して
/// 活動中の lane が毎 tick push を起こさないようにする。
pub(crate) fn apply_session_activity(info: &mut LaneInfo, activity: &HashMap<SessionKey, u64>) {
    if let Some(view) = info.sessions.as_mut() {
        for s in view.sessions.iter_mut() {
            s.last_activity_at = activity.get(&s.key).copied().map(quantize_activity_ms);
        }
    }
}

pub(crate) fn apply_acp_configs(
    info: &mut LaneInfo,
    configs: &HashMap<SessionKey, crate::conversation::acp_config::AcpConfigView>,
) {
    if let Some(view) = info.sessions.as_mut() {
        for s in view.sessions.iter_mut() {
            s.acp_config = configs.get(&s.key).cloned();
        }
    }
}

fn sessions_view_from_registry(reg: &session_registry::SessionRegistry) -> LaneSessionsView {
    LaneSessionsView {
        root: reg.root,
        focused: reg.focused,
        sessions: reg
            .sessions
            .iter()
            .map(|s| {
                let kind = EngineKind::from_agent(&s.agent);
                LaneSessionView {
                    key: s.key,
                    agent: s.agent.clone(),
                    mode: s.mode,
                    conversation: s.conversation.clone(),
                    chat_capable: kind.is_some_and(EngineKind::chat_capable),
                    image_capable: kind.is_some_and(EngineKind::image_capable),
                    model_choices: kind.map(EngineKind::model_choices).unwrap_or_default(),
                    effort_choices: kind.map(EngineKind::effort_choices).unwrap_or_default(),
                    settings: s.settings.clone(),
                    permission_choices: kind
                        .map(EngineKind::permission_choices)
                        .unwrap_or_default(),
                    last_activity_at: None,
                    last_response_at: s.response_at(),
                    progress: None,
                    acp_config: None,
                    title: s.title.clone(),
                }
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_title_is_projected_into_session_view() {
        let mut reg: session_registry::SessionRegistry =
            serde_json::from_value(serde_json::json!({
                "focused": 1, "root": 1, "next": 3,
                "sessions": [
                    {"key": 1, "agent": "claude", "title": "名前つき"},
                    {"key": 2, "agent": "codex"}
                ]
            }))
            .unwrap();
        let view = sessions_view_from_registry(&reg);
        assert_eq!(view.sessions[0].title.as_deref(), Some("名前つき"));
        assert_eq!(view.sessions[1].title, None);
        reg.sessions[0].title = None;
        assert_eq!(sessions_view_from_registry(&reg).sessions[0].title, None);
    }
}
