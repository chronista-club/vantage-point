use super::engine::Choice;
#[cfg(test)]
use ts_rs::TS;

// effort は shell 文字列にも入るため、許可した語彙だけを注入する。
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct ClaudeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub effort: Option<String>,
}

impl ClaudeSettings {
    pub fn validate_shape(&self) -> Result<(), String> {
        if let Some(m) = &self.model
            && !crate::lane::engine_model::is_valid_model(m)
        {
            return Err(format!("Claude の model 名が不正: {m:?}"));
        }
        if let Some(e) = &self.effort
            && !EFFORTS.contains(&e.as_str())
        {
            return Err(format!(
                "Claude の effort が不正: {e:?}（{}）",
                EFFORTS.join(" / ")
            ));
        }
        Ok(())
    }

    pub fn flag_pairs(&self) -> Vec<(&'static str, &str)> {
        let mut pairs = Vec::new();
        if let Some(m) = self
            .model
            .as_deref()
            .filter(|m| crate::lane::engine_model::is_valid_model(m))
        {
            pairs.push(("--model", m));
        }
        if let Some(e) = self.effort.as_deref().filter(|e| EFFORTS.contains(e)) {
            pairs.push(("--effort", e));
        }
        pairs
    }

    pub fn effort_choices() -> Vec<Choice> {
        std::iter::once(Choice {
            value: String::new(),
            label: "Default".to_string(),
        })
        .chain(EFFORTS.iter().map(|e| Choice {
            value: (*e).to_string(),
            label: (*e).to_string(),
        }))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_pairs_follow_the_settings_and_drop_invalid_values() {
        let s = ClaudeSettings {
            model: Some("claude-sonnet-5".into()),
            effort: Some("high".into()),
        };
        assert_eq!(
            s.flag_pairs(),
            vec![("--model", "claude-sonnet-5"), ("--effort", "high")]
        );
        assert!(ClaudeSettings::default().flag_pairs().is_empty());
        let bad = ClaudeSettings {
            model: Some("opus --dangerous".into()),
            effort: Some("ultra".into()),
        };
        assert!(bad.flag_pairs().is_empty(), "形式外は注入しない");
        assert!(bad.validate_shape().is_err());
    }

    #[test]
    fn effort_choices_are_default_plus_the_cli_vocabulary() {
        let values: Vec<String> = ClaudeSettings::effort_choices()
            .into_iter()
            .map(|c| c.value)
            .collect();
        assert_eq!(values, ["", "low", "medium", "high", "xhigh", "max"]);
    }
}
