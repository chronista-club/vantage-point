use std::path::PathBuf;

use anyhow::{Context, Result};
use club_kdl::{KdlDeserialize, KdlSerialize};

const LOG_LEVELS: [&str; 5] = ["trace", "debug", "info", "warn", "error"];

#[derive(Debug, Clone, Default, PartialEq, KdlDeserialize, KdlSerialize)]
#[kdl(document)]
pub struct SettingsFile {
    // EnvFilter は起動時に固定するため、ログ詳細度の変更には daemon の再起動が必要。
    #[kdl(child, name = "log-level", unwrap_arg)]
    pub log_level: Option<String>,

    #[kdl(child, name = "idle-timeout-minutes", unwrap_arg)]
    pub idle_timeout_minutes: Option<u64>,

    #[kdl(child, name = "default-lane")]
    pub default_lane: Option<DefaultLane>,
}

pub const DEFAULT_IDLE_TIMEOUT_MINUTES: u64 = 5;

// model は UI に出さなくても、既存 settings.kdl・CLI・protocol との互換のため保持する。
#[derive(Debug, Clone, Default, PartialEq, KdlDeserialize, KdlSerialize)]
#[kdl(name = "default-lane")]
pub struct DefaultLane {
    #[kdl(property)]
    pub agent: Option<String>,
    #[kdl(property)]
    pub model: Option<String>,
}

pub const SELECTABLE_AGENTS: [&str; 4] = ["claude", "codex", "agy", "grok"];

pub const DEFAULT_AGENT: &str = "claude";

impl DefaultLane {
    pub fn agent_effective(&self) -> &str {
        self.agent
            .as_deref()
            .map(str::trim)
            .filter(|a| SELECTABLE_AGENTS.contains(a))
            .unwrap_or(DEFAULT_AGENT)
    }

    // agent を見ずに model を採用すると、別 engine の model 名を session に書いてしまう。
    pub fn model_effective(&self) -> Option<&str> {
        if !agent_accepts_model(self.agent_effective()) {
            return None;
        }
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .filter(|m| crate::lane::engine_model::is_valid_model(m))
    }
}

pub fn default_lane_agent() -> String {
    SettingsFile::load()
        .default_lane
        .unwrap_or_default()
        .agent_effective()
        .to_string()
}

pub fn default_lane_pair() -> (String, Option<String>) {
    let lane = SettingsFile::load().default_lane.unwrap_or_default();
    (
        lane.agent_effective().to_string(),
        lane.model_effective().map(str::to_string),
    )
}

pub fn agent_accepts_model(agent: &str) -> bool {
    crate::conversation::engine::EngineKind::from_agent(agent)
        .is_some_and(crate::conversation::engine::EngineKind::takes_model_intent)
}

pub fn settings_file_path() -> PathBuf {
    crate::config::config_dir().join("settings.kdl")
}

impl SettingsFile {
    pub fn load() -> Self {
        let path = settings_file_path();
        if !path.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(&path) {
            Ok(s) => match Self::from_kdl(&s) {
                Ok(f) => f,
                Err(e) => {
                    tracing::warn!(
                        "settings.kdl のパースに失敗（既定で続行）: {} — {e}",
                        path.display()
                    );
                    Self::default()
                }
            },
            Err(e) => {
                tracing::warn!(
                    "settings.kdl の読み込みに失敗（既定で続行）: {} — {e}",
                    path.display()
                );
                Self::default()
            }
        }
    }

    pub fn from_kdl(s: &str) -> Result<Self> {
        if s.trim().is_empty() {
            return Ok(Self::default());
        }
        club_kdl::from_str(s).context("settings.kdl パース失敗")
    }

    pub fn to_kdl(&self) -> Result<String> {
        club_kdl::to_string_pretty(self).context("settings.kdl シリアライズ失敗")
    }

    // 不正な directive は全ログを止めうるため、EnvFilter に渡す前に検証する。
    pub fn log_level_valid(&self) -> Option<&str> {
        self.log_level
            .as_deref()
            .map(str::trim)
            .filter(|v| LOG_LEVELS.contains(&v.to_ascii_lowercase().as_str()))
    }

    pub fn idle_timeout_minutes_effective(&self) -> u64 {
        self.idle_timeout_minutes
            .filter(|m| *m > 0)
            .unwrap_or(DEFAULT_IDLE_TIMEOUT_MINUTES)
    }

    #[cfg(test)]
    pub fn save(&self) -> Result<()> {
        Ok(())
    }

    #[cfg(not(test))]
    pub fn save(&self) -> Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

        let path = settings_file_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("config dir 作成失敗: {}", parent.display()))?;
        }
        let body = self.to_kdl()?;

        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("kdl.tmp{}.{seq}", std::process::id()));
        {
            let mut f = std::fs::File::create(&tmp)
                .with_context(|| format!("settings.kdl temp 作成失敗: {}", tmp.display()))?;
            f.write_all(HEADER.as_bytes())?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("settings.kdl rename 失敗: {}", path.display()))?;
        tracing::info!("settings.kdl 保存: {}", path.display());
        Ok(())
    }
}

const HEADER: &str = "\
// VP の user 設定（好み）— VP が読み書きします。手で編集しても構いません。
//
// ここに置くのは「あなたに属する設定」です。マシン固有の環境（claude-cli-path /
// hub-addr）は config.kdl の担当で、キーは重複しません。
// 優先順位: 環境変数 > このファイル > 組み込み既定。
//
// 変更の反映には daemon の再起動が要ります（vp daemon restart）。

";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_missing_yields_default() {
        assert_eq!(SettingsFile::from_kdl("").unwrap(), SettingsFile::default());
        assert_eq!(
            SettingsFile::from_kdl("   \n  ").unwrap(),
            SettingsFile::default()
        );
    }

    #[test]
    fn log_level_roundtrips_through_kdl() {
        let f = SettingsFile {
            log_level: Some("debug".to_string()),
            ..Default::default()
        };
        let kdl = f.to_kdl().unwrap();
        assert!(kdl.contains("log-level"), "kdl: {kdl}");
        assert_eq!(SettingsFile::from_kdl(&kdl).unwrap(), f);
    }

    #[test]
    fn invalid_log_level_degrades_to_none() {
        let f = SettingsFile {
            log_level: Some("verbose".to_string()),
            ..Default::default()
        };
        assert_eq!(f.log_level_valid(), None);
    }

    #[test]
    fn log_level_is_case_insensitive() {
        let f = SettingsFile {
            log_level: Some("DEBUG".to_string()),
            ..Default::default()
        };
        assert_eq!(f.log_level_valid(), Some("DEBUG"));
    }

    #[test]
    fn log_level_trims_surrounding_whitespace() {
        let f = SettingsFile {
            log_level: Some("  info  ".to_string()),
            ..Default::default()
        };
        assert_eq!(f.log_level_valid(), Some("info"));
    }

    #[test]
    fn default_lane_falls_back_to_claude() {
        assert_eq!(DefaultLane::default().agent_effective(), "claude");
        let odd = DefaultLane {
            agent: Some("nonexistent".into()),
            model: None,
        };
        assert_eq!(odd.agent_effective(), "claude");
    }

    #[test]
    fn selectable_agents_are_claude_codex_agy_and_grok() {
        assert_eq!(SELECTABLE_AGENTS, ["claude", "codex", "agy", "grok"]);
        for a in SELECTABLE_AGENTS {
            let l = DefaultLane {
                agent: Some(a.into()),
                model: None,
            };
            assert_eq!(l.agent_effective(), a, "agent={a}");
        }
        for rejected in ["opencode", "vpcode", "nonexistent"] {
            let l = DefaultLane {
                agent: Some(rejected.into()),
                model: None,
            };
            assert_eq!(
                l.agent_effective(),
                "claude",
                "対象外 agent={rejected} は claude に fallback"
            );
        }
    }

    #[test]
    fn model_is_dropped_when_the_agent_cannot_take_one() {
        for agent in ["codex", "grok"] {
            let bad = DefaultLane {
                agent: Some(agent.into()),
                model: Some("claude-opus-5".into()),
            };
            assert_eq!(bad.agent_effective(), agent);
            assert_eq!(
                bad.model_effective(),
                None,
                "{agent} は model を受け付けないので落とす"
            );
        }
    }

    #[test]
    fn model_survives_for_an_agent_that_takes_one() {
        let good_claude = DefaultLane {
            agent: Some("claude".into()),
            model: Some("claude-opus-5".into()),
        };
        assert_eq!(good_claude.model_effective(), Some("claude-opus-5"));

        let good_agy = DefaultLane {
            agent: Some("agy".into()),
            model: Some("gemini-3-pro".into()),
        };
        assert_eq!(good_agy.model_effective(), Some("gemini-3-pro"));
    }

    #[test]
    fn malformed_model_is_dropped() {
        let injected = DefaultLane {
            agent: Some("claude".into()),
            model: Some("opus; rm -rf /".into()),
        };
        assert_eq!(injected.model_effective(), None);
    }

    #[test]
    fn default_lane_roundtrips_through_kdl() {
        let f = SettingsFile {
            default_lane: Some(DefaultLane {
                agent: Some("claude".into()),
                model: Some("claude-opus-5".into()),
            }),
            ..Default::default()
        };
        let kdl = f.to_kdl().unwrap();
        assert!(kdl.contains("default-lane"), "kdl: {kdl}");
        assert_eq!(SettingsFile::from_kdl(&kdl).unwrap(), f);
    }

    fn compat_sample() -> SettingsFile {
        SettingsFile {
            log_level: Some("debug".into()),
            idle_timeout_minutes: Some(7),
            default_lane: Some(DefaultLane {
                agent: Some("claude".into()),
                model: Some("claude-opus-5".into()),
            }),
        }
    }

    // club-kdl 0.12.0 が書き出した互換性検証用の実物（HEADER より前）。
    const WRITTEN_BY_CLUB_KDL_012: &str = concat!(
        "log-level debug\n",
        "idle-timeout-minutes 7\n",
        "default-lane agent=claude model=claude-opus-5\n",
    );

    #[test]
    fn reads_settings_kdl_written_by_club_kdl_012() {
        assert_eq!(
            SettingsFile::from_kdl(&format!("{HEADER}{WRITTEN_BY_CLUB_KDL_012}")).unwrap(),
            compat_sample()
        );
    }

    #[test]
    fn settings_kdl_output_matches_club_kdl_012() {
        assert_eq!(compat_sample().to_kdl().unwrap(), WRITTEN_BY_CLUB_KDL_012);
    }

    #[test]
    fn agent_accepts_model_follows_the_engine_capability() {
        assert!(agent_accepts_model("claude"));
        assert!(
            !agent_accepts_model("codex"),
            "codex は model 単独指定を受け付けない"
        );
        assert!(agent_accepts_model("agy"), "agy は model 指定を受け付ける");
        assert!(
            !agent_accepts_model("grok"),
            "grok は engine 側で model を選択する"
        );
        assert!(!agent_accepts_model("nonexistent"));
    }

    #[test]
    fn all_known_levels_are_accepted() {
        for lv in LOG_LEVELS {
            let f = SettingsFile {
                log_level: Some(lv.to_string()),
                ..Default::default()
            };
            assert_eq!(f.log_level_valid(), Some(lv), "level={lv}");
        }
    }
}
