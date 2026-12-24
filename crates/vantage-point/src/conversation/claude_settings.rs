use std::sync::Arc;

use serde::{Deserialize, Serialize};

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

/// style 名は利用者が付けたファイル名・表示名なので空白や日本語を許す。shell には渡さない。
fn is_valid_output_style(s: &str) -> bool {
    s.chars().count() <= 128 && s.trim() == s && !s.chars().any(char::is_control)
}

pub(crate) fn normalized_non_default_model(model: Option<&str>) -> Option<&str> {
    model.filter(|s| !s.is_empty() && *s != "default")
}

pub(crate) fn normalized_effort(effort: Option<&str>) -> Option<&str> {
    effort.filter(|s| !s.is_empty())
}

/// `None` は「Claude の設定ファイルに従う」。`"default"` は CLI 標準の style を選ぶ明示の値なので畳まない。
pub(crate) fn normalized_output_style(style: Option<&str>) -> Option<&str> {
    style.filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct ClaudeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub output_style: Option<String>,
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
        if let Some(style) = &self.output_style
            && !is_valid_output_style(style)
        {
            return Err(format!("Claude の output style が不正: {style:?}"));
        }
        Ok(())
    }

    pub fn normalized(&self) -> Self {
        Self {
            model: normalized_non_default_model(self.model.as_deref()).map(str::to_string),
            effort: normalized_effort(self.effort.as_deref()).map(str::to_string),
            output_style: normalized_output_style(self.output_style.as_deref()).map(str::to_string),
        }
    }

    /// 起動引数にする設定。output style は含めない: 引数で渡すと、稼働中に既定へ戻せなくなる
    /// （`apply_flag_settings` の `null` は起動引数の値へ戻る）。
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

/// Composer の `/` に出す command（組み込み・skill・plugin を含む）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeCommand {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub argument_hint: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

/// 説明は数百件ぶんを 1 応答で運ぶので、1 行に出る長さで切る。
const MAX_COMMAND_TEXT_CHARS: usize = 200;

impl ClaudeCommand {
    fn from_value(item: &serde_json::Value) -> Option<Self> {
        let name = |v: &serde_json::Value| {
            let name = v.as_str()?.trim().trim_start_matches('/');
            (!name.is_empty() && !name.contains(char::is_whitespace)).then(|| name.to_string())
        };
        let text = |key: &str| -> String {
            let line = item[key].as_str().unwrap_or_default();
            let words: Vec<&str> = line.split_whitespace().collect();
            words
                .join(" ")
                .chars()
                .take(MAX_COMMAND_TEXT_CHARS)
                .collect()
        };
        // description は model 向けの長文のことがある。CLI は人のメニュー用の短文を別に持つ。
        let menu = text("menuDescription");
        Some(Self {
            name: name(&item["name"])?,
            description: if menu.is_empty() {
                text("description")
            } else {
                menu
            },
            argument_hint: text("argumentHint"),
            aliases: item["aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(name)
                .collect(),
        })
    }

    fn list(value: &serde_json::Value) -> Option<Arc<[Self]>> {
        Some(
            value["commands"]
                .as_array()?
                .iter()
                .filter_map(Self::from_value)
                .collect(),
        )
    }
}

/// `system/commands_changed`（command ファイルの追加などで CLI が全件を送り直す）の一覧。別の行なら `None`。
pub(crate) fn commands_changed(line: &str) -> Option<Arc<[ClaudeCommand]>> {
    // 全行を二重に parse しないための前置き。
    if !line.contains("commands_changed") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if v["type"] != "system" || v["subtype"] != "commands_changed" {
        return None;
    }
    ClaudeCommand::list(&v)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeCatalog {
    pub models: Vec<ClaudeModelInfo>,
    /// lane 投影のたびに catalog ごと clone されるので、数百件の本体は共有する。
    pub commands: Arc<[ClaudeCommand]>,
    pub output_styles: Vec<String>,
    /// VP が上書きしない時に効く style（Claude の設定ファイルの値）。
    pub default_output_style: Option<String>,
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
            let style = |v: &serde_json::Value| {
                v.as_str()
                    .filter(|s| !s.is_empty() && is_valid_output_style(s))
                    .map(str::to_string)
            };
            Some(Self {
                models,
                commands: ClaudeCommand::list(response).unwrap_or_default(),
                output_styles: response["available_output_styles"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(style)
                    .collect(),
                default_output_style: style(&response["output_style"]),
            })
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

    /// 先頭は「Claude の設定に従う」（空文字）。CLI が style を申告しなければ空 = 切替を出さない。
    pub fn output_style_choices_for(&self, selected: Option<&str>) -> Vec<Choice> {
        if self.output_styles.is_empty() {
            return Vec::new();
        }
        let label = |style: &str| match style {
            "default" => "Standard".to_string(),
            other => other.to_string(),
        };
        let inherited = match self.default_output_style.as_deref() {
            Some(style) => format!("Default ({})", label(style)),
            None => "Default".to_string(),
        };
        let gone = normalized_output_style(selected)
            .filter(|sel| !self.output_styles.iter().any(|s| s == sel));
        std::iter::once(Choice {
            value: String::new(),
            label: inherited,
        })
        .chain(
            self.output_styles
                .iter()
                .map(String::as_str)
                .chain(gone)
                .map(|style| Choice {
                    value: style.to_string(),
                    label: label(style),
                }),
        )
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
        let output_style =
            normalized_output_style(desired.output_style.as_deref()).map(str::to_string);
        // CLI は無い style 名も success で受けて黙って無視するので、ここで拒否する。
        // 保存後に style のファイルが消えても、ほかの設定の変更は止めない。
        if let Some(style) = &output_style
            && !self.output_styles.iter().any(|s| s == style)
            && current.and_then(|c| c.output_style.as_ref()) != Some(style)
        {
            return Err(format!(
                "Claude に output style {style:?} はありません（{}）",
                self.output_styles.join(" / ")
            ));
        }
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
                        output_style,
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
            output_style,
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
            ..Default::default()
        };
        assert_eq!(
            s.flag_pairs(),
            vec![("--model", "claude-sonnet-5"), ("--effort", "high")]
        );
        assert!(ClaudeSettings::default().flag_pairs().is_empty());
        let bad = ClaudeSettings {
            model: Some("opus --dangerous".into()),
            effort: Some("high --bad".into()),
            ..Default::default()
        };
        assert!(bad.flag_pairs().is_empty(), "形式外は注入しない");
        assert!(bad.validate_shape().is_err());

        for flag_like in ["-p", "--help", "--dangerously-skip-permissions"] {
            let injected = ClaudeSettings {
                model: None,
                effort: Some(flag_like.into()),
                ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
        };
        let switched = catalog
            .normalize_desired(
                Some(&prev),
                &ClaudeSettings {
                    model: Some("claude-opus-4-6".into()),
                    effort: Some("xhigh".into()),
                    ..Default::default()
                },
            )
            .expect("carry-over effort resets on model switch");
        assert_eq!(
            switched,
            ClaudeSettings {
                model: Some("claude-opus-4-6".into()),
                effort: None,
                ..Default::default()
            }
        );

        // 同じ model のまま非対応 effort を明示指定した場合は拒否する。
        let cur46 = ClaudeSettings {
            model: Some("claude-opus-4-6".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        assert!(
            catalog
                .normalize_desired(
                    Some(&cur46),
                    &ClaudeSettings {
                        model: Some("claude-opus-4-6".into()),
                        effort: Some("xhigh".into()),
                        ..Default::default()
                    },
                )
                .is_err()
        );

        // model 切替と同時に新しい非対応 effort を明示指定した場合も持ち越し扱いせず拒否する。
        let prev_high = ClaudeSettings {
            model: Some("opus".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        assert!(
            catalog
                .normalize_desired(
                    Some(&prev_high),
                    &ClaudeSettings {
                        model: Some("claude-opus-4-6".into()),
                        effort: Some("xhigh".into()),
                        ..Default::default()
                    },
                )
                .is_err()
        );
    }

    /// claude 2.1.355 の `initialize` 応答の形（使う項目だけ）。
    fn catalog() -> ClaudeCatalog {
        ClaudeCatalog::from_initialize_response(&serde_json::json!({
            "models": [{"value": "default", "displayName": "Default"}],
            "commands": [
                {"name": "clear", "description": "Start a new session", "argumentHint": "[name]",
                 "aliases": ["reset", "new"], "builtin": true},
                {"name": "dataviz", "description": "Use this skill whenever\n  you …",
                 "argumentHint": "", "menuDescription": "Draw charts"},
                {"name": "chronista-style:tdd", "description": "x".repeat(500), "aliases": ["tdd"]},
                {"name": "two words"}, {"name": ""}, {"description": "no name"}
            ],
            "output_style": "Explanatory",
            "available_output_styles": ["default", "Explanatory", "私の 文体", "", 3]
        }))
        .unwrap()
    }

    #[test]
    fn catalog_reads_commands_with_hints_and_aliases() {
        let commands = catalog().commands;
        let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["clear", "dataviz", "chronista-style:tdd"]);
        assert_eq!(commands[0].argument_hint, "[name]");
        assert_eq!(commands[0].aliases, ["reset", "new"]);
        assert_eq!(commands[1].description, "Draw charts", "人向けの短文を優先");
        assert_eq!(commands[2].description.chars().count(), 200);
    }

    #[test]
    fn commands_changed_reads_only_the_system_frame() {
        let line = r#"{"type":"system","subtype":"commands_changed","commands":[{"name":"late","description":"d"}],"session_id":"s"}"#;
        assert_eq!(commands_changed(line).unwrap()[0].name, "late");
        for other in [
            r#"{"type":"system","subtype":"commands_changed"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"commands_changed"}]}}"#,
            "commands_changed",
        ] {
            assert!(commands_changed(other).is_none(), "{other}");
        }
    }

    #[test]
    fn output_style_choices_name_the_inherited_style_and_keep_a_vanished_one() {
        let pairs = |selected| -> Vec<(String, String)> {
            catalog()
                .output_style_choices_for(selected)
                .into_iter()
                .map(|c| (c.value, c.label))
                .collect()
        };
        let base = [
            ("", "Default (Explanatory)"),
            ("default", "Standard"),
            ("Explanatory", "Explanatory"),
            ("私の 文体", "私の 文体"),
        ]
        .map(|(v, l)| (v.to_string(), l.to_string()));
        assert_eq!(pairs(None), base);
        assert_eq!(pairs(Some("Explanatory")), base);
        assert_eq!(pairs(Some("消えた"))[4].0, "消えた");
        assert!(
            ClaudeCatalog::default()
                .output_style_choices_for(Some("x"))
                .is_empty(),
            "style を申告しない CLI では切替を出さない"
        );
    }

    #[test]
    fn unknown_output_style_is_rejected_unless_it_was_already_saved() {
        let style = |s: &str| ClaudeSettings {
            output_style: Some(s.into()),
            ..Default::default()
        };
        let catalog = catalog();
        assert_eq!(
            catalog.normalize_desired(None, &style("default")),
            Ok(style("default")),
            "標準の明示は、設定に従う（未指定）と区別する"
        );
        assert_eq!(
            catalog.normalize_desired(None, &style("")),
            Ok(ClaudeSettings::default())
        );
        assert!(catalog.normalize_desired(None, &style("Nope")).is_err());
        assert!(
            catalog
                .normalize_desired(Some(&style("Nope")), &style("Nope"))
                .is_ok()
        );
        for bad in ["a\nb", " x", &"x".repeat(129)] {
            assert!(style(bad).validate_shape().is_err(), "{bad:?}");
        }
        assert!(
            style("Explanatory").flag_pairs().is_empty(),
            "起動引数にすると稼働中に既定へ戻せない"
        );
    }
}
