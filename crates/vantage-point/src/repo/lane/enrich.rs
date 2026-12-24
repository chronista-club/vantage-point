//! ⚠️ [`refresh_engine_session_id`]（disk の registry）と [`apply_session_activity`]（in-memory 実体）は
//! 入力が別なので必ず対で呼ぶ。片方だけだと活動時刻が None のままになる。

use std::collections::HashMap;

use super::info::{LaneInfo, LaneSessionView, LaneSessionsView, quantize_activity_ms};
use crate::conversation::EngineKind;
use crate::lane::session_registry::{self, SessionKey};

pub(crate) fn refresh_engine_session_id(info: &mut LaneInfo) {
    let lane_label = crate::repo::agent_spawner::lane_label(&info.address);
    let persisted = crate::lane::session_registry::exists(&info.address.repo, lane_label);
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
    let mut view = sessions_view_from_registry(&reg);
    if !persisted {
        // 軽量 worktree（session registry 未永続）では毎回仮採番される ID を流さず snapshot 指紋を安定させる。
        for s in &mut view.sessions {
            s.id = None;
        }
    }
    info.sessions = Some(view);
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

pub(crate) fn apply_claude_catalog(
    info: &mut LaneInfo,
    catalog: Option<&crate::conversation::claude_settings::ClaudeCatalog>,
) {
    let Some(catalog) = catalog else {
        return;
    };
    let Some(view) = info.sessions.as_mut() else {
        return;
    };
    for s in view.sessions.iter_mut() {
        if EngineKind::from_agent(&s.agent) != Some(EngineKind::Claude) {
            continue;
        }
        let settings = s
            .settings
            .as_ref()
            .and_then(crate::conversation::EngineSettings::claude);
        let selected_model = settings.and_then(|c| c.model.as_deref());
        s.model_choices = catalog.model_choices_for(selected_model);
        s.effort_choices = catalog.effort_choices_for(selected_model);
        s.output_style_choices =
            catalog.output_style_choices_for(settings.and_then(|c| c.output_style.as_deref()));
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
                    id: s.id.is_valid().then(|| s.id.as_str().to_string()),
                    key: s.key,
                    agent: s.agent.clone(),
                    mode: s.mode,
                    conversation: s.conversation.clone(),
                    chat_capable: kind.is_some_and(EngineKind::chat_capable),
                    image_capable: kind.is_some_and(EngineKind::image_capable),
                    attachment_support: kind.and_then(EngineKind::attachment_support),
                    model_choices: kind.map(EngineKind::model_choices).unwrap_or_default(),
                    effort_choices: kind.map(EngineKind::effort_choices).unwrap_or_default(),
                    output_style_choices: Vec::new(),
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

    /// GUI が読む名前（vp-app の `LaneSessionEntryWire::attachment_support`）と、agy だけが出すこと。
    #[test]
    fn agy_view_advertises_file_attachments() {
        let reg: session_registry::SessionRegistry = serde_json::from_value(serde_json::json!({
            "focused": 1, "root": 1, "next": 3,
            "sessions": [{"key": 1, "agent": "agy"}, {"key": 2, "agent": "codex"}]
        }))
        .unwrap();
        let view = serde_json::to_value(sessions_view_from_registry(&reg)).unwrap();
        let support = &view["sessions"][0]["attachment_support"];
        assert_eq!(support["max_bytes"], 20 * 1024 * 1024);
        assert_eq!(support["max_total_bytes"], 30 * 1024 * 1024);
        assert_eq!(support["media_types"][0], "application/pdf");
        let codex = view["sessions"][1].as_object().unwrap();
        assert!(!codex.contains_key("attachment_support"));
    }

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

    #[test]
    fn claude_catalog_projects_model_and_effort_choices_per_session_model() {
        use crate::conversation::claude_settings::{ClaudeCatalog, ClaudeModelInfo};

        let reg: session_registry::SessionRegistry = serde_json::from_value(serde_json::json!({
            "focused": 1, "root": 1, "next": 4,
            "sessions": [
                {"key": 1, "agent": "claude", "settings": {"claude": {"model": "claude-opus-4-6"}}},
                {"key": 2, "agent": "claude", "settings": {"claude": {"model": "claude-haiku-4-5-20251001"}}},
                {"key": 3, "agent": "codex"}
            ]
        }))
        .unwrap();
        let mut info = LaneInfo {
            id: Default::default(),
            address: crate::repo::lane::LaneAddress::root("vp"),
            state: crate::repo::lane::LaneState::Running,
            agent: "claude".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            pid: None,
            cwd: "/tmp".into(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: Some(sessions_view_from_registry(&reg)),
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        let catalog = ClaudeCatalog {
            models: vec![
                ClaudeModelInfo {
                    value: "default".into(),
                    resolved_model: Some("claude-opus-5-5".into()),
                    display_name: "Default (recommended)".into(),
                    supports_effort: true,
                    supported_effort_levels: vec!["low".into(), "high".into(), "xhigh".into()],
                },
                ClaudeModelInfo {
                    value: "claude-opus-4-6".into(),
                    resolved_model: Some("claude-opus-4-6".into()),
                    display_name: "Opus 4.6".into(),
                    supports_effort: true,
                    supported_effort_levels: vec!["low".into(), "high".into()],
                },
                ClaudeModelInfo {
                    value: "claude-haiku-4-5-20251001".into(),
                    resolved_model: Some("claude-haiku-4-5-20251001".into()),
                    display_name: "Haiku 4.5".into(),
                    supports_effort: false,
                    supported_effort_levels: vec![],
                },
            ],
            output_styles: vec!["default".into(), "Explanatory".into()],
            ..Default::default()
        };
        apply_claude_catalog(&mut info, Some(&catalog));
        let sessions = &info.sessions.unwrap().sessions;
        let s1_efforts: Vec<&str> = sessions[0]
            .effort_choices
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(s1_efforts, ["", "low", "high"]);
        assert!(sessions[1].effort_choices.is_empty());
        assert!(sessions[2].model_choices.is_empty());
        assert_eq!(sessions[0].output_style_choices.len(), 3);
        assert!(sessions[2].output_style_choices.is_empty());
    }

    #[test]
    fn registry_entid_is_projected_into_session_view() {
        let reg: session_registry::SessionRegistry = serde_json::from_value(serde_json::json!({
            "focused": 1, "root": 1, "next": 3,
            "sessions": [
                {"id": "ses_1CXK2Q8WPAUUueD7jdRJCt", "key": 1, "agent": "agy"},
                {"key": 2, "agent": "codex"}
            ]
        }))
        .unwrap();
        let view = sessions_view_from_registry(&reg);
        assert_eq!(
            view.sessions[0].id.as_deref(),
            Some("ses_1CXK2Q8WPAUUueD7jdRJCt")
        );
        assert_eq!(view.sessions[1].id, None);
    }
}
