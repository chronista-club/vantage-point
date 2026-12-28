//! 歩荷くんに「任せる」役割（`セッションの命名` / `話題の変化を検知`）の語彙と ON / OFF の永続化。
//!
//! 役割は `bokka.kdl` の `role` ノードに置く（pin と同じ書き手 = `vp bokka` / vp-app の World Peek）。
//!
//! ```kdl
//! role "session-naming" enabled=#true brain="haiku"
//! role "topic-shift" enabled=#false
//! ```
//!
//! - ノードが無い役割は既定で ON（歩荷くんを入れた時点で命名を任せる、という mako 裁定の既定）。
//! - `topic-shift` は `session-naming` の上に乗る役割。命名が OFF なら話題追従も実効 OFF。
//! - `brain` は命名に使う頭脳（[`SessionNamingBrain`]）。無い・読めない値は `local`（会話を外へ送らない）。

use std::path::Path;

use club_kdl::{KdlDeserialize, KdlSerialize};
use serde::{Deserialize, Serialize};

use crate::companions::FrontierEngine;
use crate::config::BokkaConfig;
use crate::error::Result;

/// 歩荷くんに任せられる役割。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BokkaRole {
    /// 会話からセッション名（日本語・15 文字以内・体言止め）を付ける。
    SessionNaming,
    /// 話題が変わったことを検知して名前を付け直す。
    TopicShift,
}

impl BokkaRole {
    /// 表示順の全役割。
    pub const ALL: [Self; 2] = [Self::SessionNaming, Self::TopicShift];

    /// `bokka.kdl` / CLI / JSON で使う識別子。
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::SessionNaming => "session-naming",
            Self::TopicShift => "topic-shift",
        }
    }

    /// 人に見せる名前（World Peek の `Bokka` ノード・`vp bokka status`）。
    #[must_use]
    pub const fn label_ja(self) -> &'static str {
        match self {
            Self::SessionNaming => "セッションの命名",
            Self::TopicShift => "話題の変化を検知",
        }
    }

    /// 識別子から役割を引く（大文字小文字・前後空白は無視）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let key = raw.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|r| r.id() == key)
    }
}

/// セッションの命名に使う頭脳。`Local` 以外は会話の断片を外部サービスへ送る。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionNamingBrain {
    /// 常駐ローカル推論（loopback のみ）。
    #[default]
    Local,
    /// `claude` CLI の Haiku。
    Haiku,
    /// `agy` CLI の Gemini Hydrogen。
    Hydrogen,
}

impl SessionNamingBrain {
    /// 表示順の全頭脳。
    pub const ALL: [Self; 3] = [Self::Local, Self::Haiku, Self::Hydrogen];

    /// `bokka.kdl` / CLI / JSON で使う識別子。
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Haiku => "haiku",
            Self::Hydrogen => "hydrogen",
        }
    }

    /// 人に見せる名前。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Local => "Local",
            Self::Haiku => "Haiku",
            Self::Hydrogen => "Hydrogen",
        }
    }

    /// 識別子から頭脳を引く（大文字小文字・前後空白は無視）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let key = raw.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|b| b.id() == key)
    }

    /// 会話の断片が machine の外へ出るか。
    #[must_use]
    pub const fn is_cloud(self) -> bool {
        self.frontier_target().is_some()
    }

    /// クラウド頭脳が呼ぶ CLI と model id。`Local` は `None`。
    ///
    /// `haiku` は `claude --model` の系列 alias、Hydrogen は `agy models` の id
    /// （2026-12-28 に両方とも実機で 1 ターン確認）。
    #[must_use]
    pub const fn frontier_target(self) -> Option<(FrontierEngine, &'static str)> {
        match self {
            Self::Local => None,
            Self::Haiku => Some((FrontierEngine::Claude, "haiku")),
            Self::Hydrogen => Some((FrontierEngine::Agy, "gemini-4-hydrogen-low")),
        }
    }
}

/// `bokka.kdl` 内の 1 つの `role` エントリ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, KdlDeserialize, KdlSerialize)]
#[kdl(name = "role")]
pub struct RoleEntry {
    #[kdl(argument)]
    pub id: String,
    #[kdl(property)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// `session-naming` の頭脳。`local` は書かない。
    #[kdl(property)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brain: Option<String>,
}

/// 役割ごとの ON / OFF と命名の頭脳（記録そのまま。実効値は [`RoleStates::is_effective`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleStates {
    pub session_naming: bool,
    pub topic_shift: bool,
    #[serde(default)]
    pub session_naming_brain: SessionNamingBrain,
}

impl Default for RoleStates {
    fn default() -> Self {
        Self {
            session_naming: true,
            topic_shift: true,
            session_naming_brain: SessionNamingBrain::Local,
        }
    }
}

impl RoleStates {
    /// `role` ノード列から読む（未知の id は無視、同じ id は後勝ち、無い役割は既定 ON）。
    #[must_use]
    pub fn from_entries(entries: &[RoleEntry]) -> Self {
        let mut states = Self::default();
        for entry in entries {
            if let Some(role) = BokkaRole::parse(&entry.id) {
                states.set(role, entry.enabled.unwrap_or(true));
                if role == BokkaRole::SessionNaming {
                    states.session_naming_brain = entry
                        .brain
                        .as_deref()
                        .and_then(SessionNamingBrain::parse)
                        .unwrap_or_default();
                }
            }
        }
        states
    }

    /// 記録された値（UI のトグル表示用）。
    #[must_use]
    pub const fn is_enabled(&self, role: BokkaRole) -> bool {
        match role {
            BokkaRole::SessionNaming => self.session_naming,
            BokkaRole::TopicShift => self.topic_shift,
        }
    }

    /// 実際に働くか。`topic-shift` は `session-naming` が ON の時だけ働く。
    #[must_use]
    pub const fn is_effective(&self, role: BokkaRole) -> bool {
        match role {
            BokkaRole::SessionNaming => self.session_naming,
            BokkaRole::TopicShift => self.session_naming && self.topic_shift,
        }
    }

    pub fn set(&mut self, role: BokkaRole, enabled: bool) {
        match role {
            BokkaRole::SessionNaming => self.session_naming = enabled,
            BokkaRole::TopicShift => self.topic_shift = enabled,
        }
    }

    /// 全役割を `role` ノード列にする（書き戻し用、表示順）。
    #[must_use]
    pub fn to_entries(self) -> Vec<RoleEntry> {
        BokkaRole::ALL
            .into_iter()
            .map(|role| RoleEntry {
                id: role.id().to_string(),
                enabled: Some(self.is_enabled(role)),
                brain: (role == BokkaRole::SessionNaming && self.session_naming_brain.is_cloud())
                    .then(|| self.session_naming_brain.id().to_string()),
            })
            .collect()
    }
}

/// `bokka.kdl` から役割を読む。ファイルが無い・壊れている時は既定（全 ON）に倒す。
///
/// 壊れた設定で命名が黙って止まるより、既定で動く方を選ぶ（壊れていることは `vp bokka status` が伝える）。
#[must_use]
pub fn load_role_states(config_path: &Path) -> RoleStates {
    match BokkaConfig::load(config_path) {
        Ok(Some(cfg)) => RoleStates::from_entries(&cfg.roles),
        _ => RoleStates::default(),
    }
}

/// 役割の ON / OFF を `bokka.kdl` に書く（pin は保つ。ファイルが無ければ役割だけのファイルを作る）。
pub fn set_role_enabled(config_path: &Path, role: BokkaRole, enabled: bool) -> Result<RoleStates> {
    update_role_states(config_path, |states| states.set(role, enabled))
}

/// 命名の頭脳を `bokka.kdl` に書く（pin と ON / OFF は保つ）。
pub fn set_session_naming_brain(
    config_path: &Path,
    brain: SessionNamingBrain,
) -> Result<RoleStates> {
    update_role_states(config_path, |states| states.session_naming_brain = brain)
}

fn update_role_states(
    config_path: &Path,
    change: impl FnOnce(&mut RoleStates),
) -> Result<RoleStates> {
    let mut cfg = BokkaConfig::load(config_path)?.unwrap_or_default();
    let mut states = RoleStates::from_entries(&cfg.roles);
    change(&mut states);
    cfg.roles = states.to_entries();
    cfg.save_atomic(config_path)?;
    Ok(states)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_ids_and_labels_are_stable_vocabulary() {
        assert_eq!(BokkaRole::SessionNaming.id(), "session-naming");
        assert_eq!(BokkaRole::TopicShift.id(), "topic-shift");
        assert_eq!(BokkaRole::SessionNaming.label_ja(), "セッションの命名");
        assert_eq!(BokkaRole::TopicShift.label_ja(), "話題の変化を検知");
        assert_eq!(
            BokkaRole::parse(" Session-Naming "),
            Some(BokkaRole::SessionNaming)
        );
        assert_eq!(BokkaRole::parse("unknown"), None);
    }

    #[test]
    fn missing_roles_default_on_and_topic_shift_depends_on_naming() {
        let s = RoleStates::from_entries(&[]);
        assert!(s.is_effective(BokkaRole::SessionNaming));
        assert!(s.is_effective(BokkaRole::TopicShift));

        let off = RoleStates::from_entries(&[RoleEntry {
            id: "session-naming".into(),
            enabled: Some(false),
            brain: None,
        }]);
        assert!(!off.is_effective(BokkaRole::SessionNaming));
        // 記録上は ON でも、命名が OFF なら話題追従は働かない。
        assert!(off.is_enabled(BokkaRole::TopicShift));
        assert!(!off.is_effective(BokkaRole::TopicShift));
    }

    #[test]
    fn set_role_roundtrips_through_kdl_and_keeps_pins() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bokka.kdl");
        std::fs::write(&path, "pin \"pfnet/plamo-embedding-1b\"\n").unwrap();

        let states = set_role_enabled(&path, BokkaRole::TopicShift, false).unwrap();
        assert!(!states.topic_shift);
        assert!(states.session_naming);

        let cfg = BokkaConfig::load(&path).unwrap().unwrap();
        assert_eq!(cfg.pins.len(), 1, "pin は保たれる");
        let reloaded = load_role_states(&path);
        assert!(!reloaded.topic_shift);
        assert!(reloaded.session_naming);

        set_role_enabled(&path, BokkaRole::TopicShift, true).unwrap();
        assert!(load_role_states(&path).topic_shift);
    }

    #[test]
    fn set_role_creates_file_when_absent_and_broken_file_reads_as_default() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bokka.kdl");
        assert_eq!(load_role_states(&path), RoleStates::default());
        set_role_enabled(&path, BokkaRole::SessionNaming, false).unwrap();
        assert!(!load_role_states(&path).session_naming);

        // 役割だけのファイルに init は既定 pin を足し、役割は保つ。
        let init = crate::config::init_config(&path, false).unwrap();
        assert!(!init.already_exists);
        assert!(!init.pins.is_empty());
        assert!(!load_role_states(&path).session_naming);
        // pin が入った後の init は従来どおり上書きしない。
        assert!(
            crate::config::init_config(&path, false)
                .unwrap()
                .already_exists
        );

        std::fs::write(&path, "role {{{ broken").unwrap();
        assert_eq!(load_role_states(&path), RoleStates::default());
    }

    #[test]
    fn session_naming_brain_defaults_local_and_unknown_values_stay_local() {
        assert_eq!(
            RoleStates::default().session_naming_brain,
            SessionNamingBrain::Local
        );
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bokka.kdl");
        for (body, want) in [
            (
                "role \"session-naming\" enabled=#true\n",
                SessionNamingBrain::Local,
            ),
            (
                "role \"session-naming\" brain=\"haiku\"\n",
                SessionNamingBrain::Haiku,
            ),
            (
                "role \"session-naming\" brain=\" Hydrogen \"\n",
                SessionNamingBrain::Hydrogen,
            ),
            (
                "role \"session-naming\" brain=\"gpt\"\n",
                SessionNamingBrain::Local,
            ),
            // brain は命名だけの設定
            (
                "role \"topic-shift\" brain=\"haiku\"\n",
                SessionNamingBrain::Local,
            ),
        ] {
            std::fs::write(&path, body).unwrap();
            assert_eq!(load_role_states(&path).session_naming_brain, want, "{body}");
        }
        std::fs::write(&path, "role {{{ broken").unwrap();
        assert!(!load_role_states(&path).session_naming_brain.is_cloud());
    }

    #[test]
    fn brain_and_switches_do_not_overwrite_each_other_and_local_is_not_written() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bokka.kdl");
        std::fs::write(&path, "pin \"pfnet/plamo-embedding-1b\"\n").unwrap();

        set_role_enabled(&path, BokkaRole::TopicShift, false).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("brain"));

        let s = set_session_naming_brain(&path, SessionNamingBrain::Haiku).unwrap();
        assert!(!s.topic_shift && s.session_naming);
        set_role_enabled(&path, BokkaRole::SessionNaming, false).unwrap();
        let s = load_role_states(&path);
        assert_eq!(s.session_naming_brain, SessionNamingBrain::Haiku);
        assert!(!s.session_naming && !s.topic_shift);
        let cfg = BokkaConfig::load(&path).unwrap().unwrap();
        assert_eq!(cfg.pins.len(), 1);
        // pin の操作で書き直しても頭脳は残る
        cfg.save_atomic(&path).unwrap();
        assert_eq!(
            load_role_states(&path).session_naming_brain,
            SessionNamingBrain::Haiku
        );

        set_session_naming_brain(&path, SessionNamingBrain::Local).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("brain"));
    }

    #[test]
    fn cloud_brains_map_to_the_verified_cli_models() {
        use SessionNamingBrain::{Haiku, Hydrogen, Local};
        assert_eq!(Local.frontier_target(), None);
        assert_eq!(
            Haiku.frontier_target(),
            Some((FrontierEngine::Claude, "haiku"))
        );
        assert_eq!(
            Hydrogen.frontier_target(),
            Some((FrontierEngine::Agy, "gemini-4-hydrogen-low"))
        );
        for brain in SessionNamingBrain::ALL {
            assert_eq!(SessionNamingBrain::parse(brain.id()), Some(brain));
            assert_eq!(brain.is_cloud(), brain.frontier_target().is_some());
        }
    }

    #[test]
    fn unknown_role_properties_do_not_break_loading() {
        // brain を知らない版が新しい bokka.kdl を読んでも壊れないことの代理確認
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bokka.kdl");
        std::fs::write(&path, "role \"topic-shift\" enabled=#false future=\"x\"\n").unwrap();
        assert!(!load_role_states(&path).topic_shift);
    }
}
