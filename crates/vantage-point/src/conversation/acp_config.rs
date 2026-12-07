#[cfg(test)]
use ts_rs::TS;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct AcpConfigChoice {
    pub value: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct AcpConfigOption {
    pub id: String,
    pub name: String,
    pub current_value: String,
    pub choices: Vec<AcpConfigChoice>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct AcpConfigView {
    pub options: Vec<AcpConfigOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub notice: Option<AcpConfigNotice>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct AcpConfigNotice {
    pub message: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub occurred_at_ms: u64,
}

impl From<agent_chat_acp::AcpConfigChoice> for AcpConfigChoice {
    fn from(c: agent_chat_acp::AcpConfigChoice) -> Self {
        Self {
            value: c.value,
            name: c.name,
            description: c.description,
        }
    }
}

impl From<agent_chat_acp::AcpConfigOption> for AcpConfigOption {
    fn from(o: agent_chat_acp::AcpConfigOption) -> Self {
        Self {
            id: o.id,
            name: o.name,
            current_value: o.current_value,
            choices: o.choices.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<agent_chat_acp::AcpConfigView> for AcpConfigView {
    fn from(v: agent_chat_acp::AcpConfigView) -> Self {
        Self {
            options: v.options.into_iter().map(Into::into).collect(),
            error: v.error,
            notice: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrors_the_shared_crate_types_field_for_field() {
        let shared = agent_chat_acp::AcpConfigView {
            options: agent_chat_acp::config::parse_config_options(&serde_json::json!([
                {"id": "thought_level", "name": "Thinking Level", "type": "select",
                 "currentValue": "medium",
                 "options": [{"value": "low", "name": "Low", "description": "速い"},
                             {"value": "medium", "name": "Medium"}]}
            ]))
            .expect("configOptions"),
            error: Some("mode を plan にできません".to_string()),
        };
        let wire = AcpConfigView::from(shared.clone());
        assert_eq!(
            serde_json::to_value(&wire).unwrap(),
            serde_json::to_value(&shared).unwrap()
        );
        assert_eq!(
            wire.options[0].choices[0].description.as_deref(),
            Some("速い")
        );
    }

    #[test]
    fn export_acp_config_ts() {
        <AcpConfigView as TS>::export_all(&ts_rs::Config::from_env())
            .expect("AcpConfigView の TS export 失敗");
    }
}
