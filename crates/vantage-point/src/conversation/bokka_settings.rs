#[cfg(test)]
use ts_rs::TS;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct BokkaSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub profile: Option<String>,
}

const MAX_MODEL_LEN: usize = 256;

impl BokkaSettings {
    /// 当てる順の `(config id, 値)` 列。**profile を先に当ててから model を当てる**ことで、
    /// profile の推奨モデルよりユーザーの明示 model 指定を確実に優先させる。
    pub fn config_pairs(&self) -> Vec<(String, String)> {
        [("profile", &self.profile), ("model", &self.model)]
            .into_iter()
            .filter_map(|(id, value)| value.as_ref().map(|v| (id.to_string(), v.clone())))
            .collect()
    }

    pub fn with_value(&self, config_id: &str, value: &str) -> Option<Self> {
        let mut next = self.clone();
        let slot = match config_id {
            "model" => &mut next.model,
            "profile" => &mut next.profile,
            _ => return None,
        };
        *slot = Some(value.to_string());
        Some(next)
    }

    pub fn follow_engine(&self, options: &[super::acp_config::AcpConfigOption]) -> Self {
        let follow = |id: &str, value: &Option<String>| -> Option<String> {
            let value = value.as_ref()?;
            match options.iter().find(|o| o.id == id) {
                Some(o) if !o.current_value.is_empty() => Some(o.current_value.clone()),
                _ => Some(value.clone()),
            }
        };
        Self {
            model: follow("model", &self.model),
            profile: follow("profile", &self.profile),
        }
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
        if let Some(value) = &self.profile
            && !crate::bokka_acp_profiles::is_valid_profile_id(value)
        {
            return Err(format!("Bokka の profile の値が不正: {value:?}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(model: Option<&str>, profile: Option<&str>) -> BokkaSettings {
        BokkaSettings {
            model: model.map(str::to_string),
            profile: profile.map(str::to_string),
        }
    }

    #[test]
    fn config_pairs_apply_profile_before_model_and_skip_unset() {
        assert_eq!(
            s(Some("plamo-3"), Some("coder")).config_pairs(),
            vec![
                ("profile".to_string(), "coder".to_string()),
                ("model".to_string(), "plamo-3".to_string()),
            ]
        );
        assert_eq!(
            s(None, Some("namer")).config_pairs(),
            vec![("profile".to_string(), "namer".to_string())]
        );
        assert!(BokkaSettings::default().config_pairs().is_empty());
    }

    #[test]
    fn with_value_updates_model_and_profile_only() {
        let base = s(Some("plamo-3"), None);
        assert_eq!(
            base.with_value("profile", "writer"),
            Some(s(Some("plamo-3"), Some("writer")))
        );
        assert_eq!(
            base.with_value("model", "qwen3-8b"),
            Some(s(Some("qwen3-8b"), None))
        );
        assert_eq!(base.with_value("mode", "plan"), None);
    }

    #[test]
    fn follow_engine_tracks_model_and_profile_side_effects() {
        let options: Vec<crate::conversation::acp_config::AcpConfigOption> =
            agent_chat_acp::config::parse_config_options(&serde_json::json!([
                {"id": "model", "type": "select", "currentValue": "qwen3-8b",
                 "options": [{"value": "plamo-3"}, {"value": "qwen3-8b"}]},
                {"id": "profile", "type": "select", "currentValue": "coder",
                 "options": [{"value": "default"}, {"value": "coder"}]}
            ]))
            .unwrap()
            .into_iter()
            .map(Into::into)
            .collect();
        assert_eq!(
            s(Some("plamo-3"), Some("default")).follow_engine(&options),
            s(Some("qwen3-8b"), Some("coder"))
        );
        assert_eq!(
            s(None, Some("default")).follow_engine(&options),
            s(None, Some("coder"))
        );
    }

    #[test]
    fn validate_shape_checks_profile_id_rules() {
        assert!(
            s(Some("plamo-3"), Some("my-helper_1"))
                .validate_shape()
                .is_ok()
        );
        for bad in [
            "",
            "-bad",
            "Upper",
            "a/b",
            "../x",
            "has space",
            &"a".repeat(65),
        ] {
            assert!(
                s(None, Some(bad)).validate_shape().is_err(),
                "should reject profile {bad:?}"
            );
        }
    }

    #[test]
    fn export_bokka_settings_ts() {
        <BokkaSettings as TS>::export_all(&ts_rs::Config::from_env())
            .expect("BokkaSettings の TS export 失敗");
    }
}
