use std::path::PathBuf;

use serde::{Deserialize, Serialize};

const SETTINGS_FILE: &str = "vp-app.toml";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Settings {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub developer_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub default_repo_root: Option<String>,
}

impl Settings {
    pub fn path() -> Option<PathBuf> {
        Some(vp_paths::vp_config_dir().join(SETTINGS_FILE))
    }

    pub fn load() -> Self {
        let Some(p) = Self::path() else {
            tracing::warn!("config dir 取得失敗、Settings::default() を使用");
            return Self::default();
        };
        if !p.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(&p) {
            Ok(s) => match toml::from_str::<Settings>(&s) {
                Ok(settings) => {
                    tracing::info!("Settings 読込: {}", p.display());
                    settings
                }
                Err(e) => {
                    tracing::warn!(
                        "Settings TOML パース失敗 ({}): {} - default を使用",
                        p.display(),
                        e
                    );
                    Self::default()
                }
            },
            Err(e) => {
                tracing::warn!(
                    "Settings 読込失敗 ({}): {} - default を使用",
                    p.display(),
                    e
                );
                Self::default()
            }
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let p = Self::path().ok_or_else(|| anyhow::anyhow!("config_dir が解決できない"))?;
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let s = toml::to_string_pretty(self)?;
        std::fs::write(&p, s)?;
        tracing::info!("Settings 保存: {}", p.display());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_all_none() {
        let s = Settings::default();
        assert_eq!(s.developer_mode, None);
    }

    #[test]
    fn round_trip_toml() {
        let s = Settings {
            developer_mode: Some(true),
            default_repo_root: Some("/home/mito/repos".to_string()),
        };
        let toml = toml::to_string(&s).unwrap();
        let parsed: Settings = toml::from_str(&toml).unwrap();
        assert_eq!(parsed.developer_mode, Some(true));
        assert_eq!(
            parsed.default_repo_root.as_deref(),
            Some("/home/mito/repos")
        );
    }
}
