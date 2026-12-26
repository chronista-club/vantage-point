use super::agy_settings::AgySettings;
use super::bokka_settings::BokkaSettings;
use super::claude_settings::ClaudeSettings;
use super::codex_settings::CodexSelection;
use super::engine::EngineKind;
use super::grok_settings::GrokSettings;
use super::muse_settings::MuseSettings;
use super::vpcode_catalog::VpcodeSettings;
#[cfg(test)]
use ts_rs::TS;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum EngineSettings {
    Claude(ClaudeSettings),
    Codex(
        #[cfg_attr(
            test,
            ts(type = "import('@chronista-club/agent-chat/protocol').CodexSelection")
        )]
        CodexSelection,
    ),
    Vpcode(VpcodeSettings),
    Agy(AgySettings),
    Muse(MuseSettings),
    Bokka(BokkaSettings),
    Grok(GrokSettings),
}

impl EngineSettings {
    pub fn kind(&self) -> EngineKind {
        match self {
            Self::Claude(_) => EngineKind::Claude,
            Self::Codex(_) => EngineKind::Codex,
            Self::Vpcode(_) => EngineKind::Vpcode,
            Self::Agy(_) => EngineKind::Agy,
            Self::Muse(_) => EngineKind::Muse,
            Self::Bokka(_) => EngineKind::Bokka,
            Self::Grok(_) => EngineKind::Grok,
        }
    }

    pub fn validate_shape(&self) -> Result<(), String> {
        match self {
            Self::Claude(s) => s.validate_shape(),
            Self::Codex(s) => s.validate_shape(),
            Self::Vpcode(s) => s.validate_shape(),
            Self::Agy(s) => s.validate_shape(),
            Self::Muse(s) => s.validate_shape(),
            Self::Bokka(s) => s.validate_shape(),
            Self::Grok(s) => s.validate_shape(),
        }
    }

    pub fn from_model(kind: EngineKind, model: String) -> Option<Self> {
        match kind {
            EngineKind::Claude => Some(Self::Claude(ClaudeSettings {
                model: Some(model),
                ..Default::default()
            })),
            EngineKind::Vpcode => Some(Self::Vpcode(VpcodeSettings { model })),
            EngineKind::Muse => Some(Self::Muse(MuseSettings {
                model: Some(model),
                ..Default::default()
            })),
            EngineKind::Agy => Some(Self::Agy(AgySettings {
                model: Some(model),
                ..Default::default()
            })),
            EngineKind::Codex | EngineKind::Grok | EngineKind::OpenCode | EngineKind::Bokka => None,
        }
    }

    /// model の軸だけを替える。model 単独の指定を受けない engine は `None`。
    pub fn with_model(&self, model: &str) -> Option<Self> {
        let mut next = self.clone();
        let model = model.to_string();
        match &mut next {
            Self::Claude(s) => s.model = Some(model),
            Self::Vpcode(s) => s.model = model,
            Self::Agy(s) => s.model = Some(model),
            Self::Muse(s) => s.model = Some(model),
            Self::Codex(_) | Self::Grok(_) | Self::Bokka(_) => return None,
        }
        Some(next)
    }

    pub fn claude(&self) -> Option<&ClaudeSettings> {
        match self {
            Self::Claude(s) => Some(s),
            _ => None,
        }
    }

    pub fn codex(&self) -> Option<&CodexSelection> {
        match self {
            Self::Codex(s) => Some(s),
            _ => None,
        }
    }

    pub fn vpcode(&self) -> Option<&VpcodeSettings> {
        match self {
            Self::Vpcode(s) => Some(s),
            _ => None,
        }
    }

    pub fn muse(&self) -> Option<&MuseSettings> {
        match self {
            Self::Muse(s) => Some(s),
            _ => None,
        }
    }

    pub fn bokka(&self) -> Option<&BokkaSettings> {
        match self {
            Self::Bokka(s) => Some(s),
            _ => None,
        }
    }

    pub fn grok(&self) -> Option<&GrokSettings> {
        match self {
            Self::Grok(s) => Some(s),
            _ => None,
        }
    }

    pub fn agy(&self) -> Option<&AgySettings> {
        match self {
            Self::Agy(s) => Some(s),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bokka_settings_roundtrip_and_validation() {
        let wire = serde_json::json!({"bokka": {"model": "pfnet/plamo-3-8b:q4_k_m@v1+fp16"}});
        let settings: EngineSettings =
            serde_json::from_value(wire.clone()).expect("Bokka settings");
        assert_eq!(settings.kind().agent_name(), "bokka");
        assert!(settings.validate_shape().is_ok());
        assert_eq!(serde_json::to_value(settings).unwrap(), wire);
        for bad_model in [
            "",
            "x'; echo BAD",
            "model with space",
            "bad\nmodel",
            &"a".repeat(257),
        ] {
            let bad: EngineSettings =
                serde_json::from_value(serde_json::json!({"bokka": {"model": bad_model}})).unwrap();
            assert!(bad.validate_shape().is_err(), "should reject {bad_model:?}");
        }
    }

    #[test]
    fn muse_settings_roundtrip_and_validation() {
        let wire = serde_json::json!({"muse": {"model": "muse-spark-1.3", "mode": "onRequest"}});
        let settings: EngineSettings = serde_json::from_value(wire.clone()).expect("Muse settings");
        assert_eq!(settings.kind().agent_name(), "muse");
        assert!(settings.validate_shape().is_ok());
        assert_eq!(serde_json::to_value(settings).unwrap(), wire);
        let bad: EngineSettings =
            serde_json::from_value(serde_json::json!({"muse": {"model": "x'; echo BAD"}})).unwrap();
        assert!(bad.validate_shape().is_err());
    }

    #[test]
    fn grok_settings_accept_engine_values_without_a_fixed_catalog() {
        let wire = serde_json::json!({"grok": {"model": "future-model", "reasoning_effort": "future-effort"}});
        let settings: EngineSettings = serde_json::from_value(wire.clone()).expect("Grok settings");
        assert_eq!(settings.kind(), EngineKind::Grok);
        assert!(settings.validate_shape().is_ok());
        assert_eq!(serde_json::to_value(settings).unwrap(), wire);
    }

    #[test]
    fn externally_tagged_by_engine() {
        let s = EngineSettings::Claude(ClaudeSettings {
            model: Some("claude-sonnet-5".into()),
            effort: None,
            ..Default::default()
        });
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({"claude": {"model": "claude-sonnet-5"}})
        );
        let s = EngineSettings::Codex(CodexSelection {
            model: "gpt".into(),
            effort: "high".into(),
        });
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({"codex": {"model": "gpt", "effort": "high"}})
        );
        let back: EngineSettings =
            serde_json::from_value(serde_json::json!({"vpcode": {"model": "openai/gpt-oss-20b"}}))
                .unwrap();
        assert_eq!(back.kind(), EngineKind::Vpcode);
        let s = EngineSettings::Agy(AgySettings {
            thought_level: Some("low".into()),
            ..Default::default()
        });
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({"agy": {"thought_level": "low"}})
        );
        let back: EngineSettings =
            serde_json::from_value(serde_json::json!({"agy": {"mode": "plan"}})).unwrap();
        assert_eq!(back.kind(), EngineKind::Agy);
        assert_eq!(back.agy().and_then(|a| a.mode.as_deref()), Some("plan"));
    }

    #[test]
    fn from_model_only_for_engines_that_take_a_model_intent() {
        assert!(EngineSettings::from_model(EngineKind::Claude, "m".into()).is_some());
        assert!(EngineSettings::from_model(EngineKind::Vpcode, "m".into()).is_some());
        assert_eq!(
            EngineSettings::from_model(EngineKind::Agy, "gemini-4-neon".into()),
            Some(EngineSettings::Agy(AgySettings {
                model: Some("gemini-4-neon".into()),
                ..Default::default()
            }))
        );
        assert!(EngineSettings::from_model(EngineKind::Codex, "m".into()).is_none());
        assert!(EngineSettings::from_model(EngineKind::Grok, "m".into()).is_none());
        for kind in EngineKind::ALL {
            assert_eq!(
                EngineSettings::from_model(kind, "m".into()).is_some(),
                kind.takes_model_intent(),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn validate_shape_is_the_injection_guard() {
        let bad = EngineSettings::Claude(ClaudeSettings {
            model: Some("opus --dangerous".into()),
            effort: None,
            ..Default::default()
        });
        assert!(bad.validate_shape().is_err());
        let ok = EngineSettings::Claude(ClaudeSettings::default());
        assert!(ok.validate_shape().is_ok());
        let bad_agy = EngineSettings::Agy(AgySettings {
            mode: Some("plan'; rm".into()),
            ..Default::default()
        });
        assert!(
            bad_agy.validate_shape().is_err(),
            "agy も各 module の検査に委譲"
        );
    }

    #[test]
    fn export_engine_settings_ts() {
        <EngineSettings as TS>::export_all(&ts_rs::Config::from_env())
            .expect("EngineSettings の TS export 失敗");
    }
}
