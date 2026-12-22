#[cfg(test)]
use ts_rs::TS;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct BokkaSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
}

const MAX_MODEL_LEN: usize = 256;

impl BokkaSettings {
    pub fn config_pairs(&self) -> Vec<(String, String)> {
        self.model
            .as_ref()
            .map(|v| vec![("model".to_string(), v.clone())])
            .unwrap_or_default()
    }

    pub fn with_value(&self, config_id: &str, value: &str) -> Option<Self> {
        if config_id != "model" {
            return None;
        }
        Some(Self {
            model: Some(value.to_string()),
        })
    }

    pub fn follow_engine(&self, options: &[super::acp_config::AcpConfigOption]) -> Self {
        let model =
            self.model
                .as_ref()
                .map(|value| match options.iter().find(|o| o.id == "model") {
                    Some(o) if !o.current_value.is_empty() => o.current_value.clone(),
                    _ => value.clone(),
                });
        Self { model }
    }

    pub fn validate_shape(&self) -> Result<(), String> {
        if let Some(value) = &self.model {
            let ok = !value.is_empty()
                && value.len() <= MAX_MODEL_LEN
                && value.chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, '-' | '_' | '.' | '/' | ':' | '@' | '+')
                });
            if !ok {
                return Err(format!("Bokka の model の値が不正: {value:?}"));
            }
        }
        Ok(())
    }
}
