use super::engine::Choice;
#[cfg(test)]
use ts_rs::TS;

/// effort は TUI 起動時の shell 文字列にも入るため、先頭ハイフンを除いた安全な識別子トークン（`[a-z0-9_][a-z0-9_-]{0,31}`）だけを許可する。
pub fn is_valid_effort(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub(crate) fn normalized_non_default_model(model: Option<&str>) -> Option<&str> {
    model.filter(|s| !s.is_empty() && *s != "default")
}

pub(crate) fn normalized_effort(effort: Option<&str>) -> Option<&str> {
    effort.filter(|s| !s.is_empty())
}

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
            && !m.is_empty()
            && !crate::lane::engine_model::is_valid_model(m)
        {
            return Err(format!("Claude の model 名が不正: {m:?}"));
        }
        if let Some(e) = &self.effort
            && !e.is_empty()
            && !is_valid_effort(e)
        {
            return Err(format!("Claude の effort が不正: {e:?}"));
        }
        Ok(())
    }

    pub fn normalized(&self) -> Self {
        Self {
            model: normalized_non_default_model(self.model.as_deref()).map(str::to_string),
            effort: normalized_effort(self.effort.as_deref()).map(str::to_string),
        }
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
        if let Some(e) = self.effort.as_deref().filter(|e| is_valid_effort(e)) {
            pairs.push(("--effort", e));
        }
        pairs
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeModelInfo {
    pub value: String,
    pub resolved_model: Option<String>,
    pub display_name: String,
    pub supports_effort: bool,
    pub supported_effort_levels: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeCatalog {
    pub models: Vec<ClaudeModelInfo>,
}

impl ClaudeCatalog {
    pub fn from_initialize_response(response: &serde_json::Value) -> Option<Self> {
        let items = response.get("models")?.as_array()?;
        let mut models: Vec<ClaudeModelInfo> = Vec::new();
        for item in items {
            let Some(raw_val) = item.get("value").and_then(|v| v.as_str()).map(str::trim) else {
                continue;
            };
            if raw_val.is_empty()
                || (raw_val != "default" && !crate::lane::engine_model::is_valid_model(raw_val))
            {
                continue;
            }
            if models.iter().any(|m| m.value == raw_val) {
                continue;
            }
            let resolved_model = item
                .get("resolvedModel")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|m| crate::lane::engine_model::is_valid_model(m))
                .map(str::to_string);
            let display_name = item
                .get("displayName")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(raw_val)
                .to_string();
            let mut supported_effort_levels = Vec::new();
            if let Some(levels) = item.get("supportedEffortLevels").and_then(|v| v.as_array()) {
                for lvl in levels {
                    if let Some(s) = lvl.as_str().map(str::trim)
                        && is_valid_effort(s)
                        && !supported_effort_levels.iter().any(|existing| existing == s)
                    {
                        supported_effort_levels.push(s.to_string());
                    }
                }
            }
            let supports_effort = item
                .get("supportsEffort")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                && !supported_effort_levels.is_empty();
            models.push(ClaudeModelInfo {
                value: raw_val.to_string(),
                resolved_model,
                display_name,
                supports_effort,
                supported_effort_levels,
            });
        }
        if models.is_empty() {
            None
        } else {
            Some(Self { models })
        }
    }

    pub fn find_model(&self, selected_model: Option<&str>) -> Option<&ClaudeModelInfo> {
        match normalized_non_default_model(selected_model) {
            None => self.models.iter().find(|m| m.value == "default"),
            Some(target) => self.models.iter().find(|m| m.value == target).or_else(|| {
                self.models
                    .iter()
                    .find(|m| m.resolved_model.as_deref() == Some(target))
            }),
        }
    }

    pub fn model_choices_for(&self, selected_model: Option<&str>) -> Vec<Choice> {
        let mut choices = Vec::with_capacity(self.models.len() + 2);
        if !self.models.iter().any(|m| m.value == "default") {
            choices.push(Choice {
                value: String::new(),
                label: "Default".to_string(),
            });
        }
        for m in &self.models {
            let value = if m.value == "default" {
                String::new()
            } else {
                m.value.clone()
            };
            choices.push(Choice {
                value,
                label: m.display_name.clone(),
            });
        }
        if let Some(sel) = normalized_non_default_model(selected_model)
            && !choices.iter().any(|c| c.value == sel)
        {
            choices.push(Choice {
                value: sel.to_string(),
                label: sel.to_string(),
            });
        }
        choices
    }

    fn union_effort_levels(&self) -> Vec<String> {
        let mut out = Vec::new();
        for m in &self.models {
            if !m.supports_effort {
                continue;
            }
            for lvl in &m.supported_effort_levels {
                if !out.iter().any(|existing| existing == lvl) {
                    out.push(lvl.clone());
                }
            }
        }
        out
    }

    pub fn supported_efforts_for(&self, selected_model: Option<&str>) -> Vec<String> {
        if let Some(entry) = self.find_model(selected_model) {
            if entry.supports_effort {
                entry.supported_effort_levels.clone()
            } else {
                Vec::new()
            }
        } else {
            self.union_effort_levels()
        }
    }

    pub fn effort_choices_for(&self, selected_model: Option<&str>) -> Vec<Choice> {
        let levels = self.supported_efforts_for(selected_model);
        if levels.is_empty() {
            return Vec::new();
        }
        std::iter::once(Choice {
            value: String::new(),
            label: "Default".to_string(),
        })
        .chain(levels.into_iter().map(|lvl| Choice {
            label: lvl.clone(),
            value: lvl,
        }))
        .collect()
    }

    pub fn normalize_desired(
        &self,
        current: Option<&ClaudeSettings>,
        desired: &ClaudeSettings,
    ) -> Result<ClaudeSettings, String> {
        desired.validate_shape()?;
        let desired_model =
            normalized_non_default_model(desired.model.as_deref()).map(str::to_string);
        let desired_effort = normalized_effort(desired.effort.as_deref()).map(str::to_string);
        if let Some(ref effort) = desired_effort {
            let allowed = self.supported_efforts_for(desired_model.as_deref());
            if !allowed.iter().any(|a| a == effort) {
                let prev_model =
                    normalized_non_default_model(current.and_then(|c| c.model.as_deref()));
                let prev_effort = normalized_effort(current.and_then(|c| c.effort.as_deref()));
                if prev_model != desired_model.as_deref() && prev_effort == Some(effort.as_str()) {
                    return Ok(ClaudeSettings {
                        model: desired_model,
                        effort: None,
                    });
                }
                let model_label = desired_model.as_deref().unwrap_or("default");
                if allowed.is_empty() {
                    return Err(format!(
                        "Claude の model {model_label:?} は effort 指定に対応していません"
                    ));
                }
                return Err(format!(
                    "Claude の effort {effort:?} は model {model_label:?} で未対応です（{}）",
                    allowed.join(" / ")
                ));
            }
        }
        Ok(ClaudeSettings {
            model: desired_model,
            effort: desired_effort,
        })
    }
}

#[cfg(test)]
mod tests {
    // Memory: mem_1Ci4cNy8NQtjh7e7Yy9kmR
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
            effort: Some("high --bad".into()),
        };
        assert!(bad.flag_pairs().is_empty(), "形式外は注入しない");
        assert!(bad.validate_shape().is_err());

        for flag_like in ["-p", "--help", "--dangerously-skip-permissions"] {
            let injected = ClaudeSettings {
                model: None,
                effort: Some(flag_like.into()),
            };
            assert!(
                injected.validate_shape().is_err(),
                "先頭ハイフンの CLI option 注入を拒否する: {flag_like}"
            );
            assert!(injected.flag_pairs().is_empty());
        }

        // Default 選択肢の空文字 value ("") は validate_shape を通り normalized で None に畳まれる。
        let empty_default = ClaudeSettings {
            model: Some(String::new()),
            effort: Some(String::new()),
        };
        assert!(empty_default.validate_shape().is_ok());
        assert_eq!(empty_default.normalized(), ClaudeSettings::default());
        assert!(empty_default.flag_pairs().is_empty());
    }

    #[test]
    fn catalog_parses_models_and_per_model_effort_choices() {
        let init_resp = serde_json::json!({
            "models": [
                {
                    "value": "default",
                    "resolvedModel": "claude-opus-5-5",
                    "displayName": "Default (recommended)",
                    "supportsEffort": true,
                    "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"]
                },
                {
                    "value": "opus",
                    "resolvedModel": "claude-opus-5-5",
                    "displayName": "Opus 5.5",
                    "supportsEffort": true,
                    "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"]
                },
                {
                    "value": "claude-opus-4-6",
                    "resolvedModel": "claude-opus-4-6",
                    "displayName": "Opus 4.6",
                    "overflow": true,
                    "supportsEffort": true,
                    "supportedEffortLevels": ["low", "medium", "high", "max"]
                },
                {
                    "value": "claude-haiku-4-5-20251001",
                    "resolvedModel": "claude-haiku-4-5-20251001",
                    "displayName": "Haiku 4.5",
                    "overflow": true,
                    "supportsThinkingOff": true
                }
            ]
        });
        let catalog =
            ClaudeCatalog::from_initialize_response(&init_resp).expect("catalog from initialize");

        let models: Vec<(String, String)> = catalog
            .model_choices_for(None)
            .into_iter()
            .map(|c| (c.value, c.label))
            .collect();
        assert_eq!(
            models,
            vec![
                ("".into(), "Default (recommended)".into()),
                ("opus".into(), "Opus 5.5".into()),
                ("claude-opus-4-6".into(), "Opus 4.6".into()),
                ("claude-haiku-4-5-20251001".into(), "Haiku 4.5".into()),
            ]
        );

        let with_custom = catalog.model_choices_for(Some("claude-custom-preview"));
        assert!(
            with_custom
                .iter()
                .any(|c| c.value == "claude-custom-preview" && c.label == "claude-custom-preview"),
            "catalog 外のカスタム model ID も先頭に誤表示させないため選択肢に保持する"
        );

        let opus_efforts: Vec<String> = catalog
            .effort_choices_for(Some("opus"))
            .into_iter()
            .map(|c| c.value)
            .collect();
        assert_eq!(opus_efforts, ["", "low", "medium", "high", "xhigh", "max"]);

        let resolved_efforts: Vec<String> = catalog
            .effort_choices_for(Some("claude-opus-5-5"))
            .into_iter()
            .map(|c| c.value)
            .collect();
        assert_eq!(
            resolved_efforts,
            ["", "low", "medium", "high", "xhigh", "max"]
        );

        let opus46_efforts: Vec<String> = catalog
            .effort_choices_for(Some("claude-opus-4-6"))
            .into_iter()
            .map(|c| c.value)
            .collect();
        assert_eq!(opus46_efforts, ["", "low", "medium", "high", "max"]);

        assert!(
            catalog
                .effort_choices_for(Some("claude-haiku-4-5-20251001"))
                .is_empty(),
            "supportsEffort が無い model は effort 候補を出さない"
        );

        // model 切替時に前の model から持ち越した非対応 effort は既定へ戻す。
        let prev = ClaudeSettings {
            model: Some("opus".into()),
            effort: Some("xhigh".into()),
        };
        let switched = catalog
            .normalize_desired(
                Some(&prev),
                &ClaudeSettings {
                    model: Some("claude-opus-4-6".into()),
                    effort: Some("xhigh".into()),
                },
            )
            .expect("carry-over effort resets on model switch");
        assert_eq!(
            switched,
            ClaudeSettings {
                model: Some("claude-opus-4-6".into()),
                effort: None,
            }
        );

        // 同じ model のまま非対応 effort を明示指定した場合は拒否する。
        let cur46 = ClaudeSettings {
            model: Some("claude-opus-4-6".into()),
            effort: Some("high".into()),
        };
        assert!(
            catalog
                .normalize_desired(
                    Some(&cur46),
                    &ClaudeSettings {
                        model: Some("claude-opus-4-6".into()),
                        effort: Some("xhigh".into()),
                    },
                )
                .is_err()
        );

        // model 切替と同時に新しい非対応 effort を明示指定した場合も持ち越し扱いせず拒否する。
        let prev_high = ClaudeSettings {
            model: Some("opus".into()),
            effort: Some("high".into()),
        };
        assert!(
            catalog
                .normalize_desired(
                    Some(&prev_high),
                    &ClaudeSettings {
                        model: Some("claude-opus-4-6".into()),
                        effort: Some("xhigh".into()),
                    },
                )
                .is_err()
        );
    }
}
