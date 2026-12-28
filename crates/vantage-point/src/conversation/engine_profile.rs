//! engine 別の既定プロファイル（Model / Effort / 権限 Mode）を、新しい session の初期設定に解決する。
//!
//! 候補は engine が名乗ったものだけを使う。稼働中の engine から観測した catalog を daemon 全体で控え、
//! engine の休眠後も設定画面から選べるようにする（daemon の再起動で消える。未観測は「候補なし」と区別する）。

use std::collections::HashMap;
use std::sync::RwLock;

use super::EngineSettings;
use super::acp_config::AcpConfigOption;
use super::agy_settings::AgySettings;
use super::bokka_settings::BokkaSettings;
use super::claude_settings::{ClaudeCatalog, ClaudeSettings, is_valid_effort};
use super::codex_host::permissions::PRESETS;
use super::codex_settings::{CodexModel, CodexSelection};
use super::engine::EngineKind;
use super::event::CodexPermissionChoice;
use super::grok_settings::GrokSettings;
use super::muse_settings::MuseSettings;
use super::vpcode_catalog::VpcodeSettings;
use crate::settings_file::EngineProfile;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileAxis {
    Model,
    Effort,
    Mode,
}

impl ProfileAxis {
    pub const ALL: [Self; 3] = [Self::Model, Self::Effort, Self::Mode];

    pub fn name(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Effort => "effort",
            Self::Mode => "mode",
        }
    }
}

impl EngineKind {
    /// VP が新しい session に渡せる軸。渡しても効かない軸は設定させない。
    pub fn profile_axes(self) -> &'static [ProfileAxis] {
        use ProfileAxis::{Effort, Mode, Model};
        match self {
            Self::Claude | Self::Codex | Self::Agy => &[Model, Effort, Mode],
            Self::Grok => &[Model, Effort],
            Self::Muse | Self::Vpcode => &[Model, Mode],
            Self::Bokka => &[Model],
            // model は opencode 自身の config が持つ。
            Self::OpenCode => &[],
        }
    }

    fn acp_option_id(self, axis: ProfileAxis) -> &'static str {
        match (self, axis) {
            (Self::Agy, ProfileAxis::Effort) => "thought_level",
            (_, ProfileAxis::Effort) => "reasoning_effort",
            (_, ProfileAxis::Model) => "model",
            (_, ProfileAxis::Mode) => "mode",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ProfileChoice {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
}

impl ProfileChoice {
    fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            disabled_reason: None,
        }
    }
}

/// engine が最後に名乗った候補。
#[derive(Debug, Clone, Default)]
pub struct EngineCatalog {
    pub claude: Option<ClaudeCatalog>,
    pub codex_models: Vec<CodexModel>,
    pub codex_modes: Vec<CodexPermissionChoice>,
    pub acp: HashMap<&'static str, Vec<AcpConfigOption>>,
}

static OBSERVED: RwLock<Option<EngineCatalog>> = RwLock::new(None);

fn observe(update: impl FnOnce(&mut EngineCatalog)) {
    let mut slot = OBSERVED
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    update(slot.get_or_insert_with(EngineCatalog::default));
}

pub fn observe_claude(catalog: &ClaudeCatalog) {
    observe(|c| c.claude = Some(catalog.clone()));
}

/// 取得に失敗した空の一覧で、前に観測した候補を消さない。
pub fn observe_codex_models(models: &[CodexModel]) {
    if !models.is_empty() {
        observe(|c| c.codex_models = models.to_vec());
    }
}

pub fn observe_codex_modes(modes: Vec<CodexPermissionChoice>) {
    if !modes.is_empty() {
        observe(|c| c.codex_modes = modes);
    }
}

pub fn observe_acp(engine: &'static str, options: &[AcpConfigOption]) {
    if options.is_empty() {
        return;
    }
    let known = OBSERVED
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|c| c.acp.get(engine).is_some_and(|o| o == options));
    if !known {
        observe(|c| {
            c.acp.insert(engine, options.to_vec());
        });
    }
}

pub fn observed() -> EngineCatalog {
    OBSERVED
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_default()
}

impl EngineCatalog {
    /// `None` = まだ観測していない。`Some(空)` = 観測したが、この model では選べない。
    /// 「既定」（未指定）は含めない。`model` は effort の候補を決める、選択中の model。
    pub fn choices(
        &self,
        kind: EngineKind,
        axis: ProfileAxis,
        model: Option<&str>,
    ) -> Option<Vec<ProfileChoice>> {
        let fixed = |choices: Vec<super::engine::Choice>| -> Vec<ProfileChoice> {
            choices
                .into_iter()
                .filter(|c| !c.value.is_empty())
                .map(|c| ProfileChoice::new(c.value, c.label))
                .collect()
        };
        match (kind, axis) {
            (EngineKind::Claude, ProfileAxis::Model) => self
                .claude
                .as_ref()
                .map(|c| fixed(c.model_choices_for(model))),
            (EngineKind::Claude, ProfileAxis::Effort) => self
                .claude
                .as_ref()
                .map(|c| fixed(c.effort_choices_for(model))),
            (EngineKind::Claude | EngineKind::Vpcode, ProfileAxis::Mode) => {
                Some(fixed(kind.permission_choices()))
            }
            (EngineKind::Vpcode, ProfileAxis::Model) => {
                Some(fixed(kind.model_choices())).filter(|c| !c.is_empty())
            }
            (EngineKind::Codex, ProfileAxis::Model) => (!self.codex_models.is_empty()).then(|| {
                self.codex_models
                    .iter()
                    .map(|m| ProfileChoice::new(&m.model, &m.label))
                    .collect()
            }),
            (EngineKind::Codex, ProfileAxis::Effort) => {
                (!self.codex_models.is_empty()).then(|| {
                    self.codex_model(model)
                        .map(|m| m.efforts.iter().map(|e| ProfileChoice::new(e, e)).collect())
                        .unwrap_or_default()
                })
            }
            (EngineKind::Codex, ProfileAxis::Mode) if self.codex_modes.is_empty() => Some(
                PRESETS
                    .iter()
                    .map(|p| ProfileChoice::new(p.id, p.label))
                    .collect(),
            ),
            (EngineKind::Codex, ProfileAxis::Mode) => Some(
                self.codex_modes
                    .iter()
                    .map(|c| ProfileChoice {
                        value: c.id.clone(),
                        label: c.label.clone(),
                        disabled_reason: c.disabled_reason.clone(),
                    })
                    .collect(),
            ),
            _ => self.acp.get(kind.agent_name()).map(|options| {
                options
                    .iter()
                    .find(|o| o.id == kind.acp_option_id(axis))
                    .map(|o| {
                        o.choices
                            .iter()
                            .map(|c| ProfileChoice::new(&c.value, &c.name))
                            .collect()
                    })
                    .unwrap_or_default()
            }),
        }
    }

    fn codex_model(&self, model: Option<&str>) -> Option<&CodexModel> {
        self.codex_models.iter().find(|m| Some(&*m.model) == model)
    }

    /// Codex の設定は model と effort の組でしか渡せないので、欠けた effort は model の既定で補う。
    fn codex_selection(&self, profile: &EngineProfile) -> Option<CodexSelection> {
        let model = profile.model.clone()?;
        let known = self.codex_model(Some(&model));
        if known.is_none() && !self.codex_models.is_empty() {
            return None;
        }
        let effort = profile
            .effort
            .clone()
            .filter(|e| known.is_none_or(|m| m.efforts.contains(e)))
            .or_else(|| known.map(|m| m.default_effort.clone()))?;
        Some(CodexSelection { model, effort })
    }
}

/// 新しい session に最初から持たせる設定。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSeed {
    pub settings: Option<EngineSettings>,
    /// 権限 mode を `EngineSettings` に持たない engine（Claude / Codex / VPCode）の初期値。
    /// 解釈できない mode は、どの engine でも捨てずにここへ残す（[`mode_refusal`] が起動を止める）。
    pub permission_mode: Option<String>,
    /// effort と組にできない Codex の model（[`codex_unpaired_model`]）。
    pub start_model: Option<String>,
}

impl SessionSeed {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// `explicit_model` は呼び手が名指しした model。model 単独の指定を受けない engine では無視する。
pub fn resolve_seed(
    kind: EngineKind,
    profile: &EngineProfile,
    explicit_model: Option<&str>,
    catalog: &EngineCatalog,
) -> SessionSeed {
    // 1 軸の書き間違いで、ほかの軸（特に権限）まで失わないよう、軸ごとに検査する。
    let usable = |axis: ProfileAxis, value: &Option<String>| {
        let value = value.as_deref()?;
        match validate_axis(kind, axis, value) {
            Ok(()) => Some(value.to_string()),
            Err(e) => {
                tracing::warn!("既定プロファイルの値を適用しません: {e}");
                None
            }
        }
    };
    let explicit = explicit_model.map(str::trim).filter(|m| !m.is_empty());
    let explicit = if kind.takes_model_intent() {
        explicit.filter(|m| usable(ProfileAxis::Model, &Some((*m).to_string())).is_some())
    } else {
        if let Some(model) = explicit {
            tracing::warn!(
                "{} は VP からの model 単独指定を受けないため無視: {model:?}",
                kind.agent_name()
            );
        }
        None
    };
    let profile = &EngineProfile {
        engine: profile.engine.clone(),
        model: usable(ProfileAxis::Model, &profile.model),
        effort: usable(ProfileAxis::Effort, &profile.effort),
        mode: profile.mode.clone(),
    };
    let model = explicit
        .map(str::to_string)
        .or_else(|| profile.model.clone());
    let effort = profile.effort.clone();
    let wanted_mode = profile
        .mode
        .as_deref()
        .filter(|_| kind.profile_axes().contains(&ProfileAxis::Mode))
        .map(|m| canonical_mode(kind, m).to_string());
    let mode = wanted_mode.clone().filter(|m| is_valid_mode(kind, m));
    let mut start_model = None;
    let settings = match kind {
        EngineKind::Claude => {
            let effort = effort.filter(|e| {
                catalog
                    .claude
                    .as_ref()
                    .is_none_or(|c| c.supported_efforts_for(model.as_deref()).contains(e))
            });
            some_unless_default(ClaudeSettings {
                model,
                effort,
                output_style: None,
            })
            .map(EngineSettings::Claude)
        }
        EngineKind::Codex => {
            let selection = catalog.codex_selection(profile);
            start_model = codex_unpaired_model(profile, catalog);
            if selection.is_none() && start_model.is_none() && profile.model.is_some() {
                tracing::warn!(
                    "Codex の既定 model / effort を今の候補で確認できないため適用しません: {profile:?}"
                );
            }
            selection.map(EngineSettings::Codex)
        }
        EngineKind::Grok => some_unless_default(GrokSettings {
            model,
            reasoning_effort: effort,
        })
        .map(EngineSettings::Grok),
        EngineKind::Agy => some_unless_default(AgySettings {
            // thought_level の候補は model で変わるので、別の model を名指しされたら持ち込まない。
            thought_level: effort.filter(|_| model == profile.model),
            model,
            mode: mode.clone(),
        })
        .map(EngineSettings::Agy),
        EngineKind::Muse => some_unless_default(MuseSettings {
            model,
            mode: mode.clone(),
        })
        .map(EngineSettings::Muse),
        EngineKind::Bokka => some_unless_default(BokkaSettings {
            model,
            profile: None,
        })
        .map(EngineSettings::Bokka),
        EngineKind::Vpcode => model.map(|model| EngineSettings::Vpcode(VpcodeSettings { model })),
        EngineKind::OpenCode => None,
    };
    let settings = settings.filter(|s| match s.validate_shape() {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("既定プロファイルの設定が不正なため適用しません: {e}");
            false
        }
    });
    let permission_mode =
        wanted_mode.filter(|m| holds_permission_mode(kind) || !is_valid_mode(kind, m));
    SessionSeed {
        settings,
        permission_mode,
        start_model,
    }
}

fn some_unless_default<T: Default + PartialEq>(value: T) -> Option<T> {
    (value != T::default()).then_some(value)
}

/// effort と組にできない Codex の model。候補を観測するまで model の既定 effort が分からないので、
/// 新しい会話を始める要求に model だけを添える。
pub fn codex_unpaired_model(profile: &EngineProfile, catalog: &EngineCatalog) -> Option<String> {
    profile
        .model
        .clone()
        .filter(|_| profile.effort.is_none() && catalog.codex_models.is_empty())
        .filter(|m| validate_axis(EngineKind::Codex, ProfileAxis::Model, m).is_ok())
}

/// Mode を Console（TUI）の起動引数にも渡せるか。CLI の語彙が Chat と同じ engine だけ。
/// 似た引数への読み替えはしない（意味も、再開した時の残り方も CLI ごとに違う）。
pub fn mode_reaches_console(kind: EngineKind) -> bool {
    matches!(kind, EngineKind::Claude | EngineKind::Agy)
}

/// engine の承認要求を、VP が利用者に尋ねずに許可するか（ACP の host）。
pub fn auto_approves(kind: EngineKind) -> bool {
    matches!(
        kind,
        EngineKind::Grok
            | EngineKind::OpenCode
            | EngineKind::Agy
            | EngineKind::Muse
            | EngineKind::Bokka
    )
}

/// 権限 mode を `SessionEntry::permission_mode` に持つ engine か。
pub fn holds_permission_mode(kind: EngineKind) -> bool {
    matches!(
        kind,
        EngineKind::Claude | EngineKind::Codex | EngineKind::Vpcode
    )
}

/// Claude の `default` は、CLI と Chat の表示では `manual`。手で書く人は表示の方を書く。
pub fn canonical_mode(kind: EngineKind, mode: &str) -> &str {
    match (kind, mode) {
        (EngineKind::Claude, "manual") => "default",
        _ => mode,
    }
}

/// 台帳の mode を守って起動できないなら、その理由。
/// 解釈できない mode を捨てると engine の既定（多くは制限なし）で始まるので、起動の方を止める。
pub fn mode_refusal(agent: &str, permission_mode: Option<&str>) -> Option<String> {
    let mode = permission_mode?;
    let kind = EngineKind::from_agent(agent)?;
    (!holds_permission_mode(kind) || !is_valid_mode(kind, mode)).then(|| {
        format!(
            "{agent} の既定の Mode を解釈できないため、起動を止めました。設定 ＞ 動作 ＞ Agent & Model で選び直し、新しい session を開いてください"
        )
    })
}

/// 起動引数や engine への要求に入る値なので、語彙が決まっている engine はその語彙だけを通す。
pub fn is_valid_mode(kind: EngineKind, mode: &str) -> bool {
    match kind {
        EngineKind::Claude | EngineKind::Vpcode => {
            kind.permission_choices().iter().any(|c| c.value == mode)
        }
        EngineKind::Codex => {
            PRESETS.iter().any(|p| p.id == mode)
                || mode.strip_prefix("profile:").is_some_and(|id| {
                    !id.is_empty()
                        && id.len() <= 256
                        && !id.starts_with(':')
                        && !id.chars().any(char::is_control)
                })
        }
        _ => {
            !mode.is_empty()
                && !mode.starts_with('-')
                && mode.len() <= 64
                && mode
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        }
    }
}

/// 1 軸の値を検査する。候補との照合はしない（候補は未観測のことがあり、engine 側でも変わる）。
pub fn validate_axis(kind: EngineKind, axis: ProfileAxis, value: &str) -> Result<(), String> {
    let agent = kind.agent_name();
    if !kind.profile_axes().contains(&axis) {
        return Err(format!(
            "{agent} の {} は VP から指定できません",
            axis.name()
        ));
    }
    let ok = match axis {
        ProfileAxis::Mode => is_valid_mode(kind, value),
        ProfileAxis::Effort => is_valid_effort(value),
        ProfileAxis::Model => {
            let model = value.to_string();
            let probe = match kind {
                EngineKind::Codex => Some(EngineSettings::Codex(CodexSelection {
                    model,
                    effort: "low".into(),
                })),
                EngineKind::Grok => Some(EngineSettings::Grok(GrokSettings {
                    model: Some(model),
                    reasoning_effort: None,
                })),
                EngineKind::Bokka => Some(EngineSettings::Bokka(BokkaSettings {
                    model: Some(model),
                    profile: None,
                })),
                _ => EngineSettings::from_model(kind, model),
            };
            probe.is_some_and(|s| s.validate_shape().is_ok())
        }
    };
    ok.then_some(())
        .ok_or_else(|| format!("{agent} の {} の形式が不正です: {value:?}", axis.name()))
}

/// model を替えたあとの effort を、新しい model で使える値に揃える。
/// 候補を観測していなければ、確かめられないので触らない。
pub fn reconcile_effort(kind: EngineKind, profile: &mut EngineProfile, catalog: &EngineCatalog) {
    if kind == EngineKind::Codex {
        profile.effort = match &profile.model {
            // Codex は model 抜きの effort を渡せない。
            None => None,
            Some(_) => catalog
                .codex_selection(profile)
                .map(|s| s.effort)
                .or_else(|| profile.effort.clone()),
        };
        return;
    }
    // ACP の effort 候補は観測した時の model のものなので、別の model の判定には使えない。
    if kind == EngineKind::Claude
        && let Some(claude) = &catalog.claude
    {
        let allowed = claude.supported_efforts_for(profile.model.as_deref());
        profile.effort = profile.effort.take().filter(|e| allowed.contains(e));
    }
}

/// settings.kdl の既定プロファイルから、新しい session の初期設定を作る。
pub fn seed_for_new_session(agent: &str, explicit_model: Option<&str>) -> SessionSeed {
    let Some(kind) = EngineKind::from_agent(agent) else {
        return SessionSeed::default();
    };
    let profile = crate::settings_file::SettingsFile::load().engine_profile(agent);
    resolve_seed(kind, &profile, explicit_model, &observed())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::acp_config::AcpConfigChoice;

    fn profile(model: Option<&str>, effort: Option<&str>, mode: Option<&str>) -> EngineProfile {
        EngineProfile {
            engine: None,
            model: model.map(Into::into),
            effort: effort.map(Into::into),
            mode: mode.map(Into::into),
        }
    }

    fn catalog() -> EngineCatalog {
        let claude = ClaudeCatalog::from_initialize_response(&serde_json::json!({"models": [
            {"value": "default", "displayName": "Default", "supportsEffort": true,
             "supportedEffortLevels": ["low", "high"]},
            {"value": "opus", "displayName": "Opus", "supportsEffort": true,
             "supportedEffortLevels": ["low", "high", "max"]},
            {"value": "haiku", "displayName": "Haiku"},
        ]}));
        let codex = |model: &str, efforts: &[&str], default: &str| CodexModel {
            model: model.into(),
            label: model.to_uppercase(),
            efforts: efforts.iter().map(|e| (*e).into()).collect(),
            default_effort: default.into(),
        };
        EngineCatalog {
            claude,
            codex_models: vec![
                codex("gpt-a", &["low", "high"], "low"),
                codex("gpt-b", &["medium"], "medium"),
            ],
            codex_modes: Vec::new(),
            acp: HashMap::from([(
                "agy",
                vec![AcpConfigOption {
                    id: "thought_level".into(),
                    name: "Thinking".into(),
                    current_value: "low".into(),
                    choices: vec![AcpConfigChoice {
                        value: "low".into(),
                        name: "Low".into(),
                        description: None,
                    }],
                }],
            )]),
        }
    }

    fn seed_json(
        kind: EngineKind,
        p: &EngineProfile,
        explicit: Option<&str>,
    ) -> (serde_json::Value, Option<String>) {
        let seed = resolve_seed(kind, p, explicit, &catalog());
        (
            serde_json::to_value(seed.settings).unwrap(),
            seed.permission_mode,
        )
    }

    #[test]
    fn each_engine_receives_only_the_axes_it_understands() {
        let cases = [
            (
                EngineKind::Claude,
                profile(Some("opus"), Some("max"), Some("plan")),
                serde_json::json!({"claude": {"model": "opus", "effort": "max"}}),
                Some("plan"),
            ),
            (
                EngineKind::Codex,
                profile(Some("gpt-a"), Some("high"), Some("auto-review")),
                serde_json::json!({"codex": {"model": "gpt-a", "effort": "high"}}),
                Some("auto-review"),
            ),
            (
                EngineKind::Grok,
                profile(Some("grok-x"), Some("high"), Some("plan")),
                serde_json::json!({"grok": {"model": "grok-x", "reasoning_effort": "high"}}),
                None,
            ),
            (
                EngineKind::Agy,
                profile(Some("gemini"), Some("low"), Some("plan")),
                serde_json::json!({"agy": {"model": "gemini", "thought_level": "low", "mode": "plan"}}),
                None,
            ),
            (
                EngineKind::Muse,
                profile(Some("spark"), Some("high"), Some("onRequest")),
                serde_json::json!({"muse": {"model": "spark", "mode": "onRequest"}}),
                None,
            ),
            (
                EngineKind::Bokka,
                profile(Some("a/b:q4"), Some("high"), Some("plan")),
                serde_json::json!({"bokka": {"model": "a/b:q4"}}),
                None,
            ),
            (
                EngineKind::Vpcode,
                profile(Some("qwen/x"), Some("high"), Some("auto")),
                serde_json::json!({"vpcode": {"model": "qwen/x"}}),
                Some("auto"),
            ),
            (
                EngineKind::OpenCode,
                profile(Some("x"), Some("high"), Some("plan")),
                serde_json::Value::Null,
                None,
            ),
        ];
        for (kind, p, settings, mode) in cases {
            assert_eq!(
                seed_json(kind, &p, None),
                (settings, mode.map(str::to_string)),
                "{kind:?}"
            );
        }
        for kind in EngineKind::ALL {
            assert!(
                resolve_seed(kind, &EngineProfile::default(), None, &catalog()).is_empty(),
                "未設定なら engine の既定のまま: {kind:?}"
            );
        }
    }

    #[test]
    fn explicit_model_wins_and_keeps_only_compatible_axes() {
        let claude = profile(Some("opus"), Some("max"), Some("plan"));
        assert_eq!(
            seed_json(EngineKind::Claude, &claude, Some(" haiku ")),
            (
                serde_json::json!({"claude": {"model": "haiku"}}),
                Some("plan".into())
            ),
            "haiku は effort を持たない"
        );
        let agy = profile(Some("gemini"), Some("low"), Some("plan"));
        assert_eq!(
            seed_json(EngineKind::Agy, &agy, Some("other")).0,
            serde_json::json!({"agy": {"model": "other", "mode": "plan"}})
        );
        assert_eq!(
            seed_json(
                EngineKind::Codex,
                &profile(Some("gpt-a"), Some("high"), None),
                Some("opus")
            )
            .0,
            serde_json::json!({"codex": {"model": "gpt-a", "effort": "high"}}),
            "model 単独を受けない engine では profile を使う"
        );
    }

    #[test]
    fn codex_selection_is_always_a_valid_pair() {
        let codex = |m, e| seed_json(EngineKind::Codex, &profile(m, e, None), None).0;
        assert_eq!(
            codex(Some("gpt-b"), Some("high")),
            serde_json::json!({"codex": {"model": "gpt-b", "effort": "medium"}})
        );
        assert!(codex(Some("gone"), Some("high")).is_null(), "消えた model");
        assert!(codex(None, Some("high")).is_null());
        let unobserved = resolve_seed(
            EngineKind::Codex,
            &profile(Some("gpt-z"), Some("high"), None),
            None,
            &EngineCatalog::default(),
        );
        assert!(unobserved.settings.is_some(), "未観測なら保存値を信じる");
        let alone = profile(Some("gpt-z"), None, None);
        assert_eq!(
            codex_unpaired_model(&alone, &EngineCatalog::default()).as_deref(),
            Some("gpt-z"),
            "組にできない間も model の指定は失わない"
        );
        let seed = resolve_seed(EngineKind::Codex, &alone, None, &EngineCatalog::default());
        assert_eq!(seed.start_model.as_deref(), Some("gpt-z"));
        assert_eq!(codex_unpaired_model(&alone, &catalog()), None);
    }

    #[test]
    fn hand_edited_garbage_never_reaches_an_engine() {
        assert!(
            seed_json(
                EngineKind::Claude,
                &profile(Some("a; rm -rf /"), None, None),
                None
            )
            .0
            .is_null()
        );
        assert_eq!(
            seed_json(
                EngineKind::Agy,
                &profile(Some("bad value"), Some("low"), Some("plan")),
                None
            )
            .0,
            serde_json::json!({"agy": {"thought_level": "low", "mode": "plan"}}),
            "model の書き間違いで mode を失わない"
        );
        assert_eq!(
            seed_json(
                EngineKind::Muse,
                &profile(None, None, Some("onRequest")),
                Some("a/b")
            )
            .0,
            serde_json::json!({"muse": {"mode": "onRequest"}}),
            "名指しの model が不正でも mode を失わない"
        );
    }

    #[test]
    fn an_unusable_mode_stops_the_engine_instead_of_loosening_it() {
        for (kind, mode) in [
            (EngineKind::Claude, "x; rm"),
            (EngineKind::Claude, "Plan"),
            (EngineKind::Codex, "nope"),
            (EngineKind::Codex, "profile::workspace"),
            (EngineKind::Vpcode, "bypassPermissions"),
            (EngineKind::Agy, "bad value"),
            (EngineKind::Agy, "-plan"),
            (EngineKind::Muse, "bad value"),
        ] {
            let seed = resolve_seed(
                kind,
                &profile(None, None, Some(mode)),
                None,
                &EngineCatalog::default(),
            );
            assert_eq!(seed.settings, None);
            assert!(
                mode_refusal(kind.agent_name(), seed.permission_mode.as_deref()).is_some(),
                "{kind:?} {mode}"
            );
        }
        for (kind, mode, saved) in [
            (EngineKind::Claude, "manual", Some("default")),
            (EngineKind::Codex, "profile:team", Some("profile:team")),
            (EngineKind::Agy, "plan", None),
            (EngineKind::Grok, "plan", None),
        ] {
            let (_, mode) = seed_json(kind, &profile(None, None, Some(mode)), None);
            assert_eq!(mode.as_deref(), saved, "{kind:?}");
            assert_eq!(mode_refusal(kind.agent_name(), mode.as_deref()), None);
        }
    }

    #[test]
    fn choices_distinguish_unobserved_from_unavailable() {
        let empty = EngineCatalog::default();
        let seen = catalog();
        let values = |c: Option<Vec<ProfileChoice>>| {
            c.map(|c| c.into_iter().map(|c| c.value).collect::<Vec<_>>())
        };
        for kind in [EngineKind::Claude, EngineKind::Codex, EngineKind::Agy] {
            assert_eq!(
                empty.choices(kind, ProfileAxis::Model, None),
                None,
                "{kind:?}"
            );
        }
        assert_eq!(
            values(seen.choices(EngineKind::Claude, ProfileAxis::Model, None)),
            Some(vec!["opus".into(), "haiku".into()]),
            "「既定」は呼び手が足す"
        );
        assert_eq!(
            values(seen.choices(EngineKind::Claude, ProfileAxis::Effort, Some("haiku"))),
            Some(vec![])
        );
        assert_eq!(
            values(seen.choices(EngineKind::Codex, ProfileAxis::Effort, Some("gpt-b"))),
            Some(vec!["medium".into()])
        );
        assert_eq!(
            values(seen.choices(EngineKind::Codex, ProfileAxis::Effort, None)),
            Some(vec![]),
            "Codex は model を選ぶまで effort を選べない"
        );
        assert_eq!(
            values(empty.choices(EngineKind::Codex, ProfileAxis::Mode, None)),
            Some(PRESETS.iter().map(|p| p.id.to_string()).collect())
        );
        assert_eq!(
            values(seen.choices(EngineKind::Agy, ProfileAxis::Effort, None)),
            Some(vec!["low".into()])
        );
        assert_eq!(
            values(seen.choices(EngineKind::Agy, ProfileAxis::Mode, None)),
            Some(vec![])
        );
    }

    #[test]
    fn changing_the_model_drops_an_effort_it_does_not_offer() {
        let reconciled = |kind, mut p: EngineProfile| {
            reconcile_effort(kind, &mut p, &catalog());
            p.effort
        };
        let p = |m, e| profile(m, e, None);
        assert_eq!(
            reconciled(EngineKind::Claude, p(Some("haiku"), Some("max"))),
            None
        );
        assert_eq!(
            reconciled(EngineKind::Claude, p(Some("opus"), Some("max"))),
            Some("max".into())
        );
        assert_eq!(
            reconciled(EngineKind::Codex, p(Some("gpt-b"), Some("high"))),
            Some("medium".into())
        );
        assert_eq!(reconciled(EngineKind::Codex, p(None, Some("high"))), None);
        assert_eq!(
            reconciled(EngineKind::Agy, p(Some("other"), Some("xhigh"))),
            Some("xhigh".into())
        );
    }

    #[test]
    fn validate_axis_rejects_unsupported_axes_and_bad_shapes() {
        use ProfileAxis::{Effort, Mode, Model};
        assert!(validate_axis(EngineKind::Claude, Model, "opus").is_ok());
        assert!(validate_axis(EngineKind::Codex, Model, "gpt-z").is_ok());
        assert!(validate_axis(EngineKind::Agy, Mode, "accept-edits").is_ok());
        assert!(validate_axis(EngineKind::Codex, Mode, "profile:team").is_ok());
        for (kind, axis, value) in [
            (EngineKind::Grok, Mode, "plan"),
            (EngineKind::OpenCode, Model, "x"),
            (EngineKind::Claude, Model, "a b"),
            (EngineKind::Claude, Effort, "HIGH;"),
            (EngineKind::Claude, Mode, "yolo"),
        ] {
            assert!(
                validate_axis(kind, axis, value).is_err(),
                "{kind:?} {value}"
            );
        }
    }
}
