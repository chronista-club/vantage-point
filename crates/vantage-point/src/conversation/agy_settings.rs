#[cfg(test)]
use ts_rs::TS;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct AgySettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub thought_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub mode: Option<String>,
}

const MAX_VALUE_LEN: usize = 64;

impl AgySettings {
    /// 当てる順の `(config id, 値)` 列。**model を先に当てる** — thought_level の候補は
    /// model で変わるので、逆順だと新しい model に無い level を古い model に当てて弾かれる。
    pub fn config_pairs(&self) -> Vec<(String, String)> {
        [
            ("model", &self.model),
            ("thought_level", &self.thought_level),
            ("mode", &self.mode),
        ]
        .into_iter()
        .filter_map(|(id, value)| value.as_ref().map(|v| (id.to_string(), v.clone())))
        .collect()
    }

    pub fn with_value(&self, config_id: &str, value: &str) -> Option<Self> {
        let mut next = self.clone();
        let slot = match config_id {
            "model" => &mut next.model,
            "thought_level" => &mut next.thought_level,
            "mode" => &mut next.mode,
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
            thought_level: follow("thought_level", &self.thought_level),
            mode: follow("mode", &self.mode),
        }
    }

    pub fn validate_shape(&self) -> Result<(), String> {
        for (id, value) in self.config_pairs() {
            let ok = !value.is_empty()
                && value.len() <= MAX_VALUE_LEN
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
            if !ok {
                return Err(format!("agy の {id} の値が不正: {value:?}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(model: Option<&str>, level: Option<&str>, mode: Option<&str>) -> AgySettings {
        AgySettings {
            model: model.map(str::to_string),
            thought_level: level.map(str::to_string),
            mode: mode.map(str::to_string),
        }
    }

    #[test]
    fn config_pairs_apply_model_first_and_skip_unset() {
        let all = s(Some("claude-opus-5-5"), Some("high"), Some("plan"));
        assert_eq!(
            all.config_pairs(),
            vec![
                ("model".to_string(), "claude-opus-5-5".to_string()),
                ("thought_level".to_string(), "high".to_string()),
                ("mode".to_string(), "plan".to_string()),
            ]
        );
        assert_eq!(
            s(None, Some("low"), None).config_pairs(),
            vec![("thought_level".to_string(), "low".to_string())]
        );
        assert!(AgySettings::default().config_pairs().is_empty());
    }

    #[test]
    fn with_value_updates_known_ids_only() {
        let base = s(Some("gemini-4-argon"), None, Some("plan"));
        assert_eq!(
            base.with_value("thought_level", "low"),
            Some(s(Some("gemini-4-argon"), Some("low"), Some("plan")))
        );
        assert_eq!(
            base.with_value("model", "gemini-3.8-flash"),
            Some(s(Some("gemini-3.8-flash"), None, Some("plan")))
        );
        assert_eq!(base.with_value("unknown_axis", "x"), None);
    }

    #[test]
    fn validate_shape_accepts_measured_values_and_rejects_garbage() {
        assert!(
            s(
                Some("gemini-pro-orchestrator-g1-pro"),
                Some("medium"),
                Some("accept-edits")
            )
            .validate_shape()
            .is_ok()
        );
        assert!(
            s(Some("gemini-3.8-flash"), None, None)
                .validate_shape()
                .is_ok()
        );
        assert!(AgySettings::default().validate_shape().is_ok());
        assert!(s(Some(""), None, None).validate_shape().is_err());
        assert!(s(None, Some("high --x"), None).validate_shape().is_err());
        assert!(s(None, None, Some("plan'; rm")).validate_shape().is_err());
        assert!(
            s(Some(&"a".repeat(MAX_VALUE_LEN + 1)), None, None)
                .validate_shape()
                .is_err()
        );
    }

    #[test]
    fn follow_engine_tracks_side_effects_of_a_switch() {
        let options: Vec<crate::conversation::acp_config::AcpConfigOption> =
            agent_chat_acp::config::parse_config_options(&serde_json::json!([
                {"id": "model", "type": "select", "currentValue": "gemini-3.8-flash",
                 "options": [{"value": "gemini-3.8-flash"}]},
                {"id": "thought_level", "type": "select", "currentValue": "medium",
                 "options": [{"value": "low"}, {"value": "medium"}]}
            ]))
            .unwrap()
            .into_iter()
            .map(Into::into)
            .collect();
        assert_eq!(
            s(Some("gemini-3.8-flash"), Some("low"), Some("plan")).follow_engine(&options),
            s(Some("gemini-3.8-flash"), Some("medium"), Some("plan")),
            "thought_level は engine の medium に揃う / mode は軸が無いので残す"
        );
        assert_eq!(
            s(Some("gemini-3.8-flash"), None, None).follow_engine(&options),
            s(Some("gemini-3.8-flash"), None, None),
            "選んでいない軸は None のまま（engine 既定に委ねる）"
        );
    }

    #[test]
    fn export_agy_settings_ts() {
        <AgySettings as TS>::export_all(&ts_rs::Config::from_env())
            .expect("AgySettings の TS export 失敗");
    }
}
